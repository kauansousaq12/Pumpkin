use pumpkin_macros::Event;

/// Fired with the world stopped, right before the dirty chunks are copied.
#[derive(Event, Clone)]
#[event(writeback = "selective")]
pub struct SavePointStartedEvent {
    pub number: u64,
    pub nonce: u64,
}

impl SavePointStartedEvent {
    #[must_use]
    pub const fn new(number: u64, nonce: u64) -> Self {
        Self { number, nonce }
    }
}
