use std::time::Duration;

/// What one plugin's Store has used since it was loaded. A reload starts over.
#[derive(Clone, Copy, Debug, Default)]
pub struct StoreUsage {
    /// Time the Store held a thread: guest code and the synchronous part of the host functions it
    /// called. Waiting (HTTP, timers, the server answering later) does not count. It covers all of
    /// the plugin's work, inside the tick or not, so it is not a share of the MSPT and the sum over
    /// the plugins can exceed it.
    pub busy: Duration,
    /// Guest calls accepted: events, tasks, commands.
    pub calls: u64,
}
