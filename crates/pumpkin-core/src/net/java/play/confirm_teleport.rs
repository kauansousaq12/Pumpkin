#[allow(clippy::wildcard_imports)]
use super::*;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_util::math::vector3::Vector3;

use pumpkin_util::math::wrap_degrees;
use pumpkin_util::version::JavaMinecraftVersion;

fn accept_teleport(
    pending: &mut Option<(VarInt, Vector3<f64>)>,
    id: VarInt,
    last_id: i32,
) -> Result<Option<Vector3<f64>>, &'static str> {
    if id.0 != last_id
        || pending
            .as_ref()
            .is_some_and(|(expected, _)| *expected != id)
    {
        return Ok(None);
    }
    pending
        .take()
        .map(|(_, position)| Some(position))
        .ok_or("Send Teleport confirm, but we did not teleport")
}

impl JavaClient {
    pub fn handle_confirm_teleport(&self, player: &Player, confirm: &SConfirmTeleport) {
        let result = {
            let mut pending = player
                .awaiting_teleport
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match accept_teleport(
                &mut pending,
                confirm.teleport_id,
                player.teleport_id_count.load(Ordering::Relaxed),
            ) {
                Ok(None) => return,
                Ok(Some(position))
                    if !confirm.position.x.is_nan()
                        && !confirm.position.y.is_nan()
                        && !confirm.position.z.is_nan()
                        && confirm.yaw.is_finite()
                        && confirm.pitch.is_finite() =>
                {
                    let entity = player.get_entity();
                    entity.set_pos(position);
                    // Older clients only acknowledge the id and supply no rotation.
                    if self.version.load() >= JavaMinecraftVersion::V_26_3 {
                        entity.set_rotation(wrap_degrees(confirm.yaw), wrap_degrees(confirm.pitch));
                    }
                    player.is_changing_dimension.store(false, Ordering::Relaxed);
                    true
                }
                _ => false,
            }
        };
        if !result {
            self.try_kick(&TextComponent::translate_cross(
                translation::java::MULTIPLAYER_DISCONNECT_INVALID_PLAYER_MOVEMENT,
                translation::java::MULTIPLAYER_DISCONNECT_INVALID_PLAYER_MOVEMENT,
                [],
            ));
            return;
        }
        // Vanilla `handlePlayerPositionChange` -> `getChunkSource().move(player)`.
        // Without it the view only follows the next client move, which never comes
        // while the client stands in chunks it does not have.
        if let Some(player) = player.world().get_player_by_uuid(player.gameprofile.id) {
            chunker::update_position(&player);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mismatched_acks_are_ignored_and_matching_acks_require_a_pending_teleport() {
        let destination = Vector3::new(5.5, 64.0, 0.5);
        let mut pending = Some((VarInt(3), destination));
        for id in [1, 2, 4] {
            assert_eq!(accept_teleport(&mut pending, VarInt(id), 3), Ok(None));
            assert_eq!(pending, Some((VarInt(3), destination)));
        }
        assert_eq!(
            accept_teleport(&mut pending, VarInt(3), 3),
            Ok(Some(destination))
        );
        assert!(pending.is_none());
        assert_eq!(accept_teleport(&mut pending, VarInt(2), 3), Ok(None));
        assert!(accept_teleport(&mut pending, VarInt(3), 3).is_err());
    }
}

#[cfg(test)]
mod view_tests {
    use crate::test_support::TestServer;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use crate::entity::player::client_move::ClientMove;
    use crate::entity::{Entity, vehicle::boat::BoatEntity};
    use arc_swap::ArcSwap;
    use pumpkin_config::{AdvancedConfiguration, BasicConfiguration, TelemetryConfig};
    use pumpkin_data::entity::EntityType;
    use pumpkin_protocol::java::server::play::SMoveVehicle;
    use std::time::Duration;

    use pumpkin_data::Block;
    use pumpkin_data::dimension::Dimension;
    use pumpkin_data::game_rules::{GameRule, GameRuleValue};
    use pumpkin_data::packet::CURRENT_MC_VERSION;
    use pumpkin_protocol::java::client::play::{
        CDisguisedChatMessage, CGameEvent, CKeepAlive, CPlayerChatMessage, CPlayerInfoUpdate,
        CPlayerPosition, CRemovePlayerInfo, CRespawn, GameEvent, InitChat, PlayerAction,
        PlayerInfoFlags,
    };
    use pumpkin_protocol::java::packet_decoder::TCPNetworkDecoder;
    use pumpkin_protocol::java::server::play::{SChatMessage, SClientCommand, SConfirmTeleport};
    use pumpkin_protocol::packet::MultiVersionJavaPacket;
    use pumpkin_protocol::ser::{NetworkReadExt, NetworkReadSliceExt};
    use pumpkin_protocol::{ConnectionState, codec::var_int::VarInt};
    use pumpkin_util::{
        GameMode,
        math::{position::BlockPos, vector2::Vector2, vector3::Vector3},
        text::TextComponent,
    };
    use pumpkin_world::{chunk::ChunkData, world::BlockFlags};
    use uuid::Uuid;

    use crate::{
        data::VanillaData,
        entity::{EntityBase, player::Player},
        net::{
            ClientPlatform, GameProfile, PacketRateLimiter, PlayerConfig,
            chat::{
                FilterMask, OutgoingChatMessage, PlayerChatMessage, SignedMessageBody,
                SignedMessageLink,
            },
            java::{JavaClient, pending::PendingConnection},
        },
        plugin::{
            BoxFuture, EventRwHandler, Payload,
            api::events::{
                EventPriority,
                entity::entity_portal::EntityPortalEvent,
                player::{
                    player_change_world::PlayerChangeWorldEvent, player_leave::PlayerLeaveEvent,
                },
            },
            server::packet::PacketSentEvent,
        },
        server::Server,
        world::{World, chunker},
    };

    type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

    type Peer = tokio::io::DuplexStream;

    /// A server with one logged-in Java player.
    fn java_player() -> TestResult<(TestServer, Arc<World>, Arc<Player>)> {
        let (server, world, player, _peer) = java_player_with_peer()?;
        Ok((server, world, player))
    }

    /// [`java_player`] with the other end of the player's connection, which reads what
    /// the client would receive.
    fn java_player_with_peer() -> TestResult<(TestServer, Arc<World>, Arc<Player>, Peer)> {
        java_player_in(&Dimension::OVERWORLD)
    }

    /// [`java_player_with_peer`] in the world of `dimension`.
    fn java_player_in(
        dimension: &Dimension,
    ) -> TestResult<(TestServer, Arc<World>, Arc<Player>, Peer)> {
        let directory = tempfile::tempdir()?;
        let basic = BasicConfiguration {
            default_level_name: directory
                .path()
                .join("world")
                .to_string_lossy()
                .into_owned(),
            allow_nether: *dimension == Dimension::THE_NETHER,
            allow_end: *dimension == Dimension::THE_END,
            ..Default::default()
        };
        let mut advanced = AdvancedConfiguration::default();
        advanced.networking.bedrock.online_mode = false;
        let server = TestServer::configured(
            directory,
            Server::new(
                basic,
                advanced,
                TelemetryConfig::default(),
                VanillaData::default(),
                vec![],
            ),
        )?;
        let world = server.get_loaded_world(dimension).ok_or("No world")?;
        let (player, peer) = join_test_player(&server, &world, "TeleportTest")?;
        Ok((server, world, player, peer))
    }

    fn join_test_player(
        server: &Arc<Server>,
        world: &Arc<World>,
        name: &str,
    ) -> TestResult<(Arc<Player>, Peer)> {
        let (transport, peer) = tokio::io::duplex(1 << 20);
        let (read, write) = tokio::io::split(transport);
        let pending = PendingConnection::from_transport(
            Box::new(read),
            Box::new(write),
            "127.0.0.1:25565".parse()?,
            0,
            PacketRateLimiter::new(false, 0.0, 0.0),
            Arc::downgrade(server),
        );
        let profile = GameProfile {
            id: Uuid::new_v4(),
            name: name.into(),
            properties: ArcSwap::from_pointee(vec![]),
            profile_actions: None,
        };
        let mut client =
            JavaClient::from_pending(pending, profile.clone(), PlayerConfig::default());
        client.connection_state.store(ConnectionState::Play);
        client.start_outgoing_packet_task();
        let player = Arc::new(Player::new(
            Arc::new(ClientPlatform::Java(client)),
            profile,
            PlayerConfig::default(),
            world,
            GameMode::Creative,
        ));
        if let ClientPlatform::Java(client) = player.client.as_ref() {
            client.set_player(player.clone());
        }
        world.add_player(&player)?;
        Ok((player, peer))
    }

    type Decoder = TCPNetworkDecoder<tokio::io::BufReader<Peer>>;

    /// The id and payload of every packet the client gets until the keep-alive marker
    /// sent after them.
    async fn received_packets(
        player: &Player,
        decoder: &mut Decoder,
    ) -> TestResult<Vec<(i32, Vec<u8>)>> {
        const MARKER: i64 = 0x7e1e_9047;
        let ClientPlatform::Java(java) = player.client.as_ref() else {
            return Err("not a Java client".into());
        };
        java.try_send_packet(&CKeepAlive::new(MARKER));
        let keep_alive_id = CKeepAlive::to_id(CURRENT_MC_VERSION);
        let mut packets = Vec::new();
        loop {
            let packet =
                tokio::time::timeout(Duration::from_secs(10), decoder.get_raw_packet()).await??;
            if packet.id == keep_alive_id && packet.payload.as_ref().get_i64_be()? == MARKER {
                return Ok(packets);
            }
            packets.push((packet.id, packet.payload.to_vec()));
        }
    }

    /// The id and payload of every packet the client gets up to the first with `id`.
    async fn packets_through(decoder: &mut Decoder, id: i32) -> TestResult<Vec<(i32, Vec<u8>)>> {
        let mut packets = Vec::new();
        loop {
            let packet =
                tokio::time::timeout(Duration::from_secs(10), decoder.get_raw_packet()).await??;
            packets.push((packet.id, packet.payload.to_vec()));
            if packet.id == id {
                return Ok(packets);
            }
        }
    }

    /// The teleport id and target of every position packet the client gets until the
    /// keep-alive marker sent after them.
    async fn received_teleports(
        player: &Player,
        peer: Peer,
    ) -> TestResult<Vec<(i32, Vector3<f64>)>> {
        let position_id = CPlayerPosition::to_id(CURRENT_MC_VERSION);
        let mut decoder = TCPNetworkDecoder::new(tokio::io::BufReader::new(peer));
        let mut teleports = Vec::new();
        for (id, payload) in received_packets(player, &mut decoder).await? {
            if id == position_id {
                let mut payload = payload.as_slice();
                let id = payload.get_var_int()?.0;
                let x = payload.get_f64_be()?;
                let y = payload.get_f64_be()?;
                let z = payload.get_f64_be()?;
                teleports.push((id, Vector3::new(x, y, z)));
            }
        }
        Ok(teleports)
    }

    /// Waits up to ten seconds for `done`.
    async fn wait_for(mut done: impl FnMut() -> bool) -> TestResult<()> {
        for _ in 0..1000 {
            if done() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Err("timed out".into())
    }

    struct Listener<F>(F);

    impl<E: Payload, F: Fn(&mut E) + Send + Sync> EventRwHandler<E> for Listener<F> {
        fn handle<'a>(&'a self, _server: &'a Arc<Server>, event: &'a mut E) -> BoxFuture<'a, ()> {
            Box::pin(async move { (self.0)(event) })
        }
    }

    fn listen<E: Payload + Send + Sync + 'static>(
        server: &Server,
        handler: impl Fn(&mut E) + Send + Sync + 'static,
    ) {
        server.plugin_manager.register_blocking(
            Arc::new(Listener(handler)),
            EventPriority::Normal,
            None,
        );
    }

    fn in_list(players: &[Arc<Player>], player: &Player) -> bool {
        players
            .iter()
            .any(|p| p.gameprofile.id == player.gameprofile.id)
    }

    /// Vanilla only counts a player in the air as floating while they are not going down, so
    /// a long honest fall is not kicked for flying.
    #[tokio::test]
    async fn a_falling_player_is_not_floating_and_a_hovering_one_is() -> TestResult<()> {
        let (server, world, player, _peer) = java_player_with_peer()?;
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(0, 0), ChunkData::empty_sync(0, 0));
        // The test player joins in creative, which may fly.
        player.abilities.lock().unwrap().allow_flying = false;
        player.set_client_loaded(true);
        player.get_entity().set_pos(Vector3::new(8.5, 200.0, 8.5));
        let ClientPlatform::Java(client) = player.client.as_ref() else {
            return Err("not a Java client".into());
        };
        let move_to = |y: f64| {
            player.apply_client_move(
                &server,
                ClientMove {
                    position: Some(Vector3::new(8.5, y, 8.5)),
                    yaw: None,
                    pitch: None,
                    head_yaw: None,
                    on_ground: false,
                    horizontal_collision: false,
                },
            );
            client.client_is_floating.load(Ordering::Relaxed)
        };
        assert!(!move_to(199.0), "falling");
        assert!(move_to(199.0), "standing still in the air");
        assert!(move_to(198.98), "sinking slower than a fall");
        assert!(move_to(199.5), "going up");
        Ok(())
    }

    #[tokio::test]
    async fn a_falling_vehicle_is_not_floating_and_a_hovering_one_is() -> TestResult<()> {
        let (server, world, player, _peer) = java_player_with_peer()?;
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(0, 0), ChunkData::empty_sync(0, 0));
        let start = Vector3::new(8.5, 200.0, 8.5);
        player.get_entity().set_pos(start);
        let boat: Arc<dyn EntityBase> = Arc::new(BoatEntity::new(Entity::new(
            world.clone(),
            start,
            &EntityType::OAK_BOAT,
        )));
        world.spawn_entity(boat.clone());
        assert!(
            boat.get_entity()
                .add_passenger(boat.clone(), player.clone() as Arc<dyn EntityBase>)
        );
        let ClientPlatform::Java(client) = player.client.as_ref() else {
            return Err("not a Java client".into());
        };
        // Mounting sends the player to the seat.
        *player.awaiting_teleport.lock().unwrap() = None;
        client
            .last_vehicle_id
            .store(Some(boat.get_entity().entity_id));
        client.vehicle_first_good_pos.store(start);
        let move_to = |y: f64| {
            client.handle_move_vehicle(
                &player,
                &SMoveVehicle {
                    x: start.x,
                    y,
                    z: start.z,
                    yaw: 0.0,
                    pitch: 0.0,
                    on_ground: false,
                },
                &server,
            );
            client.client_vehicle_is_floating.load(Ordering::Relaxed)
        };
        assert!(!move_to(199.0), "falling");
        assert!(move_to(199.0), "standing still in the air");
        assert!(move_to(199.5), "going up");
        Ok(())
    }

    /// What leaves the floor while its chunk unloads goes to the disk or to whoever takes it:
    /// never both, never neither.
    mod unload_take {
        use super::*;
        use crate::block::entities::hopper::HopperBlockEntity;
        use crate::entity::{
            Entity, experience_orb::ExperienceOrbEntity, item::ItemEntity, r#type::from_type,
        };
        use pumpkin_data::entity::EntityType;
        use pumpkin_data::item::Item;
        use pumpkin_data::item_stack::ItemStack;
        use pumpkin_inventory::{Clearable, Inventory};

        /// The chunk of `round`, far from the players, and the middle of its floor.
        fn far(world: &Arc<World>, round: i32) -> (Vector2<i32>, Vector3<f64>) {
            let pos = Vector2::new(40 + round, 0);
            world
                .level
                .loaded_chunks
                .insert(pos, ChunkData::empty_sync(pos.x, pos.y));
            let at = Vector3::new(f64::from(pos.x) * 16.0 + 8.5, 65.0, 8.5);
            (pos, at)
        }

        /// Seven diamonds on the floor, ready to be picked up.
        fn dropped(world: &Arc<World>, at: Vector3<f64>) -> Arc<ItemEntity> {
            let item = Arc::new(ItemEntity::new_with_velocity(
                Entity::new(world.clone(), at, &EntityType::ITEM),
                ItemStack::new(7, &Item::DIAMOND),
                Vector3::default(),
                0,
            ));
            world.spawn_entity_non_save(item.clone());
            item
        }

        fn diamonds(inventory: &dyn Inventory) -> u32 {
            (0..inventory.size())
                .map(|slot| inventory.get_stack(slot))
                .filter(|stack| stack.item.id == Item::DIAMOND.id)
                .map(|stack| u32::from(stack.item_count))
                .sum()
        }

        /// Loads the chunk at `pos` again and counts the diamonds on its floor.
        async fn floor_after_reload(world: &Arc<World>, pos: Vector2<i32>) -> u32 {
            let chunk = world.level.get_entity_chunk(pos).await;
            world.activate_entity_chunk(&chunk);
            world
                .entities
                .load()
                .iter()
                .filter(|entity| entity.get_entity().chunk_pos.load() == pos)
                .filter_map(|entity| entity.get_item_entity())
                .map(|item| u32::from(item.get_item_stack().lock().unwrap().item_count))
                .sum()
        }

        /// Runs `take` with the chunk's records copied and the unload not finished.
        async fn in_the_middle_of_the_unload(
            world: &Arc<World>,
            pos: Vector2<i32>,
            take: impl FnOnce(),
        ) {
            let mut unload = std::pin::pin!(world.remove_entities_in_chunks([pos]));
            assert!(futures::poll!(&mut unload).is_pending(), "no window");
            take();
            unload.await;
        }

        /// Runs `take` on another thread, later each round, against the unload.
        async fn against_the_unload(
            world: &Arc<World>,
            pos: Vector2<i32>,
            round: u32,
            take: impl FnOnce() + Send + 'static,
        ) -> TestResult<()> {
            let start = Arc::new(std::sync::Barrier::new(2));
            let taker = tokio::task::spawn_blocking({
                let start = start.clone();
                move || {
                    start.wait();
                    for _ in 0..round * 40 {
                        std::hint::spin_loop();
                    }
                    take();
                }
            });
            start.wait();
            world.remove_entities_in_chunks([pos]).await;
            taker.await?;
            Ok(())
        }

        #[tokio::test]
        async fn a_player_in_the_middle_of_an_unload_gets_nothing_twice() -> TestResult<()> {
            let (_server, world, player, _peer) = java_player_with_peer()?;
            let (pos, at) = far(&world, 0);
            let item = dropped(&world, at);
            in_the_middle_of_the_unload(&world, pos, || item.on_player_collision(&player)).await;
            let total =
                diamonds(player.inventory().as_ref()) + floor_after_reload(&world, pos).await;
            assert_eq!(total, 7);
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_player_racing_an_unload_keeps_the_count() -> TestResult<()> {
            let (_server, world, player, _peer) = java_player_with_peer()?;
            let mut wrong = Vec::new();
            for round in 0..100_u32 {
                let (pos, at) = far(&world, round.cast_signed());
                let item = dropped(&world, at);
                let taker = player.clone();
                against_the_unload(&world, pos, round, move || item.on_player_collision(&taker))
                    .await?;
                let total =
                    diamonds(player.inventory().as_ref()) + floor_after_reload(&world, pos).await;
                if total != 7 {
                    wrong.push((round, total));
                }
                player.inventory().clear();
            }
            assert!(wrong.is_empty(), "(round, items) {wrong:?}");
            Ok(())
        }

        #[tokio::test]
        async fn a_hopper_in_the_middle_of_an_unload_gets_nothing_twice() -> TestResult<()> {
            let (_server, world, _player, _peer) = java_player_with_peer()?;
            let (pos, at) = far(&world, 0);
            let item = dropped(&world, at);
            let hopper = HopperBlockEntity::new(BlockPos::new(8, 64, 8));
            in_the_middle_of_the_unload(&world, pos, || {
                HopperBlockEntity::pickup_item_entity(&hopper, &item);
            })
            .await;
            assert_eq!(diamonds(&hopper) + floor_after_reload(&world, pos).await, 7);
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_hopper_racing_an_unload_keeps_the_count() -> TestResult<()> {
            let (_server, world, _player, _peer) = java_player_with_peer()?;
            let mut wrong = Vec::new();
            for round in 0..100_u32 {
                let (pos, at) = far(&world, round.cast_signed());
                let item = dropped(&world, at);
                let hopper = Arc::new(HopperBlockEntity::new(BlockPos::new(8, 64, 8)));
                let into = hopper.clone();
                against_the_unload(&world, pos, round, move || {
                    HopperBlockEntity::pickup_item_entity(into.as_ref(), &item);
                })
                .await?;
                let total = diamonds(hopper.as_ref()) + floor_after_reload(&world, pos).await;
                if total != 7 {
                    wrong.push((round, total));
                }
            }
            assert!(wrong.is_empty(), "(round, items) {wrong:?}");
            Ok(())
        }

        #[tokio::test]
        async fn a_mob_in_the_middle_of_an_unload_gets_nothing_twice() -> TestResult<()> {
            let (_server, world, _player, _peer) = java_player_with_peer()?;
            let (pos, at) = far(&world, 0);
            let item = dropped(&world, at);
            let cow = from_type(&EntityType::COW, AT_HOME, &world, Uuid::new_v4());
            let living = cow.get_living_entity().ok_or("not living")?;
            let mut taken = None;
            in_the_middle_of_the_unload(&world, pos, || {
                taken = living.pick_up_from(&item, 7, |ground| ground.split(7));
            })
            .await;
            assert!(taken.is_none());
            assert_eq!(floor_after_reload(&world, pos).await, 7);
            Ok(())
        }

        #[tokio::test]
        async fn an_orb_in_the_middle_of_an_unload_gives_nothing_twice() -> TestResult<()> {
            let (_server, world, player, _peer) = java_player_with_peer()?;
            let (pos, at) = far(&world, 0);
            let orb = Arc::new(ExperienceOrbEntity::new(
                Entity::new(world.clone(), at, &EntityType::EXPERIENCE_ORB),
                3,
            ));
            world.spawn_entity_non_save(orb.clone());
            *player.experience_pick_up_delay.lock().unwrap() = 0;
            in_the_middle_of_the_unload(&world, pos, || orb.on_player_collision(&player)).await;
            assert_eq!(player.experience_points.load(Ordering::Relaxed), 0);
            Ok(())
        }

        const AT_HOME: Vector3<f64> = Vector3::new(8.5, 65.0, 8.5);
    }

    const PORTAL: BlockPos = BlockPos::new(0, 63, 0);

    /// The player steps into the End's exit portal on two ticks.
    fn enter_exit_portal(server: &Server, player: &Arc<Player>) {
        enter_portal_in_the_end(server, player, &Block::END_PORTAL);
    }

    fn enter_portal_in_the_end(server: &Server, player: &Arc<Player>, portal: &Block) {
        let end = player.world();
        end.level
            .loaded_chunks
            .insert(Vector2::new(0, 0), ChunkData::empty_sync(0, 0));
        end.set_block_state(&PORTAL, portal.default_state.id, BlockFlags::empty());
        let overworld = server.get_world_from_dimension(&Dimension::OVERWORLD);
        // Keep the spawn search inside the preloaded test chunk.
        overworld.set_game_rule(&GameRule::RespawnRadius, GameRuleValue::Int(0));
        let spawn = overworld.get_spawn_location().0.chunk_position();
        overworld
            .level
            .loaded_chunks
            .insert(spawn, ChunkData::empty_sync(spawn.x, spawn.y));
        for _ in 0..2 {
            player.get_entity().try_use_portal(
                player.as_ref(),
                overworld.clone(),
                PORTAL,
                if portal == &Block::END_PORTAL {
                    crate::world::portal::PortalType::End
                } else {
                    crate::world::portal::PortalType::Nether
                },
            );
        }
    }

    #[tokio::test]
    async fn end_portal_return_uses_a_safe_bed_exit_and_faces_the_bed() -> TestResult<()> {
        let (server, end, player, _peer) = java_player_in(&Dimension::THE_END)?;
        let world = server.find_respawn_dimension();
        let bed = BlockPos::new(8, 64, 8);
        world
            .level
            .loaded_chunks
            .insert(bed.chunk_position(), ChunkData::empty_sync(0, 0));
        world.set_block_state(
            &bed.down(),
            Block::STONE.default_state.id,
            BlockFlags::empty(),
        );
        world.set_block_state(
            &bed.add(1, -1, 0),
            Block::STONE.default_state.id,
            BlockFlags::empty(),
        );
        world.set_block_state(&bed, Block::RED_BED.default_state.id, BlockFlags::empty());
        player.set_respawn_point(&world, bed, 0.0, 0.0, false);
        let exit = crate::world::portal::PortalType::end_destination(&end, world, player.as_ref())
            .await
            .ok_or("missing return destination")?;
        assert_eq!(exit.position, Vector3::new(9.5, 64.0, 8.5));
        assert_eq!(exit.yaw, Some(90.0));
        assert!(!exit.missing_respawn_block);
        Ok(())
    }

    #[tokio::test]
    async fn end_portal_return_preserves_anchor_charge_until_death() -> TestResult<()> {
        use pumpkin_data::block_properties::RespawnAnchorLikeProperties as Anchor;
        let (_server, world, player, _peer) = java_player_in(&Dimension::THE_NETHER)?;
        let anchor = BlockPos::new(8, 64, 8);
        world
            .level
            .loaded_chunks
            .insert(anchor.chunk_position(), ChunkData::empty_sync(0, 0));
        world.set_block_state(
            &anchor.add(0, -1, -1),
            Block::STONE.default_state.id,
            BlockFlags::empty(),
        );
        world.set_block_state(
            &anchor,
            Anchor { charges: 1 }.to_state_id(&Block::RESPAWN_ANCHOR),
            BlockFlags::empty(),
        );
        player.set_respawn_point(&world, anchor, 45.0, 0.0, false);
        for consume in [false, true] {
            let exit = player
                .calculate_respawn_point(consume)
                .await
                .ok_or("missing anchor exit")?;
            assert_eq!(exit.position, Vector3::new(8.5, 64.0, 7.5));
            assert_eq!(exit.yaw, 0.0);
            let state = Anchor::from_state_id(world.get_block_state_id(&anchor));
            assert_eq!(state.charges, u8::from(!consume));
        }
        Ok(())
    }

    #[tokio::test]
    async fn end_gateway_vehicle_uses_first_player_passenger_cooldown() -> TestResult<()> {
        use pumpkin_data::entity::EntityType;
        let (_server, world, player, _peer) = java_player_in(&Dimension::THE_END)?;
        let vehicle = crate::entity::r#type::from_type(
            &EntityType::MINECART,
            PORTAL.to_f64(),
            &world,
            Uuid::new_v4(),
        );
        let entity = vehicle.get_entity();
        entity.add_passenger_silently(vehicle.clone(), player.clone());
        assert!(player.get_entity().has_vehicle());
        entity.portal_cooldown.store(1, Ordering::Relaxed);
        assert!(entity.try_use_portal(
            vehicle.as_ref(),
            world.clone(),
            PORTAL,
            crate::world::portal::PortalType::EndGateway
        ));
        assert_eq!(entity.portal_cooldown.load(Ordering::Relaxed), 10);
        Ok(())
    }

    fn perform_respawn(player: &Arc<Player>) -> TestResult<()> {
        let ClientPlatform::Java(java) = player.client.as_ref() else {
            return Err("not a Java client".into());
        };
        java.handle_client_status(
            player,
            &SClientCommand {
                action_id: VarInt(SClientCommand::PERFORM_RESPAWN),
            },
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_first_end_exit_rolls_the_credits_out_of_the_level_until_they_end() -> TestResult<()>
    {
        let (server, end, player, peer) = java_player_in(&Dimension::THE_END)?;
        let overworld = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let mut decoder = TCPNetworkDecoder::new(tokio::io::BufReader::new(peer));
        let portal_events = Arc::new(AtomicUsize::new(0));
        listen(&server, {
            let portal_events = portal_events.clone();
            move |event: &mut EntityPortalEvent| {
                assert_eq!(event.portal_pos, PORTAL);
                portal_events.fetch_add(1, Ordering::Relaxed);
            }
        });
        let win_game = |packets: &[(i32, Vec<u8>)]| {
            packets
                .iter()
                .filter(|(id, payload)| {
                    *id == CGameEvent::to_id(CURRENT_MC_VERSION)
                        && payload.first() == Some(&(GameEvent::WinGame as u8))
                })
                .count()
        };
        let respawns = |packets: &[(i32, Vec<u8>)]| {
            packets
                .iter()
                .filter(|(id, _)| *id == CRespawn::to_id(CURRENT_MC_VERSION))
                .count()
        };

        // Stepping into the portal fires the event and rolls the credits, once.
        player
            .get_entity()
            .velocity
            .store(Vector3::new(0.5, -1.0, 0.0));
        enter_exit_portal(&server, &player);
        assert_eq!(portal_events.load(Ordering::Relaxed), 1);
        assert!(player.won_game.load(Ordering::Relaxed));
        assert!(player.seen_credits.load(Ordering::Relaxed));
        assert!(player.get_entity().portal_manager.lock().unwrap().is_none());
        // Out of the level, but still online.
        assert!(!in_list(&end.players.load(), &player));
        assert!(in_list(&end.players_in_credits.load(), &player));
        assert!(server.get_player_by_uuid(player.gameprofile.id).is_some());
        assert!(in_list(&server.get_all_players(), &player));
        server.broadcast_server_links(&[]);
        let packets = received_packets(&player, &mut decoder).await?;
        assert!(packets.iter().any(|(id, _)| *id
            == pumpkin_protocol::java::client::play::CPlayServerLinks::to_id(CURRENT_MC_VERSION)));
        assert_eq!(win_game(&packets), 1);
        assert_eq!(respawns(&packets), 0);

        // The client closes the credits.
        perform_respawn(&player)?;
        let mut packets =
            packets_through(&mut decoder, CRespawn::to_id(CURRENT_MC_VERSION)).await?;
        assert!(Arc::ptr_eq(&player.world(), &overworld));
        assert_eq!(player.get_entity().velocity.load(), Vector3::default());
        assert!(end.players_in_credits.load().is_empty());
        assert!(!player.won_game.load(Ordering::Relaxed));
        packets.extend(received_packets(&player, &mut decoder).await?);
        assert_eq!(win_game(&packets), 0);
        assert_eq!(respawns(&packets), 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_nether_portal_in_the_end_rolls_no_credits() -> TestResult<()> {
        let (server, _end, player, _peer) = java_player_in(&Dimension::THE_END)?;

        enter_portal_in_the_end(&server, &player, &Block::NETHER_PORTAL);
        assert!(!player.won_game.load(Ordering::Relaxed));
        assert!(!player.seen_credits.load(Ordering::Relaxed));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_credits_packet_exits_the_end_without_waiting_for_respawn() -> TestResult<()>
    {
        let (server, end, player, _peer) = java_player_in(&Dimension::THE_END)?;
        listen(&server, |event: &mut PacketSentEvent| {
            if event.packet_id == CGameEvent::to_id(CURRENT_MC_VERSION) {
                event.cancelled = true;
            }
        });

        enter_exit_portal(&server, &player);
        let overworld = server.get_world_from_dimension(&Dimension::OVERWORLD);
        wait_for(|| in_list(&overworld.players.load(), &player)).await?;
        assert!(!player.seen_credits.load(Ordering::Relaxed));
        assert!(!player.won_game.load(Ordering::Relaxed));
        assert!(end.players_in_credits.load().is_empty());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_entity_portal_event_rolls_no_credits() -> TestResult<()> {
        let (server, end, player, _peer) = java_player_in(&Dimension::THE_END)?;
        listen(&server, |event: &mut EntityPortalEvent| {
            event.cancelled = true;
        });

        enter_exit_portal(&server, &player);
        assert!(!player.won_game.load(Ordering::Relaxed));
        assert!(!player.seen_credits.load(Ordering::Relaxed));
        assert!(in_list(&end.players.load(), &player));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_player_kept_in_the_end_after_the_credits_is_back_in_the_level() -> TestResult<()> {
        let (server, end, player, _peer) = java_player_in(&Dimension::THE_END)?;
        listen(&server, |event: &mut PlayerChangeWorldEvent| {
            event.cancelled = true;
        });

        enter_exit_portal(&server, &player);
        assert!(in_list(&end.players_in_credits.load(), &player));
        perform_respawn(&player)?;
        wait_for(|| in_list(&end.players.load(), &player)).await?;
        assert!(Arc::ptr_eq(&player.world(), &end));
        assert!(end.players_in_credits.load().is_empty());
        assert!(!player.won_game.load(Ordering::Relaxed));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_player_leaving_during_the_credits_leaves_the_game() -> TestResult<()> {
        let (server, end, player, _peer) = java_player_in(&Dimension::THE_END)?;
        let left = Arc::new(AtomicUsize::new(0));
        listen(&server, {
            let left = left.clone();
            move |_: &mut PlayerLeaveEvent| {
                left.fetch_add(1, Ordering::Relaxed);
            }
        });

        enter_exit_portal(&server, &player);
        assert!(end.remove_player(&player, true).await.is_some());
        assert_eq!(left.load(Ordering::Relaxed), 1);
        assert!(end.players_in_credits.load().is_empty());
        assert!(server.get_player_by_uuid(player.gameprofile.id).is_none());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn chat_and_tab_list_span_dimensions() -> TestResult<()> {
        let (server, end, sender, _peer) = java_player_in(&Dimension::THE_END)?;
        let overworld = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (viewer, peer) = join_test_player(&server, &overworld, "OverworldViewer")?;
        let mut decoder = TCPNetworkDecoder::new(tokio::io::BufReader::new(peer));
        let java = sender.client.java().ok_or("a Java client")?;
        let message = "across dimensions";
        java.handle_chat_message(
            &server,
            &sender,
            SChatMessage {
                message,
                timestamp: 0,
                salt: 0,
                signature: None,
                message_count: VarInt(0),
                acknowledged: &[],
                checksum: 0,
            },
        )
        .await;
        sender.set_tab_list_latency(42);

        let chat_id = CDisguisedChatMessage::to_id(CURRENT_MC_VERSION);
        let update_id = CPlayerInfoUpdate::to_id(CURRENT_MC_VERSION);
        let packets = received_packets(&viewer, &mut decoder).await?;
        assert_eq!(
            packets
                .iter()
                .filter(|(id, payload)| {
                    *id == chat_id
                        && payload
                            .windows(message.len())
                            .any(|bytes| bytes == message.as_bytes())
                })
                .count(),
            1
        );
        let mut updates = packets.iter().filter(|(id, _)| *id == update_id);
        let (_, payload) = updates
            .next()
            .ok_or("cross-dimension tab update was missing")?;
        let mut payload = payload.as_slice();
        assert_eq!(payload.get_u8()?, PlayerInfoFlags::UPDATE_LATENCY.bits());
        assert_eq!(payload.get_var_int()?.0, 1);
        assert_eq!(payload.get_uuid()?, sender.gameprofile.id);
        assert_eq!(payload.get_var_int()?.0, 42);
        assert!(updates.next().is_none());

        // Removing the entity for a transfer leaves the online player's tab entry intact.
        let remove_id = CRemovePlayerInfo::to_id(CURRENT_MC_VERSION);
        end.remove_player(&sender, false)
            .await
            .ok_or("sender left the End early")?;
        sender.get_entity().set_world(overworld.clone());
        overworld.add_player(&sender)?;
        overworld.add_arriving_player(&sender);
        assert!(
            received_packets(&viewer, &mut decoder)
                .await?
                .iter()
                .all(|(id, _)| *id != update_id && *id != remove_id)
        );

        overworld
            .remove_player(&sender, true)
            .await
            .ok_or("sender left early")?;
        let packets = received_packets(&viewer, &mut decoder).await?;
        let (_, payload) = packets
            .iter()
            .find(|(id, _)| *id == remove_id)
            .ok_or("disconnect did not remove the tab entry")?;
        let mut payload = payload.as_slice();
        assert_eq!(payload.get_var_int()?.0, 1);
        assert_eq!(payload.get_uuid()?, sender.gameprofile.id);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn signed_chat_packs_the_senders_history_for_a_cross_dimension_recipient()
    -> TestResult<()> {
        const CACHED: [u8; 256] = [1; 256];
        const UNCACHED: [u8; 256] = [2; 256];
        const SIGNATURE: [u8; 256] = [3; 256];
        const MESSAGE: &str = "signed chat across dimensions";

        let (server, _end, sender, _peer) = java_player_in(&Dimension::THE_END)?;
        let overworld = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (viewer, peer) = join_test_player(&server, &overworld, "OverworldViewer")?;
        viewer
            .signature_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cache_signatures(&[Box::from(CACHED)]);
        let mut decoder = TCPNetworkDecoder::new(tokio::io::BufReader::new(peer));
        server.initialize_scoreboard(&viewer);
        overworld
            .remove_player(&viewer, false)
            .await
            .ok_or("viewer was not in the overworld")?;

        let sender_id = sender.gameprofile.id;
        let session_id = Uuid::new_v4();
        server.broadcast_player_info(&CPlayerInfoUpdate::new(
            PlayerInfoFlags::INITIALIZE_CHAT.bits(),
            &[pumpkin_protocol::java::client::play::Player {
                uuid: sender_id,
                actions: &[PlayerAction::InitializeChat(Some(InitChat {
                    session_id,
                    expires_at: i64::MAX,
                    public_key: Box::from([4; 1]),
                    signature: Box::from([5; 1]),
                }))],
            }],
        ));

        let message = PlayerChatMessage::new(
            SignedMessageLink::new(0, sender_id, session_id),
            Some(Box::from(SIGNATURE)),
            SignedMessageBody::new(
                MESSAGE.into(),
                0,
                0,
                vec![Box::from(CACHED), Box::from(UNCACHED)],
            ),
            None,
            FilterMask::PassThrough,
        );
        // A deadlock on the synchronous delivery path must time out the test.
        let (sent, delivered) = tokio::sync::oneshot::channel();
        let delivery_server = Arc::clone(&server);
        let _delivery_thread = std::thread::spawn(move || {
            delivery_server.broadcast_chat_message(
                &message,
                Player::is_text_filtering_enabled,
                Some(&sender),
                (pumpkin_data::world::RAW + 1).into(),
                &TextComponent::empty(),
                None,
            );
            let _ = sent.send(());
        });
        tokio::time::timeout(Duration::from_secs(10), delivered).await??;

        let packet_id = CPlayerChatMessage::to_id(CURRENT_MC_VERSION);
        let packets = received_packets(&viewer, &mut decoder).await?;
        let mut chat_packets = packets.iter().filter(|(id, _)| {
            *id == packet_id || *id == CPlayerInfoUpdate::to_id(CURRENT_MC_VERSION)
        });
        let (id, session) = chat_packets
            .next()
            .ok_or("chat session announcement was missing")?;
        assert_eq!(*id, CPlayerInfoUpdate::to_id(CURRENT_MC_VERSION));
        let mut session = session.as_slice();
        assert_eq!(session.get_u8()?, PlayerInfoFlags::INITIALIZE_CHAT.bits());
        assert_eq!(session.get_var_int()?.0, 1);
        assert_eq!(session.get_uuid()?, sender_id);
        assert!(session.get_bool()?);
        assert_eq!(session.get_uuid()?, session_id);
        let (id, data) = chat_packets
            .next()
            .ok_or("cross-dimension signed chat was missing")?;
        assert_eq!(*id, packet_id);
        let mut data = data.as_slice();
        assert_eq!(data.get_var_int()?.0, 0);
        assert_eq!(data.get_uuid()?, sender_id);
        assert_eq!(data.get_var_int()?.0, 0);
        assert!(data.get_bool()?);
        assert_eq!(data.read_slice_borrowed(SIGNATURE.len())?, SIGNATURE);
        assert_eq!(data.get_str()?.as_ref(), MESSAGE);
        let _timestamp = data.get_i64_be()?;
        let _salt = data.get_i64_be()?;
        assert_eq!(data.get_var_int()?.0, 2);
        assert_eq!(data.get_var_int()?.0, 1);
        assert_eq!(data.get_var_int()?.0, 0);
        assert_eq!(data.read_slice_borrowed(UNCACHED.len())?, UNCACHED);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_chat_uses_consecutive_recipient_packet_indices() -> TestResult<()> {
        const SENDERS: usize = 4;
        const MESSAGES_PER_SENDER: i32 = 8;
        let (_server, _world, viewer, peer) = java_player_with_peer()?;
        let mut decoder = TCPNetworkDecoder::new(tokio::io::BufReader::new(peer));
        let barrier = Arc::new(std::sync::Barrier::new(SENDERS));
        let mut deliveries = Vec::new();
        for _ in 0..SENDERS {
            let barrier = barrier.clone();
            let viewer = viewer.clone();
            let (done, delivery) = tokio::sync::oneshot::channel();
            deliveries.push(delivery);
            std::thread::spawn(move || {
                let sender = Uuid::new_v4();
                barrier.wait();
                for _ in 0..MESSAGES_PER_SENDER {
                    let message = OutgoingChatMessage::create(PlayerChatMessage::unsigned(
                        sender,
                        "concurrent chat".into(),
                    ));
                    message.send_to_player(
                        &viewer,
                        false,
                        (pumpkin_data::world::RAW + 1).into(),
                        &TextComponent::empty(),
                        None,
                    );
                }
                let _ = done.send(());
            });
        }
        for delivery in deliveries {
            tokio::time::timeout(Duration::from_secs(10), delivery).await??;
        }
        let chat_id = CPlayerChatMessage::to_id(CURRENT_MC_VERSION);
        let indices = received_packets(&viewer, &mut decoder)
            .await?
            .into_iter()
            .filter(|(id, _)| *id == chat_id)
            .map(|(_, data)| Ok(data.as_slice().get_var_int()?.0))
            .collect::<TestResult<Vec<_>>>()?;
        assert_eq!(
            indices,
            (0..SENDERS as i32 * MESSAGES_PER_SENDER).collect::<Vec<_>>()
        );
        Ok(())
    }

    fn confirm(player: &Player, teleport_id: i32, position: Vector3<f64>) -> TestResult<()> {
        let ClientPlatform::Java(java) = player.client.as_ref() else {
            return Err("not a Java client".into());
        };
        java.handle_confirm_teleport(
            player,
            &SConfirmTeleport {
                teleport_id: VarInt(teleport_id),
                position,
                yaw: 0.0,
                pitch: 0.0,
            },
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn confirmation_applies_the_clients_relative_view() -> TestResult<()> {
        let (_server, _world, player, _peer) = java_player_with_peer()?;
        let target = Vector3::new(5.5, 64.0, 0.5);
        let client = player.client.java().ok_or("not a Java client")?;
        let id = player.start_teleport(target);
        client.handle_confirm_teleport(
            &player,
            &SConfirmTeleport {
                teleport_id: VarInt(id),
                position: target,
                yaw: 270.0,
                pitch: 25.0,
            },
        );
        assert_eq!(player.rotation(), (-90.0, 25.0));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_teleport_moves_the_view_once_confirmed_without_a_client_move() -> TestResult<()> {
        let (_server, world, player) = java_player()?;
        player.get_entity().set_pos(Vector3::new(0.5, 100.0, 0.5));
        chunker::update_position(&player);
        assert_eq!(player.watched_section.load().center, Vector2::new(0, 0));

        // `/tp 1000 100 1000`: chunks there were never sent, so the client cannot move.
        let target = Vector3::new(1000.5, 100.0, 1000.5);
        player.teleport(target, None, None, world);
        assert_eq!(player.watched_section.load().center, Vector2::new(0, 0));

        confirm(
            &player,
            player.teleport_id_count.load(Ordering::Relaxed),
            target,
        )?;
        assert!(player.awaiting_teleport.lock().unwrap().is_none());
        assert_eq!(player.watched_section.load().center, Vector2::new(62, 62));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_teleport_overtaken_by_a_newer_one_leaves_the_client_at_the_newer_one()
    -> TestResult<()> {
        let (_server, _world, player, peer) = java_player_with_peer()?;
        let older = Vector3::new(10.5, 100.0, 10.5);
        let newer = Vector3::new(20.5, 100.0, 20.5);

        // The newer teleport starts and queues its packet before the older one's goes out.
        let older_id = player.start_teleport(older);
        let newer_id = player.start_teleport(newer);
        player.send_teleport_packet(&CPlayerPosition::new(
            newer_id.into(),
            newer,
            Vector3::new(0.0, 0.0, 0.0),
            0.0,
            0.0,
            Vec::new(),
        ));
        player.send_teleport_packet(&CPlayerPosition::new(
            older_id.into(),
            older,
            Vector3::new(0.0, 0.0, 0.0),
            0.0,
            0.0,
            Vec::new(),
        ));

        // The older position must not reach the client after the newer one.
        let teleports = received_teleports(&player, peer).await?;
        let &(last_id, last_position) = teleports.last().ok_or("no position packet")?;
        assert_eq!(last_position, newer);
        assert!(teleports.iter().all(|&(_, position)| position == newer));

        // Only the confirmation of the last packet the client got ends the teleport.
        confirm(&player, older_id, older)?;
        assert!(player.awaiting_teleport.lock().unwrap().is_some());
        confirm(&player, last_id, newer)?;
        assert!(player.awaiting_teleport.lock().unwrap().is_none());
        assert_eq!(player.get_entity().pos.load(), newer);
        Ok(())
    }
}
