//! Save points, see [`Context::on_save_point`].

use std::sync::Arc;

use super::{
    EVENT_HANDLERS, ErasedEventHandler, Event, EventKind, EventPriority, SavePointFinishedEvent,
    SavePointStartedEvent,
};
use crate::{Context, Server, registry::LocalBoxFuture};

/// Follows the save points of the server.
pub trait SavePointHandler: Send + Sync + 'static {
    /// Every point must be answered with `Server::confirm_save_point`, or it fails.
    ///
    /// The world is stopped: read here what has to match the chunks on disk. No tick runs and
    /// no packet is handled until this returns and the chunks are copied.
    fn started(&self, server: Server, number: u64, nonce: u64) -> impl Future<Output = ()>;

    /// Called once per started point. `error` is `None` when the point is on disk.
    fn finished(
        &self,
        server: Server,
        number: u64,
        nonce: u64,
        error: Option<String>,
    ) -> impl Future<Output = ()>;
}

struct Started<H>(Arc<H>);
struct Finished<H>(Arc<H>);

impl<H: SavePointHandler> ErasedEventHandler for Started<H> {
    fn handle_erased<'a>(&'a self, server: Server, event: &'a Event) -> LocalBoxFuture<'a, ()> {
        Box::pin(async move {
            if let Ok(point) = SavePointStartedEvent::get(event) {
                self.0.started(server, point.number, point.nonce).await;
            }
        })
    }
}

impl<H: SavePointHandler> ErasedEventHandler for Finished<H> {
    fn handle_erased<'a>(&'a self, server: Server, event: &'a Event) -> LocalBoxFuture<'a, ()> {
        Box::pin(async move {
            if let Ok(point) = SavePointFinishedEvent::get(event) {
                self.0
                    .finished(server, point.number, point.nonce, point.error)
                    .await;
            }
        })
    }
}

impl Context {
    /// Registers `handler` for the start and the end of every save point.
    pub fn on_save_point<H>(&self, handler: H)
    where
        H: SavePointHandler,
    {
        let handler = Arc::new(handler);
        let started = EVENT_HANDLERS.register(Arc::new(Started(handler.clone())));
        let finished = EVENT_HANDLERS.register(Arc::new(Finished(handler)));
        for (id, event_type) in [
            (started, SavePointStartedEvent::EVENT_TYPE),
            (finished, SavePointFinishedEvent::EVENT_TYPE),
        ] {
            self.register_event(id, event_type, EventPriority::Normal, true);
        }
    }
}
