//! Everything a player carries, for plugins that count items.

use std::sync::{Arc, TryLockError};

use pumpkin_data::item_stack::ItemStack;
use pumpkin_inventory::{Inventory, screen_handler::ScreenHandler};

use super::Player;

const BUSY: &str = "the window is being used, ask again";

/// Never waits: a plugin may ask from an event fired while a click holds the window.
fn try_lock<T: ?Sized>(lock: &std::sync::Mutex<T>) -> Result<std::sync::MutexGuard<'_, T>, String> {
    match lock.try_lock() {
        Ok(guard) => Ok(guard),
        Err(TryLockError::Poisoned(poisoned)) => Ok(poisoned.into_inner()),
        Err(TryLockError::WouldBlock) => Err(BUSY.to_string()),
    }
}

impl Player {
    /// The inventory by slot, and what the windows hold that goes back to the player: cursor,
    /// the 2 by 2 crafting grid and the loose slots of the open window. Both are read while
    /// the windows are locked, so that no click moves an item between the two readings.
    pub fn carried_items(&self) -> Result<(Vec<ItemStack>, Vec<ItemStack>), String> {
        let current = try_lock(&self.current_screen_handler)?.clone();
        let own: Arc<std::sync::Mutex<dyn ScreenHandler>> = self.player_screen_handler.clone();
        // The grid keeps its items while another window is open.
        let grid = if Arc::ptr_eq(&own, &current) {
            None
        } else {
            Some(try_lock(&own)?)
        };
        let handler = try_lock(&current)?;

        let mut window = handler.loose_stacks();
        if let Some(grid) = &grid {
            window.extend(grid.loose_stacks());
        }
        // Each window has its own cursor, and opening another one leaves the inventory's as it was.
        for handler in std::iter::once(&handler).chain(&grid) {
            let cursor = try_lock(&handler.get_behaviour().cursor_stack)?.clone();
            if !cursor.is_empty() {
                window.push(cursor);
            }
        }
        let inventory = (0..self.inventory.size())
            .map(|slot| self.inventory.get_stack(slot))
            .collect();
        Ok((inventory, window))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, PoisonError};

    use pumpkin_data::{item::Item, item_stack::ItemStack};
    use pumpkin_inventory::{
        Inventory, SimpleInventory,
        anvil::AnvilScreenHandler,
        beacon_screen_handler::create_beacon_handler,
        cartography_table_screen_handler::CartographyTableScreenHandler,
        crafting::crafting_screen_handler::CraftingTableScreenHandler,
        enchanting::enchanting_screen_handler::EnchantingTableScreenHandler,
        generic_container_screen_handler::{create_generic_9x3, create_hopper},
        grindstone_screen_handler::GrindstoneScreenHandler,
        loom_screen_handler::LoomScreenHandler,
        merchant::merchant_screen_handler::MerchantScreenHandler,
        screen_handler::ScreenHandler,
        smithing_table_screen_handler::SmithingTableScreenHandler,
        stonecutter_screen_handler::StonecutterScreenHandler,
    };
    use pumpkin_util::math::position::BlockPos;

    use super::Player;
    use crate::block::entities::beacon::BeaconBlockEntity;
    use crate::entity::ai::test_support;

    type Window = Arc<Mutex<dyn ScreenHandler>>;

    fn window(handler: impl ScreenHandler + 'static) -> Window {
        Arc::new(Mutex::new(handler))
    }

    fn count(stacks: &[ItemStack], item: &Item) -> u32 {
        stacks
            .iter()
            .filter(|stack| !stack.is_empty() && stack.item == item)
            .map(|stack| u32::from(stack.item_count))
            .sum()
    }

    fn open(player: &Player, handler: Window) {
        *player
            .current_screen_handler
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = handler;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn each_window_tells_what_closing_it_gives_back() -> Result<(), Box<dyn std::error::Error>>
    {
        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.worlds.load().first().cloned().ok_or("No world")?;
        let (player, _peer) = test_support::java_sound_recipient(&server, &world, "Carrier")?;
        let inv = &player.inventory;
        let slots = |size| Arc::new(SimpleInventory::new(size));
        let beacon = Arc::new(BeaconBlockEntity::new(BlockPos::new(0, 64, 0)));

        let windows: Vec<(&str, Window)> = vec![
            ("anvil", window(AnvilScreenHandler::new(1, inv, slots(3)))),
            ("beacon", window(create_beacon_handler(1, inv, beacon))),
            (
                "cartography",
                window(CartographyTableScreenHandler::new(1, inv)),
            ),
            (
                "crafting",
                window(CraftingTableScreenHandler::new(1, inv, None)),
            ),
            (
                "enchanting",
                window(EnchantingTableScreenHandler::new(
                    1,
                    inv,
                    &(slots(2) as Arc<dyn Inventory>),
                    0,
                    0,
                )),
            ),
            (
                "grindstone",
                window(GrindstoneScreenHandler::new(1, inv, slots(3))),
            ),
            ("loom", window(LoomScreenHandler::new(1, inv))),
            (
                "merchant",
                window(MerchantScreenHandler::new(1, inv, slots(3), Vec::new())),
            ),
            (
                "smithing",
                window(SmithingTableScreenHandler::new(1, inv, None)),
            ),
            (
                "stonecutter",
                window(StonecutterScreenHandler::new(1, inv, None)),
            ),
        ];

        for (name, handler) in windows {
            for slot in 0..inv.size() {
                inv.set_stack(slot, ItemStack::EMPTY.clone());
            }
            let loose = handler
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .loose_slots()
                .ok_or_else(|| format!("{name}: no loose slots"))?;
            for slot in 0..loose.1 {
                loose.0.set_stack(slot, ItemStack::new(2, &Item::DIAMOND));
            }
            *handler
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_behaviour()
                .cursor_stack
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = ItemStack::new(1, &Item::EMERALD);
            open(&player, handler);

            let (held, in_window) = player.carried_items()?;
            let diamonds = u32::try_from(loose.1)? * 2;
            assert_eq!(count(&held, &Item::DIAMOND), 0, "{name}");
            assert_eq!(count(&in_window, &Item::DIAMOND), diamonds, "{name}");
            assert_eq!(count(&in_window, &Item::EMERALD), 1, "{name}");

            // What was listed is exactly what closing hands back.
            player.close_handled_screen();
            let (held, in_window) = player.carried_items()?;
            // A beacon throws its payment at the player's feet, as in vanilla.
            let returned = if name == "beacon" { 0 } else { diamonds };
            assert_eq!(count(&held, &Item::DIAMOND), returned, "{name}");
            assert_eq!(count(&held, &Item::EMERALD), 1, "{name}");
            assert!(in_window.is_empty(), "{name}");
        }
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_inventory_cursor_counts_once_with_or_without_a_chest_open()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.worlds.load().first().cloned().ok_or("No world")?;
        let (player, _peer) = test_support::java_sound_recipient(&server, &world, "Holder")?;
        *player
            .player_screen_handler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_behaviour()
            .cursor_stack
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = ItemStack::new(5, &Item::EMERALD);
        let carried = || {
            player
                .carried_items()
                .map(|(held, window)| count(&held, &Item::EMERALD) + count(&window, &Item::EMERALD))
        };
        assert_eq!(carried()?, 5);

        open(
            &player,
            window(create_generic_9x3(
                1,
                &player.inventory,
                Arc::new(SimpleInventory::new(27)),
                player.as_ref(),
            )),
        );
        assert_eq!(carried()?, 5);

        player.close_handled_screen();
        assert_eq!(carried()?, 5);
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_crafting_grid_counts_and_what_a_block_keeps_does_not()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.worlds.load().first().cloned().ok_or("No world")?;
        let (player, _peer) = test_support::java_sound_recipient(&server, &world, "Keeper")?;
        let (grid, size) = player
            .player_screen_handler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .loose_slots()
            .ok_or("No grid")?;
        assert_eq!(size, 4);
        grid.set_stack(3, ItemStack::new(5, &Item::STICK));

        let kept = Arc::new(SimpleInventory::new(27));
        kept.set_stack(0, ItemStack::new(64, &Item::DIAMOND));
        for handler in [
            window(create_generic_9x3(
                1,
                &player.inventory,
                kept.clone(),
                player.as_ref(),
            )),
            window(create_hopper(
                1,
                &player.inventory,
                kept.clone(),
                player.as_ref(),
            )),
        ] {
            open(&player, handler);
            let (held, in_window) = player.carried_items()?;
            assert_eq!(count(&held, &Item::DIAMOND), 0);
            assert_eq!(count(&in_window, &Item::DIAMOND), 0);
            assert_eq!(count(&in_window, &Item::STICK), 5);
        }

        // A click in progress: refused instead of waited for.
        let handler = player
            .current_screen_handler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let click = handler.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(player.carried_items().is_err());
        drop(click);
        server.shutdown().await;
        Ok(())
    }
}
