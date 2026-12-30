//! Lightweight priority hints are disposable; they never represent server coverage.
use super::*;
use crate::chat::{backup_checks, backup_heads::BackupHead};
use std::collections::VecDeque;

const PROBE_INTERVAL: Duration = Duration::from_secs(30);
const MAX_LIVE_TURNS: u8 = 3;
pub(super) const FULL_CHECK_SECONDS: i64 = 86_400;

#[derive(Default)]
pub(crate) struct Activity {
    scope: Option<(settings::UploadOwner, u64, u64)>,
    probed: Option<Instant>,
    pub stamp: Option<String>,
    heads: HashMap<String, BackupHead>,
    empty: Option<HashMap<String, backup_checks::Fingerprint>>,
    names: Option<std::sync::Arc<Vec<String>>>,
    waiting: VecDeque<String>,
    cold: VecDeque<String>,
    live_turns: u8,
}

impl Activity {
    pub fn bind(&mut self, owner: &settings::UploadOwner, revision: u64, confirmed_revision: u64) {
        if self.scope.as_ref().is_none_or(|(saved, local, confirmed)| {
            saved != owner || *local != revision || *confirmed != confirmed_revision
        }) {
            *self = Self {
                scope: Some((owner.clone(), revision, confirmed_revision)),
                ..Self::default()
            };
        }
    }

    pub fn probe_due(&self, now: Instant) -> bool {
        self.probed
            .is_none_or(|last| now.saturating_duration_since(last) >= PROBE_INTERVAL)
    }

    pub fn names(
        &mut self,
        settings: &settings::AppSettings,
        owner: &settings::UploadOwner,
    ) -> std::sync::Arc<Vec<String>> {
        self.names
            .get_or_insert_with(|| {
                std::sync::Arc::new(
                    config_runtime::upload_names(settings, owner)
                        .cloned()
                        .collect(),
                )
            })
            .clone()
    }

    pub fn checked(&mut self, now: Instant, stamp: Option<String>) {
        self.stamp = stamp;
        self.probed = Some(now);
    }

    pub fn restore_checks(&mut self, data: &Path, owner: &settings::UploadOwner) {
        if self.empty.is_none() {
            self.empty = Some(backup_checks::load(data, owner).unwrap_or_default());
        }
    }

    pub fn observe(
        &mut self,
        names: &[String],
        heads: HashMap<String, BackupHead>,
        cursors: Option<&HashMap<String, settings::SyncCursor>>,
        continuing: Option<&HashMap<String, settings::InitialChunk>>,
        ranges: Option<&HashMap<String, settings::InitialRange>>,
        stamp: Option<&str>,
    ) {
        let mut queued: HashSet<_> = self.waiting.iter().map(String::as_str).collect();
        let mut cold: HashSet<_> = self.cold.iter().map(String::as_str).collect();
        let mut priority = Vec::new();
        let mut initialize = Vec::new();
        for name in names {
            let head = heads.get(name);
            let cursor = cursors.and_then(|entries| entries.get(name));
            let progress = continuing.and_then(|entries| entries.get(name));
            if progress.is_some() {
                // Keep the first-history boundary in the existing continuation lane.
                continue;
            }
            let checked = self.empty.as_ref().and_then(|rows| rows.get(name));
            let later = head.zip(cursor).is_some_and(|(head, cursor)| {
                head.time > cursor.time
                    || (head.time == cursor.time
                        && head.local_id.is_some_and(|id| id > cursor.local_id))
            });
            let matched = checked.is_some_and(|checked| {
                *checked
                    == backup_checks::fingerprint(
                        head,
                        stamp,
                        ranges.and_then(|entries| entries.get(name)),
                        cursor,
                        None,
                    )
            });
            let saw_head_change = self.stamp.is_some() && self.heads.get(name) != head;
            if !matched
                && (later
                    || saw_head_change
                    || (checked.is_some() && (cursor.is_none() || self.stamp.is_none())))
            {
                if queued.insert(name) {
                    cold.remove(name.as_str());
                    priority.push((name, head.map_or(0, |head| head.time)));
                }
            } else if !matched
                && (cursor.is_none()
                    || (self.stamp.is_none()
                        && head.zip(cursor).is_some_and(|(head, cursor)| {
                            head.time == cursor.time && head.local_id.is_none()
                        })))
                && !queued.contains(name.as_str())
                && cold.insert(name)
            {
                initialize.push((name, head.map_or(0, |head| head.time)));
            }
        }
        // Live activity can promote an already queued cold session, behind earlier
        // live work but ahead of initialization.
        let promoted: HashSet<_> = priority.iter().map(|(name, _)| name.as_str()).collect();
        self.cold.retain(|name| !promoted.contains(name.as_str()));
        let ordered = |mut entries: Vec<(&String, i64)>| {
            entries.sort_unstable_by(|(a, ta), (b, tb)| tb.cmp(ta).then_with(|| a.cmp(b)));
            entries
                .into_iter()
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>()
        };
        self.waiting.extend(ordered(priority));
        self.cold.extend(ordered(initialize));
        self.heads = heads;
    }

    pub fn remember_empty(
        &mut self,
        data: &Path,
        owner: &settings::UploadOwner,
        value: &settings::AppSettings,
        selected: &[String],
        job: Option<&settings::UploadJob>,
    ) -> Result<(), String> {
        let Some(stamp) = &self.stamp else {
            return Ok(());
        };
        let empty = self.empty.get_or_insert_with(HashMap::new);
        let ranges = value.chat.initial_ranges.get(&owner.account_id);
        let cursors = value.sync.cursors.get(&owner.account_id);
        let progress = value.sync.initial_progress.get(&owner.account_id);
        let checks: Vec<_> = selected
            .iter()
            .filter_map(|name| {
                if job
                    .and_then(|job| job.scope.as_ref())
                    .is_some_and(|scope| scope.message_selection.contains_key(name))
                {
                    return None;
                }
                let key = backup_checks::fingerprint(
                    self.heads.get(name),
                    Some(stamp),
                    ranges.and_then(|entries| entries.get(name)),
                    cursors.and_then(|entries| entries.get(name)),
                    progress.and_then(|entries| entries.get(name)),
                );
                (empty.get(name) != Some(&key)).then(|| (name.clone(), key))
            })
            .collect();
        // Even if the cache write fails, the successful plan is useful this
        // process. A restart with the old fingerprint repeats the local probe.
        empty.extend(checks.iter().cloned());
        backup_checks::save_empty(data, owner, &checks)?;
        Ok(())
    }

    pub fn pending(&self) -> bool {
        !self.waiting.is_empty() || !self.cold.is_empty()
    }

    pub fn has_priority_work(&self) -> bool {
        !self.waiting.is_empty()
    }

    pub fn live_batch(&self, has_history_work: bool) -> Vec<String> {
        if has_history_work && self.live_turns >= MAX_LIVE_TURNS {
            return Vec::new();
        }
        self.waiting
            .iter()
            .chain(&self.cold)
            .take(8)
            .cloned()
            .collect()
    }

    /// Retire hints only after the bounded plan was safely committed. A rejected
    /// plan can be retried, and a partial live page goes to the end of the queue.
    pub fn committed(
        &mut self,
        live: bool,
        selected: &[String],
        job: Option<&settings::UploadJob>,
        cursors: Option<&HashMap<String, settings::SyncCursor>>,
    ) {
        if live {
            self.live_turns = self.live_turns.saturating_add(1);
            let known = selected.len().min(self.waiting.len());
            self.waiting.drain(..known);
            self.cold.drain(..selected.len() - known);
        } else {
            self.live_turns = 0;
            self.waiting.retain(|name| !selected.contains(name));
            self.cold.retain(|name| !selected.contains(name));
        }
        if let Some(job) = job {
            for (name, chunk) in &job.initial_chunks {
                if !chunk.final_chunk && cursors.is_some_and(|entries| entries.contains_key(name)) {
                    if !self.waiting.contains(name) {
                        self.waiting.push_back(name.clone());
                    }
                }
            }
        }
    }
}

pub(super) fn full_scan_due(source: &config_runtime::Source, now: i64) -> bool {
    source
        .last_full_scan_at
        .is_none_or(|last| now.saturating_sub(last) >= FULL_CHECK_SECONDS)
        || source.key_recovery_pending
}

/// Keep new-message work responsive and let history still make progress under load.
pub(super) fn batch_budget(live: bool, busy: bool) -> (usize, usize) {
    if !live && busy {
        (2, 40)
    } else {
        (8, 200)
    }
}

pub(super) fn history_busy() -> bool {
    if crate::chat::LOCAL_READ_BUDGET.available_permits() < 2 {
        return true;
    }
    #[cfg(unix)]
    {
        let mut load = 0.0;
        // A one-minute load sample is a throttle hint, never a backup gate.
        let readable = unsafe { libc::getloadavg(&mut load, 1) } == 1;
        return readable
            && std::thread::available_parallelism().is_ok_and(|cpus| load > cpus.get() as f64);
    }
    #[cfg(not(unix))]
    false
}

#[cfg(test)]
mod tests;
