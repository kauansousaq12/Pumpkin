use pumpkin_macros::{Event, cancellable};
use std::sync::Arc;

use crate::entity::EntityBase;

/// Why a hanging entity broke without an entity still in the world to name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HangingBreakReason {
    /// It lost the block behind it. Nothing fires this yet: the server has no such check.
    Support,
    Explosion,
    /// An entity that is no longer in the world.
    Entity,
    Other,
}

/// An event that occurs when a hanging entity (e.g. painting, item frame) is broken.
#[cancellable]
#[derive(Event, Clone)]
#[event(cancel_only)]
pub struct HangingBreakEvent {
    /// The hanging entity that was broken.
    pub entity: Arc<dyn EntityBase>,
    /// The entity that caused the break, if any.
    pub remover: Option<Arc<dyn EntityBase>>,
    pub reason: HangingBreakReason,
}

impl HangingBreakEvent {
    #[must_use]
    pub const fn new(
        entity: Arc<dyn EntityBase>,
        remover: Option<Arc<dyn EntityBase>>,
        reason: HangingBreakReason,
    ) -> Self {
        Self {
            entity,
            remover,
            reason,
            cancelled: false,
        }
    }
}
