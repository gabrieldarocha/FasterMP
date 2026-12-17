//! Per-event rate limits that server scripts set with `net.limit(name,
//! count, ms)`: each player may send event `name` at most `count` times in
//! any `ms` milliseconds. One more is dropped before any resource hears it,
//! and the resources are told (`net_limited`), at most once a window and
//! once a second for each player and event. Nobody is kicked for it.
//!
//! The player connection's own allowance (a burst, then a steady rate for
//! all of a player's messages together) still comes first; this is for one
//! event a script knows is dear, such as a purchase or a database write.
//!
//! Memory stays bounded: only names a script limited are kept (at most
//! [`MOST_PER_RESOURCE`] for each running resource), a player keeps at most
//! `count` times for each limit, and a player's times go when they leave.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

/// Most limits one resource may hold at once.
pub const MOST_PER_RESOURCE: usize = 128;
/// Most events a limit may let through in one window.
pub const MOST_COUNT: u32 = 1000;
/// Longest window, in milliseconds (an hour).
pub const LONGEST_WINDOW_MS: u64 = 60 * 60 * 1000;
/// Reports for one player and event are at least this far apart, even
/// with a shorter window.
const REPORT_GAP: Duration = Duration::from_secs(1);

/// One resource's limit on one event.
struct Limit {
    /// The running copy of the resource that set it (a restart is a new one).
    owner: u64,
    count: u32,
    window: Duration,
    players: HashMap<u32, Seen>,
}

/// What one player sent of one limited event.
#[derive(Default)]
struct Seen {
    /// When the passed events came, oldest first: never more than the
    /// limit's count.
    times: VecDeque<Instant>,
    /// When the resources were last told this player went over.
    reported: Option<Instant>,
}

impl Seen {
    fn forget_before(&mut self, now: Instant, window: Duration) {
        while self.times.front().is_some_and(|at| now.saturating_duration_since(*at) >= window) {
            self.times.pop_front();
        }
    }
}

/// An event that went over a limit.
#[derive(Debug, PartialEq, Eq)]
pub struct Over {
    /// Whether to tell the resources now (not every time it happens).
    pub report: bool,
}

/// Every running resource's limits, by event name.
#[derive(Default)]
pub struct EventLimits {
    by_event: HashMap<String, Vec<Limit>>,
}

impl EventLimits {
    /// Sets `owner`'s limit on `name`: `count` events in `window_ms`. Set
    /// again, it takes the new numbers and keeps what each player has used
    /// (no more than the new count). The message of an error says what was
    /// wrong, for the script that asked.
    pub fn set(&mut self, owner: u64, name: &str, count: u32, window_ms: u64) -> Result<(), String> {
        if name.is_empty() || name.len() > larp_net::server::MAX_EVENT_NAME_BYTES || name.chars().any(char::is_control) {
            return Err(format!(
                "an event name is 1 to {} bytes, with no control characters",
                larp_net::server::MAX_EVENT_NAME_BYTES
            ));
        }
        if !(1..=MOST_COUNT).contains(&count) {
            return Err(format!("count is a whole number from 1 to {MOST_COUNT}"));
        }
        if !(1..=LONGEST_WINDOW_MS).contains(&window_ms) {
            return Err(format!("ms is a whole number from 1 to {LONGEST_WINDOW_MS} (an hour)"));
        }
        let window = Duration::from_millis(window_ms);
        if let Some(l) = self.by_event.get_mut(name).and_then(|ls| ls.iter_mut().find(|l| l.owner == owner)) {
            l.count = count;
            l.window = window;
            for seen in l.players.values_mut() {
                // Keep the newest: they are the ones still in a window.
                while seen.times.len() > count as usize {
                    seen.times.pop_front();
                }
            }
            return Ok(());
        }
        if self.held_by(owner) >= MOST_PER_RESOURCE {
            return Err(format!("a resource may limit at most {MOST_PER_RESOURCE} events; clear one first"));
        }
        self.by_event.entry(name.to_owned()).or_default().push(Limit { owner, count, window, players: HashMap::new() });
        Ok(())
    }

    /// Takes `owner`'s limit on `name` away. Whether it had one.
    pub fn clear(&mut self, owner: u64, name: &str) -> bool {
        let Some(limits) = self.by_event.get_mut(name) else { return false };
        let before = limits.len();
        limits.retain(|l| l.owner != owner);
        let had = limits.len() != before;
        if limits.is_empty() {
            self.by_event.remove(name);
        }
        had
    }

    /// How many limits `owner` holds.
    fn held_by(&self, owner: u64) -> usize {
        self.by_event.values().flatten().filter(|l| l.owner == owner).count()
    }

    /// Takes every limit of a resource that stopped (or was replaced by a
    /// restart) away.
    pub fn stopped(&mut self, owner: u64) {
        self.by_event.retain(|_, limits| {
            limits.retain(|l| l.owner != owner);
            !limits.is_empty()
        });
    }

    /// Forgets what player `id` sent: they left, and a later player may
    /// get their number.
    pub fn left(&mut self, id: u32) {
        for l in self.by_event.values_mut().flatten() {
            l.players.remove(&id);
        }
    }

    /// Counts event `name` from player `from` at `now`: `None` if it may go
    /// on, or how it went over. It must pass every resource's limit on
    /// `name`; one that is dropped counts against none of them.
    pub fn check(&mut self, from: u32, name: &str, now: Instant) -> Option<Over> {
        let limits = self.by_event.get_mut(name)?;
        let mut over = false;
        for l in limits.iter_mut() {
            if let Some(seen) = l.players.get_mut(&from) {
                seen.forget_before(now, l.window);
                over |= seen.times.len() >= l.count as usize;
            }
        }
        if !over {
            for l in limits.iter_mut() {
                l.players.entry(from).or_default().times.push_back(now);
            }
            return None;
        }
        let mut report = false;
        for l in limits.iter_mut() {
            let Some(seen) = l.players.get_mut(&from) else { continue };
            if seen.times.len() < l.count as usize {
                continue;
            }
            let gap = l.window.max(REPORT_GAP);
            if seen.reported.is_none_or(|at| now.saturating_duration_since(at) >= gap) {
                seen.reported = Some(now);
                report = true;
            }
        }
        Some(Over { report })
    }

    /// Whether any limit is set: with none, events skip the check.
    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.by_event.is_empty()
    }

    /// Times kept for player `id`, over every limit (for the tests).
    #[cfg(test)]
    fn kept_for(&self, id: u32) -> usize {
        self.by_event.values().flatten().filter_map(|l| l.players.get(&id)).map(|s| s.times.len()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn the_window_slides() {
        let mut limits = EventLimits::default();
        limits.set(1, "shop:buy", 3, 1000).unwrap();
        let t = Instant::now();
        assert_eq!(limits.check(7, "shop:buy", t), None);
        assert_eq!(limits.check(7, "shop:buy", t + 400 * MS), None);
        assert_eq!(limits.check(7, "shop:buy", t + 800 * MS), None);
        assert!(limits.check(7, "shop:buy", t + 900 * MS).is_some(), "a fourth within the second");
        assert!(limits.check(7, "shop:buy", t + 999 * MS).is_some());
        // The first falls out of the window: one more may go.
        assert_eq!(limits.check(7, "shop:buy", t + 1000 * MS), None);
        assert!(limits.check(7, "shop:buy", t + 1100 * MS).is_some());
        // Not a fixed window: the next frees up only when the 400 ms one leaves.
        assert!(limits.check(7, "shop:buy", t + 1399 * MS).is_some());
        assert_eq!(limits.check(7, "shop:buy", t + 1400 * MS), None);
        assert!(limits.kept_for(7) <= 3, "never more than count times");
    }

    #[test]
    fn players_are_counted_apart() {
        let mut limits = EventLimits::default();
        limits.set(1, "shop:buy", 1, 10_000).unwrap();
        let t = Instant::now();
        assert_eq!(limits.check(1, "shop:buy", t), None);
        assert!(limits.check(1, "shop:buy", t).is_some());
        assert_eq!(limits.check(2, "shop:buy", t), None, "another player has their own count");
        assert_eq!(limits.check(1, "other", t), None, "an event without a limit goes on");
    }

    #[test]
    fn a_report_comes_once_a_window_and_once_a_second_at_most() {
        let mut limits = EventLimits::default();
        limits.set(1, "a", 1, 5000).unwrap();
        limits.set(1, "b", 1, 10).unwrap();
        let t = Instant::now();
        assert_eq!(limits.check(1, "a", t), None);
        assert_eq!(limits.check(1, "a", t), Some(Over { report: true }));
        assert_eq!(limits.check(1, "a", t + 4999 * MS), Some(Over { report: false }));
        // Another player is reported on their own.
        assert_eq!(limits.check(2, "a", t), None);
        assert_eq!(limits.check(2, "a", t), Some(Over { report: true }));
        // A short window still waits a second between reports.
        assert_eq!(limits.check(1, "b", t), None);
        assert_eq!(limits.check(1, "b", t), Some(Over { report: true }));
        assert_eq!(limits.check(1, "b", t + 10 * MS), None);
        assert_eq!(limits.check(1, "b", t + 10 * MS), Some(Over { report: false }));
        assert_eq!(limits.check(1, "b", t + 1000 * MS), None);
        assert_eq!(limits.check(1, "b", t + 1000 * MS), Some(Over { report: true }));
    }

    #[test]
    fn every_resources_limit_must_pass_and_a_dropped_event_counts_for_none() {
        let mut limits = EventLimits::default();
        limits.set(1, "e", 2, 1000).unwrap();
        limits.set(2, "e", 5, 1000).unwrap();
        let t = Instant::now();
        assert_eq!(limits.check(1, "e", t), None);
        assert_eq!(limits.check(1, "e", t), None);
        for _ in 0..10 {
            assert!(limits.check(1, "e", t).is_some());
        }
        // Only the two that passed count against resource 2's five.
        limits.clear(1, "e");
        for _ in 0..3 {
            assert_eq!(limits.check(1, "e", t), None);
        }
        assert!(limits.check(1, "e", t).is_some());
    }

    #[test]
    fn setting_again_keeps_what_was_used() {
        let mut limits = EventLimits::default();
        limits.set(1, "e", 5, 1000).unwrap();
        let t = Instant::now();
        for _ in 0..4 {
            assert_eq!(limits.check(1, "e", t), None);
        }
        limits.set(1, "e", 2, 1000).unwrap();
        assert!(limits.check(1, "e", t).is_some(), "already over the new count");
        assert_eq!(limits.kept_for(1), 2);
        limits.set(1, "e", 3, 1000).unwrap();
        assert_eq!(limits.check(1, "e", t), None);
    }

    #[test]
    fn leaving_and_stopping_take_everything_away() {
        let mut limits = EventLimits::default();
        limits.set(1, "e", 1, 60_000).unwrap();
        limits.set(2, "f", 1, 60_000).unwrap();
        let t = Instant::now();
        assert_eq!(limits.check(9, "e", t), None);
        assert_eq!(limits.check(9, "f", t), None);
        assert_eq!(limits.kept_for(9), 2);
        limits.left(9);
        assert_eq!(limits.kept_for(9), 0);
        assert_eq!(limits.check(9, "e", t), None, "a new player on the same number starts from nothing");
        assert_eq!(limits.check(9, "f", t), None);
        limits.stopped(1);
        assert_eq!(limits.check(9, "e", t), None, "the limit went with its resource");
        assert_eq!(limits.check(9, "e", t), None);
        assert_eq!(limits.kept_for(9), 1, "only resource 2's");
        limits.stopped(2);
        assert!(limits.is_empty());
        assert!(!limits.clear(2, "f"));
    }

    #[test]
    fn bad_numbers_and_too_many_limits_are_refused() {
        let mut limits = EventLimits::default();
        assert!(limits.set(1, "", 1, 1).is_err());
        assert!(limits.set(1, &"x".repeat(larp_net::server::MAX_EVENT_NAME_BYTES + 1), 1, 1).is_err());
        assert!(limits.set(1, "a\nb", 1, 1).is_err());
        assert!(limits.set(1, "e", 0, 1).is_err());
        assert!(limits.set(1, "e", MOST_COUNT + 1, 1).is_err());
        assert!(limits.set(1, "e", 1, 0).is_err());
        assert!(limits.set(1, "e", 1, LONGEST_WINDOW_MS + 1).is_err());
        for i in 0..MOST_PER_RESOURCE {
            limits.set(1, &format!("e{i}"), 1, 1).unwrap();
        }
        assert!(limits.set(1, "one-more", 1, 1).is_err());
        limits.set(1, "e0", 2, 2).unwrap();
        limits.set(2, "one-more", 1, 1).unwrap();
        assert!(limits.clear(1, "e0"));
        limits.set(1, "one-more", 1, 1).unwrap();
    }
}
