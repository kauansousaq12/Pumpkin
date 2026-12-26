//! Behaviour of ours that lives in files the upstream may replace wholesale. Git marks no
//! conflict when that happens, so these fail instead. They are kept in a file of their own.

use std::sync::Arc;

use arc_swap::ArcSwap;
use pumpkin_config::{AdvancedConfiguration, BasicConfiguration, TelemetryConfig};
use pumpkin_core::{
    data::VanillaData,
    entity::player::Player,
    net::{
        ClientPlatform, GameProfile, PacketRateLimiter, PlayerConfig,
        java::{JavaClient, pending::PendingConnection},
    },
    server::Server,
};
use pumpkin_data::{dimension::Dimension, item::Item, item_stack::ItemStack};
use pumpkin_protocol::java::client::dialog::{DialogBody as ProtocolDialogBody, DialogNBT};
use pumpkin_util::{
    GameMode, math::position::BlockPos, text::TextComponent, version::JavaMinecraftVersion,
};

use crate::{
    events::dialog::protocol_dialog_from_wasm,
    pumpkin::plugin::{
        java_dialogs::{Dialog, DialogBody, DialogType},
        player::HostPlayer,
    },
    state::PluginHostState,
};

/// A plugin sees the dimension of the place of death, not the key of its world.
#[tokio::test(flavor = "multi_thread")]
async fn the_last_death_location_names_the_dimension() -> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let basic = BasicConfiguration {
        default_level_name: folder.path().to_string_lossy().into_owned(),
        allow_nether: false,
        allow_end: false,
        ..Default::default()
    };
    let mut advanced = AdvancedConfiguration::default();
    advanced.update_checker.enabled = false;
    advanced.networking.bedrock.enabled = false;
    let server = Server::new(
        basic,
        advanced,
        TelemetryConfig::default(),
        VanillaData::default(),
        Vec::new(),
    )
    .await?;
    let arena = server.create_world("arena".into(), Dimension::OVERWORLD);

    let (transport, _peer) = tokio::io::duplex(65536);
    let (read, write) = tokio::io::split(transport);
    let pending = PendingConnection::from_transport(
        Box::new(read),
        Box::new(write),
        "127.0.0.1:25565".parse()?,
        0,
        PacketRateLimiter::new(false, 0.0, 0.0),
        Arc::downgrade(&server),
    );
    let profile = GameProfile {
        id: uuid::Uuid::new_v4(),
        name: "Fallen".into(),
        properties: ArcSwap::from_pointee(Vec::new()),
        profile_actions: None,
    };
    let client = JavaClient::from_pending(pending, profile.clone(), PlayerConfig::default());
    let player = Arc::new(Player::new(
        Arc::new(ClientPlatform::Java(client)),
        profile,
        PlayerConfig::default(),
        &arena,
        GameMode::Survival,
    ));
    *player
        .last_death_location
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some((arena.world_key().into(), BlockPos::new(1, 64, 2)));

    let mut state = PluginHostState::new();
    let resource = state.add(player)?;
    let (dimension, _) =
        HostPlayer::get_last_death_location(&mut state, resource)?.ok_or("No death location")?;

    assert_ne!(arena.world_key(), "minecraft:overworld");
    assert_eq!(dimension, "minecraft:overworld");
    server.shutdown().await;
    Ok(())
}

/// An item in the body of a plugin's dialog reaches the packet.
#[test]
fn a_dialog_body_keeps_its_item() -> Result<(), Box<dyn std::error::Error>> {
    let mut state = PluginHostState::new();
    let title = state.add(TextComponent::text("title"))?;
    let item = state.add(Arc::new(tokio::sync::Mutex::new(ItemStack::new(
        3,
        &Item::DIAMOND,
    ))))?;
    let dialog = Dialog {
        title,
        type_: DialogType::Notice,
        body: vec![DialogBody::Item(item)],
        inputs: Vec::new(),
        buttons: Vec::new(),
        links: Vec::new(),
        after_action: None,
        can_close_with_escape: true,
        external_title: None,
    };

    let protocol = protocol_dialog_from_wasm(&state, &dialog);
    let Some(ProtocolDialogBody::Item { item }) = protocol.body.first() else {
        return Err("the body lost its item".into());
    };
    assert_eq!((item.item, item.item_count), (&Item::DIAMOND, 3));
    let mut bytes = Vec::new();
    DialogNBT::from_dialog(&protocol)
        .write_packet_data(&mut bytes, &JavaMinecraftVersion::V_26_4)?;
    let id = b"minecraft:diamond";
    assert!(bytes.windows(id.len()).any(|window| window == id));
    Ok(())
}
