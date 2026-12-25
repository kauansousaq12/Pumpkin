use std::sync::Arc;

use futures::future::BoxFuture;
use pumpkin_data::{item::Item, item_stack::ItemStack, packet::CURRENT_MC_VERSION};
use pumpkin_protocol::{
    MultiVersionJavaPacket,
    java::{
        client::play::{CKeepAlive, CSetContainerContent},
        packet_decoder::TCPNetworkDecoder,
    },
};

use crate::{
    entity::ai::test_support,
    plugin::{
        Cancellable, EventRwHandler, Payload,
        api::events::{
            EventPriority,
            player::{
                player_drop_item::PlayerDropItemEvent, player_swap_hands::PlayerSwapHandItemsEvent,
            },
        },
    },
    server::Server,
};

struct Cancel;

impl<E: Payload + Cancellable> EventRwHandler<E> for Cancel {
    fn handle<'a>(&'a self, _server: &'a Arc<Server>, event: &'a mut E) -> BoxFuture<'a, ()> {
        event.set_cancelled(true);
        Box::pin(std::future::ready(()))
    }
}

/// The client predicts both actions, so a cancel has to send the inventory back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_drop_and_hand_swap_resend_the_inventory()
-> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let server = test_support::server(&folder).await?;
    let world = server.get_world_from_dimension(&pumpkin_data::dimension::Dimension::OVERWORLD);
    let (player, peer) = test_support::java_sound_recipient(&server, &world, "cancel")?;
    server
        .plugin_manager
        .register_blocking::<PlayerDropItemEvent, _>(Arc::new(Cancel), EventPriority::Normal, None);
    server
        .plugin_manager
        .register_blocking::<PlayerSwapHandItemsEvent, _>(
            Arc::new(Cancel),
            EventPriority::Normal,
            None,
        );
    // The join sequence does this; it is what lets the screen send packets.
    player
        .screen_handler_sync_handler
        .store_player(player.clone());
    player.on_screen_handler_opened(&player.player_screen_handler);
    player
        .inventory()
        .set_held_item(ItemStack::new(5, &Item::DIAMOND));

    let client = player.client.java().ok_or("Expected Java client")?;
    let mut decoder = TCPNetworkDecoder::new(tokio::io::BufReader::new(peer));
    for (marker, swap) in [(1, false), (2, true)] {
        assert!(client.try_send_packet(&CKeepAlive::new(marker)));
        test_support::read_java_packets_through_marker(&mut decoder, CURRENT_MC_VERSION, marker)
            .await?;

        if swap {
            player.swap_item();
        } else {
            player.drop_held_item(false);
        }

        assert!(client.try_send_packet(&CKeepAlive::new(marker + 10)));
        let packets = test_support::read_java_packets_through_marker(
            &mut decoder,
            CURRENT_MC_VERSION,
            marker + 10,
        )
        .await?;
        assert!(
            packets
                .iter()
                .any(|p| p.id == CSetContainerContent::to_id(CURRENT_MC_VERSION)),
            "no resend, swap: {swap}"
        );
        assert_eq!(player.inventory().held_item().item_count, 5);
    }

    server.shutdown().await;
    Ok(())
}
