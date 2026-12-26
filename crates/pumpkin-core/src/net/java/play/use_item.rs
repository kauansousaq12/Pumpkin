#[allow(clippy::wildcard_imports)]
use super::*;
use pumpkin_util::math::wrap_degrees;
use pumpkin_util::version::JavaMinecraftVersion;

impl JavaClient {
    pub fn handle_use_item(&self, player: &Arc<Player>, use_item: &SUseItem, server: &Arc<Server>) {
        if !player.has_client_loaded() {
            return;
        }
        player.update_last_action_time();

        let inventory = player.inventory();
        let Ok(hand) = Hand::from_packet_id(use_item.hand.0) else {
            self.try_kick(&TextComponent::text("InvalidHand"));
            return;
        };
        if self.version.load() >= JavaMinecraftVersion::V_1_21
            && (!use_item.yaw.is_finite() || !use_item.pitch.is_finite())
        {
            self.try_kick(&TextComponent::text("Invalid item use rotation"));
            return;
        }
        self.update_sequence(use_item.sequence.0);
        // Vanilla turns the player to the packet's rotation before using the item, so that
        // nothing, plugins included, looks where the player looked before.
        if self.version.load() >= JavaMinecraftVersion::V_1_21 {
            player
                .get_entity()
                .set_rotation(wrap_degrees(use_item.yaw), wrap_degrees(use_item.pitch));
        }
        let (use_yaw, use_pitch) = player.rotation();

        let mut item_in_hand = inventory.get_stack_in_hand(hand);

        let mut consume_event =
            crate::plugin::api::events::player::player_item_consume::PlayerItemConsumeEvent::new(
                player.clone(),
                item_in_hand.item.registry_key.to_string(),
            );
        consume_event = server.plugin_manager.fire_blocking(server, consume_event);
        if consume_event.cancelled {
            player.resync_refused_use();
            return;
        }

        crate::item::record_item_use(player, item_in_hand.item);

        let hit = player.world().clip(&pumpkin_world::clip::ClipContext::new(
            player.eye_position(),
            player
                .eye_position()
                .add(&(Vector3::rotation_vector(f64::from(use_pitch), f64::from(use_yaw)) * 4.5)),
            pumpkin_world::clip::ClipBlock::Outline,
            pumpkin_world::clip::ClipFluid::None,
        ));

        let mut event = if hit.is_miss {
            PlayerInteractEvent::new(
                player,
                InteractAction::RightClickAir,
                &Block::AIR,
                None,
                None,
                hand,
            )
        } else {
            let hit_pos = hit.block_pos;
            PlayerInteractEvent::new(
                player,
                InteractAction::RightClickBlock,
                player.world().get_block(&hit_pos),
                Some(hit_pos),
                Some(hit.direction),
                hand,
            )
        };
        event.from_use_item = true;
        let stack_for_use = item_in_hand.clone();

        send_cancellable_blocking! {{
            server;
            event;
            'after: {
                // Arms, eats or swaps armor: none of it happens when the event is cancelled,
                // or when a handler changed what the hand holds.
                if player.still_holds(hand, &stack_for_use) {
                    Self::prepare_hand_item_for_use(player, hand, &mut item_in_hand);
                    server
                        .item_registry
                        .on_use_with_rotation(&stack_for_use, player, use_yaw, use_pitch, hand);
                } else {
                    player.resync_refused_use();
                }
            }
            'cancelled: {
                player.resync_refused_use();
            }
        }}
    }

    fn prepare_hand_item_for_use(player: &Arc<Player>, hand: Hand, held: &mut ItemStack) {
        let inventory = player.inventory();

        let group = held
            .get_use_cooldown()
            .and_then(|c| c.cooldown_group.clone())
            .unwrap_or_else(|| held.item.registry_key.to_string());
        if player.is_on_cooldown(&group) {
            return;
        }

        if held.get_data_component::<ConsumableImpl>().is_some()
            || held.get_data_component::<BlocksAttacksImpl>().is_some()
            || held
                .get_data_component::<pumpkin_data::data_component_impl::KineticWeaponImpl>()
                .is_some()
        {
            // If its food we want to make sure we can actually consume it
            if let Some(food) = held.get_data_component::<FoodImpl>() {
                if player.can_eat(food.can_always_eat) {
                    player.living_entity.set_active_hand(
                        hand,
                        held.clone(),
                        held.get_max_use_time(),
                    );
                }
            } else {
                player
                    .living_entity
                    .set_active_hand(hand, held.clone(), held.get_max_use_time());
            }
        }
        let equipment_slot = held
            .get_data_component::<EquippableImpl>()
            .filter(|equippable| {
                equippable.swappable
                    && (equippable.slot.slot_type()
                        == pumpkin_data::data_component_impl::EquipmentType::HumanoidArmor
                        || matches!(equippable.slot, EquipmentSlot::OffHand(_)))
                    && equippable.allowed_entities.as_ref().is_none_or(|allowed| {
                        allowed.contains(&pumpkin_data::entity::EntityType::PLAYER)
                    })
            })
            .map(|equippable| equippable.slot.clone());
        if let Some(slot) = equipment_slot {
            // The equipment lock has to be released before touching the hand again:
            // the off hand lives in the same map, so holding it here would deadlock.
            let current_equipped = inventory
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&slot);
            let gamemode = player.gamemode.load();
            if (current_equipped.has_prevent_armor_change() && gamemode != GameMode::Creative)
                || current_equipped.are_items_and_components_equal(held)
            {
                return;
            }

            let equipped = if held.item_count <= 1 {
                let swapped_to_eq = if gamemode == GameMode::Creative {
                    held.clone()
                } else {
                    held.copy_with_count(1)
                };
                if gamemode != GameMode::Creative || !current_equipped.is_empty() {
                    *held = current_equipped;
                }
                swapped_to_eq
            } else {
                let swapped_to_eq = held.copy_with_count(1);
                held.decrement_unless_creative(gamemode, 1);
                if !current_equipped.is_empty() {
                    inventory.offer(current_equipped, false, player.as_ref());
                }
                swapped_to_eq
            };

            player.enqueue_equipment_change(&slot, &equipped);
            inventory
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .put(&slot, equipped);
            inventory.set_stack_in_hand(hand, held.clone());
            player
                .player_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .send_content_updates();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, PoisonError};

    use pumpkin_data::{
        Block, BlockDirection, dimension::Dimension, item::Item, item_stack::ItemStack,
    };
    use pumpkin_inventory::Inventory;
    use pumpkin_protocol::{
        VarInt,
        java::server::play::{SUseItem, SUseItemOn},
    };
    use pumpkin_util::{
        Hand,
        math::{position::BlockPos, vector2::Vector2, vector3::Vector3},
    };
    use pumpkin_world::{chunk::ChunkData, world::BlockFlags};

    use crate::entity::{EntityBase, ai::test_support};
    use crate::plugin::api::events::player::player_interact_event::{
        InteractAction, PlayerInteractEvent,
    };
    use crate::server::Server;

    /// The rotation and the action every interaction is announced with.
    #[derive(Default)]
    struct Looks(Mutex<Vec<((f32, f32), bool)>>);

    impl crate::plugin::EventRwHandler<PlayerInteractEvent> for Looks {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            event: &'a mut PlayerInteractEvent,
        ) -> crate::plugin::BoxFuture<'a, ()> {
            Box::pin(async move {
                self.0.lock().unwrap_or_else(PoisonError::into_inner).push((
                    event.player.rotation(),
                    event.action == InteractAction::RightClickBlock,
                ));
            })
        }
    }

    /// Looks up, then uses `item` with a packet that looks straight down at `floor`.
    /// Returns what the plugin saw and the item left in hand.
    async fn use_looking_down(
        item: &'static Item,
        floor: &'static Block,
        yaw: f32,
        pitch: f32,
    ) -> Result<(Vec<((f32, f32), bool)>, ItemStack), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(0, 0), ChunkData::empty_sync(0, 0));
        world.set_block_state(
            &BlockPos::new(4, 63, 4),
            floor.default_state.id,
            BlockFlags::NOTIFY_LISTENERS,
        );
        let (player, _peer) = test_support::java_sound_recipient(&server, &world, "Turner")?;
        player.set_client_loaded(true);
        player.get_entity().set_pos(Vector3::new(4.5, 64.0, 4.5));
        player.get_entity().set_rotation(0.0, -90.0);
        player.inventory.set_held_item(ItemStack::new(1, item));
        let looks = Arc::new(Looks::default());
        server.plugin_manager.register_blocking(
            Arc::clone(&looks),
            crate::plugin::EventPriority::Normal,
            None,
        );

        let client = player.client.java().ok_or("expected Java client")?;
        let use_item = SUseItem {
            hand: VarInt(i32::from(Hand::Right.packet_id())),
            sequence: VarInt(1),
            yaw,
            pitch,
        };
        client.handle_use_item(&player, &use_item, &server);

        let seen = std::mem::take(&mut *looks.0.lock().unwrap_or_else(PoisonError::into_inner));
        let held = player.inventory.held_item();
        world.level.shutdown().await;
        Ok((seen, held))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_sent_only_with_the_use_is_seen_by_the_plugin_and_the_item()
    -> Result<(), Box<dyn std::error::Error>> {
        for (item, floor) in [
            (&Item::OAK_BOAT, &Block::STONE),
            (&Item::WATER_BUCKET, &Block::STONE),
            (&Item::PIG_SPAWN_EGG, &Block::WATER),
        ] {
            // A full turn and a half and a pitch past the vertical are brought into range.
            let (seen, held) = use_looking_down(item, floor, 540.0, 100.0).await?;
            assert_eq!(
                seen.first(),
                Some(&((-180.0, 90.0), floor != &Block::WATER))
            );
            assert!(
                held.is_empty() || held.item != item,
                "{} was not used",
                item.registry_key
            );
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rotation_that_is_not_a_number_uses_nothing() -> Result<(), Box<dyn std::error::Error>>
    {
        for (yaw, pitch) in [(f32::NAN, 90.0), (0.0, f32::INFINITY)] {
            let (seen, held) =
                use_looking_down(&Item::WATER_BUCKET, &Block::STONE, yaw, pitch).await?;
            assert!(seen.is_empty());
            assert_eq!(held.item, &Item::WATER_BUCKET);
        }
        Ok(())
    }

    /// What each interaction says about itself; cancels the ones `cancel` picks.
    struct Sources {
        seen: Mutex<Vec<(bool, InteractAction)>>,
        cancel: Option<bool>,
    }

    impl crate::plugin::EventRwHandler<PlayerInteractEvent> for Sources {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            event: &'a mut PlayerInteractEvent,
        ) -> crate::plugin::BoxFuture<'a, ()> {
            Box::pin(async move {
                self.seen
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((event.from_use_item, event.action));
                event.cancelled = self.cancel == Some(event.from_use_item);
            })
        }
    }

    /// Clicks the floor block when `on_block`, then uses `item`, looking at `pitch`.
    /// Returns what the plugin saw and whether the item ended up being drawn or raised.
    async fn click_then_use(
        item: &'static Item,
        on_block: bool,
        pitch: f32,
        cancel: Option<bool>,
    ) -> Result<(Vec<(bool, InteractAction)>, bool), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(2, 2), ChunkData::empty_sync(2, 2));
        let floor = BlockPos::new(40, 63, 40);
        world.set_block_state(
            &floor,
            Block::STONE.default_state.id,
            BlockFlags::NOTIFY_LISTENERS,
        );
        let (player, _peer) = test_support::java_sound_recipient(&server, &world, "Clicker")?;
        player.set_client_loaded(true);
        // The test world's spawn is random: an operator is not stopped by spawn protection.
        player
            .permission_lvl
            .store(pumpkin_util::permission::PermissionLvl::Four);
        player.get_entity().set_pos(Vector3::new(40.5, 64.0, 40.5));
        player.inventory.set_held_item(ItemStack::new(1, item));
        player
            .inventory
            .set_stack(9, ItemStack::new(1, &Item::ARROW));
        let sources = Arc::new(Sources {
            seen: Mutex::default(),
            cancel,
        });
        server.plugin_manager.register_blocking(
            Arc::clone(&sources),
            crate::plugin::EventPriority::Normal,
            None,
        );

        let client = player.client.java().ok_or("expected Java client")?;
        let hand = VarInt(i32::from(Hand::Right.packet_id()));
        if on_block {
            let click = SUseItemOn {
                hand,
                position: floor,
                face: VarInt(i32::from(BlockDirection::Up.to_index())),
                cursor_pos: Vector3::new(0.5, 1.0, 0.5),
                inside_block: false,
                is_against_world_border: false,
                sequence: VarInt(1),
            };
            client.handle_use_item_on(&player, &click, &server)?;
        }
        let use_item = SUseItem {
            hand,
            sequence: VarInt(2),
            yaw: 0.0,
            pitch,
        };
        client.handle_use_item(&player, &use_item, &server);

        let seen =
            std::mem::take(&mut *sources.seen.lock().unwrap_or_else(PoisonError::into_inner));
        let drawn = player
            .living_entity
            .active_hand
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        world.level.shutdown().await;
        Ok((seen, drawn))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_event_says_whether_it_comes_from_using_the_item()
    -> Result<(), Box<dyn std::error::Error>> {
        let (seen, _) = click_then_use(&Item::SHIELD, true, 90.0, None).await?;
        assert!(
            seen == [
                (false, InteractAction::RightClickBlock),
                (true, InteractAction::RightClickBlock),
            ]
        );
        let (seen, _) = click_then_use(&Item::SHIELD, false, -90.0, None).await?;
        assert!(seen == [(true, InteractAction::RightClickAir)]);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn each_of_the_two_clicks_is_cancelled_on_its_own()
    -> Result<(), Box<dyn std::error::Error>> {
        for item in [&Item::SHIELD, &Item::BOW] {
            for (on_block, pitch) in [(true, 90.0), (false, -90.0)] {
                // Cancelling the click on the block leaves the item usable.
                let (seen, drawn) = click_then_use(item, on_block, pitch, Some(false)).await?;
                assert_eq!(
                    seen.len(),
                    1 + usize::from(on_block),
                    "{} {on_block} {:?}",
                    item.registry_key,
                    seen.iter()
                        .map(|(used, action)| (
                            *used,
                            action.is_right_click(),
                            *action == InteractAction::RightClickBlock
                        ))
                        .collect::<Vec<_>>()
                );
                assert!(drawn, "{} {on_block}", item.registry_key);
                let (_, drawn) = click_then_use(item, on_block, pitch, Some(true)).await?;
                assert!(!drawn, "{} {on_block}", item.registry_key);
            }
        }
        Ok(())
    }

    /// Moves the hand item to slot 9 while the use is announced, leaving `left` behind.
    struct Takes {
        left: Option<&'static Item>,
    }

    impl crate::plugin::EventRwHandler<PlayerInteractEvent> for Takes {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            event: &'a mut PlayerInteractEvent,
        ) -> crate::plugin::BoxFuture<'a, ()> {
            Box::pin(async move {
                let inventory = event.player.inventory();
                inventory.set_stack(9, inventory.held_item());
                inventory.set_held_item(
                    self.left
                        .map_or_else(|| ItemStack::EMPTY.clone(), |item| ItemStack::new(1, item)),
                );
            })
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hand_changed_by_the_handler_is_not_used_nor_copied()
    -> Result<(), Box<dyn std::error::Error>> {
        for item in [&Item::IRON_HELMET, &Item::WATER_BUCKET, &Item::BREAD] {
            for left in [None, Some(&Item::STONE)] {
                let folder = tempfile::tempdir()?;
                let server = test_support::server(&folder).await?;
                let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
                world
                    .level
                    .loaded_chunks
                    .insert(Vector2::new(2, 2), ChunkData::empty_sync(2, 2));
                world.set_block_state(
                    &BlockPos::new(40, 63, 40),
                    Block::STONE.default_state.id,
                    BlockFlags::NOTIFY_LISTENERS,
                );
                let (player, _peer) = test_support::java_sound_recipient(&server, &world, "Taken")?;
                player.set_client_loaded(true);
                player.get_entity().set_pos(Vector3::new(40.5, 64.0, 40.5));
                player.hunger_manager.level.store(10);
                player.inventory.set_held_item(ItemStack::new(1, item));
                server.plugin_manager.register_blocking(
                    Arc::new(Takes { left }),
                    crate::plugin::EventPriority::Normal,
                    None,
                );

                let client = player.client.java().ok_or("expected Java client")?;
                let use_item = SUseItem {
                    hand: VarInt(i32::from(Hand::Right.packet_id())),
                    sequence: VarInt(1),
                    yaw: 0.0,
                    pitch: 90.0,
                };
                client.handle_use_item(&player, &use_item, &server);

                let name = item.registry_key;
                let copies = (0..player.inventory.size())
                    .map(|slot| player.inventory.get_stack(slot))
                    .filter(|stack| stack.item == item && !stack.is_empty())
                    .map(|stack| u32::from(stack.item_count))
                    .sum::<u32>();
                assert_eq!(copies, 1, "{name}");
                assert_eq!(player.inventory.get_stack(9).item, item, "{name}");
                assert_eq!(
                    player.inventory.held_item().is_empty(),
                    left.is_none(),
                    "{name}"
                );
                assert!(
                    player
                        .living_entity
                        .active_hand
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .is_none(),
                    "{name}"
                );
                assert_eq!(
                    world.get_block(&BlockPos::new(40, 64, 40)),
                    &Block::AIR,
                    "{name}"
                );
                world.level.shutdown().await;
            }
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_use_sends_the_inventory_again() -> Result<(), Box<dyn std::error::Error>> {
        use pumpkin_data::packet::CURRENT_MC_VERSION;
        use pumpkin_protocol::{
            java::{client::play::CSetContainerContent, packet_decoder::TCPNetworkDecoder},
            packet::MultiVersionJavaPacket,
        };

        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(2, 2), ChunkData::empty_sync(2, 2));
        let (player, peer) = test_support::java_sound_recipient(&server, &world, "Refused")?;
        player.set_client_loaded(true);
        player
            .screen_handler_sync_handler
            .store_player(player.clone());
        player.on_screen_handler_opened(&player.player_screen_handler);
        player
            .inventory
            .set_held_item(ItemStack::new(1, &Item::IRON_HELMET));
        server.plugin_manager.register_blocking(
            Arc::new(Sources {
                seen: Mutex::default(),
                cancel: Some(true),
            }),
            crate::plugin::EventPriority::Normal,
            None,
        );
        let mut decoder = TCPNetworkDecoder::new(tokio::io::BufReader::new(peer));
        let wanted = CSetContainerContent::to_id(CURRENT_MC_VERSION);
        let client = player.client.java().ok_or("expected Java client")?;
        let use_item = SUseItem {
            hand: VarInt(i32::from(Hand::Right.packet_id())),
            sequence: VarInt(1),
            yaw: 0.0,
            pitch: -90.0,
        };
        client.handle_use_item(&player, &use_item, &server);

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while decoder.get_raw_packet().await?.id != wanted {}
            Ok::<_, Box<dyn std::error::Error>>(())
        })
        .await??;
        world.level.shutdown().await;
        Ok(())
    }

    async fn bedrock_player(
        server: &Arc<Server>,
        world: &Arc<crate::world::World>,
    ) -> Result<Arc<crate::entity::player::Player>, Box<dyn std::error::Error>> {
        use crate::net::{
            ClientPlatform, GameProfile, PlayerConfig, bedrock::nethernet::test_client,
        };

        let client = test_client(server).await?;
        let player = Arc::new(crate::entity::player::Player::new(
            Arc::new(ClientPlatform::Bedrock(client.clone())),
            GameProfile {
                id: uuid::Uuid::from_u128(7),
                name: "Pocket".to_owned(),
                properties: arc_swap::ArcSwap::default(),
                profile_actions: None,
            },
            PlayerConfig::default(),
            world,
            pumpkin_util::GameMode::Survival,
        ));
        client.set_player(player.clone());
        player.set_client_loaded(true);
        Ok(player)
    }

    fn bedrock_click_air(player: &Arc<crate::entity::player::Player>) -> Result<(), &'static str> {
        use pumpkin_protocol::bedrock::server::inventory_transaction::{
            HandSlot, SInventoryTransaction, TransactionData, UseItemTransactionData,
        };

        let crate::net::ClientPlatform::Bedrock(client) = player.client.as_ref() else {
            return Err("not a Bedrock player");
        };
        client.handle_inventory_action(
            player,
            SInventoryTransaction {
                legacy_request_id: VarInt(0),
                legacy_set_item_slots: Vec::new(),
                has_value: true,
                actions: Vec::new(),
                transaction_type: pumpkin_protocol::codec::var_uint::VarUInt(2),
                transaction_data: TransactionData::UseItem(UseItemTransactionData {
                    action_type: VarInt(1),
                    trigger_type: 0,
                    block_position: BlockPos::new(0, 0, 0),
                    block_face: 1,
                    hot_bar_slot: VarInt(0),
                    hand: HandSlot::Mainhand,
                    item_in_hand:
                        pumpkin_protocol::bedrock::network_item::NetworkItemDescriptor::default(),
                    player_position: Vector3::new(0.0, 0.0, 0.0),
                    click_position: Vector3::new(0.0, 0.0, 0.0),
                    block_runtime_id: pumpkin_protocol::codec::var_uint::VarUInt(0),
                    client_prediction: 0,
                    client_cooldown_state: 0,
                }),
            },
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bedrock_does_not_use_nor_copy_a_hand_changed_by_the_handler()
    -> Result<(), Box<dyn std::error::Error>> {
        for item in [&Item::IRON_HELMET, &Item::WATER_BUCKET, &Item::BREAD] {
            for left in [None, Some(&Item::STONE)] {
                let folder = tempfile::tempdir()?;
                let server = test_support::server(&folder).await?;
                let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
                let player = bedrock_player(&server, &world).await?;
                player.hunger_manager.level.store(10);
                player.inventory.set_held_item(ItemStack::new(1, item));
                server.plugin_manager.register_blocking(
                    Arc::new(Takes { left }),
                    crate::plugin::EventPriority::Normal,
                    None,
                );

                bedrock_click_air(&player)?;

                let name = item.registry_key;
                let copies = (0..player.inventory.size())
                    .map(|slot| player.inventory.get_stack(slot))
                    .filter(|stack| stack.item == item && !stack.is_empty())
                    .map(|stack| u32::from(stack.item_count))
                    .sum::<u32>();
                assert_eq!(copies, 1, "{name}");
                assert_eq!(player.inventory.get_stack(9).item, item, "{name}");
                assert!(
                    player
                        .living_entity
                        .item_in_use
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .is_none(),
                    "{name}"
                );
                world.level.shutdown().await;
            }
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bedrock_sends_the_inventory_again_after_a_cancelled_use()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::plugin::api::events::server::packet::PacketSentEvent;
        use pumpkin_protocol::{Packet, bedrock::client::inventory_content::CInventoryContent};

        #[derive(Default)]
        struct Resent(std::sync::atomic::AtomicBool);
        impl crate::plugin::EventRwHandler<PacketSentEvent> for Resent {
            fn handle<'a>(
                &'a self,
                _server: &'a Arc<Server>,
                event: &'a mut PacketSentEvent,
            ) -> crate::plugin::BoxFuture<'a, ()> {
                Box::pin(async move {
                    if event.packet_id == CInventoryContent::PACKET_ID {
                        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                })
            }
        }

        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let player = bedrock_player(&server, &world).await?;
        player
            .screen_handler_sync_handler
            .store_player(player.clone());
        player.on_screen_handler_opened(&player.player_screen_handler);
        player
            .inventory
            .set_held_item(ItemStack::new(1, &Item::IRON_HELMET));
        server.plugin_manager.register_blocking(
            Arc::new(Sources {
                seen: Mutex::default(),
                cancel: Some(true),
            }),
            crate::plugin::EventPriority::Normal,
            None,
        );
        let resent = Arc::new(Resent::default());
        server.plugin_manager.register_blocking(
            Arc::clone(&resent),
            crate::plugin::EventPriority::Normal,
            None,
        );

        bedrock_click_air(&player)?;

        for _ in 0..100 {
            if resent.0.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(resent.0.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(player.inventory.held_item().item, &Item::IRON_HELMET);
        world.level.shutdown().await;
        Ok(())
    }
}
