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

impl CallWatch {
    fn begin(&self, what: &'static str, now: Instant) -> u64 {
        let _ = (what, now);
        0
    }

    fn finish(&self, id: u64, now: Instant) -> Option<Report> {
        let _ = (id, now);
        None
    }

    fn stuck(&self, now: Instant) -> Option<Report> {
        let _ = now;
        None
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
