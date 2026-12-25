use std::sync::Arc;

use crate::block::{
    BlockBehaviour, CanPlaceAtArgs, GetStateForNeighborUpdateArgs, OnLandedUponArgs, OnPlaceArgs,
    OnScheduledTickArgs, PathComputationType, RandomTickArgs,
};
use crate::world::World;
use pumpkin_data::block_properties::FarmlandLikeProperties;
use pumpkin_data::tag;
use pumpkin_data::tag::Taggable;
use pumpkin_data::{Block, BlockDirection, BlockState, BlockStateId};
use pumpkin_macros::pumpkin_block;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::tick::TickPriority;
use pumpkin_world::world::BlockAccessor;
use pumpkin_world::world::BlockFlags;
use rand::RngExt;

type FarmlandProperties = FarmlandLikeProperties;

#[pumpkin_block("minecraft:farmland")]
pub struct FarmlandBlock;

impl BlockBehaviour for FarmlandBlock {
    fn on_scheduled_tick(&self, args: OnScheduledTickArgs<'_>) {
        // TODO: push up entities
        if !can_place_at(args.world.as_ref(), args.position) {
            args.world.set_block_state(
                args.position,
                Block::DIRT.default_state.id,
                BlockFlags::NOTIFY_ALL,
            );
        }
    }

    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        if !can_place_at(args.world, args.position) {
            return Block::DIRT.default_state.id;
        }
        args.block.default_state.id
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        if args.direction == BlockDirection::Up && !can_place_at(args.world, args.position) {
            args.world
                .schedule_block_tick(args.block, *args.position, 1, TickPriority::Normal);
        }
        args.state_id
    }

    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        can_place_at(args.block_accessor, args.position)
    }

    fn on_landed_upon(&self, args: OnLandedUponArgs<'_>) {
        if args.entity.get_living_entity().is_some() {
            let entity = args.entity.get_entity();
            let pos = entity.get_supporting_block_pos().unwrap_or_else(|| {
                let entity_pos = entity.pos.load();
                BlockPos(Vector3::new(
                    entity_pos.x.floor() as i32,
                    (entity_pos.y - 0.2).floor() as i32,
                    entity_pos.z.floor() as i32,
                ))
            });
            if args.world.get_block(&pos) == &Block::FARMLAND
                && f64::from(rand::rng().random::<f32>()) < args.fall_distance - 0.5
            {
                let can_trample = args.entity.get_player().map_or_else(
                    || args.world.level_info.load().game_rules.mob_griefing,
                    |player| !args.world.is_in_spawn_protection(player, &pos),
                );
                let dim = entity.entity_dimension.load();
                if can_trample
                    && dim.width * dim.width * dim.height > 0.512
                    && crate::block::may_trample(args.world, args.entity, &pos)
                {
                    args.world.set_block_state(
                        &pos,
                        Block::DIRT.default_state.id,
                        BlockFlags::NOTIFY_ALL,
                    );
                }
            }
        }
        args.entity
            .cause_fall_damage(args.entity, args.fall_distance, 1.0);
    }

    fn random_tick(&self, args: RandomTickArgs<'_>) {
        let mut props = FarmlandProperties::from_state_id(args.state_id);
        if args.world.is_raining_at(&args.position.up())
            || is_water_nearby(args.world, args.position)
        {
            if props.moisture < 7 {
                let event =
                    crate::plugin::api::events::block::moisture_change::MoistureChangeEvent::new(
                        *args.position,
                        args.world.clone(),
                        7,
                    );
                let Some(event) = args
                    .world
                    .fire_block_event(args.position, args.block, event)
                else {
                    return;
                };
                props.moisture = event.new_moisture.clamp(0, 7) as u8;
                args.world.set_block_state(
                    args.position,
                    props.to_state_id(args.block),
                    BlockFlags::NOTIFY_LISTENERS,
                );
            }
        } else if props.moisture == 0 {
            if !args
                .world
                .get_block(&args.position.up())
                .has_tag(&tag::Block::MINECRAFT_MAINTAINS_FARMLAND)
            {
                //TODO push entities up
                args.world.set_block_state(
                    args.position,
                    Block::DIRT.default_state.id,
                    BlockFlags::NOTIFY_ALL,
                );
            }
        } else {
            let event =
                crate::plugin::api::events::block::moisture_change::MoistureChangeEvent::new(
                    *args.position,
                    args.world.clone(),
                    (props.moisture as i32 - 1).clamp(0, 7),
                );
            let Some(event) = args
                .world
                .fire_block_event(args.position, args.block, event)
            else {
                return;
            };
            props.moisture = event.new_moisture.clamp(0, 7) as u8;
            args.world.set_block_state(
                args.position,
                props.to_state_id(args.block),
                BlockFlags::NOTIFY_LISTENERS,
            );
        }
    }

    fn is_pathfindable(&self, _state: &BlockState, _computation_type: PathComputationType) -> bool {
        false
    }
}

fn can_place_at(world: &dyn BlockAccessor, block_pos: &BlockPos) -> bool {
    let above_pos = block_pos.up();
    let state = world.get_block_state(&above_pos);
    !state.is_solid()
        || world
            .get_block(&above_pos)
            .has_tag(&tag::Block::MINECRAFT_MAINTAINS_FARMLAND)
}

fn is_water_nearby(world: &Arc<World>, block_pos: &BlockPos) -> bool {
    for dx in -4..=4 {
        for dy in 0..=1 {
            for dz in -4..=4 {
                let check_pos = block_pos.offset(Vector3 {
                    x: dx,
                    y: dy,
                    z: dz,
                });
                if world
                    .get_fluid(&check_pos)
                    .has_tag(&tag::Fluid::MINECRAFT_WATER)
                {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        entity::{EntityBase, ai::test_support, r#type::from_type},
        plugin::{
            BoxFuture, EventPriority, EventRwHandler,
            api::events::{
                entity::entity_interact::EntityInteractEvent,
                player::player_interact_event::{InteractAction, PlayerInteractEvent},
            },
        },
        server::Server,
    };
    use pumpkin_data::{dimension::Dimension, entity::EntityType};
    use pumpkin_util::math::vector2::Vector2;
    use pumpkin_world::chunk::ChunkData;
    use std::sync::Mutex;

    struct Trample {
        cancel: bool,
        seen: Mutex<Vec<i32>>,
    }

    impl EventRwHandler<EntityInteractEvent> for Trample {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            event: &'a mut EntityInteractEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.seen
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(event.entity_id);
                assert_eq!(event.world.world_key(), "minecraft:overworld");
                event.cancelled = self.cancel;
            })
        }
    }

    impl EventRwHandler<PlayerInteractEvent> for Trample {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            event: &'a mut PlayerInteractEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                assert!(event.action == InteractAction::Physical);
                assert!(!event.action.is_left_click() && !event.action.is_right_click());
                assert!(event.clicked_face.is_none());
                assert!(event.clicked_pos.is_some());
                self.seen
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(event.player.get_entity().entity_id);
                event.cancelled = self.cancel;
            })
        }
    }

    /// Farmland by landing, then a turtle egg with a roll that always succeeds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_player_tramples_unless_cancelled() -> Result<(), Box<dyn std::error::Error>> {
        use crate::block::blocks::turtle_egg::TurtleEggBlock;

        for cancel in [true, false] {
            let folder = tempfile::tempdir()?;
            let server = test_support::server(&folder).await?;
            let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
            world
                .level
                .loaded_chunks
                .insert(Vector2::new(0, 0), ChunkData::empty_sync(0, 0));
            let handler = Arc::new(Trample {
                cancel,
                seen: Mutex::default(),
            });
            server
                .plugin_manager
                .register_blocking::<PlayerInteractEvent, _>(
                    Arc::clone(&handler),
                    EventPriority::Normal,
                    None,
                );
            let (player, _stream) =
                test_support::java_sound_recipient(&server, &world, "Trampler")?;
            player
                .permission_lvl
                .store(pumpkin_util::permission::PermissionLvl::Four);
            player
                .get_entity()
                .pos
                .store(Vector3::new(1.5, 64.9375, 1.5));
            let farmland = BlockPos::new(1, 64, 1);
            world.set_block_state(
                &farmland,
                Block::FARMLAND.default_state.id,
                BlockFlags::empty(),
            );
            let egg = BlockPos::new(3, 64, 3);
            world.set_block_state(
                &egg,
                Block::TURTLE_EGG.default_state.id,
                BlockFlags::empty(),
            );

            FarmlandBlock.on_landed_upon(OnLandedUponArgs {
                world: &world,
                block: &Block::FARMLAND,
                fall_distance: 10.0,
                entity: player.as_ref(),
            });
            let state = world.get_block_state_id(&egg);
            TurtleEggBlock::destroy_egg(
                &world,
                &egg,
                state,
                &Block::TURTLE_EGG,
                player.as_ref(),
                1,
            );

            let dirt = world.get_block(&farmland) == &Block::DIRT;
            let egg_gone = world.get_block(&egg) != &Block::TURTLE_EGG;
            assert_eq!((dirt, egg_gone), (!cancel, !cancel), "cancel={cancel}");
            let id = player.get_entity().entity_id;
            assert_eq!(
                *handler
                    .seen
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                vec![id, id]
            );
            server.shutdown().await;
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_mob_tramples_farmland_unless_cancelled() -> Result<(), Box<dyn std::error::Error>> {
        for (cancel, left) in [(true, &Block::FARMLAND), (false, &Block::DIRT)] {
            let folder = tempfile::tempdir()?;
            let server = test_support::server(&folder).await?;
            let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
            world
                .level
                .loaded_chunks
                .insert(Vector2::new(0, 0), ChunkData::empty_sync(0, 0));
            let handler = Arc::new(Trample {
                cancel,
                seen: Mutex::default(),
            });
            server
                .plugin_manager
                .register_blocking::<EntityInteractEvent, _>(
                    Arc::clone(&handler),
                    EventPriority::Normal,
                    None,
                );
            let pos = BlockPos::new(1, 64, 1);
            world.set_block_state(&pos, Block::FARMLAND.default_state.id, BlockFlags::empty());
            let cow = from_type(
                &EntityType::COW,
                Vector3::new(1.5, 64.9375, 1.5),
                &world,
                uuid::Uuid::new_v4(),
            );
            let health = |entity: &dyn crate::entity::EntityBase| {
                entity
                    .get_living_entity()
                    .map_or(0.0, |living| living.health.load())
            };
            let before = health(cow.as_ref());

            FarmlandBlock.on_landed_upon(OnLandedUponArgs {
                world: &world,
                block: &Block::FARMLAND,
                fall_distance: 10.0,
                entity: cow.as_ref(),
            });

            assert_eq!(world.get_block(&pos), left, "cancel={cancel}");
            assert!(
                health(cow.as_ref()) < before,
                "cancel={cancel}: no fall damage"
            );
            assert_eq!(
                *handler
                    .seen
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                vec![cow.get_entity().entity_id]
            );
            server.shutdown().await;
        }
        Ok(())
    }
}
