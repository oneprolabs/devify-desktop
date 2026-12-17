use super::*;

/// One request per coordinator pass. Each message needs up to two keys
/// (server limit 1,000). Do not resize a page awaiting an upload receipt.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub(super) struct Pace {
    size: usize,
}

impl Pace {
    pub(super) fn limit(&self) -> usize {
        self.size.clamp(100, 400)
    }

    pub(super) fn observe(&mut self, elapsed: Duration) -> Duration {
        let delay = if elapsed <= Duration::from_millis(500) {
            self.size = (self.limit() * 2).min(400);
            3
        } else if elapsed <= Duration::from_secs(2) {
            self.size = self.limit().min(200);
            6
        } else {
            self.size = 100;
            15
        };
        Duration::from_secs(delay)
    }
}
