use sha2::{Digest, Sha256};

/// A scheduling hint, not a checkpoint. Missing or stale index rows are handled
/// by the coordinator's separate full verification pass.
#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub(crate) struct BackupHead {
    pub time: i64,
    pub local_id: Option<i64>,
    signature: [u8; 16],
}

impl BackupHead {
    pub(crate) fn new(
        time: i64,
        local_id: Option<i64>,
        unread: Option<i64>,
        preview_prefix: &[u8],
    ) -> Self {
        let mut hash = Sha256::new();
        hash.update(b"desktop-session-head-v1\0");
        hash.update(unread.unwrap_or(-1).to_le_bytes());
        hash.update(preview_prefix);
        Self {
            time,
            local_id,
            signature: hash.finalize()[..16].try_into().unwrap(),
        }
    }
}
