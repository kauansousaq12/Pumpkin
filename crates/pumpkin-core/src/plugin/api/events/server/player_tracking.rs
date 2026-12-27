use pumpkin_macros::Event;

/// Players that started or stopped seeing other players since the last tick, in the order it happened.
///
/// Each entry is `(viewer entity id, target entity id, started)`. It is queued after the spawn packet
/// of the target was queued for the viewer, and the same pair may start again without stopping
/// (the client had it respawned).
#[derive(Event, Clone)]
#[event(writeback = "selective")]
pub struct PlayerTrackingEvent {
    pub changes: Vec<(i32, i32, bool)>,
}

impl PlayerTrackingEvent {
    #[must_use]
    pub const fn new(changes: Vec<(i32, i32, bool)>) -> Self {
        Self { changes }
    }
}
