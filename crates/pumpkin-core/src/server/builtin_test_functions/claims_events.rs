use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use pumpkin_data::{Block, damage::DamageType, entity::EntityType};
use pumpkin_gametest::{GameTestContext, GameTestResult};
use pumpkin_util::math::{position::BlockPos, vector3::Vector3};

use super::TestEventHandlers;

use crate::{
    entity::{Entity, EntityBase, decoration::item_frame::ItemFrameEntity},
    plugin::{
        BoxFuture, EventRwHandler,
        api::events::{
            block::block_from_to::BlockFromToEvent, hanging::hanging_break::HangingBreakEvent,
        },
    },
    server::{Server, server_test_manager::server_world},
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
        "A cancelled break must keep the frame",
    )?;

    hooks.cancel.store(false, Ordering::Relaxed);
    frame.damage(frame.as_ref(), 1.0, DamageType::GENERIC);
    test.assert_true(
        hooks.calls.load(Ordering::Relaxed) == 2 && frame.get_entity().is_removed(),
        "An allowed break must remove the frame",
    )?;

    test.succeed();
    Ok(())
}
