use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use pumpkin_data::{
    Block, BlockDirection,
    block_properties::{DispenserLikeProperties, Facing},
    damage::DamageType,
    entity::EntityType,
    item::Item,
    item_stack::ItemStack,
    painting_variant::PaintingVariant,
};
use pumpkin_gametest::{GameTestContext, GameTestError, GameTestResult};
use pumpkin_util::{
    GameMode, Hand,
    math::{position::BlockPos, vector3::Vector3},
};
use uuid::Uuid;

use super::TestEventHandlers;

use crate::{
    entity::{
        Entity, EntityBase,
        decoration::{item_frame::ItemFrameEntity, painting::PaintingEntity},
        r#type::from_type,
    },
    plugin::{
        BoxFuture, EventRwHandler,
        api::events::{
            block::{block_dispense::BlockDispenseEvent, block_from_to::BlockFromToEvent},
            entity::entity_damage_by_entity::EntityDamageByEntityEvent,
            hanging::{
                hanging_break::HangingBreakEvent,
                hanging_break_by_entity::HangingBreakByEntityEvent,
                hanging_place::HangingPlaceEvent,
            },
        },
    },
    server::{Server, server_test_manager::server_world},
    world::World,
};

struct FlowInto {
    target: BlockPos,
    sources: Mutex<Vec<BlockPos>>,
}

impl EventRwHandler<BlockFromToEvent> for FlowInto {
    fn handle<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        event: &'a mut BlockFromToEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.to_pos == self.target {
                self.sources
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(event.from_pos);
                event.cancelled = true;
            }
        })
    }
}

/// Water between two sources: the event names a neighbor as the origin, and cancelling keeps
/// the block dry.
pub(super) async fn test_fluid_flow_reports_its_source(
    test: GameTestContext,
) -> GameTestResult<()> {
    test.set_dimensions(5, 4, 3).await?;
    test.build_floor(5, 3, &Block::STONE).await?;
    for x in 0..5 {
        for z in [0, 2] {
            test.set_block_default(&BlockPos::new(x, 1, z), &Block::STONE)
                .await?;
        }
    }
    for x in [0, 4] {
        test.set_block_default(&BlockPos::new(x, 1, 1), &Block::STONE)
            .await?;
    }

    let gap = BlockPos::new(2, 1, 1);
    let world = server_world(&test)?;
    let Some(server) = world.server.upgrade() else {
        return Ok(());
    };
    let target = test.absolute_pos(&gap);
    let hooks = Arc::new(FlowInto {
        target,
        sources: Mutex::new(Vec::new()),
    });
    // The server owns the plugin manager, so the guard can borrow it for the whole run.
    let server: &'static Arc<Server> = Box::leak(Box::new(server));
    let handlers = TestEventHandlers::new(&server.plugin_manager, -1);
    handlers.register::<BlockFromToEvent>(hooks.clone());

    let west = BlockPos::new(1, 1, 1);
    let east = BlockPos::new(3, 1, 1);
    test.set_block_default(&west, &Block::WATER).await?;
    test.set_block_default(&east, &Block::WATER).await?;
    let neighbors = [test.absolute_pos(&west), test.absolute_pos(&east)];

    test.succeed_on_tick_when(30, move |test| {
        // The handlers live as long as this check does.
        let _registered = &handlers;
        let sources = hooks
            .sources
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        async move {
            test.assert_true(!sources.is_empty(), "No flow event for the gap")?;
            test.assert_true(
                sources.iter().all(|source| neighbors.contains(source)),
                format!("Flow origins {sources:?}, expected one of {neighbors:?}"),
            )?;
            test.assert_block_present(&BlockPos::new(2, 1, 1), &Block::AIR)
                .await
        }
    })?;
    Ok(())
}

struct BreakGate {
    frame_id: AtomicUsize,
    calls: AtomicUsize,
    cancel: AtomicBool,
}

impl EventRwHandler<HangingBreakEvent> for BreakGate {
    fn handle<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        event: &'a mut HangingBreakEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity.get_entity().entity_id as usize == self.frame_id.load(Ordering::Relaxed)
            {
                self.calls.fetch_add(1, Ordering::Relaxed);
                event.cancelled = self.cancel.load(Ordering::Relaxed);
            }
        })
    }
}

/// An empty item frame stays when a plugin cancels its break, and breaks when it does not.
pub(super) async fn test_hanging_break_can_be_cancelled(
    test: GameTestContext,
) -> GameTestResult<()> {
    test.set_dimensions(5, 4, 5).await?;
    test.build_floor(5, 5, &Block::STONE).await?;
    let world = server_world(&test)?;
    let Some(server) = world.server.upgrade() else {
        return Ok(());
    };

    let position = test.absolute_vec(Vector3::new(2.5, 1.5, 2.5));
    let entity = Entity::new(world.clone(), position, &EntityType::ITEM_FRAME);
    let frame: Arc<dyn EntityBase> = Arc::new(ItemFrameEntity::new(entity));
    world.spawn_entity(frame.clone());
    assert_break_can_be_cancelled(&test, &server, &frame)?;

    test.succeed();
    Ok(())
}

/// The painting breaks through its own damage path.
pub(super) async fn test_painting_break_can_be_cancelled(
    test: GameTestContext,
) -> GameTestResult<()> {
    test.set_dimensions(5, 4, 5).await?;
    test.build_floor(5, 5, &Block::STONE).await?;
    let world = server_world(&test)?;
    let Some(server) = world.server.upgrade() else {
        return Ok(());
    };
    let variant = PaintingVariant::from_name("minecraft:kebab")
        .ok_or_else(|| GameTestError::World("Missing painting variant".to_string()))?;

    let position = test.absolute_vec(Vector3::new(2.5, 1.5, 2.5));
    let entity = Entity::new(world.clone(), position, &EntityType::PAINTING);
    let painting: Arc<dyn EntityBase> = Arc::new(PaintingEntity::new_with_variant(entity, variant));
    world.spawn_entity(painting.clone());
    assert_break_can_be_cancelled(&test, &server, &painting)?;

    test.succeed();
    Ok(())
}

fn assert_break_can_be_cancelled(
    test: &GameTestContext,
    server: &Arc<Server>,
    frame: &Arc<dyn EntityBase>,
) -> GameTestResult<()> {
    let hooks = Arc::new(BreakGate {
        frame_id: AtomicUsize::new(frame.get_entity().entity_id as usize),
        calls: AtomicUsize::new(0),
        cancel: AtomicBool::new(true),
    });
    let handlers = TestEventHandlers::new(&server.plugin_manager, frame.get_entity().entity_id);
    handlers.register::<HangingBreakEvent>(hooks.clone());

    frame.damage(frame.as_ref(), 1.0, DamageType::GENERIC);
    test.assert_true(
        hooks.calls.load(Ordering::Relaxed) == 1 && !frame.get_entity().is_removed(),
        "A cancelled break must keep the entity",
    )?;

    hooks.cancel.store(false, Ordering::Relaxed);
    frame.damage(frame.as_ref(), 1.0, DamageType::GENERIC);
    test.assert_true(
        hooks.calls.load(Ordering::Relaxed) == 2 && frame.get_entity().is_removed(),
        "An allowed break must remove the entity",
    )?;
    Ok(())
}

/// Lava falling on water asks before the stone replaces it.
pub(super) async fn test_lava_onto_water_can_be_cancelled(
    test: GameTestContext,
) -> GameTestResult<()> {
    test.set_dimensions(3, 5, 3).await?;
    test.build_floor(3, 3, &Block::STONE).await?;
    let water = BlockPos::new(1, 1, 1);
    for side in [
        BlockPos::new(0, 1, 1),
        BlockPos::new(2, 1, 1),
        BlockPos::new(1, 1, 0),
        BlockPos::new(1, 1, 2),
    ] {
        test.set_block_default(&side, &Block::STONE).await?;
    }
    test.set_block_default(&water, &Block::WATER).await?;

    let world = server_world(&test)?;
    let Some(server) = world.server.upgrade() else {
        return Ok(());
    };
    let hooks = Arc::new(FlowInto {
        target: test.absolute_pos(&water),
        sources: Mutex::new(Vec::new()),
    });
    let server: &'static Arc<Server> = Box::leak(Box::new(server));
    let handlers = TestEventHandlers::new(&server.plugin_manager, -2);
    handlers.register::<BlockFromToEvent>(hooks.clone());

    let lava = BlockPos::new(1, 2, 1);
    test.set_block_default(&lava, &Block::LAVA).await?;
    let above = test.absolute_pos(&lava);

    test.succeed_on_tick_when(70, move |test| {
        let _registered = &handlers;
        let sources = hooks
            .sources
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        async move {
            test.assert_true(
                sources.contains(&above),
                format!("No flow event from the lava above: {sources:?}"),
            )?;
            test.assert_block_present(&BlockPos::new(1, 1, 1), &Block::WATER)
                .await
        }
    })?;
    Ok(())
}

struct ByPlayer {
    frame_id: i32,
    remover_id: AtomicUsize,
}

impl EventRwHandler<HangingBreakByEntityEvent> for ByPlayer {
    fn handle<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        event: &'a mut HangingBreakByEntityEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity.get_entity().entity_id == self.frame_id {
                self.remover_id.store(
                    event.remover.get_entity().entity_id as usize,
                    Ordering::Relaxed,
                );
                event.cancelled = true;
            }
        })
    }
}

fn spawn_frame(
    test: &GameTestContext,
    relative: Vector3<f64>,
) -> GameTestResult<Arc<ItemFrameEntity>> {
    let world = server_world(test)?;
    let entity = Entity::new(
        world.clone(),
        test.absolute_vec(relative),
        &EntityType::ITEM_FRAME,
    );
    let frame = Arc::new(ItemFrameEntity::new(entity));
    frame.set_facing(BlockDirection::North);
    world.spawn_entity(frame.clone());
    Ok(frame)
}

/// A player breaking a frame is named as the remover, and cancelling keeps the frame.
pub(super) async fn test_hanging_break_names_the_player(
    test: GameTestContext,
) -> GameTestResult<()> {
    test.set_dimensions(5, 4, 5).await?;
    test.build_floor(5, 5, &Block::STONE).await?;
    let world = server_world(&test)?;
    let Some(server) = world.server.upgrade() else {
        return Ok(());
    };
    let simulated = test
        .spawn_simulated_player("Breaker", Vector3::new(2.5, 1.0, 1.0), GameMode::Survival)
        .await?;
    let player = world
        .get_player_by_id(simulated.entity_id())
        .ok_or_else(|| GameTestError::World("Simulated player is missing".to_string()))?;
    let frame = spawn_frame(&test, Vector3::new(2.5, 2.0, 2.5))?;

    let hooks = Arc::new(ByPlayer {
        frame_id: frame.get_entity().entity_id,
        remover_id: AtomicUsize::new(0),
    });
    let handlers = TestEventHandlers::new(&server.plugin_manager, frame.get_entity().entity_id);
    handlers.register::<HangingBreakByEntityEvent>(hooks.clone());

    let target: Arc<dyn EntityBase> = frame.clone();
    player.attack(&target);
    let remover = hooks.remover_id.load(Ordering::Relaxed);
    test.assert_true(
        remover == player.entity_id() as usize && !frame.get_entity().is_removed(),
        format!("Remover {remover}, expected player {}", player.entity_id()),
    )?;
    test.succeed();
    Ok(())
}

struct KeepFramed {
    frame_id: i32,
    calls: AtomicUsize,
}

impl EventRwHandler<EntityDamageByEntityEvent> for KeepFramed {
    fn handle<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        event: &'a mut EntityDamageByEntityEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity_id == self.frame_id {
                self.calls.fetch_add(1, Ordering::Relaxed);
                event.cancelled = true;
            }
        })
    }
}

/// An arrow cannot knock the item out of a frame when a plugin cancels the damage.
pub(super) async fn test_arrow_leaves_protected_frame_item(
    test: GameTestContext,
) -> GameTestResult<()> {
    test.set_dimensions(5, 4, 5).await?;
    test.build_floor(5, 5, &Block::STONE).await?;
    let world = server_world(&test)?;
    let Some(server) = world.server.upgrade() else {
        return Ok(());
    };
    let frame = spawn_frame(&test, Vector3::new(2.5, 2.0, 3.5))?;
    frame.set_item(ItemStack::new(1, &Item::DIAMOND), false);

    let hooks = Arc::new(KeepFramed {
        frame_id: frame.get_entity().entity_id,
        calls: AtomicUsize::new(0),
    });
    let server: &'static Arc<Server> = Box::leak(Box::new(server));
    let handlers = TestEventHandlers::new(&server.plugin_manager, frame.get_entity().entity_id);
    handlers.register::<EntityDamageByEntityEvent>(hooks.clone());

    let arrow = from_type(
        &EntityType::ARROW,
        test.absolute_vec(Vector3::new(2.5, 2.1, 1.5)),
        &world,
        Uuid::new_v4(),
    );
    let toward = test.absolute_vec(Vector3::new(2.5, 2.1, 2.5))
        - test.absolute_vec(Vector3::new(2.5, 2.1, 1.5));
    arrow.get_entity().velocity.store(toward);
    world.spawn_entity(arrow);

    test.succeed_on_tick_when(10, move |test| {
        let _registered = &handlers;
        let calls = hooks.calls.load(Ordering::Relaxed);
        let kept = !frame.get_item().is_empty();
        async move {
            test.assert_true(
                calls > 0 && kept,
                format!("Arrow damage events {calls}, item kept: {kept}"),
            )
        }
    })?;
    Ok(())
}

struct RefusePlacing {
    block: BlockPos,
    calls: AtomicUsize,
}

impl EventRwHandler<HangingPlaceEvent> for RefusePlacing {
    fn handle<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        event: &'a mut HangingPlaceEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.block_pos == self.block {
                self.calls.fetch_add(1, Ordering::Relaxed);
                event.cancelled = true;
            }
        })
    }
}

/// A refused frame spawns nothing and stays in the player's hand.
pub(super) async fn test_refused_frame_stays_in_hand(test: GameTestContext) -> GameTestResult<()> {
    test.set_dimensions(5, 4, 5).await?;
    test.build_floor(5, 5, &Block::STONE).await?;
    let world = server_world(&test)?;
    let Some(server) = world.server.upgrade() else {
        return Ok(());
    };
    let player = test
        .spawn_simulated_player("Placer", Vector3::new(2.5, 1.0, 1.0), GameMode::Survival)
        .await?;
    player.set_held_item(Hand::Right, ItemStack::new(1, &Item::ITEM_FRAME))?;

    let floor = test.absolute_pos(&BlockPos::new(2, 0, 2));
    let hooks = Arc::new(RefusePlacing {
        block: floor,
        calls: AtomicUsize::new(0),
    });
    let handlers = TestEventHandlers::new(&server.plugin_manager, player.entity_id());
    handlers.register::<HangingPlaceEvent>(hooks.clone());

    player.use_block_face(&floor, BlockDirection::Up, Hand::Right)?;
    test.assert_true(
        hooks.calls.load(Ordering::Relaxed) == 1 && player.held_item(Hand::Right).item_count == 1,
        "A refused frame must stay in the hand",
    )?;
    test.assert_entity_not_present("minecraft:item_frame")
        .await?;
    test.succeed();
    Ok(())
}

struct SeenDispense {
    block: BlockPos,
    world: Arc<World>,
    right_world: AtomicBool,
}

impl EventRwHandler<BlockDispenseEvent> for SeenDispense {
    fn handle<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        event: &'a mut BlockDispenseEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.block_pos == self.block {
                self.right_world
                    .store(Arc::ptr_eq(&event.world, &self.world), Ordering::Relaxed);
                event.cancelled = true;
            }
        })
    }
}

/// The dispense event carries the dispenser's world.
pub(super) async fn test_dispense_event_carries_the_world(
    test: GameTestContext,
) -> GameTestResult<()> {
    test.set_dimensions(5, 4, 3).await?;
    test.build_floor(5, 3, &Block::STONE).await?;
    let world = server_world(&test)?;
    let Some(server) = world.server.upgrade() else {
        return Ok(());
    };
    let dispenser = BlockPos::new(1, 1, 1);
    let mut props = DispenserLikeProperties::default(&Block::DISPENSER);
    props.facing = Facing::East;
    test.set_block(&dispenser, props.to_state_id(&Block::DISPENSER))
        .await?;
    test.set_container_item(&dispenser, 0, "minecraft:stone", 1)
        .await?;

    let hooks = Arc::new(SeenDispense {
        block: test.absolute_pos(&dispenser),
        world,
        right_world: AtomicBool::new(false),
    });
    let server: &'static Arc<Server> = Box::leak(Box::new(server));
    let handlers = TestEventHandlers::new(&server.plugin_manager, -3);
    handlers.register::<BlockDispenseEvent>(hooks.clone());
    test.set_block_default(&BlockPos::new(1, 2, 1), &Block::REDSTONE_BLOCK)
        .await?;

    test.succeed_on_tick_when(10, move |test| {
        let _registered = &handlers;
        let right = hooks.right_world.load(Ordering::Relaxed);
        async move {
            test.assert_true(right, "No dispense event with the dispenser's world")?;
            test.assert_container_contains_count(&BlockPos::new(1, 1, 1), "minecraft:stone", 1)
                .await
        }
    })?;
    Ok(())
}
