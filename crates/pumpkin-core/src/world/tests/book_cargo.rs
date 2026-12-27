// The ignored cost tests print what they measure.
#![allow(clippy::print_stdout)]

use std::sync::{Arc, MutexGuard, PoisonError};

use pumpkin_data::{
    Block, book_cargo,
    data_component_impl::{BundleContentsImpl, WritableBookContentImpl, WrittenBookContentImpl},
    dimension::Dimension,
    item::Item,
    item_stack::ItemStack,
};
use pumpkin_inventory::{
    Clearable, Inventory, generic_container_screen_handler::create_shulker_box,
    screen_handler::ScreenHandler,
};
use pumpkin_protocol::java::server::play::SlotActionType;
use pumpkin_util::{math::position::BlockPos, text::TextComponent};

use crate::{
    block::entities::{BlockEntity, hopper::HopperBlockEntity, shulker_box::ShulkerBoxBlockEntity},
    entity::ai::test_support,
    world::BlockFlags,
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

/// A slot refusing what a bundle just gave out must give it back, rule or no rule.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_bundle_keeps_the_book_a_slot_refuses() -> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let server = test_support::server(&folder).await?;
    let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
    let (player, _peer) = test_support::java_sound_recipient(&server, &world, "keeper")?;
    let shulker = Arc::new(ShulkerBoxBlockEntity::new(BlockPos::new(0, 64, 0)));
    for slot in 0..3 {
        shulker.set_stack(slot, heavy());
    }
    let inventory: Arc<dyn Inventory> = shulker.clone();
    let mut menu = create_shulker_box(1, player.inventory(), inventory.clone(), player.as_ref());
    let holding = |inner: ItemStack| {
        let mut stack = ItemStack::new(1, &Item::BUNDLE);
        stack.set_data_component(BundleContentsImpl::new(vec![inner]));
        stack
    };
    let count = |stack: &ItemStack| {
        stack
            .get_data_component::<BundleContentsImpl>()
            .map_or(0, |contents| contents.items.len())
    };

    // A book in a bundle, and the same nested in another bundle.
    for bundle in [holding(heavy()), holding(holding(heavy()))] {
        *cursor(&menu) = bundle;
        menu.on_slot_click(5, 1, SlotActionType::Pickup, player.as_ref());
        assert!(inventory.get_stack(5).is_empty(), "the full box refuses");
        assert_eq!(count(&cursor(&menu)), 1, "kept in the bundle");
        assert!(book_cargo::holds_book(&cursor(&menu)));
    }

    // The helmet slot of the player's own screen takes no book either.
    let player_menu = player.player_screen_handler.clone();
    {
        let mut own = player_menu.lock().unwrap_or_else(PoisonError::into_inner);
        *cursor(&*own) = holding(heavy());
        own.on_slot_click(5, 1, SlotActionType::Pickup, player.as_ref());
        assert_eq!(count(&cursor(&*own)), 1, "kept when the armor slot refuses");
    };

    server.shutdown().await;
    Ok(())
}

/// Every way of changing a slot must drop its cached weight.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_slot_is_weighed_again() -> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let _server = test_support::server(&folder).await?;
    let shulker = ShulkerBoxBlockEntity::new(BlockPos::new(0, 64, 0));
    let full = || {
        for slot in 0..3 {
            shulker.set_stack(slot, heavy());
        }
        assert!(!shulker.is_valid_slot_for(3, &heavy()), "full");
    };
    let room = |why: &str| assert!(shulker.is_valid_slot_for(3, &heavy()), "{why}");

    full();
    shulker.remove_stack(0);
    room("remove");
    full();
    shulker.remove_stack_specific(0, 1);
    room("split");
    full();
    shulker.set_stack(0, ItemStack::new(1, &Item::DIAMOND));
    room("set");
    full();
    shulker.update_stack(0, &mut |stack| {
        *stack = ItemStack::EMPTY.clone();
        true
    });
    room("update");
    full();
    shulker.clear();
    room("clear");

    // And the other way: an empty slot that gets a book counts from then on.
    full();
    Ok(())
}

/// Dragging copies over several empty slots asks again at each one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drag_cannot_pass_the_limit() -> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let server = test_support::server(&folder).await?;
    let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
    let (player, _peer) = test_support::java_sound_recipient(&server, &world, "dragger")?;
    let shulker = Arc::new(ShulkerBoxBlockEntity::new(BlockPos::new(0, 64, 0)));
    let inventory: Arc<dyn Inventory> = shulker.clone();
    let mut menu = create_shulker_box(1, player.inventory(), inventory.clone(), player.as_ref());

    // A stack of eight equal written books, dragged over eight slots.
    let mut books = ItemStack::new(8, &Item::WRITTEN_BOOK);
    books.set_data_component(WrittenBookContentImpl {
        title: "t".to_owned(),
        author: "a".to_owned(),
        generation: 0,
        pages: vec![TextComponent::text("a".repeat(2500)); 12],
        resolved: true,
    });
    *cursor(&menu) = books;
    menu.on_slot_click(-999, 0, SlotActionType::QuickCraft, player.as_ref());
    for slot in 0..8 {
        menu.on_slot_click(slot, 1, SlotActionType::QuickCraft, player.as_ref());
    }
    menu.on_slot_click(-999, 2, SlotActionType::QuickCraft, player.as_ref());

    let weight: usize = (0..27)
        .map(|slot| book_cargo::weight(&inventory.get_stack(slot)))
        .sum();
    assert!(weight <= 100 * 1024, "{weight}");
    let held: u8 = cursor(&menu).item_count;
    let placed: u8 = (0..27)
        .map(|slot| inventory.get_stack(slot).item_count)
        .sum();
    assert_eq!(held + placed, 8, "nothing lost or doubled");

    server.shutdown().await;
    Ok(())
}

/// Not a rule, a number for the review: what 27 heavy items that are no book weigh.
#[test]
#[ignore = "prints weights"]
fn heavy_items_that_are_no_book() {
    use pumpkin_data::data_component_impl::{CustomNameImpl, LoreImpl};
    let mut named = ItemStack::new(1, &Item::NETHERITE_SWORD);
    named.set_data_component(CustomNameImpl {
        name: TextComponent::text("Espada com um nome bem comprido da loja do servidor"),
    });
    named.set_data_component(LoreImpl {
        lines: vec![
            TextComponent::text("Uma linha de descrição do nosso item, com acentuação.");
            10
        ],
    });
    let shulker = ShulkerBoxBlockEntity::new(BlockPos::new(0, 64, 0));
    for slot in 0..27 {
        shulker.set_stack(slot, named.clone());
    }
    let total: usize = (0..27)
        .map(|slot| book_cargo::weight(&shulker.get_stack(slot)))
        .sum();
    println!(
        "27 items with a name and ten lore lines: {total} bytes, {} each",
        total / 27
    );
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

/// Not a check, a measure: `cargo test ... book_cargo_cost -- --ignored --nocapture`.
#[test]
#[ignore = "prints timings"]
fn book_cargo_cost() {
    let heavy_box = |books: usize| {
        let shulker = ShulkerBoxBlockEntity::new(BlockPos::new(0, 64, 0));
        for slot in 0..books {
            let mut page = "a".repeat(2500);
            page.push_str(&slot.to_string());
            shulker.set_stack(slot, book(if books > 3 { 17 } else { 12 }, &page)); // 24 of 17 pages: 1 MB
        }
        shulker
    };
    let incoming: Vec<ItemStack> = (0..5)
        .map(|i| book(12, &format!("{}{i}", "z".repeat(2500))))
        .collect();
    book_cargo::LIMIT.store(100 * 1024, std::sync::atomic::Ordering::Relaxed);
    // What one tick of 20 refused hoppers with 5 books each asks of full boxes.
    for books in [3, 24] {
        let boxes: Vec<_> = (0..20).map(|_| heavy_box(books)).collect();
        for round in 0..2 {
            let start = std::time::Instant::now();
            for shulker in &boxes {
                for stack in &incoming {
                    for slot in books..27 {
                        assert!(!shulker.is_valid_slot_for(slot, stack));
                    }
                }
            }
            println!(
                "{books} books, 20 hoppers, tick {round}: {:?}",
                start.elapsed()
            );
        }
        let start = std::time::Instant::now();
        for slot in books..27 {
            assert!(!boxes[0].is_valid_slot_for(slot, &incoming[0]));
        }
        println!(
            "{books} books, one refused shift click: {:?}",
            start.elapsed()
        );
    }
}

/// Real hoppers over full boxes, fed from other full boxes above: the worst a base can do.
/// Prints the average tick; `cargo test --release ... book_cargo -- --include-ignored`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "prints timings"]
async fn book_cargo_hopper_cost() -> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let server = test_support::server(&folder).await?;
    for (hoppers, books) in [(20, 3), (20, 24), (100, 3), (100, 24)] {
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let chunk = pumpkin_world::chunk::ChunkData::empty_sync(0, 0);
        world
            .level
            .loaded_chunks
            .insert(pumpkin_util::math::vector2::Vector2::new(0, 0), chunk);
        let flags = BlockFlags::UPDATE_KNOWN_SHAPE | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK;
        let ticking: Vec<_> = (0..hoppers)
            .map(|i| {
                let at = |y| BlockPos::new(i % 10, y, i / 10);
                for y in [64, 66] {
                    let shulker = Arc::new(ShulkerBoxBlockEntity::new(at(y)));
                    for slot in 0..books {
                        let page = format!("{}{i}-{y}-{slot}", "a".repeat(2500));
                        shulker.set_stack(slot, book(if books > 3 { 17 } else { 12 }, &page));
                    }
                    world.set_block_state(&at(y), Block::SHULKER_BOX.default_state.id, flags);
                    world.add_block_entity(shulker);
                }
                let hopper = Arc::new(HopperBlockEntity::new(at(65)));
                for slot in 0..HopperBlockEntity::INVENTORY_SIZE {
                    let page = format!("{}{i}-{slot}", "z".repeat(2500));
                    hopper.set_stack(slot, book(12, &page));
                }
                world.set_block_state(&at(65), Block::HOPPER.default_state.id, flags);
                world.add_block_entity(hopper.clone());
                hopper
            })
            .collect();
        let start = std::time::Instant::now();
        for _ in 0..80 {
            for hopper in &ticking {
                hopper.tick(&world);
            }
        }
        println!(
            "{hoppers} hoppers, {books} books in the box: {:?} per tick",
            start.elapsed() / 80
        );
        assert!(
            ticking.iter().all(|h| !h.get_stack(0).is_empty()),
            "nothing went in"
        );
    }
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_book_does_not_clog_the_hopper() -> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let server = test_support::server(&folder).await?;
    let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
    let chunk = pumpkin_world::chunk::ChunkData::empty_sync(0, 0);
    world
        .level
        .loaded_chunks
        .insert(pumpkin_util::math::vector2::Vector2::new(0, 0), chunk);
    let flags = BlockFlags::UPDATE_KNOWN_SHAPE | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK;
    let (above, below) = (BlockPos::new(0, 65, 0), BlockPos::new(0, 64, 0));
    let shulker = Arc::new(ShulkerBoxBlockEntity::new(below));
    for slot in 0..3 {
        shulker.set_stack(slot, heavy());
    }
    world.set_block_state(&below, Block::SHULKER_BOX.default_state.id, flags);
    world.add_block_entity(shulker.clone());
    let hopper = Arc::new(HopperBlockEntity::new(above));
    hopper.set_stack(0, heavy());
    hopper.set_stack(1, ItemStack::new(1, &Item::DIAMOND));
    hopper.set_stack(2, book(1, "curto"));
    world.set_block_state(&above, Block::HOPPER.default_state.id, flags);
    world.add_block_entity(hopper.clone());

    for _ in 0..40 {
        hopper.tick(&world);
    }

    assert!(!hopper.get_stack(0).is_empty(), "the heavy book stays");
    assert!(hopper.get_stack(1).is_empty(), "the diamond goes past it");
    assert!(hopper.get_stack(2).is_empty(), "and so does the short book");
    assert_eq!(books(&(shulker as Arc<dyn Inventory>)), 4);
    server.shutdown().await;
    Ok(())
}
