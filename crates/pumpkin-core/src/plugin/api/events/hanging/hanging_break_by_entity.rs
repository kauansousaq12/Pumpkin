use pumpkin_macros::{Event, cancellable};
use std::sync::Arc;

use crate::entity::EntityBase;

/// An event that occurs when a hanging entity is broken by another entity.
#[cancellable]
#[derive(Event, Clone)]
#[event(cancel_only)]
pub struct HangingBreakByEntityEvent {
    /// The hanging entity that was broken.
    pub entity: Arc<dyn EntityBase>,
    /// The entity that broke the hanging entity.
    pub remover: Arc<dyn EntityBase>,
    /// Who shot the projectile that hit it. `remover` is then the shooter, when there is one.
    pub shooter_uuid: Option<uuid::Uuid>,
}

impl HangingBreakByEntityEvent {
    #[must_use]
    pub const fn new(entity: Arc<dyn EntityBase>, remover: Arc<dyn EntityBase>) -> Self {
        Self {
            entity,
            remover,
            shooter_uuid: None,
            cancelled: false,
        }
    }
}
