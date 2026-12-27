//! Server side checks of the position a client claims, as vanilla `handleMovePlayer` does them.
//! Pure functions and the per tick state; `client_move.rs` gathers the inputs and applies the answer.

use std::time::{Duration, Instant};

use pumpkin_util::math::vector3::Vector3;

/// Vanilla allows 100 squared blocks per move, 300 while gliding.
const LIMIT_SQ: f64 = 100.0;
const GLIDING_LIMIT_SQ: f64 = 300.0;
/// Vanilla "moved wrongly": squared blocks between the claimed and the collided position.
const COLLIDED_SQ: f64 = 0.0625;
/// The most silent ticks a burst of moves is credited for: one second of lag.
const MAX_QUIET: u32 = 20;
/// How long a client takes to walk the push the server already made.
const PUSH_TIME: Duration = Duration::from_secs(1);

/// What the checks remember about one player.
#[derive(Default)]
pub struct MoveState {
    pub window: MoveWindow,
    pub speed: SpeedWindow,
    /// Until when the speed average is skipped: a push, a flight or a jump of position.
    excused: Option<Instant>,
    /// Refused or reported moves since joining.
    pub count: u32,
    pub last_report: Option<Instant>,
    /// Where the last pushes started and ended, and until when the client may be between.
    pushed: Option<(Vector3<f64>, Vector3<f64>, Instant)>,
}

impl MoveState {
    /// Before a client move from `current`.
    pub fn before_move(&mut self, current: Vector3<f64>) {
        if current != self.window.last {
            self.speed.clear();
        }
        self.window.follow(current);
    }

    /// The server's tick starts with the player at `position`.
    pub fn tick(&mut self, position: Vector3<f64>) {
        if position != self.window.last {
            self.speed.clear();
        }
        self.window.end_tick();
        self.window.restart(position);
    }

    /// The server pushed the player from `from` to `to`.
    pub fn push(&mut self, now: Instant, from: Vector3<f64>, to: Vector3<f64>) {
        let start = self
            .pushed
            .filter(|&(.., until)| now < until)
            .map_or(from, |(start, ..)| start);
        self.pushed = Some((start, to, now + PUSH_TIME));
    }

    /// Whether `target` lies on the way of a push the client may still be walking.
    #[must_use]
    pub fn in_push(&self, now: Instant, target: Vector3<f64>) -> bool {
        self.pushed.is_some_and(|(from, to, until)| {
            let within = |a: f64, b: f64, x: f64| x >= a.min(b) - 0.25 && x <= a.max(b) + 0.25;
            now < until
                && within(from.x, to.x, target.x)
                && within(from.y, to.y, target.y)
                && within(from.z, to.z, target.z)
        })
    }

    /// Momentum the client may keep for a while: no speed average for 3 s.
    pub fn excuse(&mut self, now: Instant) {
        self.excused = Some(now + Duration::from_secs(3));
        self.speed.clear();
    }

    #[must_use]
    pub fn is_excused(&self, now: Instant) -> bool {
        self.excused.is_some_and(|until| now < until)
    }

    /// Counts a bad move; true when it is time to write a line, at most one per 10 s.
    pub fn report(&mut self, now: Instant) -> bool {
        self.count += 1;
        let due = self
            .last_report
            .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(10));
        if due {
            self.last_report = Some(now);
        }
        due
    }
}

/// Average horizontal speed over about 1.5 s, in blocks per second. Only reported.
#[derive(Default)]
pub struct SpeedWindow {
    start: Option<Instant>,
    distance: f64,
    limit: f64,
}

impl SpeedWindow {
    pub const fn clear(&mut self) {
        self.start = None;
    }

    /// Counts a move of `distance` blocks under `limit`. At the end of a window, the
    /// average speed and the limit, when the speed is over it.
    pub fn add(&mut self, now: Instant, distance: f64, limit: f64) -> Option<(f64, f64)> {
        let Some(start) = self.start else {
            // The first move only opens the window: its distance took unknown time.
            self.start = Some(now);
            self.distance = 0.0;
            self.limit = limit;
            return None;
        };
        self.distance += distance;
        self.limit = self.limit.max(limit);
        let seconds = now.duration_since(start).as_secs_f64();
        if seconds < 1.5 {
            return None;
        }
        let (speed, limit) = (self.distance / seconds, self.limit);
        self.start = Some(now);
        self.distance = 0.0;
        self.limit = 0.0;
        (speed > limit).then_some((speed, limit))
    }
}

/// The most blocks per second the movement speed attribute explains, with slack.
#[must_use]
pub fn speed_limit(attribute: f64, on_ice: bool) -> f64 {
    // Walking at attribute 0.1 is 4.317 blocks per second; jumping adds up to 30%.
    let ice = if on_ice { 3.0 } else { 1.0 };
    attribute * 43.17 * 1.3 * 1.25 * ice
}

/// Start of the current tick and how many moves arrived in it.
#[derive(Clone, Copy, Default)]
pub struct MoveWindow {
    pub first_good: Vector3<f64>,
    pub packets: u32,
    /// Ticks without a move from the client, spent by the moves that arrive late.
    quiet: u32,
    /// Where the last client move left the player. Anywhere else means the server moved them.
    last: Vector3<f64>,
}

impl MoveWindow {
    /// The server itself put the player at `position`: at the tick, or by moving them.
    pub const fn restart(&mut self, position: Vector3<f64>) {
        self.first_good = position;
        self.packets = 0;
        self.last = position;
    }

    /// A tick ends: with no move it may be lag, and its moves come later.
    pub fn end_tick(&mut self) {
        self.quiet = if self.packets == 0 {
            (self.quiet + 1).min(MAX_QUIET)
        } else {
            self.quiet.saturating_sub(self.packets)
        };
    }

    /// Counts a vehicle move and tells how many it may stand for: more than one only
    /// when they were held back.
    pub const fn count_late(&mut self) -> u32 {
        self.packets = self.packets.saturating_add(1);
        if self.packets <= self.quiet {
            self.packets
        } else {
            1
        }
    }

    /// Before a client move: a teleport, a push or a new world since the last one restarts.
    pub fn follow(&mut self, current: Vector3<f64>) {
        if current != self.last {
            self.restart(current);
        }
    }

    /// The client's move, or a correction of it, left the player at `position`.
    pub const fn leave_at(&mut self, position: Vector3<f64>) {
        self.last = position;
    }

    /// Counts one move and tells whether `target` is further than the moves so far allow.
    pub fn too_fast(
        &mut self,
        target: Vector3<f64>,
        velocity: Vector3<f64>,
        gliding: bool,
    ) -> bool {
        self.packets = self.packets.saturating_add(1);
        // A burst does not multiply the allowance, unless silence came before it.
        let packets = if self.packets > self.quiet.max(5) {
            1
        } else {
            self.packets
        };
        let limit = if gliding { GLIDING_LIMIT_SQ } else { LIMIT_SQ };
        (target - self.first_good).length_squared() - velocity.length_squared()
            > limit * f64::from(packets)
    }
}

/// Whether the server's collision stopped the player short of where the client says it went.
#[must_use]
pub fn collided(requested: Vector3<f64>, allowed: Vector3<f64>) -> bool {
    let mut difference = requested - allowed;
    // Vanilla forgives half a block of height: steps and slabs.
    if difference.y.abs() <= 0.5 + 1.0e-9 {
        difference.y = 0.0;
    }
    difference.length_squared() > COLLIDED_SQ
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn v(x: f64, y: f64, z: f64) -> Vector3<f64> {
        Vector3::new(x, y, z)
    }

    fn window() -> MoveWindow {
        let mut w = MoveWindow::default();
        w.restart(v(0.0, 64.0, 0.0));
        w
    }

    #[test]
    fn one_move_of_ten_blocks_passes_and_more_does_not() {
        assert!(!window().too_fast(v(10.0, 64.0, 0.0), v(0.0, 0.0, 0.0), false));
        assert!(window().too_fast(v(10.1, 64.0, 0.0), v(0.0, 0.0, 0.0), false));
    }

    #[test]
    fn gliding_and_server_velocity_allow_more() {
        assert!(!window().too_fast(v(17.0, 64.0, 0.0), v(0.0, 0.0, 0.0), true));
        assert!(window().too_fast(v(18.0, 64.0, 0.0), v(0.0, 0.0, 0.0), true));
        assert!(!window().too_fast(v(10.5, 64.0, 0.0), v(4.0, 0.0, 0.0), false));
    }

    #[test]
    fn distance_adds_up_over_the_moves_of_one_tick() {
        let mut w = window();
        let zero = v(0.0, 0.0, 0.0);
        assert!(!w.too_fast(v(9.0, 64.0, 0.0), zero, false));
        assert!(!w.too_fast(v(14.0, 64.0, 0.0), zero, false));
        // Third move: the limit is the square root of 300.
        assert!(w.too_fast(v(18.0, 64.0, 0.0), zero, false));
    }

    #[test]
    fn more_than_five_moves_in_a_tick_count_as_one() {
        let mut w = window();
        let zero = v(0.0, 0.0, 0.0);
        for _ in 0..5 {
            assert!(!w.too_fast(v(1.0, 64.0, 0.0), zero, false));
        }
        assert!(w.too_fast(v(11.0, 64.0, 0.0), zero, false));
    }

    #[test]
    fn restart_moves_the_origin_and_forgets_the_count() {
        let mut w = window();
        let zero = v(0.0, 0.0, 0.0);
        assert!(!w.too_fast(v(9.0, 64.0, 0.0), zero, false));
        w.restart(v(500.0, 64.0, 0.0));
        assert_eq!(w.packets, 0);
        assert!(!w.too_fast(v(509.0, 64.0, 0.0), zero, false));
    }

    #[test]
    fn only_a_move_by_the_server_restarts() {
        let mut w = window();
        let zero = v(0.0, 0.0, 0.0);
        assert!(!w.too_fast(v(9.0, 64.0, 0.0), zero, false));
        w.leave_at(v(9.0, 64.0, 0.0));
        w.follow(v(9.0, 64.0, 0.0));
        assert_eq!(w.packets, 1);
        w.follow(v(80.0, 64.0, 0.0));
        assert_eq!((w.packets, w.first_good), (0, v(80.0, 64.0, 0.0)));
    }

    #[test]
    fn sprint_jumping_fits_the_limit_and_ice_allows_more() {
        // Vanilla: sprinting is attribute 0.13 and sprint jumping about 7.13 blocks per second.
        assert!(speed_limit(0.13, false) > 7.13 && speed_limit(0.13, false) < 10.0);
        assert!(speed_limit(0.13, true) > 16.0);
    }

    #[test]
    fn only_a_whole_window_over_the_limit_is_reported() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut fast = SpeedWindow::default();
        assert_eq!(fast.add(at(0), 5.0, 9.0), None);
        assert_eq!(fast.add(at(1000), 12.0, 9.0), None);
        assert_eq!(fast.add(at(2000), 12.0, 9.0), Some((12.0, 9.0)));

        let mut honest = SpeedWindow::default();
        honest.add(at(0), 0.0, 9.0);
        // A burst after a stall averages out over the window.
        assert_eq!(honest.add(at(2000), 14.0, 9.0), None);

        let mut cleared = SpeedWindow::default();
        cleared.add(at(0), 0.0, 9.0);
        cleared.clear();
        assert_eq!(cleared.add(at(2000), 100.0, 9.0), None);
    }

    #[test]
    fn the_highest_limit_of_the_window_counts() {
        let start = Instant::now();
        let mut window = SpeedWindow::default();
        window.add(start, 0.0, 9.0);
        window.add(start + Duration::from_millis(100), 1.0, 30.0);
        assert_eq!(window.add(start + Duration::from_secs(2), 30.0, 9.0), None);
    }

    #[test]
    fn a_burst_after_silence_is_allowed_for() {
        let from = Vector3::new(0.0, 64.0, 0.0);
        let still = Vector3::default();
        let far = Vector3::new(32.0, 64.0, 0.0);
        let mut window = MoveWindow::default();
        for _ in 0..20 {
            window.end_tick();
            window.restart(from);
        }
        for _ in 0..19 {
            assert!(!window.too_fast(from, still, true));
        }
        assert!(!window.too_fast(far, still, true), "20 ticks of moves at once");

        // Without the silence, a burst counts as one move.
        window.end_tick();
        window.restart(from);
        for _ in 0..19 {
            window.too_fast(from, still, true);
        }
        assert!(window.too_fast(far, still, true));
    }

    #[test]
    fn the_rest_of_a_burst_is_allowed_for_in_the_next_tick() {
        let from = Vector3::new(0.0, 64.0, 0.0);
        let still = Vector3::default();
        let mut window = MoveWindow::default();
        for _ in 0..20 {
            window.end_tick();
            window.restart(from);
        }
        for _ in 0..12 {
            assert!(!window.too_fast(from, still, false));
        }
        window.end_tick();
        window.restart(from);
        for _ in 0..7 {
            assert!(!window.too_fast(from, still, false));
        }
        assert!(!window.too_fast(Vector3::new(25.0, 64.0, 0.0), still, false));
    }

    #[test]
    fn a_step_of_exactly_half_a_block_is_forgiven() {
        // At the very edge of a slab the server may step up where the client has not yet.
        let flat = Vector3::new(0.2, 0.0, 0.0);
        assert!(!collided(flat, Vector3::new(0.2, 0.5, 0.0)));
        assert!(!collided(flat, Vector3::new(0.2, -0.5, 0.0)));
        assert!(collided(flat, Vector3::new(0.2, 0.6, 0.0)));
    }

    #[test]
    fn collision_ignores_small_differences_and_height() {
        let from = v(3.0, 64.0, 0.0);
        assert!(!collided(from, v(2.8, 64.0, 0.0)));
        assert!(collided(from, v(2.7, 64.0, 0.0)));
        assert!(!collided(from, v(3.0, 63.6, 0.0)));
        assert!(collided(from, v(3.0, 63.0, 0.0)));
    }
}
