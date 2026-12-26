//! Moves the player from a plugin while the same plugin blocks on the events the move fires.

use pumpkin_plugin_api::{
    Context, EventPriority, Player, Plugin, PluginMetadata, Server,
    command::{Command, CommandError, CommandNode, CommandSender, ConsumedArgs},
    commands::CommandHandler,
    events::{
        EventHandler, EventRef, PlayerJoinEvent, PlayerRespawnEvent, PlayerTeleportEvent,
    },
    permission::{Permission, PermissionDefault},
    register_plugin,
};

async fn move_to(server: &Server, player: &Player, dimension: &str) {
    let Some(world) = server.get_world_by_name(dimension) else {
        tracing::error!("moves: no world {dimension}");
        return;
    };
    player
        .teleport_world(world, (0.5, 100.0, 0.5), None, None)
        .await;
}

struct Join;
impl EventHandler<PlayerJoinEvent> for Join {
    async fn handle(&self, server: Server, event: EventRef<'_, PlayerJoinEvent>) {
        let Ok(data) = event.get() else { return };
        move_to(&server, &data.player, "minecraft:the_nether").await;
        tracing::info!("moves: done inside a blocking event");
    }
}

struct Teleport;
impl EventHandler<PlayerTeleportEvent> for Teleport {
    async fn handle(&self, _: Server, _: EventRef<'_, PlayerTeleportEvent>) {
        tracing::info!("moves: saw teleport");
    }
}

struct Respawn;
impl EventHandler<PlayerRespawnEvent> for Respawn {
    async fn handle(&self, _: Server, _: EventRef<'_, PlayerRespawnEvent>) {
        tracing::info!("moves: saw respawn");
    }
}

struct Back;
impl CommandHandler for Back {
    async fn handle(
        &self,
        sender: CommandSender,
        server: Server,
        _: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        if let Some(player) = sender.as_player() {
            move_to(&server, &player, "minecraft:overworld").await;
            tracing::info!("moves: done from a command");
        }
        Ok(1)
    }
}

struct Again;
impl CommandHandler for Again {
    async fn handle(
        &self,
        sender: CommandSender,
        _: Server,
        _: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        if let Some(player) = sender.as_player() {
            player.respawn().await;
            tracing::info!("moves: done respawning");
        }
        Ok(1)
    }
}

struct Moves;
impl Plugin for Moves {
    fn new() -> Self {
        Self
    }

    fn metadata(&self) -> PluginMetadata {
        PluginMetadata {
            name: "moves".into(),
            version: "0.1.0".into(),
            authors: Vec::new(),
            description: "Test fixture".into(),
            dependencies: Vec::new(),
            permissions: Vec::new(),
        }
    }

    async fn on_load(&self, context: Context) -> pumpkin_plugin_api::Result<()> {
        context.register_event_handler::<PlayerJoinEvent, _>(Join, EventPriority::Normal, true);
        context.register_event_handler::<PlayerTeleportEvent, _>(
            Teleport,
            EventPriority::Normal,
            true,
        );
        context.register_event_handler::<PlayerRespawnEvent, _>(
            Respawn,
            EventPriority::Normal,
            true,
        );
        context.register_permission(&Permission {
            node: "moves:use".into(),
            description: "Use the test command".into(),
            default: PermissionDefault::Allow,
            children: Vec::new(),
        })?;
        let command = Command::new(&["moves".to_string()], "Test fixture")
            .then(CommandNode::literal("back").execute(Back))
            .then(CommandNode::literal("again").execute(Again));
        context.register_command(command, "moves:use".into()).await;
        Ok(())
    }
}

register_plugin!(Moves);
