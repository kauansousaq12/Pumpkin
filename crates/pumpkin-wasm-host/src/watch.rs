//! Says which plugin is taking long, or never came back. A thread stack shows that wasm is stuck,
//! not whose.

use std::{
    sync::{Arc, Mutex, Once, OnceLock, PoisonError, Weak},
    time::{Duration, Instant},
};

/// A call that returns after this long gets a line.
const SLOW: Duration = Duration::from_millis(100);
/// A call still running after this long gets a line while it runs.
const STUCK: Duration = Duration::from_secs(1);
/// At most one line per plugin in this long.
const QUIET: Duration = Duration::from_secs(5);

/// What one line says.
#[derive(Debug, Eq, PartialEq)]
struct Report {
    what: &'static str,
    elapsed: Duration,
}

/// The calls into one plugin that have not returned.
#[derive(Default)]
pub struct CallWatch {
    name: OnceLock<String>,
    calls: Mutex<Calls>,
}

#[derive(Default)]
struct Calls {
    next: u64,
    running: Vec<Running>,
    last_line: Option<Instant>,
}

struct Running {
    id: u64,
    what: &'static str,
    start: Instant,
    warned: bool,
}

/// Every watch still alive, for the one thread that looks for stuck calls.
static WATCHED: Mutex<Vec<Weak<CallWatch>>> = Mutex::new(Vec::new());

impl CallWatch {
    /// A watch the background thread looks at. A thread of its own, so that it still runs when
    /// wasm holds the runtime's workers.
    pub fn watched() -> Arc<Self> {
        static THREAD: Once = Once::new();
        let watch = Arc::new(Self::default());
        WATCHED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::downgrade(&watch));
        THREAD.call_once(|| {
            if let Err(error) = std::thread::Builder::new()
                .name("plugin-call-watch".to_string())
                .spawn(look_for_stuck_calls)
            {
                tracing::error!(%error, "Stuck plugin calls will not be reported");
            }
        });
        watch
    }

    pub fn set_name(&self, name: &str) {
        let _ = self.name.set(name.to_owned());
    }

    fn name(&self) -> &str {
        self.name.get().map_or("?", String::as_str)
    }

    /// Times one call, until the guard is dropped.
    pub fn start(self: &Arc<Self>, what: &'static str) -> CallGuard {
        CallGuard {
            id: self.begin(what, Instant::now()),
            watch: Arc::clone(self),
        }
    }

    fn calls(&self) -> std::sync::MutexGuard<'_, Calls> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn begin(&self, what: &'static str, now: Instant) -> u64 {
        let mut calls = self.calls();
        let id = calls.next;
        calls.next += 1;
        calls.running.push(Running {
            id,
            what,
            start: now,
            warned: false,
        });
        id
    }

    fn finish(&self, id: u64, now: Instant) -> Option<Report> {
        let mut calls = self.calls();
        let index = calls.running.iter().position(|call| call.id == id)?;
        let call = calls.running.swap_remove(index);
        let elapsed = now.saturating_duration_since(call.start);
        (elapsed > SLOW && calls.may_write(now)).then_some(Report {
            what: call.what,
            elapsed,
        })
    }

    /// The oldest call running for too long that has not had its line.
    fn stuck(&self, now: Instant) -> Option<Report> {
        let mut calls = self.calls();
        let call = calls
            .running
            .iter()
            .enumerate()
            .filter(|(_, call)| !call.warned && now.saturating_duration_since(call.start) > STUCK)
            .min_by_key(|(_, call)| call.start)
            .map(|(index, _)| index)?;
        if !calls.may_write(now) {
            return None;
        }
        let call = &mut calls.running[call];
        call.warned = true;
        Some(Report {
            what: call.what,
            elapsed: now.saturating_duration_since(call.start),
        })
    }
}

impl Calls {
    fn may_write(&mut self, now: Instant) -> bool {
        let quiet = self
            .last_line
            .is_none_or(|last| now.saturating_duration_since(last) >= QUIET);
        if quiet {
            self.last_line = Some(now);
        }
        quiet
    }
}

fn look_for_stuck_calls() {
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let watches: Vec<_> = {
            let mut watched = WATCHED.lock().unwrap_or_else(PoisonError::into_inner);
            watched.retain(|watch| watch.strong_count() > 0);
            watched.iter().filter_map(Weak::upgrade).collect()
        };
        for watch in watches {
            if let Some(Report { what, elapsed }) = watch.stuck(Instant::now()) {
                tracing::warn!(
                    "Plugin {} is still in {what} after {} ms",
                    watch.name(),
                    elapsed.as_millis()
                );
            }
        }
    }
}

pub struct CallGuard {
    watch: Arc<CallWatch>,
    id: u64,
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        if let Some(Report { what, elapsed }) = self.watch.finish(self.id, Instant::now()) {
            tracing::warn!(
                "Plugin {} took {} ms in {what}",
                self.watch.name(),
                elapsed.as_millis()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn report(what: &'static str, elapsed: Duration) -> Report {
        Report { what, elapsed }
    }

    #[test]
    fn only_a_slow_call_is_reported_when_it_returns() {
        let watch = CallWatch::default();
        let t = Instant::now();
        let quick = watch.begin("quick", t);
        let slow = watch.begin("slow", t);
        assert_eq!(watch.finish(quick, t + ms(100)), None);
        assert_eq!(
            watch.finish(slow, t + ms(150)),
            Some(report("slow", ms(150)))
        );
    }

    #[test]
    fn a_call_that_never_returns_is_reported_while_it_runs() {
        let watch = CallWatch::default();
        let t = Instant::now();
        watch.begin("task", t);
        assert_eq!(watch.stuck(t + ms(900)), None);
        assert_eq!(watch.stuck(t + ms(1100)), Some(report("task", ms(1100))));
        // Once per call, however long it stays.
        assert_eq!(watch.stuck(t + ms(60_000)), None);
    }

    #[test]
    fn one_line_per_plugin_in_five_seconds() {
        let watch = CallWatch::default();
        let t = Instant::now();
        let first = watch.begin("first", t);
        let second = watch.begin("second", t);
        watch.begin("third", t);
        assert!(watch.finish(first, t + ms(200)).is_some());
        assert_eq!(watch.finish(second, t + ms(300)), None);
        // The one still running is not lost: its line comes when the quiet time is over.
        assert_eq!(watch.stuck(t + ms(2000)), None);
        assert_eq!(watch.stuck(t + ms(5300)), Some(report("third", ms(5300))));
    }
}
