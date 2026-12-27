use crate::entity::projectile::owner::ProjectileOwner;
use std::sync::RwLock;

use crate::entity::projectile::splash_potion::{
    affect_entities_around, extinguish_fire_if_water_potion, play_break_sound,
    rehydrate_axolotls_around,
};
use crate::{
    entity::{Entity, EntityBase, projectile::ThrownItemEntity},
    server::Server,
};
use pumpkin_data::entity::EntityStatus;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_protocol::bedrock::server::actor_event::ActorEventID;
use pumpkin_protocol::java::client::play::CWorldEvent;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector2::{Vector2, to_chunk_pos};
use pumpkin_util::math::vector3::Vector3;
use uuid::Uuid;

const GRAVITY: f64 = 0.05;

pub struct LingeringPotionEntity {
    pub thrown: ThrownItemEntity,
    pub item_stack: RwLock<ItemStack>,
}

impl LingeringPotionEntity {
    pub fn new(entity: Entity) -> Self {
        entity.set_velocity(Vector3::new(0.0, 0.1, 0.0));
        let thrown = ThrownItemEntity {
            entity,
            owner: ProjectileOwner::none(),
            gravity: GRAVITY,
        };

        Self {
            thrown,
            item_stack: RwLock::new(ItemStack::new(
                1,
                &pumpkin_data::item::Item::LINGERING_POTION,
            )),
        }
    }

    pub fn new_shot(entity: Entity, shooter: &Entity) -> Self {
        let thrown = ThrownItemEntity::new(entity, shooter, GRAVITY);
        thrown.entity.set_velocity(Vector3::new(0.0, 0.1, 0.0));
        Self {
            thrown,
            item_stack: RwLock::new(ItemStack::new(
                1,
                &pumpkin_data::item::Item::LINGERING_POTION,
            )),
        }
    }

    pub fn set_item_stack(&self, item_stack: ItemStack) {
        let mut write = self
            .item_stack
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *write = item_stack;
    }
}

impl EntityBase for LingeringPotionEntity {
    fn hurt_knockback_direction(&self, hurt: &Entity) -> Option<(f64, f64)> {
        super::knockback_away_from(self.get_entity(), hurt)
    }

    fn get_projectile_owner(&self) -> Option<&ProjectileOwner> {
        Some(&self.thrown.owner)
    }

    fn init_data_tracker(&self) {
        let entity = self.get_entity();
        let stack = self
            .item_stack
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Sync the item stack so the client renders the correct potion type
        entity.set_synced_data(
            pumpkin_data::tracked_data::lingering_potion::ITEM_STACK,
            pumpkin_protocol::codec::item_stack_seralizer::ItemStackSerializer::from(stack.clone()),
        );
    }

    fn tick(&self, caller: &dyn EntityBase, server: &Server) {
        self.thrown.process_tick(caller, server);
    }

    fn get_entity(&self) -> &Entity {
        self.thrown.get_entity()
    }

    fn get_living_entity(&self) -> Option<&crate::entity::living::LivingEntity> {
        None
    }
    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }

    #[expect(clippy::too_many_lines)]
    fn on_hit(&self, hit: crate::entity::projectile::ProjectileHit) {
        let world = self.get_entity().world.load();
        let hit_pos = hit.hit_pos();

        // Read stored item stack and compute potion effects
        let stack = self
            .item_stack
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        // Play impact particles
        world.send_entity_status(self.get_entity(), EntityStatus::Death, ActorEventID::Death);

        let effects = crate::item::potion::PotionContents::read_potion_effects(&stack);

        let owner = self.thrown.owner.get(&world);
        affect_entities_around(self, &world, &stack, owner.as_deref());
        let search_box = self.get_entity().bounding_box.load().expand(4.0, 2.0, 4.0);
        rehydrate_axolotls_around(&world, &stack, &search_box);

        let block_pos = BlockPos(Vector3::new(
            hit_pos.x.floor() as i32,
            hit_pos.y.floor() as i32,
            hit_pos.z.floor() as i32,
        ));

        // If no effects, just splash (like water bottles)
        if effects.is_empty() {
            play_break_sound(self.get_entity(), &world, false, block_pos);
            extinguish_fire_if_water_potion(&world, hit_pos, &stack);
            return;
        }

        // Play splash/break particles & sound
        let mut color = 0x385dc6; // default water-like color
        if let Some(pc) =
            stack.get_data_component::<pumpkin_data::data_component_impl::PotionContentsImpl>()
        {
            if let Some(c) = pc.custom_color {
                color = c;
            } else if !effects.is_empty() {
                let mut r_sum = 0.0;
                let mut g_sum = 0.0;
                let mut b_sum = 0.0;
                let count = effects.len() as f32;
                for (eff, _, _, _, _, _) in &effects {
                    let c = eff.color;
                    r_sum += ((c >> 16) & 0xFF) as f32;
                    g_sum += ((c >> 8) & 0xFF) as f32;
                    b_sum += (c & 0xFF) as f32;
                }
                let r = (r_sum / count) as i32;
                let g = (g_sum / count) as i32;
                let b = (b_sum / count) as i32;
                color = (r << 16) | (g << 8) | b;
            }
        } else if !effects.is_empty() {
            let mut r_sum = 0.0;
            let mut g_sum = 0.0;
            let mut b_sum = 0.0;
            let count = effects.len() as f32;
            for (eff, _, _, _, _, _) in &effects {
                let c = eff.color;
                r_sum += ((c >> 16) & 0xFF) as f32;
                g_sum += ((c >> 8) & 0xFF) as f32;
                b_sum += (c & 0xFF) as f32;
            }
            let r = (r_sum / count) as i32;
            let g = (g_sum / count) as i32;
            let b = (b_sum / count) as i32;
            color = (r << 16) | (g << 8) | b;
        }

        let has_instant = effects.iter().any(|(e, _, _, _, _, _)| {
            e.id == pumpkin_data::effect::StatusEffect::INSTANT_DAMAGE.id
                || e.id == pumpkin_data::effect::StatusEffect::INSTANT_HEALTH.id
        });
        let event_id = if has_instant { 2007 } else { 2002 };
        let chunk_pos = to_chunk_pos(&Vector2::new(block_pos.0.x, block_pos.0.z));
        world.broadcast_to_chunk(
            chunk_pos,
            &CWorldEvent::new(event_id, block_pos, color, false),
        );
        play_break_sound(self.get_entity(), &world, has_instant, block_pos);

        // Spawn and configure an `AreaEffectCloud` entity
        extinguish_fire_if_water_potion(&world, hit_pos, &stack);

        if let Some(server) = world.server.upgrade() {
            let mut event = crate::plugin::api::events::entity::lingering_potion_splash::LingeringPotionSplashEvent::new(
                self.get_entity().entity_id,
                block_pos,
                stack.item.registry_key.to_string(),
            );
            event.shooter_uuid = self.thrown.owner.uuid();
            event = server.plugin_manager.fire_blocking(&server, event);
            if event.cancelled {
                return;
            }
        }

        let cloud_entity = crate::entity::Entity::from_uuid(
            Uuid::new_v4(),
            world.clone(),
            hit_pos,
            &pumpkin_data::entity::EntityType::AREA_EFFECT_CLOUD,
        );
        let cloud = crate::entity::area_effect_cloud::AreaEffectCloudEntity::create(
            cloud_entity,
            stack,
            effects,
            600,
            3.0,
            20,
            20,
            -0.5,
            -100,
            // The cloud's harm and help are the thrower's.
            self.thrown.owner.uuid(),
        );

        world.spawn_entity(cloud);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, PoisonError};

    use pumpkin_data::{
        BlockDirection, data_component::DataComponent, data_component_impl::PotionContentsImpl,
        dimension::Dimension, entity::EntityType, item::Item, item_stack::ItemStack,
        potion::Potion,
    };
    use pumpkin_util::math::{position::BlockPos, vector2::Vector2, vector3::Vector3};
    use pumpkin_world::chunk::ChunkData;

    use crate::entity::projectile::{ProjectileHit, splash_potion::SplashPotionEntity};
    use crate::entity::{Entity, EntityBase, ai::test_support, passive::axolotl::AxolotlEntity};
    use crate::plugin::api::events::entity::{
        area_effect_cloud_apply::AreaEffectCloudApplyEvent,
        entity_damage_by_entity::EntityDamageByEntityEvent,
        lingering_potion_splash::LingeringPotionSplashEvent, potion_splash::PotionSplashEvent,
    };
    use crate::server::Server;

    use super::LingeringPotionEntity;

    #[derive(Default)]
    struct Throwers(Mutex<Vec<(&'static str, Option<uuid::Uuid>)>>);

    macro_rules! records {
        ($event:ty, $name:literal) => {
            impl crate::plugin::EventRwHandler<$event> for Throwers {
                fn handle<'a>(
                    &'a self,
                    _server: &'a Arc<Server>,
                    event: &'a mut $event,
                ) -> crate::plugin::BoxFuture<'a, ()> {
                    Box::pin(async move {
                        self.0
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(($name, event.shooter_uuid));
                    })
                }
            }
        };
    }
    records!(PotionSplashEvent, "splash");
    records!(LingeringPotionSplashEvent, "lingering");
    records!(AreaEffectCloudApplyEvent, "cloud");
    records!(EntityDamageByEntityEvent, "damage");

    #[tokio::test(flavor = "multi_thread")]
    #[expect(clippy::too_many_lines)]
    async fn a_lingering_cloud_and_its_damage_name_the_thrower()
    -> Result<(), Box<dyn std::error::Error>> {
        // Thrown by someone who is not in the world, then by a dispenser.
        for thrown in [true, false] {
            let folder = tempfile::tempdir()?;
            let server = test_support::server(&folder).await?;
            let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
            world
                .level
                .loaded_chunks
                .insert(Vector2::new(0, 0), ChunkData::empty_sync(0, 0));
            let throwers = Arc::new(Throwers::default());
            let manager = &server.plugin_manager;
            let normal = || crate::plugin::EventPriority::Normal;
            manager.register_blocking::<PotionSplashEvent, _>(
                Arc::clone(&throwers),
                normal(),
                None,
            );
            manager.register_blocking::<LingeringPotionSplashEvent, _>(
                Arc::clone(&throwers),
                normal(),
                None,
            );
            manager.register_blocking::<AreaEffectCloudApplyEvent, _>(
                Arc::clone(&throwers),
                normal(),
                None,
            );
            manager.register_blocking::<EntityDamageByEntityEvent, _>(
                Arc::clone(&throwers),
                normal(),
                None,
            );

            let at = |x, kind| Entity::new(world.clone(), Vector3::new(x, 64.0, 2.0), kind);
            let thrower = at(8.0, &EntityType::PLAYER);
            let expected = thrown.then_some(thrower.entity_uuid);
            world.spawn_entity(AxolotlEntity::new(at(2.0, &EntityType::AXOLOTL)));
            let harming = ItemStack::new_with_component(
                1,
                &Item::LINGERING_POTION,
                vec![(
                    DataComponent::PotionContents,
                    Some(Box::new(PotionContentsImpl {
                        potion_id: Some(i32::from(Potion::HARMING.id)),
                        custom_color: None,
                        custom_effects: Vec::new(),
                        custom_name: None,
                    }) as Box<_>),
                )],
            );
            let potion = at(2.0, &EntityType::LINGERING_POTION);
            let lingering = if thrown {
                LingeringPotionEntity::new_shot(potion, &thrower)
            } else {
                LingeringPotionEntity::new(potion)
            };
            lingering.set_item_stack(harming.clone());
            lingering.on_hit(ProjectileHit::Block {
                pos: BlockPos(Vector3::new(2, 63, 2)),
                face: BlockDirection::Up,
                hit_pos: Vector3::new(2.0, 64.0, 2.0),
                normal: Vector3::new(0.0, 1.0, 0.0),
                world_border: false,
            });
            let cloud = world
                .entities
                .load()
                .iter()
                .find(|entity| entity.get_entity().entity_type == &EntityType::AREA_EFFECT_CLOUD)
                .cloned()
                .ok_or("No cloud")?;
            for _ in 0..40 {
                cloud.tick(cloud.as_ref(), &server);
            }

            let splash =
                SplashPotionEntity::new_shot(at(2.0, &EntityType::SPLASH_POTION), &thrower);
            *splash
                .item_stack
                .write()
                .unwrap_or_else(PoisonError::into_inner) = harming;
            splash.on_hit(ProjectileHit::Block {
                pos: BlockPos(Vector3::new(2, 63, 2)),
                face: BlockDirection::Up,
                hit_pos: Vector3::new(2.0, 64.0, 2.0),
                normal: Vector3::new(0.0, 1.0, 0.0),
                world_border: false,
            });

            let seen = throwers
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            for name in ["lingering", "cloud", "damage"] {
                let first = seen.iter().find(|(event, _)| *event == name);
                assert_eq!(first, Some(&(name, expected)), "{thrown}: {seen:?}");
            }
            assert!(
                seen.contains(&("splash", Some(thrower.entity_uuid))),
                "{seen:?}"
            );
            server.shutdown().await;
        }
        Ok(())
    }
}
