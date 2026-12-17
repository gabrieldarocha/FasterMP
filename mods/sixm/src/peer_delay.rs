//! Each other player's own playback delay.
//!
//! Puppets play [`DELAY`] (100 ms) behind the sender's clock as the median
//! state sets it: room for one state every 50 ms plus 50 ms to spare. A
//! player whose states come late now and then, or seldom (a game under
//! 20 fps sends as often as it draws), used up that room and was guessed
//! ahead of what had come, then pulled back at the next state.
//!
//! Here each player's room is measured from their own states: their own send
//! interval, plus room for lateness: how much later than the median the
//! 90th percentile of their states came (arrival less their clock, so the
//! two clocks' offset drops out), and 10 ms, or the old 50 ms if that is
//! more. It never goes under [`DELAY`] or over [`MOST`], grows fast
//! ([`RISE`]) and shrinks slowly ([`FALL`]), so a late burst is covered at
//! once and the copy isn't hurried on the moment the line is quiet again.
//!
//! It takes over the cut for slow senders (#452): a steady sender at 7 fps
//! gets the same 93 ms, but all of it now (the cut came off the lead, so a
//! player with a small lead got little of it). The lead's own cap for uneven
//! arrivals ([`super::lead_parts`]) stays; what it took is not counted twice.
//!
//! `SIXM_PEER_DELAY=0` turns it off: every player plays at the old timing.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use larp_net::PlayerState;

use super::DELAY;

/// The most a player is played behind (ms): past this, guessing errs less
/// than lagging (a still player's states come every 250 ms at most, and the
/// pose playback's room stops at 245 ms).
pub(super) const MOST: f64 = 250.0;
/// How fast the delay grows: ms per ms (the copy plays at 0.85 times speed
/// meanwhile, the pose playback's slowest).
pub(super) const RISE: f64 = 0.15;
/// How fast it shrinks: ms per ms (1.03 times speed, too little to see).
pub(super) const FALL: f64 = 0.03;
/// States measured, newest kept: about three seconds of a 20 Hz sender.
const RING: usize = 64;
/// Fewer states than this say nothing yet: the delay stays at [`DELAY`].
const FIRST: usize = 8;
/// The usual send interval (ms), and the room for lateness on top of it
/// [`DELAY`] has.
const SEND_MS: f64 = 50.0;
const SPARE_MS: f64 = 50.0;
/// Room past the 90th percentile of lateness (ms).
const MARGIN_MS: f64 = 10.0;
/// Our own frames this far apart (ms) are a hitch here: the states that came
/// in it were stamped late by us, not by the network, and are not measured.
pub(super) const HITCH_MS: u64 = 150;
/// A lateness this far from the ring's least (ms) is a new clock (the
/// sender restarted its game): the ring starts again.
const NEW_CLOCK_MS: f64 = 1000.0;
/// A state at under this speed (m/s) is still: a server sends a still
/// player's less often (`idle_heartbeat`), which is no slow sender.
const STILL: f32 = 0.3;

/// On unless `SIXM_PEER_DELAY=0`.
pub(super) fn on() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var("SIXM_PEER_DELAY").as_deref() != Ok("0"));
    *ON
}

/// Drops the delays of players no longer on the server.
pub(super) fn forget_gone(delays: &mut BTreeMap<u32, PeerDelay>, here: impl Fn(u32) -> bool) {
    delays.retain(|id, _| here(*id));
}

#[derive(Clone, Copy)]
struct Sample {
    /// The sender's clock (ms).
    time: u32,
    /// Arrival here less the sender's clock (ms), from [`PeerDelay::base`].
    late: f64,
    moving: bool,
}

/// One player's measured delay. Kept by player id for as long as they are on
/// the server, beside (not in) their copy, which is made again now and then.
#[derive(Default)]
pub(super) struct PeerDelay {
    ring: VecDeque<Sample>,
    /// The arrivals are counted from here.
    base: Option<Instant>,
    /// The newest state measured: when it came, and its clock.
    seen: Option<(Instant, u32)>,
    /// The delay in use (ms) and when it was worked out.
    shown: Option<(Instant, f64)>,
}

impl PeerDelay {
    /// Takes in the states of `history` not seen yet and gives how much later
    /// than [`DELAY`] to play this player now. `hitch` is our last frame
    /// before this one when they were [`HITCH_MS`] or more apart: states that
    /// came after it are not measured. `taken` is what the lead's cap for
    /// uneven arrivals already took off.
    pub(super) fn update(&mut self, history: &VecDeque<(PlayerState, Instant)>, now: Instant, hitch: Option<Instant>, taken: Duration) -> Duration {
        for (s, at) in history {
            // Two states may come in one instant: then the sender's clock tells.
            if self.seen.is_some_and(|(seen, time)| *at < seen || (*at == seen && s.time <= time)) { continue; }
            self.seen = Some((*at, s.time));
            if hitch.is_some_and(|h| *at > h) { continue; }
            let base = *self.base.get_or_insert(*at);
            let arrival = at.saturating_duration_since(base).as_secs_f64() * 1000.0;
            let late = arrival - f64::from(s.time);
            if self.ring.iter().map(|r| r.late).reduce(f64::min).is_some_and(|least| (late - least).abs() > NEW_CLOCK_MS) {
                self.ring.clear();
            }
            let moving = s.speed.abs() > STILL || s.velocity[0].hypot(s.velocity[1]).hypot(s.velocity[2]) > STILL;
            self.ring.push_back(Sample { time: s.time, late, moving });
            if self.ring.len() > RING { self.ring.pop_front(); }
        }
        let want = self.wanted(taken.as_secs_f64() * 1000.0);
        let floor = DELAY.as_secs_f64() * 1000.0;
        let next = match self.shown {
            Some((at, was)) => {
                // A hitch of ours moves it by no more than a frame's worth.
                let dt = now.saturating_duration_since(at).min(Duration::from_millis(100)).as_secs_f64() * 1000.0;
                was + (want - was).clamp(-FALL * dt, RISE * dt)
            }
            None => floor,
        };
        self.shown = Some((now, next));
        Duration::from_secs_f64((next - floor).max(0.0) / 1000.0)
    }

    /// The delay (ms) the measured states ask for, between [`DELAY`] and
    /// [`MOST`].
    fn wanted(&self, taken_ms: f64) -> f64 {
        let floor = DELAY.as_secs_f64() * 1000.0;
        if self.ring.len() < FIRST { return floor; }
        let mut late: Vec<f64> = self.ring.iter().map(|s| s.late).collect();
        late.sort_by(f64::total_cmp);
        let at = |q: usize| late[(late.len() - 1) * q / 100];
        // Our clock sits on the median: room is needed for how much later
        // than that the late ones come, less what the lead gave up for it.
        let spread = (at(90) - at(50) - taken_ms).max(0.0);
        let mut gaps: Vec<u32> = self.ring.iter().zip(self.ring.iter().skip(1))
            .filter(|(_, b)| b.moving)
            .map(|(a, b)| b.time.wrapping_sub(a.time))
            .filter(|g| *g > 0 && *g < 2000)
            .collect();
        let every = if gaps.len() < 4 { SEND_MS } else {
            gaps.sort_unstable();
            f64::from(gaps[gaps.len() / 2])
        };
        (every + SPARE_MS.max(spread + MARGIN_MS)).clamp(floor, MOST)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration { Duration::from_millis(n) }

    fn moving(time: u32) -> PlayerState {
        PlayerState { time, speed: 6.0, velocity: [6.0, 0.0, 0.0], ..PlayerState::default() }
    }

    /// `n` states of a moving sender every `every` ms, state `i` coming
    /// `late(i)` ms after it was sent. The client keeps states in the order
    /// they came, so `late` may drop by at most `every` from one to the next.
    fn states(start: Instant, n: u32, every: u32, late: impl Fn(u32) -> u32) -> VecDeque<(PlayerState, Instant)> {
        (0..n).map(|i| (moving(i * every), start + ms(u64::from(i * every + late(i))))).collect()
    }

    /// A stall now and then: one state in 18 is held up so that it and the
    /// three after it come 120 ms late, then the line catches up (70, 20).
    fn stalls(i: u32) -> u32 {
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 120, 120, 120, 120, 70, 20][(i % 18) as usize]
    }

    /// `states` played out frame by frame (60 fps) for ten seconds: the
    /// delay over [`DELAY`] (ms) at the end.
    fn run(every: u32, late: impl Fn(u32) -> u32) -> f64 {
        let start = Instant::now();
        let all = states(start, 10_000 / every, every, late);
        let mut d = PeerDelay::default();
        let mut history = VecDeque::new();
        let mut next = 0;
        let mut out = Duration::ZERO;
        for frame in 0..600u64 {
            let now = start + ms(frame * 16);
            while next < all.len() && all[next].1 <= now {
                history.push_back(all[next]);
                if history.len() > 40 { history.pop_front(); }
                next += 1;
            }
            out = d.update(&history, now, None, Duration::ZERO);
        }
        out.as_secs_f64() * 1000.0
    }

    #[test]
    fn a_steady_player_stays_at_the_floor() {
        assert_eq!(run(50, |_| 0), 0.0);
        // A little jitter is what the floor already has room for.
        assert_eq!(run(50, |i| (i * 7) % 20), 0.0);
    }

    #[test]
    fn a_late_or_slow_player_is_played_later() {
        // 120 ms over the median at the 90th percentile: 50 + 120 + 10 = 180.
        let late = run(50, stalls);
        assert!((late - 80.0).abs() < 0.5, "{late}");
        // A 7 fps sender gets what #452 gave it: 143 - 50.
        let slow = run(143, |_| 0);
        assert!((slow - 93.0).abs() < 0.5, "{slow}");
        // Never past the cap.
        let worst = run(300, |_| 0);
        assert!((worst - (MOST - 100.0)).abs() < 0.5, "{worst}");
    }

    #[test]
    fn what_the_lead_took_is_not_counted_twice() {
        let start = Instant::now();
        let mut d = PeerDelay::default();
        assert_eq!(d.wanted(0.0), 100.0);
        d.update(&states(start, 72, 50, stalls), start + ms(4000), None, Duration::ZERO);
        assert_eq!(d.wanted(0.0), 180.0);
        assert_eq!(d.wanted(50.0), 130.0);
        assert_eq!(d.wanted(80.0), 100.0);
    }

    #[test]
    fn rises_fast_and_falls_slowly() {
        let start = Instant::now();
        let mut d = PeerDelay::default();
        let late = states(start, 72, 50, stalls);
        let at = |d: &mut PeerDelay, h: &VecDeque<_>, t: u64| d.update(h, start + ms(t), None, Duration::ZERO).as_secs_f64() * 1000.0;
        assert_eq!(at(&mut d, &late, 4000), 0.0);
        // 100 ms on: up by 15 ms, no more.
        assert!((at(&mut d, &late, 4100) - 15.0).abs() < 1e-6);
        for t in (4200..=4800).step_by(100) { at(&mut d, &late, t); }
        assert!((at(&mut d, &late, 4900) - 80.0).abs() < 1e-6);
        // On time again: 64 states fill the ring, and it comes down 3 ms in 100.
        let mut steady = late.clone();
        steady.extend(states(start, 140, 50, |_| 0).into_iter().skip(72));
        let first = at(&mut d, &steady, 7100);
        let then = at(&mut d, &steady, 7200);
        assert!((first - then - 3.0).abs() < 1e-6, "{first} -> {then}");
        // A long frame of ours moves it by a frame's worth at most.
        let after = at(&mut d, &steady, 9200);
        assert!((then - after - 3.0).abs() < 1e-6, "{then} -> {after}");
    }

    #[test]
    fn states_that_came_in_our_hitch_are_not_measured() {
        let start = Instant::now();
        let on_time = states(start, 20, 50, |_| 0);
        // We stalled 400 ms: what came meanwhile was stamped in one bunch.
        let mut bunched = on_time.clone();
        for i in 20..28u32 { bunched.push_back((moving(i * 50), start + ms(1400))); }
        let mut hitched = PeerDelay::default();
        hitched.update(&on_time, start + ms(1000), None, Duration::ZERO);
        hitched.update(&bunched, start + ms(1400), Some(start + ms(1000)), Duration::ZERO);
        assert_eq!(hitched.ring.len(), 20);
        assert_eq!(hitched.wanted(0.0), 100.0);
        // Measured, the same bunch would have asked for the most.
        let mut measured = PeerDelay::default();
        measured.update(&on_time, start + ms(1000), None, Duration::ZERO);
        measured.update(&bunched, start + ms(1400), None, Duration::ZERO);
        assert_eq!(measured.wanted(0.0), MOST);
        // What comes after the hitch is measured again.
        bunched.push_back((moving(28 * 50), start + ms(1420)));
        hitched.update(&bunched, start + ms(1420), None, Duration::ZERO);
        assert_eq!(hitched.ring.len(), 21);
    }

    #[test]
    fn a_player_who_leaves_takes_their_delay_along() {
        let start = Instant::now();
        let mut delays = BTreeMap::new();
        for id in [3, 7] {
            delays.entry(id).or_insert_with(PeerDelay::default).update(&states(start, 72, 50, stalls), start + ms(4000), None, Duration::ZERO);
        }
        forget_gone(&mut delays, |id| id == 7);
        assert_eq!(delays.keys().copied().collect::<Vec<_>>(), [7]);
        // Back again, they start from the floor.
        assert_eq!(delays.entry(3).or_default().wanted(0.0), 100.0);
        assert_eq!(delays[&7].wanted(0.0), 180.0);
    }

    #[test]
    fn a_still_player_is_no_slow_sender() {
        let start = Instant::now();
        // Still: the server passes on 4 states a second.
        let still: VecDeque<_> = (0..20u32).map(|i| (PlayerState { time: i * 250, ..PlayerState::default() }, start + ms(u64::from(i * 250)))).collect();
        let mut d = PeerDelay::default();
        d.update(&still, start + ms(5000), None, Duration::ZERO);
        assert_eq!(d.wanted(0.0), 100.0);
        // Their game restarted, its clock at 0 again: the ring starts over.
        let mut again = still;
        again.push_back((moving(0), start + ms(5100)));
        d.update(&again, start + ms(5100), None, Duration::ZERO);
        assert_eq!(d.ring.len(), 1);
    }
}
