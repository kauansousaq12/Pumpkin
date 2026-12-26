use pumpkin_macros::{Event, cancellable};
use pumpkin_util::math::position::BlockPos;
use std::sync::Arc;

use crate::world::World;

/// An event that occurs when an entity breaks a door.
#[cancellable]
#[derive(Event, Clone)]
#[event(cancel_only)]
pub struct EntityBreakDoorEvent {
    /// The world the block is in.
    pub world: Arc<World>,
    /// The ID of the entity.
    pub entity_id: i32,
    /// Position of the door block.
    pub block_pos: BlockPos,
}

impl EntityBreakDoorEvent {
    #[must_use]
    pub const fn new(world: Arc<World>, entity_id: i32, block_pos: BlockPos) -> Self {
        Self {
            world,
            entity_id,
            block_pos,
            cancelled: false,
        }
    }
}
