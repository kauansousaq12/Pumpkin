use std::sync::Arc;

use pumpkin_macros::{Event, cancellable};
use pumpkin_util::math::{position::BlockPos, vector3::Vector3};

use crate::world::World;

/// An event that occurs when an entity explodes.
#[cancellable]
#[derive(Event, Clone)]
pub struct EntityExplodeEvent {
    pub world: Arc<World>,

    /// The ID of the exploding entity.
    pub entity_id: i32,

    /// Registry name of its type. A TNT or TNT minecart has already left the world.
    pub entity_type: String,

    /// The position where the explosion occurred.
    pub position: Vector3<f64>,

    /// The yield rate of blocks destroyed.
    pub yield_rate: f32,

    /// The list of block positions affected by the explosion.
    pub affected_blocks: Vec<BlockPos>,
}

impl EntityExplodeEvent {
    #[must_use]
    pub const fn new(
        world: Arc<World>,
        entity_id: i32,
        entity_type: String,
        position: Vector3<f64>,
        yield_rate: f32,
        affected_blocks: Vec<BlockPos>,
    ) -> Self {
        Self {
            world,
            entity_id,
            entity_type,
            position,
            yield_rate,
            affected_blocks,
            cancelled: false,
        }
    }
}
