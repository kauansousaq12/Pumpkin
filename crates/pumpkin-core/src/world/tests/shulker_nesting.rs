use std::sync::Arc;

use pumpkin_data::{dimension::Dimension, item::Item, item_stack::ItemStack};
use pumpkin_inventory::{
    Inventory, generic_container_screen_handler::create_shulker_box, screen_handler::ScreenHandler,
};
use pumpkin_protocol::java::server::play::SlotActionType;
use pumpkin_util::math::position::BlockPos;

use crate::{block::entities::shulker_box::ShulkerBoxBlockEntity, entity::ai::test_support};

/// Click, shift click, number key and drag must all refuse a shulker box inside another.
/// Hoppers go through `is_valid_slot_for`, covered next to the hopper.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shulker_box_menu_refuses_shulker_boxes() -> Result<(), Box<dyn std::error::Error>> {
    fn cursor(menu: &impl ScreenHandler) -> std::sync::MutexGuard<'_, ItemStack> {
        menu.get_behaviour()
            .cursor_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    let folder = tempfile::tempdir()?;
    let server = test_support::server(&folder).await?;
    let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
    let (player, _peer) = test_support::java_sound_recipient(&server, &world, "packer")?;
    let shulker = Arc::new(ShulkerBoxBlockEntity::new(BlockPos::new(0, 64, 0)));
    let inventory: Arc<dyn Inventory> = shulker.clone();
    let mut menu = create_shulker_box(1, player.inventory(), inventory.clone(), player.as_ref());

    let boxed = || ItemStack::new(1, &Item::SHULKER_BOX);
    let empty = |menu_inventory: &Arc<dyn Inventory>| {
        (0..27).all(|slot| menu_inventory.get_stack(slot).is_empty())
    };

    // Left and right click with it on the cursor.
    for button in [0, 1] {
        *cursor(&menu) = boxed();
        menu.on_slot_click(0, button, SlotActionType::Pickup, player.as_ref());
        assert!(empty(&inventory), "click {button}");
        assert!(!cursor(&menu).is_empty(), "click {button} kept it");
    }

    // Drag over two slots.
    for (slot, button) in [(-999, 0), (0, 1), (1, 1), (-999, 2)] {
        menu.on_slot_click(slot, button, SlotActionType::QuickCraft, player.as_ref());
    }
    assert!(empty(&inventory), "drag");
    *cursor(&menu) = ItemStack::EMPTY.clone();

    // Shift click and number key from the hotbar, menu slot 54.
    player.inventory().set_stack(0, boxed());
    menu.on_slot_click(54, 0, SlotActionType::QuickMove, player.as_ref());
    assert!(empty(&inventory), "shift click");
    menu.on_slot_click(0, 0, SlotActionType::Swap, player.as_ref());
    assert!(empty(&inventory), "number key");
    assert!(!player.inventory().get_stack(0).is_empty(), "still held");

    // Everything else still goes in.
    *cursor(&menu) = ItemStack::new(3, &Item::DIAMOND);
    menu.on_slot_click(0, 0, SlotActionType::Pickup, player.as_ref());
    assert_eq!(inventory.get_stack(0).item_count, 3);

    server.shutdown().await;
    Ok(())
}
