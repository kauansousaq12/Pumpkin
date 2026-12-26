use pumpkin_macros::Event;

/// Fired once for every started save point, after it is on disk or has failed.
#[derive(Event, Clone)]
#[event(writeback = "selective")]
pub struct SavePointFinishedEvent {
    pub number: u64,
    pub nonce: u64,
    /// `None` when the point is on disk.
    pub error: Option<String>,
}

impl SavePointFinishedEvent {
    #[must_use]
    pub const fn new(number: u64, nonce: u64, error: Option<String>) -> Self {
        Self {
            number,
            nonce,
            error,
        }
    }
}
