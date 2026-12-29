//! Lightweight priority hints are disposable. Loss/restart only loses priority;
//! the separate durable verification scan and confirmed cursor remain authoritative.
use super::*;
use crate::chat::backup_heads::BackupHead;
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
    names: Option<std::sync::Arc<Vec<String>>>,
    waiting: VecDeque<String>,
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

    pub fn observe(
        &mut self,
        heads: HashMap<String, BackupHead>,
        cursors: Option<&HashMap<String, settings::SyncCursor>>,
        continuing: Option<&HashMap<String, settings::InitialChunk>>,
    ) {
        let mut queued: HashSet<_> = self.waiting.iter().map(String::as_str).collect();
        let mut updates = Vec::new();
        let saw_source = self.stamp.is_some();
        for (name, head) in &heads {
            if continuing.is_some_and(|entries| entries.contains_key(name)) {
                // This session already has a frozen first-history boundary. Leave
                // it to the continuation lane until that checkpoint is complete.
                continue;
            }
            let cursor = cursors.and_then(|entries| entries.get(name));
            let later = cursor.is_some_and(|cursor| {
                head.time > cursor.time
                    || (head.time == cursor.time
                        && head.local_id.is_some_and(|id| id > cursor.local_id))
            });
            let changed = self.heads.get(name).map_or(saw_source, |last| last != head);
            if (later || changed) && queued.insert(name) {
                updates.push((name, head.time));
            }
        }
        // New hints go behind older unhandled hints, even when the same busy
        // conversation changes repeatedly. The priority lane cannot starve a cold one.
        updates.sort_unstable_by(|(a, ta), (b, tb)| tb.cmp(ta).then_with(|| a.cmp(b)));
        self.waiting
            .extend(updates.into_iter().map(|(name, _)| name.clone()));
        self.heads = heads;
    }

    pub fn pending(&self) -> bool {
        !self.waiting.is_empty()
    }

    pub fn live_batch(&self, has_history_work: bool) -> Vec<String> {
        if has_history_work && self.live_turns >= MAX_LIVE_TURNS {
            return Vec::new();
        }
        self.waiting.iter().take(8).cloned().collect()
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
            self.waiting.drain(..selected.len());
        } else {
            self.live_turns = 0;
            self.waiting.retain(|name| !selected.contains(name));
        }
        if let Some(job) = job {
            for (name, chunk) in &job.initial_chunks {
                if !chunk.final_chunk && cursors.is_some_and(|entries| entries.contains_key(name)) {
                    self.waiting.push_back(name.clone());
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
