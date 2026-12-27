use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use crossbeam::atomic::AtomicCell;
use pumpkin_data::data_component_impl::{CanBreakImpl, DataComponentImpl};
use pumpkin_data::item_stack::ItemStack;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;
use uuid::Uuid;

use crate::entity::area_effect_cloud::AreaEffectCloudEntity;
use crate::entity::player::Player;
use crate::entity::{Entity, EntityBase};
use crate::world::World;
use crate::world::game_event::GameEventContext;
use pumpkin_data::game_event::GameEvent;

/// Vanilla `EntityReference`: an entity known by UUID, found in any dimension.
#[derive(Default)]
pub struct EntityReference {
    uuid: AtomicCell<Option<Uuid>>,
    /// Vanilla keeps the resolved entity until it is removed. Players are always looked up,
    /// since leaving the server does not mark them removed.
    resolved: Mutex<Option<Weak<dyn EntityBase>>>,
}

impl EntityReference {
    #[must_use]
    pub const fn none() -> Self {
        Self {
            uuid: AtomicCell::new(None),
            resolved: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn new(entity: Option<&Entity>) -> Self {
        Self {
            uuid: AtomicCell::new(entity.map(|entity| entity.entity_uuid)),
            resolved: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn uuid(&self) -> Option<Uuid> {
        self.uuid.load()
    }

    #[must_use]
    pub fn matches(&self, entity: &Entity) -> bool {
        self.uuid() == Some(entity.entity_uuid)
    }

    #[must_use]
    pub fn get(&self, world: &World) -> Option<Arc<dyn EntityBase>> {
        let uuid = self.uuid()?;
        let mut resolved = self.resolved.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entity) = resolved.as_ref().and_then(Weak::upgrade)
            && !entity.get_entity().is_removed()
        {
            return Some(entity);
        }
        *resolved = None;
        if let Some(player) = self.get_player(world) {
            return Some(player);
        }
        let entity = world.get_entity_by_uuid(uuid).or_else(|| {
            world
                .server
                .upgrade()?
                .worlds
                .load()
                .iter()
                .find_map(|other| other.get_entity_by_uuid(uuid))
        })?;
        *resolved = Some(Arc::downgrade(&entity));
        Some(entity)
    }

    #[must_use]
    pub fn get_player(&self, world: &World) -> Option<Arc<Player>> {
        let uuid = self.uuid()?;
        world
            .get_player_by_uuid(uuid)
            .or_else(|| world.server.upgrade()?.get_player_by_uuid(uuid))
    }

    pub fn write_nbt(&self, nbt: &mut NbtCompound, key: &str) {
        if let Some(uuid) = self.uuid() {
            nbt.put_uuid(key, uuid);
        }
    }

    /// Updates only when `key` is present
    /// an invalid UUID clears it like vanilla.
    pub fn read_nbt(&self, nbt: &NbtCompound, key: &str) {
        if nbt.has(key) {
            self.set_uuid(nbt.get_uuid(key));
        }
    }

    /// Forgets the entity, e.g. `data remove`.
    pub fn clear(&self) {
        self.set_uuid(None);
    }

    pub fn set_uuid(&self, uuid: Option<Uuid>) {
        self.uuid.store(uuid);
        *self.resolved.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

/// Who shot or threw `direct`, for events. `None` if it is neither a projectile nor a lingering
/// cloud, or has no owner.
/// The owner does not need to be online or loaded.
#[must_use]
pub fn shooter_uuid(direct: Option<&dyn EntityBase>) -> Option<Uuid> {
    let direct = direct?;
    direct.get_projectile_owner().map_or_else(
        || {
            let cloud = direct.cast_any().downcast_ref::<AreaEffectCloudEntity>()?;
            cloud.owner.uuid()
        },
        |projectile| projectile.owner.uuid(),
    )
}

/// State every projectile shares: who shot it, whether it has cleared them and whether the
/// shot was announced.
#[derive(Default)]
pub struct ProjectileOwner {
    owner: EntityReference,
    can_break: Mutex<Option<CanBreakImpl>>,
    left_owner: AtomicBool,
    has_been_shot: AtomicBool,
    /// Not saved, so a reload can deflect off the same entity again.
    last_deflected_by: AtomicCell<Option<i32>>,
}

impl ProjectileOwner {
    #[must_use]
    pub const fn none() -> Self {
        Self {
            owner: EntityReference::none(),
            can_break: Mutex::new(None),
            left_owner: AtomicBool::new(false),
            has_been_shot: AtomicBool::new(false),
            last_deflected_by: AtomicCell::new(None),
        }
    }

    /// Who shot or threw it, online or not.
    #[must_use]
    pub fn uuid(&self) -> Option<Uuid> {
        self.owner.uuid()
    }

    #[must_use]
    pub fn new(owner: Option<&Entity>) -> Self {
        Self {
            owner: EntityReference::new(owner),
            ..Self::none()
        }
    }

    pub(super) fn with_pickup_item(mut self, stack: &ItemStack) -> Self {
        self.can_break = Mutex::new(stack.get_data_component::<CanBreakImpl>().cloned());
        self
    }

    pub(super) fn can_break(&self, world: &World, pos: &BlockPos) -> bool {
        self.can_break
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|predicate| {
                predicate.matches_state(world.get_block_state_id(pos), || {
                    world.get_block_entity_nbt(pos)
                })
            })
    }

    /// Start of every projectile tick: announces the shot once, then checks the owner.
    pub fn tick(&self, projectile: &Entity) {
        if !self.has_been_shot.swap(true, Relaxed) {
            let world = projectile.world.load();
            let owner = self.owner.get(&world);
            world.emit_game_event_with_context(
                GameEvent::ProjectileShoot.name(),
                projectile.pos.load(),
                &GameEventContext::from_source(owner.as_ref(), None),
            );
        }
        self.check_left_owner(projectile);
    }

    /// The entity that deflected the projectile last, which can't deflect it again in a row.
    #[must_use]
    pub fn last_deflected_by(&self) -> Option<i32> {
        self.last_deflected_by.load()
    }

    pub fn set_last_deflected_by(&self, entity: &Entity) {
        self.last_deflected_by.store(Some(entity.entity_id));
    }

    fn check_left_owner(&self, projectile: &Entity) {
        if self.left_owner.load(Relaxed) {
            return;
        }
        let outside = self
            .owner
            .get(&projectile.world.load())
            .is_none_or(|owner| Self::outside_owner_collision_range(projectile, &*owner));
        self.left_owner.store(outside, Relaxed);
    }

    /// Vanilla `isOutsideOwnerCollisionRange`: nothing of the owner's vehicle near the path.
    fn outside_owner_collision_range(projectile: &Entity, owner: &dyn EntityBase) -> bool {
        let velocity = projectile.velocity.load();
        let area = projectile
            .bounding_box
            .load()
            .expand_towards(velocity.x, velocity.y, velocity.z)
            .expand_all(1.0);
        let root = owner.get_entity().get_root_vehicle();
        !Self::any_self_or_passenger(root.as_deref().unwrap_or(owner), &|entity| {
            entity.get_entity().bounding_box.load().intersects(&area)
        })
    }

    fn any_self_or_passenger(
        entity: &dyn EntityBase,
        predicate: &dyn Fn(&dyn EntityBase) -> bool,
    ) -> bool {
        predicate(entity)
            || entity
                .get_entity()
                .passengers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|passenger| Self::any_self_or_passenger(&**passenger, predicate))
    }

    /// Vanilla `canHitEntity` owner rule: the owner's vehicle group only once it has left.
    #[must_use]
    pub fn can_hit(&self, world: &World, entity: &Entity) -> bool {
        self.left_owner.load(Relaxed)
            || self
                .owner
                .get(world)
                .is_none_or(|owner| !owner.get_entity().is_passenger_of_same_vehicle(entity))
    }

    pub fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.owner.write_nbt(nbt, "Owner");
        if let Some(predicate) = self
            .can_break
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            nbt.put("can_break", predicate.write_data());
        }
        if self.left_owner.load(Relaxed) {
            nbt.put_bool("LeftOwner", true);
        }
        nbt.put_bool("HasBeenShot", self.has_been_shot.load(Relaxed));
    }

    /// Updates only the keys present, so a partial read keeps the rest.
    pub fn read_nbt(&self, nbt: &NbtCompound) {
        self.owner.read_nbt(nbt, "Owner");
        if let Some(tag) = nbt.get("can_break") {
            *self
                .can_break
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = CanBreakImpl::read_data(tag);
        }
        if nbt.has("LeftOwner") {
            self.left_owner
                .store(nbt.get_bool("LeftOwner").unwrap_or(false), Relaxed);
        }
        if nbt.has("HasBeenShot") {
            self.has_been_shot
                .store(nbt.get_bool("HasBeenShot").unwrap_or(false), Relaxed);
        }
    }

    /// Resets the removed keys to vanilla's defaults.
    pub fn remove_nbt(&self, removed: &[Box<str>]) {
        for key in removed {
            match &**key {
                "Owner" => self.owner.clear(),
                "can_break" => {
                    *self
                        .can_break
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) = None;
                }
                "LeftOwner" => self.left_owner.store(false, Relaxed),
                "HasBeenShot" => self.has_been_shot.store(false, Relaxed),
                _ => {}
            }
        }
    }
}

impl std::ops::Deref for ProjectileOwner {
    type Target = EntityReference;

    fn deref(&self) -> &EntityReference {
        &self.owner
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        block::{BlockBehaviour, OnProjectileHitArgs, blocks::decorated_pot::DecoratedPotBlock},
        entity::{
            ai::test_support, decoration::painting::PaintingEntity, projectile::arrow::ArrowEntity,
            r#type::from_type, vehicle::boat::BoatEntity,
        },
        plugin::{
            BoxFuture, EventPriority, EventRwHandler,
            api::events::{
                block::block_break::BlockBreakEvent,
                hanging::hanging_break_by_entity::HangingBreakByEntityEvent,
                vehicle::vehicle_damage::VehicleDamageEvent,
            },
        },
        server::Server,
    };
    use pumpkin_data::{Block, damage::DamageType, dimension::Dimension, entity::EntityType};
    use pumpkin_util::math::{position::BlockPos, vector2::Vector2, vector3::Vector3};
    use pumpkin_world::{chunk::ChunkData, world::BlockFlags};

    /// Records who shot, and cancels so the same targets serve every arrow.
    #[derive(Default)]
    struct Shooters(Mutex<Vec<(&'static str, Option<Uuid>)>>);

    macro_rules! record {
        ($event:ty, $name:literal) => {
            impl EventRwHandler<$event> for Shooters {
                fn handle<'a>(
                    &'a self,
                    _server: &'a Arc<Server>,
                    event: &'a mut $event,
                ) -> BoxFuture<'a, ()> {
                    Box::pin(async move {
                        self.0
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(($name, event.shooter_uuid));
                        event.cancelled = true;
                    })
                }
            }
        };
    }
    record!(HangingBreakByEntityEvent, "painting");
    record!(VehicleDamageEvent, "boat");
    record!(BlockBreakEvent, "pot");

    /// A player, a skeleton and a dispenser shoot a painting, a boat and a decorated pot.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_events_name_who_shot() -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(0, 0), ChunkData::empty_sync(0, 0));
        let shooters = Arc::new(Shooters::default());
        server
            .plugin_manager
            .register_blocking::<HangingBreakByEntityEvent, _>(
                Arc::clone(&shooters),
                EventPriority::Normal,
                None,
            );
        server
            .plugin_manager
            .register_blocking::<VehicleDamageEvent, _>(
                Arc::clone(&shooters),
                EventPriority::Normal,
                None,
            );
        server
            .plugin_manager
            .register_blocking::<BlockBreakEvent, _>(
                Arc::clone(&shooters),
                EventPriority::Normal,
                None,
            );

        let (player, _stream) = test_support::java_sound_recipient(&server, &world, "Archer")?;
        player
            .permission_lvl
            .store(pumpkin_util::permission::PermissionLvl::Four);
        player.get_entity().set_pos(Vector3::new(1.5, 64.0, 1.5));
        let skeleton = from_type(
            &EntityType::SKELETON,
            Vector3::new(2.5, 64.0, 1.5),
            &world,
            Uuid::new_v4(),
        );
        world.spawn_entity(skeleton.clone());

        let entity = |kind, x| Entity::new(world.clone(), Vector3::new(x, 64.0, 4.5), kind);
        let painting: Arc<dyn EntityBase> =
            Arc::new(PaintingEntity::new(entity(&EntityType::PAINTING, 4.5)));
        world.spawn_entity(painting.clone());
        let boat: Arc<dyn EntityBase> =
            Arc::new(BoatEntity::new(entity(&EntityType::OAK_BOAT, 8.5)));
        world.spawn_entity(boat.clone());
        let pot = BlockPos::new(12, 64, 4);

        let shots: [Option<Arc<dyn EntityBase>>; 3] = [
            Some(player.clone() as Arc<dyn EntityBase>),
            Some(skeleton.clone()),
            None,
        ];
        for owner in shots {
            let uuid = owner.as_ref().map(|owner| owner.get_entity().entity_uuid);
            let arrow: Arc<dyn EntityBase> = Arc::new(ArrowEntity::new(
                entity(&EntityType::ARROW, 6.5),
                owner.as_ref().map(|owner| owner.get_entity()),
            ));
            world.spawn_entity(arrow.clone());
            let cause = owner.as_deref().unwrap_or(arrow.as_ref());
            for target in [&painting, &boat] {
                target.damage_with_context(
                    target.as_ref(),
                    1.0,
                    DamageType::ARROW,
                    None,
                    Some(arrow.as_ref()),
                    Some(cause),
                );
            }
            world.set_block_state(
                &pot,
                Block::DECORATED_POT.default_state.id,
                BlockFlags::empty(),
            );
            let state = world.get_block_state(&pot);
            DecoratedPotBlock.on_projectile_hit(OnProjectileHitArgs {
                server: &server,
                world: &world,
                block: &Block::DECORATED_POT,
                state,
                position: &pot,
                projectile: arrow.as_ref(),
                hit_pos: &pot.to_f64(),
            });

            let seen =
                std::mem::take(&mut *shooters.0.lock().unwrap_or_else(PoisonError::into_inner));
            assert_eq!(
                seen,
                vec![("painting", uuid), ("boat", uuid), ("pot", uuid)]
            );
        }
        server.shutdown().await;
        Ok(())
    }
}
