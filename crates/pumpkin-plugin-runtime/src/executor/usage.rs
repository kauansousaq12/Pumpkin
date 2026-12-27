use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    sync::atomic::{AtomicU64, Ordering},
    task::{Context, Poll},
    time::{Duration, Instant},
};

/// What one plugin's Store has used since it was loaded. A reload starts over.
#[derive(Clone, Copy, Debug, Default)]
pub struct StoreUsage {
    /// Time the Store held a thread: guest code and the synchronous part of the host functions it
    /// called, events, tasks, commands and background guest tasks alike. Waiting (HTTP, timers,
    /// the server answering later) does not count. Much of it happens outside the tick, so it is
    /// not a share of the MSPT and the sum over the plugins can exceed it.
    ///
    /// Left out: loading the component (before the Store has a driver), host work handed to other
    /// threads, and native plugins, whose exports run on their own pool.
    pub busy: Duration,
    /// Guest calls accepted: events, tasks, commands.
    pub calls: u64,
}

#[derive(Default)]
pub(super) struct UsageCounter {
    busy_nanos: AtomicU64,
    calls: AtomicU64,
}

impl UsageCounter {
    pub(super) fn add_call(&self) {
        self.calls.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn read(&self) -> StoreUsage {
        StoreUsage {
            busy: Duration::from_nanos(self.busy_nanos.load(Ordering::Relaxed)),
            calls: self.calls.load(Ordering::Relaxed),
        }
    }
}

/// Times every poll of the Store driver. All guest code of a Store runs inside those polls, so
/// this one place sees all of it, and a pending poll returns at once, so waiting costs nothing.
pub(super) struct Timed<F> {
    future: Pin<Box<F>>,
    counter: Arc<UsageCounter>,
}

impl<F> Timed<F> {
    pub(super) fn new(future: F, counter: Arc<UsageCounter>) -> Self {
        Self {
            future: Box::pin(future),
            counter,
        }
    }
}

impl<F: Future> Future for Timed<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<F::Output> {
        let start = Instant::now();
        let output = self.future.as_mut().poll(context);
        // u64 nanoseconds hold 584 years.
        self.counter
            .busy_nanos
            .fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
        output
    }
}
