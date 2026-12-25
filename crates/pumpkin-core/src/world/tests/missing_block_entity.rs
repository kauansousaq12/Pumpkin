use pumpkin_data::{Block, BlockDirection, item::Item, item_stack::ItemStack};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::{position::BlockPos, vector2::Vector2, vector3::Vector3};
use pumpkin_world::{chunk::ChunkData, world::BlockFlags};

use crate::{
    block::{
        BlockHitResult,
        entities::{BlockEntity, chest::ChestBlockEntity},
    },
    entity::ai::test_support,
};

/// Opening a container that lost its block entity recreates it, and never over saved data.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn using_a_container_restores_only_a_block_entity_with_no_saved_data()
-> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let server = test_support::server(&folder).await?;
    let world = server.get_world_from_dimension(&pumpkin_data::dimension::Dimension::OVERWORLD);
    let chunk = ChunkData::empty_sync(0, 0);
    world
        .level
        .loaded_chunks
        .insert(Vector2::new(0, 0), chunk.clone());
    let (player, _peer) = test_support::java_sound_recipient(&server, &world, "opener")?;

    let pos = BlockPos::new(3, 64, 3);
    let flags = BlockFlags::UPDATE_KNOWN_SHAPE | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK;
    world.set_block_state(&pos, Block::CHEST.default_state.id, flags);
    let open = || {
        server.block_registry.on_use(
            &Block::CHEST,
            &player,
            &pos,
            &BlockHitResult {
                face: &BlockDirection::Up,
                cursor_pos: &Vector3::new(0.5, 1.0, 0.5),
            },
            &server,
            &world,
        );
    };

    // Nothing saved: an empty chest comes back.
    world.remove_block_entity(&pos);
    assert!(world.get_block_entity(&pos).is_none());
    open();
    assert!(
        world
            .get_block_entity(&pos)
            .and_then(BlockEntity::get_inventory)
            .is_some()
    );

    // Saved items that are not live yet survive.
    let saved = ChestBlockEntity::new(pos);
    pumpkin_inventory::Inventory::set_stack(&saved, 4, ItemStack::new(7, &Item::DIAMOND));
    let mut nbt = NbtCompound::new();
    saved.write_internal(&mut nbt);
    world.remove_block_entity(&pos);
    world.add_block_entity_nbt(pos, &nbt);
    open();
    let inventory = world
        .get_block_entity(&pos)
        .and_then(BlockEntity::get_inventory)
        .ok_or("missing chest")?;
    assert_eq!(inventory.get_stack(4).item_count, 7);

    // Saved data that cannot be read stays exactly as it was.
    nbt.put_string("id", "minecraft:not_a_block_entity".to_string());
    world.remove_block_entity(&pos);
    world.add_block_entity_nbt(pos, &nbt);
    open();
    assert!(world.get_block_entity(&pos).is_none());
    assert_eq!(
        chunk
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&pos),
        Some(&nbt)
    );

    server.shutdown().await;
    Ok(())
}
