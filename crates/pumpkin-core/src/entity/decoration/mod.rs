pub mod armor_stand;
pub mod cushion;
pub mod display;
pub mod end_crystal;
pub mod item_frame;
pub mod leash_knot;
pub mod mannequin;
pub mod painting;

fn attachment_ignores_explosion(
    explosion: &crate::world::Explosion<'_>,
    world: &crate::world::World,
) -> bool {
    explosion
        .source()
        .is_some_and(|source| source.get_entity().is_in_water())
        || !explosion.should_affect_blocklike_entities(world)
}

use super::EntityBase;
use crate::plugin::api::events::hanging::{
    hanging_break::HangingBreakEvent, hanging_break::HangingBreakReason,
    hanging_break_by_entity::HangingBreakByEntityEvent,
};
use crate::world::World;
use crate::world::game_event::GameEventContext;
use pumpkin_data::damage::DamageType;
use pumpkin_data::game_event::GameEvent;
use pumpkin_data::tag::{self, Taggable};
use std::sync::{Arc, OnceLock};

pub(crate) struct LastDamage {
    pub(crate) cause: Option<Arc<dyn EntityBase>>,
    pub(crate) time: i64,
}

fn mob_damage_blocked(entity: &super::Entity, cause: Option<&dyn EntityBase>) -> bool {
    cause.is_some_and(|entity| entity.get_mob().is_some())
        && !entity
            .world
            .load()
            .level_info
            .load()
            .game_rules
            .mob_griefing
}

/// Asks plugins before an item frame or painting is broken.
fn hanging_break_allowed(
    entity: &super::Entity,
    damage_type: DamageType,
    source: Option<&dyn EntityBase>,
    cause: Option<&dyn EntityBase>,
) -> bool {
    let world = entity.world.load_full();
    let Some(server) = world.server.upgrade() else {
        return true;
    };
    // Not registered in the world yet: there is nothing a plugin could look up.
    let Some(hanging) = world.get_entity_by_id(entity.entity_id) else {
        return true;
    };
    let remover = cause.and_then(|cause| world.get_entity_by_id(cause.get_entity().entity_id));
    match remover {
        Some(remover) => {
            let mut event = HangingBreakByEntityEvent::new(hanging, remover);
            event.shooter_uuid = crate::entity::projectile::owner::shooter_uuid(source);
            !server
                .plugin_manager
                .fire_blocking(&server, event)
                .cancelled
        }
        None => {
            let reason = if damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_EXPLOSION) {
                HangingBreakReason::Explosion
            } else if cause.is_some() {
                HangingBreakReason::Entity
            } else {
                HangingBreakReason::Other
            };
            let event = HangingBreakEvent::new(hanging, None, reason);
            !server
                .plugin_manager
                .fire_blocking(&server, event)
                .cancelled
        }
    }
}

fn kill_with_damage(
    source: &dyn EntityBase,
    damage: &OnceLock<LastDamage>,
    cause: Option<&dyn EntityBase>,
) -> bool {
    let entity = source.get_entity();
    let world = entity.world.load_full();
    let context = GameEventContext::new(Some(source), None);
    // The victim is already the event source. A strong self-reference would keep it alive.
    let cause = cause.filter(|other| !std::ptr::eq(other.get_entity(), entity));
    let cause = GameEventContext::new(cause, None).captured_source;
    if entity.is_removed()
        || damage
            .set(LastDamage {
                cause,
                time: world.get_world_age(),
            })
            .is_err()
    {
        return false;
    }
    if !world.discard_entity(source) {
        return false;
    }
    world.emit_game_event_with_context(GameEvent::EntityDie.name(), entity.pos.load(), &context);
    true
}

use pumpkin_data::BlockDirection;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;

/// Vanilla `HangingEntity`: half a pixel short of the block's center, against the wall.
const SHIFT_TO_BLOCK_WALL: f64 = 0.46875;

/// The offset of a hanging entity's position from the center of the block it hangs in
/// (vanilla `calculateBoundingBox`). A painting with an even width or height is shifted
/// half a block to its left or up; an item frame is one block in size.
fn hanging_offset(facing: BlockDirection, width: u32, height: u32) -> Vector3<f64> {
    let wall = facing.to_offset().to_f64() * -SHIFT_TO_BLOCK_WALL;
    let horizontal = if width.is_multiple_of(2) { 0.5 } else { 0.0 };
    let vertical = if height.is_multiple_of(2) { 0.5 } else { 0.0 };
    let left = if horizontal == 0.0 {
        Vector3::new(0.0, 0.0, 0.0)
    } else {
        facing.rotate_counter_clockwise().to_offset().to_f64() * horizontal
    };
    wall + left + Vector3::new(0.0, vertical, 0.0)
}

/// The position of a hanging entity that hangs in `block`, facing `facing`.
#[must_use]
pub fn hanging_position(
    block: BlockPos,
    facing: BlockDirection,
    width: u32,
    height: u32,
) -> Vector3<f64> {
    block.0.to_f64() + Vector3::new(0.5, 0.5, 0.5) + hanging_offset(facing, width, height)
}

/// The block a hanging entity at `position` hangs in (vanilla `HangingEntity.pos`), the
/// inverse of [`hanging_position`].
#[must_use]
pub fn hanging_block(
    position: Vector3<f64>,
    facing: BlockDirection,
    width: u32,
    height: u32,
) -> BlockPos {
    BlockPos::floored_v(position - hanging_offset(facing, width, height))
}

#[cfg(test)]
mod tests {
    use super::{hanging_block, hanging_position};
    use pumpkin_data::BlockDirection;
    use pumpkin_util::math::position::BlockPos;
    use pumpkin_util::math::vector3::Vector3;

    #[test]
    fn hanging_block_inverts_hanging_position() {
        let block = BlockPos(Vector3::new(10, 64, -20));
        for facing in [
            BlockDirection::North,
            BlockDirection::South,
            BlockDirection::West,
            BlockDirection::East,
        ] {
            for width in 1..=4 {
                for height in 1..=4 {
                    let position = hanging_position(block, facing, width, height);
                    assert_eq!(
                        hanging_block(position, facing, width, height),
                        block,
                        "{facing:?} {width}x{height}"
                    );
                }
            }
        }
        for facing in [BlockDirection::Up, BlockDirection::Down] {
            let position = hanging_position(block, facing, 1, 1);
            assert_eq!(hanging_block(position, facing, 1, 1), block);
        }
    }

    /// Vanilla: a 2x2 painting facing north sits half a block left and up of its block.
    #[test]
    fn even_sized_painting_sits_off_its_block_center() {
        let block = BlockPos(Vector3::new(10, 64, 19));
        let position = hanging_position(block, BlockDirection::North, 2, 2);
        assert_eq!(position.x, 10.0);
        assert_eq!(position.y, 65.0);
        assert!((position.z - 19.96875).abs() < 1e-9);
        // The client's `BlockPos.containing` of that position would be a different block,
        // which is why the block itself is sent.
        assert_ne!(BlockPos::floored_v(position), block);
    }
}

#[cfg(test)]
mod break_tests {
    use super::{EntityBase, painting::PaintingEntity};
    use crate::{
        entity::{Entity, ai::test_support, r#type::from_type},
        plugin::{
            BoxFuture, EventPriority, EventRwHandler,
            api::events::{
                entity::entity_explode::EntityExplodeEvent,
                hanging::hanging_break::{HangingBreakEvent, HangingBreakReason},
            },
        },
        server::Server,
        world::ExplosionInteraction,
    };
    use pumpkin_data::{damage::DamageType, dimension::Dimension, entity::EntityType};
    use pumpkin_util::math::{vector2::Vector2, vector3::Vector3};
    use pumpkin_world::chunk::ChunkData;
    use std::sync::{Arc, Mutex, PoisonError};

    #[derive(Default)]
    struct Seen {
        exploded: Mutex<Vec<String>>,
        reasons: Mutex<Vec<HangingBreakReason>>,
    }

    impl EventRwHandler<EntityExplodeEvent> for Seen {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            event: &'a mut EntityExplodeEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.exploded
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(event.entity_type.clone());
            })
        }
    }

    impl EventRwHandler<HangingBreakEvent> for Seen {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            event: &'a mut HangingBreakEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.reasons
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(event.reason);
                event.cancelled = true;
            })
        }
    }

    /// TNT that has already left the world and a creeper explode with their types, and a
    /// painting broken by the gone TNT says so, unlike one broken by nobody.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn explosions_and_hanging_breaks_say_what_did_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(0, 0), ChunkData::empty_sync(0, 0));
        let seen = Arc::new(Seen::default());
        server
            .plugin_manager
            .register_blocking::<EntityExplodeEvent, _>(
                Arc::clone(&seen),
                EventPriority::Normal,
                None,
            );
        server
            .plugin_manager
            .register_blocking::<HangingBreakEvent, _>(
                Arc::clone(&seen),
                EventPriority::Normal,
                None,
            );

        let spawn = |kind, x| {
            let entity = from_type(
                kind,
                Vector3::new(x, 64.0, 8.5),
                &world,
                uuid::Uuid::new_v4(),
            );
            world.spawn_entity(entity.clone());
            entity
        };
        let tnt = spawn(&EntityType::TNT, 2.5);
        tnt.get_entity().remove();
        world.explode_from(
            tnt.as_ref(),
            Vector3::new(2.5, 64.0, 8.5),
            4.0,
            ExplosionInteraction::Tnt,
        );
        let creeper = spawn(&EntityType::CREEPER, 12.5);
        world.explode_from(
            creeper.as_ref(),
            Vector3::new(12.5, 64.0, 8.5),
            3.0,
            ExplosionInteraction::Mob,
        );
        assert_eq!(
            *seen.exploded.lock().unwrap_or_else(PoisonError::into_inner),
            vec![
                EntityType::TNT.resource_name,
                EntityType::CREEPER.resource_name
            ]
        );

        let painting: Arc<dyn EntityBase> = Arc::new(PaintingEntity::new(Entity::new(
            world.clone(),
            Vector3::new(8.5, 64.0, 2.5),
            &EntityType::PAINTING,
        )));
        world.spawn_entity(painting.clone());
        painting.damage_with_context(
            painting.as_ref(),
            1.0,
            DamageType::EXPLOSION,
            None,
            Some(tnt.as_ref()),
            Some(tnt.as_ref()),
        );
        painting.damage(painting.as_ref(), 1.0, DamageType::GENERIC);
        assert_eq!(
            *seen.reasons.lock().unwrap_or_else(PoisonError::into_inner),
            vec![HangingBreakReason::Explosion, HangingBreakReason::Other]
        );
        server.shutdown().await;
        Ok(())
    }
}
