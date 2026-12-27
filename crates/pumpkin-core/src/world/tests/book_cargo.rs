use std::sync::{Arc, MutexGuard, PoisonError};

use pumpkin_data::{
    book_cargo,
    data_component_impl::{BundleContentsImpl, WritableBookContentImpl},
    dimension::Dimension,
    item::Item,
    item_stack::ItemStack,
};
use pumpkin_inventory::{
    Inventory, generic_container_screen_handler::create_shulker_box, screen_handler::ScreenHandler,
};
use pumpkin_protocol::java::server::play::SlotActionType;
use pumpkin_util::math::position::BlockPos;

use crate::{
    block::entities::{hopper::HopperBlockEntity, shulker_box::ShulkerBoxBlockEntity},
    entity::ai::test_support,
};

fn book(pages: usize, page: &str) -> ItemStack {
    let mut stack = ItemStack::new(1, &Item::WRITABLE_BOOK);
    stack.set_data_component(WritableBookContentImpl {
        pages: vec![page.to_owned(); pages],
    });
    stack
}

/// About 30 KB: three fit under the 100 KB of a box, a fourth does not.
fn heavy() -> ItemStack {
    book(12, &"a".repeat(2500))
}

fn cursor(menu: &impl ScreenHandler) -> MutexGuard<'_, ItemStack> {
    menu.get_behaviour()
        .cursor_stack
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn books(inventory: &Arc<dyn Inventory>) -> usize {
    (0..27)
        .filter(|&slot| book_cargo::holds_book(&inventory.get_stack(slot)))
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_box_refuses_books_and_loses_nothing() -> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let server = test_support::server(&folder).await?;
    let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
    let (player, _peer) = test_support::java_sound_recipient(&server, &world, "writer")?;
    let shulker = Arc::new(ShulkerBoxBlockEntity::new(BlockPos::new(0, 64, 0)));
    let inventory: Arc<dyn Inventory> = shulker.clone();
    let mut menu = create_shulker_box(1, player.inventory(), inventory.clone(), player.as_ref());

    for slot in 0..3 {
        *cursor(&menu) = heavy();
        menu.on_slot_click(slot, 0, SlotActionType::Pickup, player.as_ref());
    }
    assert_eq!(books(&inventory), 3, "under the limit");
    let _ = book_cargo::take_refused();

    for button in [0, 1] {
        *cursor(&menu) = heavy();
        menu.on_slot_click(3, button, SlotActionType::Pickup, player.as_ref());
        assert_eq!(books(&inventory), 3, "click {button}");
        assert!(!cursor(&menu).is_empty(), "click {button} kept it");
    }
    assert!(book_cargo::take_refused(), "the player is told");

    for (slot, button) in [(-999, 0), (3, 1), (4, 1), (-999, 2)] {
        menu.on_slot_click(slot, button, SlotActionType::QuickCraft, player.as_ref());
    }
    assert_eq!(books(&inventory), 3, "drag");
    *cursor(&menu) = ItemStack::EMPTY.clone();

    player.inventory().set_stack(0, heavy());
    menu.on_slot_click(54, 0, SlotActionType::QuickMove, player.as_ref());
    assert_eq!(books(&inventory), 3, "shift click");
    menu.on_slot_click(3, 0, SlotActionType::Swap, player.as_ref());
    assert_eq!(books(&inventory), 3, "number key");
    assert!(!player.inventory().get_stack(0).is_empty(), "still held");

    let left = HopperBlockEntity::add_item(None, shulker.as_ref(), heavy(), None);
    assert_eq!((books(&inventory), left.item_count), (3, 1), "hopper");

    // A slot already holding a book does not take a heavier one.
    player.inventory().set_stack(0, book(20, &"b".repeat(2500)));
    menu.on_slot_click(0, 0, SlotActionType::Swap, player.as_ref());
    *cursor(&menu) = book(20, &"c".repeat(2500));
    menu.on_slot_click(1, 0, SlotActionType::Pickup, player.as_ref());
    assert!(
        inventory
            .get_stack(0)
            .are_items_and_components_equal(&heavy())
    );
    assert!(
        inventory
            .get_stack(1)
            .are_items_and_components_equal(&heavy())
    );
    assert!(!cursor(&menu).is_empty() && !player.inventory().get_stack(0).is_empty());
    *cursor(&menu) = ItemStack::EMPTY.clone();

    // The number key still trades a heavy book for a light one.
    player.inventory().set_stack(0, book(1, "x"));
    menu.on_slot_click(0, 0, SlotActionType::Swap, player.as_ref());
    assert_eq!(player.inventory().get_stack(0).item_count, 1);
    assert_eq!(books(&inventory), 3);

    // Everything else still goes in.
    *cursor(&menu) = ItemStack::new(3, &Item::DIAMOND);
    menu.on_slot_click(10, 0, SlotActionType::Pickup, player.as_ref());
    assert_eq!(inventory.get_stack(10).item_count, 3);

    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_box_filled_before_the_limit_still_empties() -> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let server = test_support::server(&folder).await?;
    let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
    let (player, _peer) = test_support::java_sound_recipient(&server, &world, "reader")?;
    let shulker = Arc::new(ShulkerBoxBlockEntity::new(BlockPos::new(0, 64, 0)));
    let inventory: Arc<dyn Inventory> = shulker.clone();
    let mut stacked = heavy();
    stacked.item_count = 8;
    inventory.set_stack(0, stacked);
    for slot in 1..10 {
        inventory.set_stack(slot, heavy());
    }
    let mut menu = create_shulker_box(1, player.inventory(), inventory.clone(), player.as_ref());

    // Half of a stack comes out.
    menu.on_slot_click(0, 1, SlotActionType::Pickup, player.as_ref());
    assert_eq!(cursor(&menu).item_count, 4);
    assert_eq!(inventory.get_stack(0).item_count, 4);
    menu.on_slot_click(27, 0, SlotActionType::Pickup, player.as_ref());
    for slot in 0..10 {
        menu.on_slot_click(slot, 0, SlotActionType::QuickMove, player.as_ref());
    }
    assert_eq!(books(&inventory), 0);

    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_books_fill_a_box_and_stay_out_of_bundles()
-> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let server = test_support::server(&folder).await?;
    let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
    let (player, _peer) = test_support::java_sound_recipient(&server, &world, "scribe")?;
    let shulker = Arc::new(ShulkerBoxBlockEntity::new(BlockPos::new(0, 64, 0)));
    let inventory: Arc<dyn Inventory> = shulker.clone();
    let mut menu = create_shulker_box(1, player.inventory(), inventory.clone(), player.as_ref());

    for slot in 0..27 {
        *cursor(&menu) = book(10, &"a".repeat(256));
        menu.on_slot_click(slot, 0, SlotActionType::Pickup, player.as_ref());
    }
    assert_eq!(books(&inventory), 27, "ten page books fill the box");

    let bundle = || {
        let mut stack = ItemStack::new(1, &Item::BUNDLE);
        stack.set_data_component(BundleContentsImpl::EMPTY);
        stack
    };
    let inside = |stack: &ItemStack| {
        stack
            .get_data_component::<BundleContentsImpl>()
            .map_or(0, |contents| contents.items.len())
    };
    // Menu slot 27 is the first of the player's main inventory, slot 9 there.
    for button in [0, 1] {
        // A bundle on the cursor, clicked on a book.
        player.inventory().set_stack(9, book(1, "x"));
        *cursor(&menu) = bundle();
        menu.on_slot_click(27, button, SlotActionType::Pickup, player.as_ref());
        // The right button swaps the two, as in vanilla: the book may end on the cursor.
        let (held, in_slot) = (cursor(&menu).clone(), player.inventory().get_stack(9));
        assert_eq!(inside(&held).max(inside(&in_slot)), 0, "button {button}");
        assert!(
            book_cargo::holds_book(&held) || book_cargo::holds_book(&in_slot),
            "book kept"
        );

        // A book on the cursor, clicked on a bundle.
        player.inventory().set_stack(9, bundle());
        *cursor(&menu) = book(1, "x");
        menu.on_slot_click(27, button, SlotActionType::Pickup, player.as_ref());
        let held = !cursor(&menu).is_empty();
        let in_slot = player.inventory().get_stack(9);
        assert_eq!(inside(&in_slot), 0, "button {button}");
        assert!(held || book_cargo::holds_book(&in_slot), "book kept");
    }

    server.shutdown().await;
    Ok(())
}
