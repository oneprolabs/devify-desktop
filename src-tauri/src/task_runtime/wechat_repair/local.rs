//! Check one authorized attachment locally before creating any upload job.
use super::*;
use diagnostics::flow::{self, Outcome};

const PROBE_INTERVAL: i64 = 15 * 60;
pub(super) const UNAVAILABLE: &str = "附件暂不可读，稍后自动重试。";
pub(super) const DECODE: &str = "图片暂时无法解码。";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Missing {
    directories: Vec<Option<std::time::SystemTime>>,
    recheck_at: i64,
}

impl Gap {
    fn directories(&self, root: &Path) -> std::io::Result<Vec<Option<std::time::SystemTime>>> {
        let month = media::month_of(self.reference.time);
        let dirs = match self.kind.as_str() {
            "image" => {
                let hash = query::md5_hex(&self.chat);
                let cache = root.join("cache").join(&month).join("Message").join(&hash);
                vec![
                    root.join("msg/attach").join(hash).join(month).join("Img"),
                    cache.join("Bubble"),
                    cache.join("Thumb"),
                ]
            }
            "video" => vec![root.join("msg/video").join(month)],
            "file" => vec![root.join("msg/file").join(month)],
            _ => return Ok(Vec::new()),
        };
        dirs.into_iter()
            .map(|dir| match std::fs::metadata(dir) {
                Ok(meta) => meta.modified().map(Some),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            })
            .collect()
    }

    pub(super) fn backoff(&mut self, now: i64) {
        self.attempts = self.attempts.saturating_add(1);
        self.retry_at = now + (RETRY << self.attempts.min(9)).min(CHECK_INTERVAL);
    }

    pub(super) fn probe(
        &mut self,
        root: &Path,
        cache: &Path,
        now: i64,
    ) -> Result<bool, &'static str> {
        let directories = self.directories(root).map_err(|_| "directory_unreadable")?;
        if directories.is_empty() {
            return Ok(true);
        }
        if let Some(missing) = &self.missing {
            if now < missing.recheck_at && directories == missing.directories {
                self.retry_at = (now + PROBE_INTERVAL).min(missing.recheck_at);
                return Ok(false);
            }
        }
        let rows =
            query::messages_selected(cache, &self.chat, std::slice::from_ref(&self.reference))
                .map_err(|_| "message_unreadable")?;
        let raw = query::raw_messages_selected(cache, &self.chat, &rows)
            .map_err(|_| "message_unreadable")?;
        let report = media::resolve(root, &self.chat, &raw, None);
        let [item] = report.items.as_slice() else {
            return Err("message_changed");
        };
        if item.server_id != self.server_id || item.kind != self.kind {
            return Err("message_changed");
        }
        if item.exists {
            self.missing = None;
            return Ok(true);
        }
        self.missing = Some(Missing {
            directories,
            recheck_at: now + FULL_INTERVAL,
        });
        self.retry_at = now + PROBE_INTERVAL;
        Ok(false)
    }
}

// Discovery walks the WeChat container. Reuse its result for local probes
// only. Preparing an upload still resolves the current account independently.
fn probe_root(account: &str) -> Result<PathBuf, &'static str> {
    use std::sync::Mutex;
    static ROOT: Mutex<Option<(PathBuf, Instant)>> = Mutex::new(None);
    if let Ok(saved) = ROOT.lock() {
        if let Some((root, found)) = saved.as_ref() {
            if root.file_name().and_then(|name| name.to_str()) == Some(account)
                && found.elapsed() < Duration::from_secs(PROBE_INTERVAL as u64)
                && root.join("db_storage").is_dir()
            {
                return Ok(root.clone());
            }
        }
    }
    let root = account_root(account).map_err(|_| "account_unavailable")?;
    if let Ok(mut saved) = ROOT.lock() {
        *saved = Some((root.clone(), Instant::now()));
    }
    Ok(root)
}

pub(super) async fn check(
    data: &Path,
    owner: &UploadOwner,
    mut gap: Gap,
    now: i64,
) -> Result<(Gap, bool), String> {
    let cache = decrypt::cache_dir(data, &owner.account_id);
    let account = owner.account_id.clone();
    let (gap, ready, reason) = tauri::async_runtime::spawn_blocking(move || {
        let before = gap.missing.is_some();
        let result = probe_root(&account).and_then(|root| gap.probe(&root, &cache, now));
        let (ready, reason) = match result {
            Ok(true) => (true, Some("local_candidate")),
            Ok(false) => (false, (!before).then_some("local_missing")),
            Err(reason) => {
                gap.backoff(now);
                (false, Some(reason))
            }
        };
        (gap, ready, reason)
    })
    .await
    .map_err(|e| e.to_string())?;
    if let Some(reason) = reason {
        let outcome = if ready {
            Outcome::Success
        } else {
            Outcome::Waiting
        };
        let _ = flow::record(
            data,
            "wechat_attachment_probe",
            "scheduled",
            &flow::id(),
            outcome,
            reason,
            None,
        );
    }
    Ok((gap, ready))
}
