use std::hash::{DefaultHasher, Hash, Hasher};

/// A scheduling hint, not a checkpoint. Missing or stale index rows are handled
/// by the coordinator's separate full verification pass.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct BackupHead {
    pub time: i64,
    pub local_id: Option<i64>,
    signature: u64,
}

impl BackupHead {
    pub(crate) fn new(
        time: i64,
        local_id: Option<i64>,
        unread: Option<i64>,
        preview_prefix: &[u8],
    ) -> Self {
        let mut hasher = DefaultHasher::new();
        (unread, preview_prefix).hash(&mut hasher);
        Self {
            time,
            local_id,
            signature: hasher.finish(),
        }
    }
}
