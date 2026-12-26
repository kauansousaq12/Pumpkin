use pumpkin_macros::{Event, cancellable};
use std::sync::Arc;

use crate::world::World;

/// An event that occurs when a vehicle is destroyed.
#[cancellable]
#[derive(Event, Clone)]
#[event(writeback = "selective")]
pub struct VehicleDestroyEvent {
    /// The world of the vehicle.
    pub world: Arc<World>,
    /// Who shot the projectile in `attacker_id`.
    pub shooter_uuid: Option<uuid::Uuid>,
    /// The ID of the vehicle entity.
    pub vehicle_id: i32,
    /// ID of attacker if applicable.
    #[event(writable)]
    pub attacker_id: Option<i32>,
}

impl VehicleDestroyEvent {
    #[must_use]
    pub const fn new(world: Arc<World>, vehicle_id: i32, attacker_id: Option<i32>) -> Self {
        Self {
            world,
            shooter_uuid: None,
            vehicle_id,
            attacker_id,
            cancelled: false,
        }
    }
}
