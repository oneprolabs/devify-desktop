//! A page token freezes the ordered IDs, not the message database. Presentation
//! is read for the requested IDs only, and never changes the continuation.
use crate::{
    settings::UploadOwner,
    wechat::query::{self, SessionItem},
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, BufRead, BufReader, BufWriter, Cursor, Read, Seek, SeekFrom, Write},
    mem::size_of,
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

pub(crate) const EXPIRED: &str = "SESSION_PAGE_EXPIRED: 会话列表已更新，请刷新后继续。";
const TOO_LARGE: &str = "会话列表超出本机分页快照可用空间。";
const MEMORY_BUDGET: usize = 8 * 1024 * 1024;
const SPILL_BUDGET: usize = 64 * 1024 * 1024;
const MAX_TOKENS: usize = 128;
const IDLE_TTL: Duration = Duration::from_secs(15 * 60);
const OFFSET_BYTES: usize = size_of::<u32>();
type Token = [u8; 36];

#[derive(Clone, PartialEq, Eq)]
struct Scope {
    data: PathBuf,
    owner: UploadOwner,
    revision: (u64, u64),
    search: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Layout {
    count: usize,
    bytes: usize,
    fingerprint: u64,
}

// Both backings use [little-endian u32 byte offsets, including end][UTF-8 IDs].
// An oversized roster keeps its index on disk too, so continuation reads are
// proportional to a page, not to the number of conversations.
enum StoredIds {
    Memory(Box<[u8]>),
    Spill(Mutex<File>),
}

struct Roster {
    scope: Scope,
    layout: Layout,
    ids: StoredIds,
}

struct Entry {
    token: Token,
    last_used: Instant,
    roster: Arc<Roster>,
}

struct Usage {
    memory: usize,
    spill: usize,
}

struct Cache {
    entries: VecDeque<Entry>,
    memory_budget: usize,
    spill_budget: usize,
}

static ROSTERS: LazyLock<Mutex<Cache>> =
    LazyLock::new(|| Mutex::new(Cache::new(MEMORY_BUDGET, SPILL_BUDGET)));

pub(crate) fn clear(data: &std::path::Path) {
    if let Ok(mut cache) = ROSTERS.lock() {
        cache
            .entries
            .retain(|entry| entry.roster.scope.data != data);
    }
}

// Keep the scoped identity and bounded page parameters explicit.
#[allow(clippy::too_many_arguments)]
pub(crate) fn page(
    data: PathBuf,
    owner: UploadOwner,
    token: String,
    revision: (u64, u64),
    search: String,
    offset: usize,
    limit: usize,
    read: impl FnOnce() -> Result<Vec<SessionItem>, String>,
) -> Result<Vec<String>, String> {
    page_in(
        &ROSTERS,
        Scope {
            data,
            owner,
            revision,
            search,
        },
        &token,
        offset,
        limit,
        Instant::now,
        read,
    )
}

fn page_in(
    cache: &Mutex<Cache>,
    scope: Scope,
    token: &str,
    offset: usize,
    limit: usize,
    now: impl Fn() -> Instant,
    read: impl FnOnce() -> Result<Vec<SessionItem>, String>,
) -> Result<Vec<String>, String> {
    let token: Token = token.as_bytes().try_into().map_err(|_| EXPIRED)?;
    if !token.iter().all(|b| b.is_ascii_hexdigit() || *b == b'-') {
        return Err(EXPIRED.into());
    }
    let live = cache.lock().map_err(|_| EXPIRED)?.get(&scope, token, now());
    if let Some(roster) = live {
        return roster.page(offset, limit);
    }
    if offset != 0 {
        return Err(EXPIRED.into());
    }
    // Offset zero starts a snapshot or retries a live token. After expiry the
    // client must restart with a fresh UUID; a continuation never starts one.
    let mut rows: Vec<_> = read()?
        .into_iter()
        .map(|row| (row.username, row.last_time))
        .collect();
    rows.sort_unstable_by(|(a, at), (b, bt)| bt.cmp(at).then_with(|| a.cmp(b)));
    let ids: Vec<_> = {
        let mut seen = HashSet::with_capacity(rows.len());
        rows.iter()
            .map(|(id, _)| id.as_str())
            .filter(|id| seen.insert(*id))
            .collect()
    };
    let layout = Layout::new(&ids)?;
    let spill = {
        let mut cache = cache.lock().map_err(|_| EXPIRED)?;
        if let Some(roster) = cache.reuse(&scope, token, layout, &ids, now()) {
            drop(cache);
            return roster.page(0, limit);
        }
        cache.needs_spill(&scope, layout)?
    };
    let candidate = Arc::new(Roster::new(scope, layout, &ids, spill)?);
    let roster = {
        let mut cache = cache.lock().map_err(|_| EXPIRED)?;
        let now = now();
        // Another first page may have admitted this token or roster while we
        // built the backing. The first published token binding always wins.
        cache
            .reuse(&candidate.scope, token, layout, &ids, now)
            .unwrap_or_else(|| cache.insert(token, candidate, now))
    };
    roster.page(0, limit)
}

impl Cache {
    fn new(memory_budget: usize, spill_budget: usize) -> Self {
        Self {
            entries: VecDeque::with_capacity(MAX_TOKENS),
            memory_budget,
            spill_budget,
        }
    }

    fn get(&mut self, scope: &Scope, token: Token, now: Instant) -> Option<Arc<Roster>> {
        self.entries
            .retain(|entry| now.saturating_duration_since(entry.last_used) < IDLE_TTL);
        let index = self
            .entries
            .iter()
            .position(|entry| entry.token == token && entry.roster.scope == *scope)?;
        let mut entry = self.entries.remove(index)?;
        entry.last_used = now;
        let roster = Arc::clone(&entry.roster);
        self.entries.push_front(entry);
        Some(roster)
    }

    fn reuse(
        &mut self,
        scope: &Scope,
        token: Token,
        layout: Layout,
        ids: &[&str],
        now: Instant,
    ) -> Option<Arc<Roster>> {
        if let Some(roster) = self.get(scope, token, now) {
            return Some(roster);
        }
        let mut checked = HashSet::new();
        let shared = self.entries.iter().find_map(|entry| {
            let roster = &entry.roster;
            (roster.scope == *scope
                && roster.layout == layout
                && checked.insert(Arc::as_ptr(roster))
                && roster.same_ids(ids))
            .then(|| Arc::clone(roster))
        })?;
        Some(self.insert(token, shared, now))
    }

    fn insert(&mut self, token: Token, roster: Arc<Roster>, now: Instant) -> Arc<Roster> {
        if self.entries.len() == MAX_TOKENS {
            self.entries.pop_back();
        }
        self.entries.push_front(Entry {
            token,
            last_used: now,
            roster: Arc::clone(&roster),
        });
        loop {
            let usage = self.usage();
            if usage.memory <= self.memory_budget && usage.spill <= self.spill_budget {
                return roster;
            }
            // The newest roster fits on its own (checked before construction).
            self.entries.pop_back();
        }
    }

    fn entry_bytes(&self) -> usize {
        size_of::<Mutex<Self>>() + self.entries.capacity() * size_of::<Entry>()
    }

    fn needs_spill(&self, scope: &Scope, layout: Layout) -> Result<bool, String> {
        let overhead = self.entry_bytes() + Roster::overhead(scope);
        if overhead > self.memory_budget {
            return Err(TOO_LARGE.into());
        }
        let spill = layout.bytes > self.memory_budget - overhead;
        if spill && layout.bytes > self.spill_budget {
            return Err(TOO_LARGE.into());
        }
        Ok(spill)
    }

    // Logical retained bytes: reserved token slots, each distinct Arc and its
    // owned capacities. Not allocator/RSS overhead or in-flight backing, catalogs
    // and replies (the command has two local read permits).
    fn usage(&self) -> Usage {
        let mut usage = Usage {
            memory: self.entry_bytes(),
            spill: 0,
        };
        let mut seen = HashSet::with_capacity(self.entries.len());
        for roster in self.entries.iter().map(|entry| &entry.roster) {
            if seen.insert(Arc::as_ptr(roster)) {
                usage.memory += Roster::overhead(&roster.scope);
                match &roster.ids {
                    StoredIds::Memory(ids) => usage.memory += ids.len(),
                    StoredIds::Spill(_) => usage.spill += roster.layout.bytes,
                }
            }
        }
        usage
    }
}

impl Layout {
    fn new(ids: &[&str]) -> Result<Self, String> {
        let bytes = ids.iter().fold(table_bytes(ids.len()), |size, id| {
            size.saturating_add(id.len())
        });
        if bytes > u32::MAX as usize {
            return Err(TOO_LARGE.into());
        }
        let mut fingerprint = DefaultHasher::new();
        ids.hash(&mut fingerprint);
        Ok(Self {
            count: ids.len(),
            bytes,
            fingerprint: fingerprint.finish(),
        })
    }
}

impl Roster {
    fn overhead(scope: &Scope) -> usize {
        let owner = &scope.owner;
        // Arc's two reference counts plus its payload and owned scope strings.
        size_of::<Self>()
            + 2 * size_of::<usize>()
            + scope.data.capacity()
            + scope.search.capacity()
            + owner.account_id.capacity()
            + owner.base_url.capacity()
            + owner.space_id.capacity()
            + owner.device_id.capacity()
    }

    fn new(scope: Scope, layout: Layout, ids: &[&str], spill: bool) -> Result<Self, String> {
        let storage_error = |error| format!("无法保存本机会话分页快照：{error}");
        let ids = if spill {
            // An anonymous file carries only IDs and closes with the last Arc.
            let mut file = tempfile::tempfile().map_err(storage_error)?;
            let mut writer = BufWriter::new(&mut file);
            write_ids(&mut writer, ids)
                .and_then(|_| writer.flush())
                .map_err(storage_error)?;
            drop(writer);
            StoredIds::Spill(Mutex::new(file))
        } else {
            let mut bytes = Vec::with_capacity(layout.bytes);
            write_ids(&mut bytes, ids).map_err(storage_error)?;
            StoredIds::Memory(bytes.into_boxed_slice())
        };
        Ok(Self { scope, layout, ids })
    }

    fn same_ids(&self, ids: &[&str]) -> bool {
        match &self.ids {
            StoredIds::Memory(bytes) => ids_equal(bytes.as_ref(), ids).unwrap_or(false),
            StoredIds::Spill(file) => file.lock().is_ok_and(|mut file| {
                file.rewind().is_ok() && ids_equal(BufReader::new(&mut *file), ids).unwrap_or(false)
            }),
        }
    }

    fn page(&self, offset: usize, limit: usize) -> Result<Vec<String>, String> {
        let end = offset
            .saturating_add(limit.clamp(1, 100))
            .min(self.layout.count);
        if offset >= end {
            return Ok(Vec::new());
        }
        let result = match &self.ids {
            StoredIds::Memory(bytes) => {
                read_page(Cursor::new(bytes.as_ref()), self.layout, offset, end)
            }
            StoredIds::Spill(file) => {
                let mut file = file.lock().map_err(|_| EXPIRED)?;
                read_page(BufReader::new(&mut *file), self.layout, offset, end)
            }
        };
        result.map_err(|_| EXPIRED.into())
    }
}

fn table_bytes(count: usize) -> usize {
    count.saturating_add(1).saturating_mul(OFFSET_BYTES)
}

fn write_ids(out: &mut impl Write, ids: &[&str]) -> io::Result<()> {
    let mut offset = 0u32;
    out.write_all(&offset.to_le_bytes())?;
    for id in ids {
        offset += id.len() as u32;
        out.write_all(&offset.to_le_bytes())?;
    }
    for id in ids {
        out.write_all(id.as_bytes())?;
    }
    Ok(())
}

fn read_offset(input: &mut impl Read) -> io::Result<usize> {
    let mut bytes = [0; OFFSET_BYTES];
    input.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes) as usize)
}

fn ids_equal(mut input: impl BufRead, ids: &[&str]) -> io::Result<bool> {
    // Fingerprints select candidates, not identity: compare ID boundaries and bytes.
    let mut end = 0;
    if read_offset(&mut input)? != end {
        return Ok(false);
    }
    for id in ids {
        end += id.len();
        if read_offset(&mut input)? != end {
            return Ok(false);
        }
    }
    for id in ids {
        let mut remaining = id.as_bytes();
        while !remaining.is_empty() {
            let buffer = input.fill_buf()?;
            let count = buffer.len().min(remaining.len());
            if count == 0 || buffer[..count] != remaining[..count] {
                return Ok(false);
            }
            input.consume(count);
            remaining = &remaining[count..];
        }
    }
    Ok(true)
}

fn read_page(
    mut input: impl Read + Seek,
    layout: Layout,
    start: usize,
    end: usize,
) -> io::Result<Vec<String>> {
    input.seek(SeekFrom::Start((start * OFFSET_BYTES) as u64))?;
    let offsets = (start..=end)
        .map(|_| read_offset(&mut input))
        .collect::<io::Result<Vec<_>>>()?;
    let header = table_bytes(layout.count);
    if offsets[end - start] > layout.bytes - header || offsets.windows(2).any(|p| p[0] > p[1]) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    input.seek(SeekFrom::Start((header + offsets[0]) as u64))?;
    offsets
        .windows(2)
        .map(|pair| {
            let mut id = vec![0; pair[1] - pair[0]];
            input.read_exact(&mut id)?;
            String::from_utf8(id).map_err(|_| io::ErrorKind::InvalidData.into())
        })
        .collect()
}

pub(crate) fn present(
    ids: Vec<String>,
    details: Vec<SessionItem>,
    whatsapp: bool,
) -> Vec<SessionItem> {
    let mut details: HashMap<_, _> = details
        .into_iter()
        .map(|row| (row.username.clone(), row))
        .collect();
    ids.into_iter()
        .map(|username| {
            details.remove(&username).unwrap_or_else(|| {
                let display = match username.char_indices().nth(120) {
                    Some((end, _)) => format!("{}…", &username[..end]),
                    None => username.clone(),
                };
                SessionItem {
                    display,
                    is_group: if whatsapp {
                        username.ends_with("@g.us")
                    } else {
                        query::is_group_username(&username)
                    },
                    username,
                    last_time: None,
                    member_count: None,
                    preview: None,
                    unread: None,
                    community: None,
                }
            })
        })
        .collect()
}

#[cfg(test)]
mod tests;
