//! Snapshot copy + page decryption into a read-only cache used by the query layer.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufReader, BufWriter, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use super::crypto;
use super::discover::{Account, DbFile};
use super::keys::{self, KeyStore};
use super::{resource_recovery, wal};

#[derive(Serialize, Clone, Debug)]
pub struct DecryptOutcome {
    pub account: String,
    pub rel: String,
    /// ok | cached | no-key | failed
    pub status: String,
    pub pages: u64,
    pub failed_page: Option<u64>,
    pub error: Option<String>,
    pub wal: Option<wal::WalOutcome>,
    pub output: Option<String>,
    #[serde(skip)]
    pub(crate) failure: Option<ReadFailure>,
}

impl DecryptOutcome {
    pub(crate) fn readable(&self) -> bool {
        matches!(self.status.as_str(), "ok" | "cached")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub(crate) enum ReadFailure {
    FileMissing,
    PermissionDenied,
    ShortRead,
    ReadIo,
    InvalidHeader,
    KeyMissing,
    KeyInvalid,
    PageOneAuth {
        salt_changed: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        recovery: Option<resource_recovery::RecoveryReject>,
    },
    SourceChanged,
    PageAuth,
    Decrypt,
    SnapshotIo,
    RecoveryKeyWrite,
    RecoveryKeyChanged,
    Wal,
}

impl From<ErrorKind> for ReadFailure {
    fn from(kind: ErrorKind) -> Self {
        match kind {
            ErrorKind::NotFound => Self::FileMissing,
            ErrorKind::PermissionDenied => Self::PermissionDenied,
            ErrorKind::UnexpectedEof => Self::ShortRead,
            _ => Self::ReadIo,
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
struct SyncMeta {
    entries: BTreeMap<String, SyncEntry>,
}

#[derive(Serialize, Deserialize, Clone)]
struct SyncEntry {
    src_size: u64,
    src_mtime: u64,
    out_size: u64,
    #[serde(default)]
    wal_size: u64,
    #[serde(default)]
    wal_mtime: u64,
    /// Older entries and snapshots made with WAL replay disabled must retry a nonempty WAL.
    #[serde(default)]
    wal_replayed: bool,
    /// Salt of the key that produced this decrypted copy. The cache is only reusable while the
    /// same salt still unlocks the database: entries written before this field existed carry an
    /// empty value and therefore force one re-decryption instead of trusting a stale copy.
    #[serde(default)]
    key_salt: String,
}

pub fn cache_dir(app_data_dir: &Path, account: &str) -> PathBuf {
    crate::local_scope::root(app_data_dir).join("wechat-cache").join(account)
}

fn meta_path(cache: &Path) -> PathBuf {
    cache.join("_sync.json")
}

fn load_meta(cache: &Path) -> SyncMeta {
    fs::read_to_string(meta_path(cache))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save_meta(cache: &Path, meta: &SyncMeta) {
    if let Ok(text) = serde_json::to_string_pretty(meta) {
        let _ = fs::write(meta_path(cache), text);
    }
}

fn signature_from_metadata(metadata: &fs::Metadata) -> (u64, u64) {
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos().min(u64::MAX as u128) as u64)
        .unwrap_or(0);
    (metadata.len(), modified)
}

fn file_signature(path: &Path) -> (u64, u64) {
    fs::metadata(path)
        .as_ref()
        .map(signature_from_metadata)
        .unwrap_or((0, 0))
}

/// Make an independent copy of an existing local cache file. On APFS the two
/// files can share blocks until edited. Keep the regular copy fallback for
/// other volumes and for a temporary file left by an interrupted attempt.
fn copy_local_snapshot(source: &Path, destination: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        if let (Ok(src), Ok(dst)) = (
            CString::new(source.as_os_str().as_bytes()),
            CString::new(destination.as_os_str().as_bytes()),
        ) {
            // Both C strings live through the call. clonefile creates a distinct
            // file, so editing the temporary snapshot does not change the source.
            if unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), 0) } == 0 {
                return Ok(());
            }
        }
    }
    fs::copy(source, destination).map(|_| ())
}

/// Another reader (e.g. automatic backup) can update the cache before a chat poll.
pub fn snapshot_revision(outcomes: &[DecryptOutcome]) -> String {
    let mut hash = DefaultHasher::new();
    for outcome in outcomes {
        if let Some(output) = outcome.output.as_deref() {
            (
                outcome.rel.as_str(),
                file_signature(Path::new(output)),
                file_signature(&wal_path(output)),
            )
                .hash(&mut hash);
        }
    }
    format!("{:016x}", hash.finish())
}

fn wal_path(path: &str) -> PathBuf {
    sidecar(Path::new(path), "-wal")
}

fn base_path(path: &Path) -> PathBuf {
    sidecar(path, ".base")
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}{}", path.to_string_lossy(), suffix))
}

fn remove_if_exists(path: &Path) {
    let _ = fs::remove_file(path);
}

fn failed(
    account: &str,
    rel: &str,
    failure: ReadFailure,
    error: impl Into<String>,
) -> DecryptOutcome {
    DecryptOutcome {
        account: account.to_string(),
        rel: rel.to_string(),
        status: "failed".into(),
        pages: 0,
        failed_page: None,
        error: Some(error.into()),
        wal: None,
        output: None,
        failure: Some(failure),
    }
}

#[cfg(test)]
fn validated_key(
    db: &DbFile,
    account: &str,
    store: &KeyStore,
) -> Result<([u8; crypto::SALT_LEN], [u8; crypto::KEY_LEN]), DecryptOutcome> {
    validate_key(db, account, store, None).map(|(salt, key, _)| (salt, key))
}

fn validate_key(
    db: &DbFile,
    account: &str,
    store: &KeyStore,
    passphrase_file: Option<&Path>,
) -> Result<([u8; crypto::SALT_LEN], [u8; crypto::KEY_LEN], bool), DecryptOutcome> {
    let no_key = |failure, message| {
        let mut outcome = failed(account, &db.rel, failure, message);
        outcome.status = "no-key".into();
        outcome
    };
    // Discovery and saved metadata may be stale. Authenticate the actual page first.
    let mut page = [0; crypto::PAGE_SIZE];
    File::open(&db.path)
        .and_then(|mut source| source.read_exact(&mut page))
        .map_err(|error| {
            failed(
                account,
                &db.rel,
                error.kind().into(),
                format!("无法读取数据库首页：{error}"),
            )
        })?;
    let salt = crypto::read_salt(&page).ok_or_else(|| {
        failed(
            account,
            &db.rel,
            ReadFailure::InvalidHeader,
            "数据库格式已变化，稍后重新读取。",
        )
    })?;
    let entry = keys::lookup(store, account, &db.rel)
        .ok_or_else(|| no_key(ReadFailure::KeyMissing, "没有该数据库的密钥。"))?;
    let enc_key: [u8; crypto::KEY_LEN] = hex::decode(&entry.enc_key)
        .ok()
        .and_then(|key| key.try_into().ok())
        .ok_or_else(|| no_key(ReadFailure::KeyInvalid, "保存的密钥格式无效。"))?;
    if !crypto::verify_key(&page, &enc_key) {
        let saved_salt = hex::decode(&entry.salt)
            .ok()
            .filter(|saved| saved.len() == salt.len());
        let salt_changed = saved_salt.as_deref().map(|saved| saved != salt);
        let mut recovery = None;
        if db.rel == resource_recovery::DATABASE && salt_changed == Some(true) {
            if let (Some(path), Some(previous_salt)) = (passphrase_file, saved_salt.as_deref()) {
                match resource_recovery::revalidate(&page, &enc_key, previous_salt, path) {
                    Ok(new_key) => return Ok((salt, new_key, true)),
                    Err(reason) => recovery = Some(reason),
                }
            }
        }
        return Err(no_key(
            ReadFailure::PageOneAuth { salt_changed, recovery },
            "已保存的密钥未通过数据库首页校验。",
        ));
    }
    Ok((salt, enc_key, false))
}

/// Copy a plaintext database together with its WAL so SQLite can see the latest committed state.
fn copy_plaintext(db: &DbFile, out: &Path) -> Result<u64, (ReadFailure, String)> {
    let size = fs::copy(&db.path, out)
        .map_err(|e| (ReadFailure::SnapshotIo, format!("复制明文数据库失败：{e}")))?;
    let src_wal = sidecar(Path::new(&db.path), "-wal");
    let out_wal = sidecar(out, "-wal");
    let src_shm = sidecar(Path::new(&db.path), "-shm");
    let out_shm = sidecar(out, "-shm");
    if src_wal.exists() {
        fs::copy(&src_wal, &out_wal)
            .map_err(|e| (ReadFailure::Wal, format!("复制 WAL 失败：{e}")))?;
    } else {
        remove_if_exists(&out_wal);
    }
    if src_shm.exists() {
        let _ = fs::copy(&src_shm, &out_shm);
    } else {
        remove_if_exists(&out_shm);
    }
    Ok(size)
}

fn decrypt_file(
    db: &DbFile,
    out: &Path,
    salt: &[u8],
    enc_key: &[u8],
    expected_pages: u64,
    replay_wal: bool,
) -> DecryptOutcome {
    let fail = |reason, error: String| failed("", &db.rel, reason, error);
    let mut pages: u64 = 0;

    let mac_key = match crypto::derive_mac_key(enc_key, salt) {
        Ok(mac) => mac,
        Err(error) => return fail(ReadFailure::Decrypt, error),
    };

    let source = match File::open(&db.path) {
        Ok(file) => file,
        Err(error) => return fail(error.kind().into(), format!("无法读取数据库：{error}")),
    };
    let mut reader = BufReader::new(source);
    let tmp = out.with_extension("db.part");
    let sink = match File::create(&tmp) {
        Ok(file) => file,
        Err(error) => {
            return fail(
                ReadFailure::SnapshotIo,
                format!("无法创建临时文件：{error}"),
            )
        }
    };
    let mut writer = BufWriter::new(sink);

    let mut page = vec![0u8; crypto::PAGE_SIZE];
    let mut pgno: u32 = 1;
    loop {
        let read = reader.read(&mut page).and_then(|n| {
            if n > 0 {
                reader.read_exact(&mut page[n..])?;
            }
            Ok(n)
        });
        match read {
            Ok(0) if pages >= expected_pages => break,
            Ok(0) => {
                remove_if_exists(&tmp);
                return fail(
                    ReadFailure::ShortRead,
                    "读取期间数据库缩短，稍后重新读取。".into(),
                );
            }
            Ok(_) => {}
            Err(error) => {
                remove_if_exists(&tmp);
                return fail(
                    error.kind().into(),
                    format!("读取第 {pgno} 页失败：{error}"),
                );
            }
        }
        if pgno == 1 && !page.starts_with(salt) {
            remove_if_exists(&tmp);
            return fail(
                ReadFailure::SourceChanged,
                "数据库首页已变化，稍后重新读取。".into(),
            );
        }
        if !crypto::verify_page(&page, &mac_key, pgno) {
            remove_if_exists(&tmp);
            let mut outcome = fail(
                ReadFailure::PageAuth,
                format!("第 {pgno} 页 HMAC 校验失败：密钥与该数据库不匹配，或读取时文件正在被写入。"),
            );
            outcome.failed_page = Some(pgno as u64);
            return outcome;
        }
        match crypto::decrypt_page(&page, enc_key, pgno) {
            Ok(plain) => {
                if let Err(error) = writer.write_all(&plain) {
                    remove_if_exists(&tmp);
                    return fail(
                        ReadFailure::SnapshotIo,
                        format!("写入解密数据失败：{error}"),
                    );
                }
            }
            Err(error) => {
                remove_if_exists(&tmp);
                return fail(ReadFailure::Decrypt, error);
            }
        }
        pages = pgno as u64;
        pgno = pgno.saturating_add(1);
    }

    if let Err(error) = writer.flush() {
        remove_if_exists(&tmp);
        return fail(
            ReadFailure::SnapshotIo,
            format!("刷新解密数据失败：{error}"),
        );
    }
    drop(writer);

    let base = base_path(out);
    let base_part = sidecar(&tmp, ".base.part");
    if let Err(error) = copy_local_snapshot(&tmp, &base_part) {
        remove_if_exists(&tmp);
        remove_if_exists(&base_part);
        return fail(
            ReadFailure::SnapshotIo,
            format!("保存解密基线失败：{error}"),
        );
    }

    let wal_outcome = if replay_wal {
        match replay_snapshot_wal(db, &tmp, enc_key, &mac_key) {
            Ok(outcome) => Some(outcome),
            Err(error) => {
                remove_if_exists(&tmp);
                remove_if_exists(&base_part);
                return fail(ReadFailure::Wal, error);
            }
        }
    } else {
        None
    };

    if let Err(error) = fs::rename(&base_part, &base) {
        remove_if_exists(&tmp);
        remove_if_exists(&base_part);
        return fail(
            ReadFailure::SnapshotIo,
            format!("保存解密基线失败：{error}"),
        );
    }

    if let Err(error) = fs::rename(&tmp, out) {
        remove_if_exists(&tmp);
        return fail(
            ReadFailure::SnapshotIo,
            format!("替换解密文件失败：{error}"),
        );
    }
    remove_if_exists(&sidecar(out, "-wal"));
    remove_if_exists(&sidecar(out, "-shm"));

    DecryptOutcome {
        account: String::new(),
        rel: db.rel.clone(),
        status: "ok".into(),
        pages,
        failed_page: None,
        error: None,
        wal: wal_outcome,
        output: Some(out.to_string_lossy().to_string()),
        failure: None,
    }
}

fn replay_snapshot_wal(db: &DbFile, tmp: &Path, enc_key: &[u8], mac_key: &[u8]) -> Result<wal::WalOutcome, String> {
    let mut handle = File::options()
        .read(true)
        .write(true)
        .open(tmp)
        .map_err(|error| format!("无法打开解密文件以重放 WAL：{error}"))?;
    wal::apply(&mut handle, &wal_path(&db.path), enc_key, mac_key)
}

fn refresh_wal(
    db: &DbFile,
    out: &Path,
    salt: &[u8],
    enc_key: &[u8],
    base: &Path,
) -> Result<wal::WalOutcome, (ReadFailure, String)> {
    let mac_key =
        crypto::derive_mac_key(enc_key, salt).map_err(|error| (ReadFailure::Decrypt, error))?;
    let tmp = out.with_extension("db.refresh.part");
    let result = (|| {
        copy_local_snapshot(base, &tmp)
            .map_err(|e| (ReadFailure::SnapshotIo, format!("复制解密基线失败：{e}")))?;
        let outcome = replay_snapshot_wal(db, &tmp, enc_key, &mac_key)
            .map_err(|error| (ReadFailure::Wal, error))?;
        fs::rename(&tmp, out).map_err(|e| {
            (
                ReadFailure::SnapshotIo,
                format!("替换增量解密文件失败：{e}"),
            )
        })?;
        Ok(outcome)
    })();
    if result.is_err() {
        remove_if_exists(&tmp);
        return result;
    }
    remove_if_exists(&sidecar(out, "-wal"));
    remove_if_exists(&sidecar(out, "-shm"));
    result
}

fn is_chat_db(rel: &str) -> bool {
    rel == "session/session.db"
        || rel == "contact/contact.db"
        || rel == "bizchat/bizchat.db"
        // WeChat 4.x also keeps `message/message_0.kvdb` LevelDB sidecars next to the shards.
        // They are not SQLCipher databases, have no derived key, and are not needed to read
        // messages, so the suffix matters here.
        || (rel.starts_with("message/message_") && rel.ends_with(".db"))
        || (rel.starts_with("message/biz_message_") && rel.ends_with(".db"))
        // Voice payloads live in `message/media_0.db` (`VoiceInfo.voice_data`), so the media
        // shard has to be decrypted for transcription and attachment metadata.
        || (rel.starts_with("message/media_") && rel.ends_with(".db"))
        || (rel.starts_with("message/biz_media_") && rel.ends_with(".db"))
        // Avatars live beside the chat databases and are keyed by username, so they are part
        // of rendering a conversation rather than a separate feature.
        || rel.starts_with("head_image/")
}

/// Upgrade an older cache lazily when a business conversation is first opened.
/// Only the previously omitted databases are prepared, never the whole chat history.
pub fn prepare_business_cache(data: &Path, account_id: &str, include_messages: bool) -> Result<(), String> {
    let cache = cache_dir(data, account_id);
    if cache.join("bizchat/bizchat.db").is_file() && (!include_messages || cache.join("message/biz_message_0.db").is_file()) { return Ok(()); }
    let account = super::discover::scan().accounts.into_iter().find(|account| account.id == account_id)
        .ok_or("未找到本机微信账号，请检查微信连接。")?;
    prepare_business_account(data, account, include_messages)
}

fn prepare_business_account(data: &Path, mut account: Account, include_messages: bool) -> Result<(), String> {
    let cache = cache_dir(data, &account.id);
    account.dbs.retain(|db| (db.rel == "bizchat/bizchat.db" || (include_messages && (db.rel.starts_with("message/biz_message_") || db.rel.starts_with("message/biz_media_")))) && db.rel.ends_with(".db") && !cache.join(&db.rel).is_file());
    if account.dbs.is_empty() { return Ok(()); }
    let store = keys::load(&keys::store_path(data));
    let outcomes = decrypt_account(data, &account, &store, true, true);
    if outcomes.iter().any(|outcome| !matches!(outcome.status.as_str(), "ok" | "cached")) {
        return Err("这段微信记录尚未准备好，请在连接器中重新检查微信连接。".into());
    }
    Ok(())
}

pub fn decrypt_account(
    app_data_dir: &Path,
    account: &Account,
    store: &KeyStore,
    apply_wal: bool,
    only_chat: bool,
) -> Vec<DecryptOutcome> {
    decrypt_account_with_recovery(app_data_dir, account, store, apply_wal, only_chat, None)
}

pub(crate) fn decrypt_account_with_recovery(
    app_data_dir: &Path,
    account: &Account,
    store: &KeyStore,
    apply_wal: bool,
    only_chat: bool,
    passphrase_file: Option<&Path>,
) -> Vec<DecryptOutcome> {
    // Explicit refreshes and the automatic coordinator share the same atomic outputs.
    static DECRYPT_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _serial = DECRYPT_SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let recovery_store = passphrase_file.map(|_| keys::store_path(app_data_dir));
    let cache = cache_dir(app_data_dir, &account.id);
    let _ = fs::create_dir_all(&cache);
    let mut meta = load_meta(&cache);
    let mut meta_changed = false;
    let mut outcomes = Vec::new();

    for db in account
        .dbs
        .iter()
        .filter(|db| !only_chat || is_chat_db(&db.rel))
    {
        let out = cache.join(&db.rel);
        if let Some(parent) = out.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let src = Path::new(&db.path);
        let source_metadata = fs::metadata(src);
        let (src_size, src_mtime) = source_metadata
            .as_ref()
            .map(signature_from_metadata)
            .unwrap_or((0, 0));
        let (wal_size, wal_mtime) = file_signature(&wal_path(&db.path));
        let replay_wal = apply_wal && db.encrypted && wal_size > 0;
        if src_size < crypto::PAGE_SIZE as u64
            || (db.encrypted && src_size % crypto::PAGE_SIZE as u64 != 0)
        {
            outcomes.push(failed(
                &account.id,
                &db.rel,
                source_metadata
                    .err()
                    .map_or(ReadFailure::ShortRead, |e| e.kind().into()),
                "数据库无法读取或包含不完整的页面，稍后重新读取。",
            ));
            continue;
        }
        let key = if db.encrypted {
            match validate_key(db, &account.id, store, passphrase_file) {
                Ok(key) => Some(key),
                Err(outcome) => {
                    outcomes.push(outcome);
                    continue;
                }
            }
        } else {
            None
        };

        let key_salt = key
            .as_ref()
            .map_or_else(String::new, |(salt, _, _)| hex::encode(salt));
        if let Some(entry) = meta
            .entries
            .get(&db.rel)
            .filter(|_| !key.as_ref().is_some_and(|(_, _, recovered)| *recovered))
        {
            // Reuse only a snapshot produced from the current, authenticated page salt.
            let matching_key = !db.encrypted || entry.key_salt == key_salt;
            if entry.src_size == src_size
                && entry.src_mtime == src_mtime
                && entry.wal_size == wal_size
                && entry.wal_mtime == wal_mtime
                && (!replay_wal || entry.wal_replayed)
                && out.exists()
                && matching_key
            {
                outcomes.push(DecryptOutcome {
                    account: account.id.clone(),
                    rel: db.rel.clone(),
                    status: "cached".into(),
                    pages: entry.out_size / crypto::PAGE_SIZE as u64,
                    failed_page: None,
                    error: None,
                    wal: None,
                    output: Some(out.to_string_lossy().to_string()),
                    failure: None,
                });
                continue;
            }

            if let Some((salt, enc_key, _)) = key.as_ref().filter(|_| {
                replay_wal && matching_key
                    && entry.src_size == src_size
                    && entry.src_mtime == src_mtime
                    && base_path(&out).exists()
            }) {
                match refresh_wal(db, &out, salt, enc_key, &base_path(&out)) {
                    Ok(wal) => {
                        meta_changed = true;
                        meta.entries.insert(
                            db.rel.clone(),
                            SyncEntry {
                                src_size,
                                src_mtime,
                                out_size: fs::metadata(&out)
                                    .map(|m| m.len())
                                    .unwrap_or(entry.out_size),
                                wal_size,
                                wal_mtime,
                                wal_replayed: true,
                                key_salt,
                            },
                        );
                        outcomes.push(DecryptOutcome {
                            account: account.id.clone(),
                            rel: db.rel.clone(),
                            status: "ok".into(),
                            pages: fs::metadata(&out).map(|m| m.len()).unwrap_or(0) / crypto::PAGE_SIZE as u64,
                            failed_page: None,
                            error: None,
                            wal: Some(wal),
                            output: Some(out.to_string_lossy().to_string()),
                            failure: None,
                        });
                        continue;
                    }
                    Err((failure, error)) => {
                        outcomes.push(failed(&account.id, &db.rel, failure, error));
                        continue;
                    }
                }
            }
        }

        let Some((salt, enc_key, did_recover)) = key else {
            match copy_plaintext(db, &out) {
                Ok(size) => {
                    meta_changed = true;
                    meta.entries.insert(
                        db.rel.clone(),
                        SyncEntry {
                            src_size,
                            src_mtime,
                            out_size: size,
                            wal_size,
                            wal_mtime,
                            wal_replayed: false,
                            key_salt: String::new(),
                        },
                    );
                    outcomes.push(DecryptOutcome {
                        account: account.id.clone(),
                        rel: db.rel.clone(),
                        status: "ok".into(),
                        pages: size / crypto::PAGE_SIZE as u64,
                        failed_page: None,
                        error: None,
                        wal: None,
                        output: Some(out.to_string_lossy().to_string()),
                        failure: None,
                    });
                }
                Err((failure, error)) => {
                    outcomes.push(failed(&account.id, &db.rel, failure, error))
                }
            }
            continue;
        };

        let mut outcome = decrypt_file(
            db,
            &out,
            &salt,
            &enc_key,
            src_size / crypto::PAGE_SIZE as u64,
            replay_wal,
        );
        outcome.account = account.id.clone();
        if outcome.status == "ok" {
            if did_recover {
                let persisted = recovery_store
                    .as_deref()
                    .filter(|path| *path == keys::store_path(app_data_dir))
                    .ok_or(ReadFailure::RecoveryKeyChanged)
                    .and_then(|path| {
                        persist_recovered_key(path, &account.id, store, &salt, &enc_key)
                    });
                if let Err(reason) = persisted {
                    outcomes.push(failed(
                        &account.id,
                        &db.rel,
                        reason,
                        "附件索引恢复后的密钥未能保存，将重新检查。",
                    ));
                    continue;
                }
            }
            let out_size = fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
            meta_changed = true;
            meta.entries.insert(
                db.rel.clone(),
                SyncEntry {
                    src_size,
                    src_mtime,
                    out_size,
                    wal_size,
                    wal_mtime,
                    wal_replayed: replay_wal,
                    key_salt,
                },
            );
        }
        outcomes.push(outcome);
    }

    if meta_changed {
        save_meta(&cache, &meta);
    }
    outcomes
}

fn persist_recovered_key(
    path: &Path,
    account: &str,
    store: &KeyStore,
    salt: &[u8],
    key: &[u8],
) -> Result<(), ReadFailure> {
    let rel = resource_recovery::DATABASE;
    let previous = keys::lookup(store, account, rel);
    let encoded_key = hex::encode(key);
    let encoded_salt = hex::encode(salt);
    let persisted = keys::edit(path, |latest| {
        let current = keys::lookup(latest, account, rel);
        if current.is_some_and(|entry| entry.enc_key == encoded_key && entry.salt == encoded_salt) {
            return (true, false);
        }
        // Preserve concurrent revocation or a newer explicitly imported key.
        if previous.is_none() || current != previous {
            return (false, false);
        }
        keys::store_key(latest, account, rel, key, salt, "已授权口令恢复");
        (true, true)
    })
    .map_err(|_| ReadFailure::RecoveryKeyWrite)?;
    persisted
        .then_some(())
        .ok_or(ReadFailure::RecoveryKeyChanged)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovered_key_preserves_revocation_and_accepts_an_identical_import() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("keys.json");
        let account = "account";
        let rel = resource_recovery::DATABASE;
        let salt = [2; crypto::SALT_LEN];
        let key = [2; crypto::KEY_LEN];
        let mut previous = KeyStore::default();
        keys::store_key(
            &mut previous,
            account,
            rel,
            &[1; crypto::KEY_LEN],
            &[1; crypto::SALT_LEN],
            "old",
        );

        assert_eq!(
            persist_recovered_key(&path, account, &previous, &salt, &key),
            Err(ReadFailure::RecoveryKeyChanged)
        );
        assert!(!path.exists());

        let mut imported = KeyStore::default();
        keys::store_key(&mut imported, account, rel, &key, &salt, "import");
        keys::save(&path, &imported).unwrap();
        assert_eq!(
            persist_recovered_key(&path, account, &previous, &salt, &key),
            Ok(())
        );
        let saved = keys::load(&path);
        assert_eq!(
            keys::lookup(&saved, account, rel),
            keys::lookup(&imported, account, rel)
        );
    }

    #[test]
    fn local_snapshot_copy_is_independent_and_replaces_a_stale_temporary_file() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("base.db");
        let staging = temp.path().join("staging.db");
        fs::write(&source, b"cached snapshot").unwrap();

        copy_local_snapshot(&source, &staging).unwrap();
        assert_eq!(fs::read(&staging).unwrap(), b"cached snapshot");
        fs::write(&staging, b"updated").unwrap();
        assert_eq!(fs::read(&source).unwrap(), b"cached snapshot");

        copy_local_snapshot(&source, &staging).unwrap();
        assert_eq!(fs::read(&staging).unwrap(), b"cached snapshot");
    }

    #[test]
    fn business_metadata_upgrade_defers_messages_and_preserves_existing_cache() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let data = temp.path().join("data");
        let mut dbs = Vec::new();
        for rel in ["bizchat/bizchat.db", "message/biz_message_0.db", "message/message_0.db"] {
            let path = source.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE fixture (value TEXT); INSERT INTO fixture VALUES ('source');").unwrap();
            drop(conn);
            dbs.push(DbFile { rel: rel.into(), path: path.to_string_lossy().into(), size: fs::metadata(&path).unwrap().len(), encrypted: false, salt: None, has_wal: false });
        }
        let account = Account { id: "business-test".into(), dir: source.to_string_lossy().into(), db_count: dbs.len(), encrypted_count: 0, total_bytes: 0, modified_at: None, dbs };
        let cache = cache_dir(&data, &account.id);
        fs::create_dir_all(cache.join("message")).unwrap();
        let ordinary = cache.join("message/message_0.db");
        fs::write(&ordinary, b"existing ordinary cache").unwrap();

        prepare_business_account(&data, account.clone(), false).unwrap();
        assert!(cache.join("bizchat/bizchat.db").is_file());
        assert!(!cache.join("message/biz_message_0.db").exists());
        prepare_business_account(&data, account, true).unwrap();
        assert!(cache.join("message/biz_message_0.db").is_file());
        assert_eq!(fs::read(&ordinary).unwrap(), b"existing ordinary cache");
        let conn = rusqlite::Connection::open(cache.join("message/biz_message_0.db")).unwrap();
        assert_eq!(conn.query_row("SELECT value FROM fixture", [], |row| row.get::<_, String>(0)).unwrap(), "source");
    }

    #[test]
    fn chat_dbs_exclude_kvdb_sidecars() {
        assert!(is_chat_db("message/message_0.db"));
        assert!(is_chat_db("message/message_fts.db"));
        assert!(is_chat_db("message/message_resource.db"));
        assert!(is_chat_db("session/session.db"));
        assert!(is_chat_db("contact/contact.db"));
        assert!(is_chat_db("head_image/head_image.db"));
        // WeChat 4.x LevelDB sidecars have no derived key and are not chat databases.
        assert!(!is_chat_db("message/message_0.kvdb"));
        assert!(!is_chat_db("message/biz_message_0.kvdb"));
        assert!(!is_chat_db("message/media_0.kvdb"));
        assert!(is_chat_db("message/biz_message_0.db"));
        assert!(is_chat_db("message/biz_media_0.db"));
        assert!(is_chat_db("bizchat/bizchat.db"));
        assert!(!is_chat_db("contact/contact_fts.db"));
    }

    fn db(encrypted: bool) -> DbFile {
        DbFile {
            rel: "message/message_0.db".into(),
            path: "/tmp/message_0.db".into(),
            size: 4096,
            encrypted,
            salt: Some("6161".into()),
            has_wal: false,
        }
    }

    fn cached(key_salt: &str) -> SyncEntry {
        SyncEntry {
            src_size: 4096,
            src_mtime: 1,
            out_size: 4096,
            wal_size: 0,
            wal_mtime: 0,
            wal_replayed: false,
            key_salt: key_salt.into(),
        }
    }

    fn store_with(salt: Option<&str>) -> KeyStore {
        let mut store = KeyStore::default();
        if let Some(salt) = salt {
            keys::store_key(
                &mut store,
                "acct",
                "message/message_0.db",
                &[0u8; crypto::KEY_LEN],
                salt.as_bytes(),
                "test",
            );
        }
        store
    }

    #[test]
    fn diagnostic_distinguishes_short_reads_missing_and_malformed_keys() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("fixture.db");
        let mut database = db(true);
        database.path = path.to_string_lossy().into();
        let mut store = KeyStore::default();
        fs::write(&path, [0; 16]).unwrap();
        let short = validated_key(&database, "acct", &store).unwrap_err();
        assert_eq!(short.status, "failed");
        assert_eq!(short.failure, Some(ReadFailure::ShortRead));

        fs::write(&path, [0; crypto::PAGE_SIZE]).unwrap();
        let missing = validated_key(&database, "acct", &store).unwrap_err();
        assert_eq!(missing.status, "no-key");
        assert_eq!(missing.failure, Some(ReadFailure::KeyMissing));
        keys::store_key(&mut store, "acct", &database.rel, &[0; 1], &[0; 16], "test");
        let malformed = validated_key(&database, "acct", &store).unwrap_err();
        assert_eq!(malformed.status, "no-key");
        assert_eq!(malformed.failure, Some(ReadFailure::KeyInvalid));
        assert!(serde_json::to_value(malformed)
            .unwrap()
            .get("failure")
            .is_none());
    }

    #[test]
    fn changed_salt_bypasses_cache_and_wal_shortcuts() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("message_0.db");
        fs::write(&source, [0u8; crypto::PAGE_SIZE]).unwrap();
        let mut rotated = db(true);
        rotated.path = source.to_string_lossy().into();
        rotated.salt = Some("62".repeat(crypto::SALT_LEN));
        rotated.has_wal = true;
        let account = Account {
            id: "acct".into(), dir: temp.path().to_string_lossy().into(), db_count: 1,
            encrypted_count: 1, total_bytes: rotated.size, modified_at: None, dbs: vec![rotated.clone()],
        };
        let cache = cache_dir(temp.path(), &account.id);
        let out = cache.join(&rotated.rel);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        fs::write(&out, b"previous snapshot").unwrap();
        fs::write(base_path(&out), b"previous base").unwrap();
        let salt = "a".repeat(crypto::SALT_LEN);
        let mut entry = cached(&"61".repeat(crypto::SALT_LEN));
        entry.src_mtime = file_signature(&source).1;
        save_meta(&cache, &SyncMeta { entries: BTreeMap::from([(rotated.rel, entry)]) });

        for wal_changed in [false, true] {
            if wal_changed {
                fs::write(wal_path(&account.dbs[0].path), b"new WAL").unwrap();
            }
            let outcome = decrypt_account(temp.path(), &account, &store_with(Some(&salt)), true, true);
            assert_eq!(outcome[0].status, "no-key");
            assert_eq!(
                outcome[0].failure,
                Some(ReadFailure::PageOneAuth {
                    salt_changed: Some(true),
                    recovery: None,
                })
            );
            assert_eq!(fs::read(&out).unwrap(), b"previous snapshot");
        }
    }

    #[test]
    fn stale_salt_metadata_with_a_valid_key_rebuilds_and_then_reuses_the_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("message_0.db");
        let old_salt = "a".repeat(crypto::SALT_LEN);
        let new_salt = [b'b'; crypto::SALT_LEN];
        let page = crypto::authenticated_fixture_page(&[0; crypto::KEY_LEN], &new_salt, 1);
        fs::write(&source, page).unwrap();
        let account = Account {
            id: "acct".into(),
            dir: temp.path().to_string_lossy().into(),
            db_count: 1,
            encrypted_count: 1,
            total_bytes: page.len() as u64,
            modified_at: None,
            dbs: vec![DbFile {
                path: source.to_string_lossy().into(),
                salt: Some(hex::encode(&old_salt)),
                ..db(true)
            }],
        };
        let cache = cache_dir(temp.path(), &account.id);
        let out = cache.join(&account.dbs[0].rel);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        fs::write(&out, b"previous snapshot").unwrap();
        let mut entry = cached(&hex::encode(&old_salt));
        entry.src_size = page.len() as u64;
        entry.src_mtime = file_signature(&source).1;
        save_meta(
            &cache,
            &SyncMeta {
                entries: BTreeMap::from([(account.dbs[0].rel.clone(), entry)]),
            },
        );

        let store = store_with(Some(&old_salt));
        assert_eq!(
            decrypt_account(temp.path(), &account, &store, true, true)[0].status,
            "ok"
        );
        let snapshot = fs::read(&out).unwrap();
        assert_ne!(snapshot, b"previous snapshot");
        assert_eq!(
            decrypt_account(temp.path(), &account, &store, true, true)[0].status,
            "cached"
        );

        // A page-one WAL frame must use the authenticated salt, not the stale saved salt.
        let key = [0; crypto::KEY_LEN];
        let changed_page = marked_page(&key, &new_salt, 1, 0x11);
        let mut header = [0u8; 32];
        header[..4].copy_from_slice(&0x377f_0682u32.to_be_bytes());
        header[8..12].copy_from_slice(&(crypto::PAGE_SIZE as u32).to_be_bytes());
        fs::write(
            wal_path(&account.dbs[0].path),
            [header.as_slice(), wal_frame(1, 1, &changed_page).as_slice()].concat(),
        )
        .unwrap();
        assert_eq!(
            decrypt_account(temp.path(), &account, &store, true, true)[0].status,
            "ok"
        );
        let snapshot = fs::read(&out).unwrap();
        assert_eq!(
            snapshot,
            crypto::decrypt_page(&changed_page, &key, 1).unwrap()
        );
        assert_eq!(
            decrypt_account(temp.path(), &account, &KeyStore::default(), true, true)[0].status,
            "no-key"
        );
        fs::write(&source, &page[..128]).unwrap();
        assert_eq!(
            decrypt_account(temp.path(), &account, &store, true, true)[0].status,
            "failed"
        );
        assert_eq!(fs::read(&out).unwrap(), snapshot);
    }

    #[test]
    fn failed_wal_keeps_last_snapshot_and_can_be_retried() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("message_0.db");
        let salt = "a".repeat(crypto::SALT_LEN);
        let key = [0; crypto::KEY_LEN];
        let page = crypto::authenticated_fixture_page(&key, salt.as_bytes(), 1);
        fs::write(&source, page).unwrap();
        let mut account = Account {
            id: "acct".into(),
            dir: temp.path().to_string_lossy().into(),
            db_count: 1,
            encrypted_count: 1,
            total_bytes: page.len() as u64,
            modified_at: None,
            dbs: vec![DbFile {
                path: source.to_string_lossy().into(),
                salt: Some(hex::encode(salt.as_bytes())),
                has_wal: true,
                ..db(true)
            }],
        };
        let cache = cache_dir(temp.path(), &account.id);
        let out = cache.join(&account.dbs[0].rel);
        let wal = wal_path(&account.dbs[0].path);
        let store = store_with(Some(&salt));
        fs::write(&wal, []).unwrap();
        let initial = decrypt_account(temp.path(), &account, &store, true, true);
        assert_eq!(initial[0].status, "ok");
        let initial_revision = snapshot_revision(&initial);

        // One committed frame makes the current snapshot newer than its base.
        let mut header = [0; 32];
        header[..4].copy_from_slice(&0x377f_0682u32.to_be_bytes());
        header[8..12].copy_from_slice(&(crypto::PAGE_SIZE as u32).to_be_bytes());
        let mut frame = [0; 24];
        frame[..4].copy_from_slice(&2u32.to_be_bytes());
        frame[4..8].copy_from_slice(&2u32.to_be_bytes());
        let page2 = crypto::authenticated_fixture_page(&key, salt.as_bytes(), 2);
        let committed = [header.as_slice(), frame.as_slice(), page2.as_slice()].concat();
        fs::write(&wal, &committed).unwrap();
        // The WAL signature alone doesn't prove it was replayed. Old metadata has no flag.
        assert_eq!(decrypt_account(temp.path(), &account, &store, false, true)[0].status, "ok");
        let mut legacy: serde_json::Value = serde_json::from_slice(&fs::read(meta_path(&cache)).unwrap()).unwrap();
        legacy["entries"][&account.dbs[0].rel].as_object_mut().unwrap().remove("wal_replayed");
        fs::write(meta_path(&cache), serde_json::to_vec(&legacy).unwrap()).unwrap();
        let replayed = decrypt_account(temp.path(), &account, &store, true, true);
        assert_eq!(replayed[0].status, "ok");
        let replayed_revision = snapshot_revision(&replayed);
        assert_ne!(replayed_revision, initial_revision);
        let cached = decrypt_account(temp.path(), &account, &store, true, true);
        assert_eq!(cached[0].status, "cached");
        assert_eq!(snapshot_revision(&cached), replayed_revision);
        let previous = fs::read(&out).unwrap();
        assert_eq!(previous.len(), 2 * crypto::PAGE_SIZE);
        let previous_base = fs::read(base_path(&out)).unwrap();
        let previous_meta = fs::read(meta_path(&cache)).unwrap();

        // An incorrect saved key with the original salt must be reported even when the
        // snapshot could be reused or when only the WAL grew.
        let mut wrong_store = store.clone();
        keys::store_key(
            &mut wrong_store,
            &account.id,
            &account.dbs[0].rel,
            &[1; crypto::KEY_LEN],
            salt.as_bytes(),
            "test",
        );
        for wal_changed in [false, true] {
            if wal_changed {
                fs::write(&wal, [committed.as_slice(), &frame[..12]].concat()).unwrap();
            }
            let result = decrypt_account(temp.path(), &account, &wrong_store, true, true);
            assert_eq!(result[0].status, "no-key");
            assert_eq!(
                result[0].failure,
                Some(ReadFailure::PageOneAuth {
                    salt_changed: Some(false),
                    recovery: None,
                })
            );
            assert_eq!(fs::read(&out).unwrap(), previous);
            assert_eq!(fs::read(meta_path(&cache)).unwrap(), previous_meta);
        }

        for main_file_changed in [false, true] {
            if main_file_changed {
                fs::write(&wal, b"interrupted header").unwrap();
                fs::write(&source, [page.as_slice(), page2.as_slice()].concat()).unwrap();
                account.dbs[0].size = (2 * crypto::PAGE_SIZE) as u64;
            } else {
                fs::write(&wal, [committed.as_slice(), &frame[..12]].concat()).unwrap();
            }
            let result = decrypt_account(temp.path(), &account, &store, true, true);
            assert_eq!(result[0].status, "failed");
            assert_eq!(result[0].failure, Some(ReadFailure::Wal));
            assert!(result[0].error.as_deref().unwrap().contains("WAL"));
            assert_eq!(fs::read(&out).unwrap(), previous);
            assert_eq!(fs::read(base_path(&out)).unwrap(), previous_base);
            assert_eq!(fs::read(meta_path(&cache)).unwrap(), previous_meta);
        }

        // A valid WAL with no committed frames is a successful refresh.
        fs::write(&wal, header).unwrap();
        assert_eq!(decrypt_account(temp.path(), &account, &store, true, true)[0].status, "ok");
        assert_eq!(decrypt_account(temp.path(), &account, &store, true, true)[0].status, "cached");
    }

    fn marked_page(key: &[u8], salt: &[u8], pgno: u32, mark: u8) -> [u8; crypto::PAGE_SIZE] {
        use hmac::Mac;
        let mut page = crypto::authenticated_fixture_page(key, salt, pgno);
        let at = if pgno == 1 { crypto::SALT_LEN } else { 0 };
        page[at] = mark;
        let mac_key = crypto::derive_mac_key(key, salt).unwrap();
        let mut mac = hmac::Hmac::<sha2::Sha512>::new_from_slice(&mac_key).unwrap();
        mac.update(&page[at..crypto::PAGE_SIZE - crypto::HMAC_LEN]);
        mac.update(&pgno.to_le_bytes());
        page[crypto::PAGE_SIZE - crypto::HMAC_LEN..].copy_from_slice(&mac.finalize().into_bytes());
        assert!(crypto::verify_page(&page, &mac_key, pgno));
        page
    }

    fn wal_frame(pgno: u32, db_size: u32, page: &[u8]) -> Vec<u8> {
        let mut frame = [0u8; 24];
        frame[..4].copy_from_slice(&pgno.to_be_bytes());
        frame[4..8].copy_from_slice(&db_size.to_be_bytes());
        [frame.as_slice(), page].concat()
    }

    #[test]
    fn committed_page_one_wal_frame_replays_and_bad_frames_keep_the_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("message_0.db");
        let salt = "a".repeat(crypto::SALT_LEN);
        let key = [0; crypto::KEY_LEN];
        let page = crypto::authenticated_fixture_page(&key, salt.as_bytes(), 1);
        fs::write(&source, page).unwrap();
        let account = Account {
            id: "acct".into(),
            dir: temp.path().to_string_lossy().into(),
            db_count: 1,
            encrypted_count: 1,
            total_bytes: page.len() as u64,
            modified_at: None,
            dbs: vec![DbFile {
                path: source.to_string_lossy().into(),
                salt: Some(hex::encode(salt.as_bytes())),
                has_wal: true,
                ..db(true)
            }],
        };
        let cache = cache_dir(temp.path(), &account.id);
        let out = cache.join(&account.dbs[0].rel);
        let wal = wal_path(&account.dbs[0].path);
        let store = store_with(Some(&salt));
        fs::write(&wal, []).unwrap();
        assert_eq!(decrypt_account(temp.path(), &account, &store, true, true)[0].status, "ok");

        let mut header = [0u8; 32];
        header[..4].copy_from_slice(&0x377f_0682u32.to_be_bytes());
        header[8..12].copy_from_slice(&(crypto::PAGE_SIZE as u32).to_be_bytes());
        let page2 = marked_page(&key, salt.as_bytes(), 2, 0x22);
        fs::write(&wal, [header.as_slice(), wal_frame(2, 2, &page2).as_slice()].concat()).unwrap();
        let ordinary = decrypt_account(temp.path(), &account, &store, true, true);
        assert_eq!(ordinary[0].status, "ok", "{:?}", ordinary[0].error);
        let expected_page2 = crypto::decrypt_page(&page2, &key, 2).unwrap();
        let ordinary_bytes = fs::read(&out).unwrap();
        assert_eq!(ordinary_bytes.len(), 2 * crypto::PAGE_SIZE);
        assert_eq!(&ordinary_bytes[crypto::PAGE_SIZE..], expected_page2.as_slice());

        let page1 = marked_page(&key, salt.as_bytes(), 1, 0x11);
        fs::write(
            &wal,
            [
                header.as_slice(),
                wal_frame(2, 0, &page2).as_slice(),
                wal_frame(1, 2, &page1).as_slice(),
            ]
            .concat(),
        )
        .unwrap();
        let replayed = decrypt_account(temp.path(), &account, &store, true, true);
        assert_eq!(replayed[0].status, "ok", "{:?}", replayed[0].error);
        let expected_page1 = crypto::decrypt_page(&page1, &key, 1).unwrap();
        let replayed_bytes = fs::read(&out).unwrap();
        assert_eq!(&replayed_bytes[..crypto::PAGE_SIZE], expected_page1.as_slice());
        assert_eq!(&replayed_bytes[..crypto::SQLITE_HEADER.len()], crypto::SQLITE_HEADER);
        assert_eq!(&replayed_bytes[crypto::PAGE_SIZE..], expected_page2.as_slice());
        let kept = fs::read(&out).unwrap();
        let kept_base = fs::read(base_path(&out)).unwrap();
        let kept_meta = fs::read(meta_path(&cache)).unwrap();

        let mut broken = page1;
        *broken.last_mut().unwrap() ^= 0xff;
        fs::write(&wal, [header.as_slice(), wal_frame(1, 1, &broken).as_slice()].concat()).unwrap();
        let damaged = decrypt_account(temp.path(), &account, &store, true, true);
        assert_eq!(damaged[0].status, "failed");
        assert!(damaged[0].error.as_deref().unwrap().contains("HMAC"));
        assert_eq!(fs::read(&out).unwrap(), kept);
        assert_eq!(fs::read(base_path(&out)).unwrap(), kept_base);
        assert_eq!(fs::read(meta_path(&cache)).unwrap(), kept_meta);

        header[..4].copy_from_slice(&0x1234_5678u32.to_be_bytes());
        fs::write(&wal, [header.as_slice(), wal_frame(2, 2, &page2).as_slice()].concat()).unwrap();
        let unsupported = decrypt_account(temp.path(), &account, &store, true, true);
        assert_eq!(unsupported[0].status, "failed");
        assert!(unsupported[0].error.as_deref().unwrap().contains("WAL"));
        assert_eq!(fs::read(&out).unwrap(), kept);
        assert_eq!(fs::read(meta_path(&cache)).unwrap(), kept_meta);
    }

}
