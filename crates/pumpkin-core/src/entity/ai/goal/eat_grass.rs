use super::{Controls, Goal, GoalReach};
use crate::entity::ageable::AgeableMob;
use crate::entity::mob::Mob;
use pumpkin_data::Block;
use pumpkin_data::entity::EntityStatus;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::world::WorldEvent;
use pumpkin_protocol::bedrock::server::ActorEventID;
use pumpkin_world::world::BlockFlags;
use rand::RngExt;

const MAX_TIMER: i32 = 40;
const MAX_INTERVAL: i32 = 1000;
const BABY_INTERVAL: i32 = 50;

pub struct EatGrassGoal {
    goal_control: Controls,
    timer: i32,
}

impl Default for EatGrassGoal {
    fn default() -> Self {
        Self {
            goal_control: Controls::MOVE | Controls::LOOK | Controls::JUMP,
            timer: 0,
        }
    }
}

impl EatGrassGoal {
    #[must_use]
    pub const fn get_timer(&self) -> i32 {
        self.timer
    }
}

impl Goal for EatGrassGoal {
    fn tick_reach(&self, _mob: &dyn Mob, running: bool) -> Option<GoalReach> {
        Some(GoalReach {
            // `tick` eats at this timer value.
            changes_blocks: running && (self.timer - 1).max(0) == self.get_tick_count(4),
            ..GoalReach::default()
        })
    }

    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let interval = self.get_tick_count(if mob.as_ageable().is_some_and(AgeableMob::is_baby) {
            BABY_INTERVAL
        } else {
            MAX_INTERVAL
        });
        if mob.get_random().random_range(0..interval) != 0 {
            return false;
        }

        let entity = &mob.get_mob_entity().living_entity.entity;
        let block_pos = entity.block_pos.load();
        let world = entity.world.load();

        let block_at_pos = world.get_block(&block_pos);
        if block_at_pos.has_tag(&tag::Block::MINECRAFT_EDIBLE_FOR_SHEEP) {
            return true;
        }

        let block_below = world.get_block(&block_pos.down());
        block_below.id == Block::GRASS_BLOCK.id
    }

    fn should_continue(&mut self, _mob: &dyn Mob) -> bool {
        self.timer > 0
    }

    fn start(&mut self, mob: &dyn Mob) {
        self.timer = self.get_tick_count(MAX_TIMER);
        let entity = &mob.get_mob_entity().living_entity.entity;
        entity.world.load().send_entity_status(
            entity,
            EntityStatus::EatGrass,
            ActorEventID::EatGrass,
        );
        let steered = mob.get_mob_entity().steered();
        let mut navigator = steered.navigator();
        navigator.stop();
    }

    fn tick(&mut self, mob: &dyn Mob) {
        self.timer = (self.timer - 1).max(0);

        if self.timer == self.get_tick_count(4) {
            let entity = &mob.get_mob_entity().living_entity.entity;
            let block_pos = entity.block_pos.load();
            let world = entity.world.load_full();

            let mob_griefing = world.level_info.load().game_rules.mob_griefing;

            let block_at_pos = world.get_block(&block_pos);
            if block_at_pos.has_tag(&tag::Block::MINECRAFT_EDIBLE_FOR_SHEEP) {
                if mob_griefing {
                    // Break effects, no drops.
                    world.break_block_by(&block_pos, BlockFlags::SKIP_DROPS, entity.entity_id);
                }
                mob.on_eating_grass();
            } else {
                let below_pos = block_pos.down();
                let block_below = world.get_block(&below_pos);
                if block_below.id == Block::GRASS_BLOCK.id {
                    if mob_griefing {
                        world.sync_world_event(
                            if entity.is_silent() {
                                WorldEvent::ParticlesDestroyBlock
                            } else {
                                WorldEvent::ParticlesAndSoundDestroyBlock
                            },
                            below_pos,
                            i32::from(Block::GRASS_BLOCK.default_state.id.as_u16()),
                        );
                        world.set_block_state(
                            &below_pos,
                            Block::DIRT.default_state.id,
                            BlockFlags::NOTIFY_LISTENERS,
                        );
                    }
                    mob.on_eating_grass();
                }
            }
        }
    }

    fn stop(&mut self, _mob: &dyn Mob) {
        self.timer = 0;
    }

    fn should_run_every_tick(&self) -> bool {
        true
    }

    fn controls(&self) -> Controls {
        self.goal_control
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        entity::{ai::test_support, r#type::from_type},
        plugin::{
            BoxFuture, EventPriority, EventRwHandler,
            api::events::block::block_break::BlockBreakEvent,
        },
        server::Server,
    };
    use pumpkin_data::{dimension::Dimension, entity::EntityType};
    use pumpkin_util::math::{position::BlockPos, vector2::Vector2, vector3::Vector3};
    use pumpkin_world::chunk::ChunkData;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Breakers(Mutex<Vec<Option<i32>>>);

    impl EventRwHandler<BlockBreakEvent> for Breakers {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            event: &'a mut BlockBreakEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(event.breaker_entity_id);
            })
        }
    }

    /// The sheep's break names it; water's break names nobody.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_break_event_names_the_sheep() -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(0, 0), ChunkData::empty_sync(0, 0));
        let breakers = Arc::new(Breakers::default());
        server
            .plugin_manager
            .register_blocking(Arc::clone(&breakers), EventPriority::Normal, None);
        let pos = BlockPos::new(1, 64, 1);
        let grass = Block::SHORT_GRASS.default_state.id;
        world.set_block_state(&pos, grass, BlockFlags::empty());
        let sheep = from_type(
            &EntityType::SHEEP,
            Vector3::new(1.5, 64.0, 1.5),
            &world,
            uuid::Uuid::new_v4(),
        );
        let mob = sheep.get_mob().ok_or("sheep is a mob")?;
        let mut goal = EatGrassGoal::default();
        goal.timer = goal.get_tick_count(4) + 1;
        goal.tick(mob);

        world.set_block_state(&pos, grass, BlockFlags::empty());
        world.break_block(&pos, None, BlockFlags::NOTIFY_ALL);

        assert_eq!(
            *breakers
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![Some(sheep.get_entity().entity_id), None]
        );
        server.shutdown().await;
        Ok(())
    }
}
