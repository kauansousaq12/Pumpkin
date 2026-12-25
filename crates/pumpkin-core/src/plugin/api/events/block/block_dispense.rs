use pumpkin_macros::{Event, cancellable};
use pumpkin_util::math::position::BlockPos;
use std::sync::Arc;

use crate::world::World;

/// An event that occurs when a block dispenses an item.
#[cancellable]
#[derive(Event, Clone)]
pub struct BlockDispenseEvent {
    pub world: Arc<World>,
    pub block_pos: BlockPos,
    pub item_name: String,
}

impl BlockDispenseEvent {
    #[must_use]
    pub const fn new(world: Arc<World>, block_pos: BlockPos, item_name: String) -> Self {
        Self {
            world,
            block_pos,
            item_name,
            cancelled: false,
        }
    }
}
