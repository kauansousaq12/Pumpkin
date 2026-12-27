#[allow(clippy::wildcard_imports)]
use super::*;

impl JavaClient {
    #[expect(clippy::too_many_lines)]
    pub fn handle_interact(
        &self,
        player: &Arc<Player>,
        interact: &SInteract,
        server: &Arc<Server>,
    ) {
        if !player.has_client_loaded() {
            return;
        }
        player.update_last_action_time();
        let entity_id = interact.entity_id;

        let sneaking = interact.sneaking;
        let player_entity = &player.get_entity();
        if player_entity.is_sneaking() != sneaking {
            player_entity.set_sneaking(sneaking);
        }
        let Ok(action) = ActionType::try_from(interact.r#type.0) else {
            self.try_kick(&TextComponent::text("Invalid action type"));
            return;
        };

        // Resolve the target entity for the event
        let world = player_entity.world.load_full();
        let player_target = world.get_player_by_id(entity_id.0);
        let target: Option<Arc<dyn EntityBase>> = player_target
            .as_ref()
            .map(|p| Arc::clone(p) as Arc<dyn EntityBase>)
            .or_else(|| world.get_entity_or_part(entity_id.0));

        if let Some(target) = target {
            if !player.can_interact_with_entity(target.as_ref(), 1.0) {
                return;
            }
            if player.gamemode.load() == GameMode::Spectator {
                player.camera_target_id.store(Some(entity_id.0));
                player.try_send_client_packet(&CSetCamera::new(entity_id));
                return;
            }
            send_cancellable_blocking! {{
                server;
                PlayerInteractEntityEvent::new(
                    player,
                    Arc::clone(&target),
                    action,
                    interact.target_position,
                    sneaking,
                );

                'after: {
                    if !valid_target(player, &target, &event.target) {
                        return;
                    }
                    match event.action {
                        ActionType::Attack => {
                            let config = &server.advanced_config.pvp;
                            if !config.enabled {
                                return;
                            }

                            if super::attack::is_invalid_attack_target(
                                player,
                                event.target.as_ref(),
                            ) {
                                if action == ActionType::Attack && Arc::ptr_eq(&target, &event.target)
                                {
                                    self.try_kick(&TextComponent::translate_cross(
                                        translation::java::MULTIPLAYER_DISCONNECT_INVALID_ENTITY_ATTACKED,
                                        translation::java::MULTIPLAYER_DISCONNECT_INVALID_ENTITY_ATTACKED,
                                        [],
                                    ));
                                }
                                return;
                            }

                            if let Some(player_victim) = event.target.get_player() {
                                if player_victim.living_entity.health.load() <= 0.0 {
                                    return;
                                }
                                if config.protect_creative
                                    && player_victim.gamemode.load() == GameMode::Creative
                                {
                                    world
                                        .play_sound(
                                            Sound::EntityPlayerAttackNodamage,
                                            SoundCategory::Players,
                                            &player_victim.position(),
                                        )
                                        ;
                                    return;
                                }
                            }
                            player.attack(&event.target);
                        }
                        ActionType::Interact | ActionType::InteractAt => {
                            if event.action == ActionType::InteractAt
                                && let Some(pos) = interact.target_position
                            {
                                let mut at_event = crate::plugin::api::events::player::player_interact_at_entity::PlayerInteractAtEntityEvent::new(
                                    player.clone(),
                                    entity_id.0,
                                    pos.x,
                                    pos.y,
                                    pos.z,
                                    u8::from(interact.hand.map_or(0, |h| h.0) != 0),
                                );
                                at_event = server.plugin_manager.fire_blocking(server, at_event);
                                if at_event.cancelled || !valid_target(player, &target, &event.target) {
                                    return;
                                }
                            }
                            let packet_hand = interact.hand.map_or(0, |hand| hand.0);
                            let Ok(hand) = pumpkin_util::Hand::from_packet_id(packet_hand) else {
                                return;
                            };
                            let mut stack = player.inventory().get_stack_in_hand(hand);
                            let group = stack
                                .get_use_cooldown()
                                .and_then(|c| c.cooldown_group.clone())
                                .unwrap_or_else(|| stack.item.registry_key.to_string());
                            if player.is_on_cooldown(&group) {
                                return;
                            }
                            let before = stack.clone();
                            let native_interaction =
                                event.target.interact_with_hand(player, &mut stack, hand);
                            let mut interacted = native_interaction
                                .unwrap_or_else(|| event.target.interact(player, &mut stack));
                            let item_id = before.item.id;
                            if !interacted {
                                interacted = server
                                    .item_registry
                                    .use_on_entity(&mut stack, player, event.target.clone());
                            }
                            if interacted || !stack.are_equal(&before) {
                                player.trigger_interacted_with_entity(
                                    event.target.get_entity(),
                                    &before,
                                );
                            }
                            if native_interaction.is_none() && !stack.are_equal(&before) {
                                player.increment_stat(StatisticCategory::Used, item_id as i32, 1);
                                if before.is_damageable() && stack.is_empty() {
                                    player.increment_stat(
                                        StatisticCategory::Broken,
                                        item_id as i32,
                                        1,
                                    );
                                    player.world().send_entity_status(
                                        player.get_entity(),
                                        crate::entity::equipment_break_status(
                                            &crate::entity::hand_equipment_slot(hand),
                                        ),
                                        ActorEventID::None,
                                    );
                                }
                            }
                            player.inventory().set_stack_in_hand(hand, stack);
                        }
                    }
                }
            }}
        } else {
            // Entity not found
            send_cancellable_blocking! {{
                server;
                PlayerInteractUnknownEntityEvent::new(player, entity_id.0, action);

                'after: {
                    if event.action == ActionType::Attack && entity_id.0 < FIRST_PLUGIN_ENTITY_ID {
                        error!(
                            "Player id {} interacted with entity id {}, which was not found.",
                            player.entity_id(),
                            event.entity_id
                        );
                        self.try_kick(&TextComponent::translate_cross(translation::java::MULTIPLAYER_DISCONNECT_INVALID_ENTITY_ATTACKED, translation::java::MULTIPLAYER_DISCONNECT_INVALID_ENTITY_ATTACKED, []));
                    }
                }
            }}
        }
    }
}

pub(super) fn valid_target(
    player: &Player,
    original: &Arc<dyn EntityBase>,
    target: &Arc<dyn EntityBase>,
) -> bool {
    let entity = target.get_entity();
    if entity.is_removed() {
        return false;
    }
    if Arc::ptr_eq(original, target) {
        return true;
    }
    let world = player.world();
    entity.entity_id != player.entity_id()
        && Arc::ptr_eq(&world, &entity.world.load_full())
        && world
            .get_entity_or_part(entity.entity_id)
            .is_some_and(|live| Arc::ptr_eq(&live, target))
        && target
            .get_living_entity()
            .is_none_or(crate::entity::living::LivingEntity::is_alive)
        && player.can_interact_with_entity(target.as_ref(), 1.0)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, PoisonError};

    use pumpkin_data::dimension::Dimension;
    use pumpkin_protocol::{
        VarInt,
        java::server::play::{ActionType, SAttack, SInteract},
    };

    use crate::entity::ai::test_support;
    use crate::plugin::player::player_interact_unknown_entity_event::PlayerInteractUnknownEntityEvent;
    use crate::server::Server;

    const FAKE: i32 = 0x4100_0007;
    const GONE: i32 = 123_456;

    #[derive(Default)]
    struct Seen(Mutex<Vec<(i32, ActionType)>>);

    impl crate::plugin::EventRwHandler<PlayerInteractUnknownEntityEvent> for Seen {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            event: &'a mut PlayerInteractUnknownEntityEvent,
        ) -> crate::plugin::BoxFuture<'a, ()> {
            Box::pin(async move {
                self.0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((event.entity_id, event.action));
            })
        }
    }

    enum Click {
        /// The attack packet of 26.1 and later.
        Attack,
        /// The interact packet: a use, or an attack from an older client.
        Interact(ActionType),
    }

    /// Clicks an entity the server does not have. Returns what plugins saw and whether the player
    /// was kicked.
    async fn click(
        entity_id: i32,
        click: Click,
    ) -> Result<(Vec<(i32, ActionType)>, bool), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (player, _peer) = test_support::java_sound_recipient(&server, &world, "Clicker")?;
        player.set_client_loaded(true);
        let seen = Arc::new(Seen::default());
        server.plugin_manager.register_blocking(
            Arc::clone(&seen),
            crate::plugin::EventPriority::Normal,
            None,
        );

        let client = player.client.java().ok_or("expected Java client")?;
        match click {
            Click::Attack => client.handle_attack(
                &player,
                &SAttack {
                    entity_id: VarInt(entity_id),
                },
                &server,
            ),
            Click::Interact(action) => client.handle_interact(
                &player,
                &SInteract {
                    entity_id: VarInt(entity_id),
                    r#type: VarInt(action as i32),
                    target_position: None,
                    hand: None,
                    sneaking: false,
                },
                &server,
            ),
        }
        let kicked = client.is_closed();
        let seen = std::mem::take(&mut *seen.0.lock().unwrap_or_else(PoisonError::into_inner));
        world.level.shutdown().await;
        Ok((seen, kicked))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_click_on_a_plugin_entity_reaches_plugins_and_never_kicks()
    -> Result<(), Box<dyn std::error::Error>> {
        for (sent, action) in [
            (Click::Attack, ActionType::Attack),
            (Click::Interact(ActionType::Attack), ActionType::Attack),
            (
                Click::Interact(ActionType::InteractAt),
                ActionType::InteractAt,
            ),
        ] {
            assert_eq!(click(FAKE, sent).await?, (vec![(FAKE, action)], false));
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unknown_server_entity_is_treated_as_before()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(click(GONE, Click::Attack).await?, (vec![], false));
        assert_eq!(
            click(GONE, Click::Interact(ActionType::Attack)).await?,
            (vec![(GONE, ActionType::Attack)], true)
        );
        Ok(())
    }
}
