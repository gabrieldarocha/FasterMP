//! When the station's stream is fetched: only while someone hears it, a
//! while longer after the last one has gone, and again after a wait when it
//! breaks, the wait growing while it keeps breaking.

use std::time::{Duration, Instant};

/// How long the stream is kept after the last listener has gone: someone
/// driving past the edge, or getting out for a moment, doesn't restart it.
pub const LINGER: Duration = Duration::from_secs(15);
/// Playing this long without a break forgets the breaks before.
pub const STABLE: Duration = Duration::from_secs(30);
/// The first wait after a break; it doubles up to [`MAX_WAIT`].
pub const FIRST_WAIT: Duration = Duration::from_secs(2);
pub const MAX_WAIT: Duration = Duration::from_secs(60);

/// Where the station's fetching stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Not fetching: nobody hears it, or it is off the air.
    Idle,
    /// Connecting; no sound yet.
    Starting,
    /// Sound is coming, since then.
    Playing(Instant),
    /// It broke: not before then.
    Waiting(Instant),
}

/// What to do with the fetch now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Do {
    Nothing,
    Start,
    Stop,
}

#[derive(Debug)]
pub struct Machine {
    phase: Phase,
    /// Breaks in a row.
    breaks: u32,
    /// Since when nobody has heard it.
    quiet: Option<Instant>,
}

impl Default for Machine {
    fn default() -> Self {
        Self { phase: Phase::Idle, breaks: 0, quiet: None }
    }
}

/// The wait after `breaks` breaks in a row (1 or more).
pub fn wait_after(breaks: u32) -> Duration {
    FIRST_WAIT.saturating_mul(1 << breaks.saturating_sub(1).min(16)).min(MAX_WAIT)
}

impl Machine {
    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// One step: `on_air` while a station is set, `heard` while someone hears it.
    pub fn step(&mut self, on_air: bool, heard: bool, now: Instant) -> Do {
        self.quiet = if heard { None } else { Some(self.quiet.unwrap_or(now)) };
        let fetching = matches!(self.phase, Phase::Starting | Phase::Playing(_));
        if !on_air {
            self.phase = Phase::Idle;
            self.breaks = 0;
            return if fetching { Do::Stop } else { Do::Nothing };
        }
        let gone = self.quiet.is_some_and(|q| now.saturating_duration_since(q) >= LINGER);
        match self.phase {
            Phase::Idle if heard => {
                self.phase = Phase::Starting;
                Do::Start
            }
            Phase::Starting | Phase::Playing(_) if gone => {
                self.phase = Phase::Idle;
                Do::Stop
            }
            Phase::Playing(since) => {
                if now.saturating_duration_since(since) >= STABLE {
                    self.breaks = 0;
                }
                Do::Nothing
            }
            Phase::Waiting(until) if now >= until => {
                if heard {
                    self.phase = Phase::Starting;
                    Do::Start
                } else {
                    self.phase = Phase::Idle;
                    Do::Nothing
                }
            }
            _ => Do::Nothing,
        }
    }

    /// The first sound came.
    pub fn sounding(&mut self, now: Instant) {
        if self.phase == Phase::Starting {
            self.phase = Phase::Playing(now);
        }
    }

    /// The fetch ended or failed; the wait before the next try.
    pub fn broke(&mut self, now: Instant) -> Duration {
        self.breaks = self.breaks.saturating_add(1);
        let wait = wait_after(self.breaks);
        self.phase = Phase::Waiting(now + wait);
        wait
    }

    /// A new station (or address): from the start.
    pub fn reset(&mut self) -> Do {
        let fetching = matches!(self.phase, Phase::Starting | Phase::Playing(_));
        *self = Self::default();
        if fetching { Do::Stop } else { Do::Nothing }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    #[test]
    fn fetches_only_while_heard_and_stops_after_the_last_listener() {
        let t = Instant::now();
        let mut m = Machine::default();
        assert_eq!(m.step(true, false, t), Do::Nothing, "on the air, nobody near a tuned car");
        assert_eq!(m.step(false, true, t), Do::Nothing, "heard but off the air");
        assert_eq!(m.step(true, true, t + S), Do::Start);
        assert_eq!(m.phase(), Phase::Starting);
        assert_eq!(m.step(true, true, t + S), Do::Nothing, "once");
        m.sounding(t + 2 * S);
        assert_eq!(m.phase(), Phase::Playing(t + 2 * S));
        // The last listener goes: kept for a while...
        assert_eq!(m.step(true, false, t + 3 * S), Do::Nothing);
        assert_eq!(m.step(true, false, t + 3 * S + LINGER - S), Do::Nothing);
        // ...someone comes back in time: nothing changes, and the wait starts again.
        assert_eq!(m.step(true, true, t + 4 * S + LINGER - S), Do::Nothing);
        assert_eq!(m.step(true, false, t + 5 * S + LINGER), Do::Nothing);
        assert_eq!(m.step(true, false, t + 5 * S + 2 * LINGER - S), Do::Nothing);
        // ...and then stopped.
        assert_eq!(m.step(true, false, t + 5 * S + 2 * LINGER), Do::Stop);
        assert_eq!(m.phase(), Phase::Idle);
        assert_eq!(m.step(true, false, t + 6 * S + 2 * LINGER), Do::Nothing);
        // Heard again: started again.
        assert_eq!(m.step(true, true, t + 7 * S + 2 * LINGER), Do::Start);
    }

    #[test]
    fn off_the_air_stops_at_once() {
        let t = Instant::now();
        let mut m = Machine::default();
        assert_eq!(m.step(true, true, t), Do::Start);
        assert_eq!(m.step(false, true, t + S), Do::Stop);
        assert_eq!(m.step(false, true, t + 2 * S), Do::Nothing);
        assert_eq!(m.step(true, true, t + 3 * S), Do::Start, "back on the air");
        assert_eq!(m.reset(), Do::Stop, "a new address: the old fetch goes");
        assert_eq!(m.step(true, true, t + 3 * S), Do::Start);
    }

    #[test]
    fn a_break_waits_longer_each_time_and_a_good_run_forgets_them() {
        assert_eq!(wait_after(1), FIRST_WAIT);
        assert_eq!(wait_after(2), FIRST_WAIT * 2);
        assert_eq!(wait_after(4), FIRST_WAIT * 8);
        assert_eq!(wait_after(10), MAX_WAIT);
        assert_eq!(wait_after(u32::MAX), MAX_WAIT);
        let mut t = Instant::now();
        let mut m = Machine::default();
        assert_eq!(m.step(true, true, t), Do::Start);
        for n in 1..=4u32 {
            let wait = m.broke(t);
            assert_eq!(wait, wait_after(n));
            assert_eq!(m.step(true, true, t + wait - Duration::from_millis(1)), Do::Nothing, "waits");
            t += wait;
            assert_eq!(m.step(true, true, t), Do::Start, "then tries again");
        }
        // Playing long enough forgets the breaks.
        m.sounding(t);
        assert_eq!(m.step(true, true, t + STABLE), Do::Nothing);
        assert_eq!(m.broke(t + STABLE), FIRST_WAIT);
        // A wait that ends with nobody listening tries nothing.
        let t2 = t + STABLE + FIRST_WAIT;
        assert_eq!(m.step(true, false, t2), Do::Nothing);
        assert_eq!(m.phase(), Phase::Idle);
        assert_eq!(m.step(true, true, t2 + S), Do::Start);
    }

    #[test]
    fn a_stream_that_never_sounds_is_still_stopped_when_nobody_listens() {
        let t = Instant::now();
        let mut m = Machine::default();
        assert_eq!(m.step(true, true, t), Do::Start);
        assert_eq!(m.step(true, false, t + S), Do::Nothing);
        assert_eq!(m.step(true, false, t + S + LINGER), Do::Stop);
    }
}
