//! The way out for places and body poses: only the newest of each thing
//! waits, and what they take leaves room for everything else.
//!
//! QUIC sends datagrams before its reliable messages, oldest first, and
//! keeps up to a megabyte of them waiting. On a line that can't take it all,
//! players saw each other 10 s late and chat, hits, spawns and pings came
//! after ~20 s, behind all that (2026-12-12). So little is handed to it at a time, and
//! what waits here is replaced when something newer comes.
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use std::sync::atomic::{AtomicU64, Ordering};

/// Accepted application datagrams, not retransmits, streams or transport overhead.
#[derive(Clone, Copy)]
pub(crate) enum Lane { Player, Object, Pose, NpcPose, Voice, Radio, Thing, Echo }
pub(crate) const LANES: usize = Lane::Echo as usize + 1;

#[derive(Default)]
struct Traffic {
    bytes: [AtomicU64; LANES],
    previous: [AtomicU64; LANES],
    udp: AtomicU64,
}
impl Traffic {
    fn add(&self, lane: Lane, bytes: usize) {
        self.bytes[lane as usize].fetch_add(bytes as u64, Ordering::Relaxed);
    }
    fn snapshot(&self) -> [u64; LANES] {
        std::array::from_fn(|i| self.bytes[i].load(Ordering::Relaxed))
    }
    fn interval(&self, udp: u64) -> (u64, [u64; LANES]) {
        let now = self.snapshot();
        (udp.wrapping_sub(self.udp.swap(udp, Ordering::Relaxed)),
         std::array::from_fn(|i| now[i].wrapping_sub(self.previous[i].swap(now[i], Ordering::Relaxed))))
    }
}

#[test]
fn traffic_intervals_do_not_double_count() {
    let t = Traffic::default();
    t.add(Lane::Voice, 231);
    t.add(Lane::Voice, 70);
    t.add(Lane::NpcPose, 594);
    assert_eq!(t.interval(960), (960, [0,0,0,594,301,0,0,0]));
    assert_eq!(t.interval(973), (13, [0; LANES]));
}

use tokio::sync::Notify;

use crate::feed::Thing;

/// What QUIC may hold of datagrams waiting: voice and the clock go straight
/// there, so a little more than [`Drain`] ever leaves in it.
pub(crate) const QUIC_HOLDS: usize = 32 * 1024;

/// How long the server's wait for others to the same player: each is small,
/// and a packet of its own costs about as much again.
pub(crate) const GATHER: Duration = Duration::from_millis(5);
const TURN: Duration = Duration::from_millis(5);
/// The part of a line's speed that places and poses may take.
const SHARE: f64 = 0.75;
/// Handed over ahead, in time and at least (two packets).
const AHEAD: f64 = 0.03;
const LEAST: f64 = 2400.0;
/// More things than this wait only on a line that is as good as dead.
const MOST: usize = 2048;

/// What a state says besides the place ([`said`]).
pub(crate) type Said = (
    i16,
    u16,
    u64,
    u64,
    i8,
    u8,
    u32,
    Option<crate::proto::VehicleLights>,
    Option<crate::proto::CombatState>,
);
pub(crate) fn said(s: &crate::proto::PlayerState) -> Said {
    (
        s.health,
        s.flags,
        s.weapon,
        s.vehicle,
        s.seat,
        s.doors,
        s.seat_parent,
        s.lights.map(crate::proto::VehicleLights::sanitized),
        s.combat.map(crate::proto::CombatState::sanitized),
    )
}

/// Whose and what: a state (and what it says), or a pose.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Kind {
    State(Thing, Said),
    Pose(Thing),
}

impl Kind {
    fn slot(self) -> (Thing, bool) {
        match self {
            Kind::State(t, _) => (t, false),
            Kind::Pose(t) => (t, true),
        }
    }
}

#[derive(Default)]
struct Waiting {
    items: VecDeque<(Kind, Bytes)>,
    /// The count of the first item, and of the newest of each thing.
    first: u64,
    newest: HashMap<(Thing, bool), u64>,
}

impl Waiting {
    /// In the place of the one that waits, unless that says something this
    /// doesn't (a shot, a seat, a hit): then both go, in order.
    fn put(&mut self, kind: Kind, bytes: Bytes) {
        if let Some(n) = self.newest.get(&kind.slot()) {
            let at = &mut self.items[(n - self.first) as usize];
            if at.0 == kind {
                at.1 = bytes;
                return;
            }
        }
        if self.items.len() >= MOST {
            self.take();
        }
        self.newest.insert(kind.slot(), self.first + self.items.len() as u64);
        self.items.push_back((kind, bytes));
    }

    fn take(&mut self) -> Option<(Kind, Bytes)> {
        let (kind, bytes) = self.items.pop_front()?;
        if self.newest.get(&kind.slot()) == Some(&self.first) {
            self.newest.remove(&kind.slot());
        }
        self.first += 1;
        Some((kind, bytes))
    }
}

/// How much may be handed over now.
struct Allowed {
    at: Instant,
    bytes: f64,
}

impl Allowed {
    /// For a line at `speed` (bytes a second).
    fn refill(&mut self, now: Instant, speed: f64) {
        let most = (speed * SHARE * AHEAD).max(LEAST);
        let more = now.saturating_duration_since(self.at).as_secs_f64() * speed * SHARE;
        (self.at, self.bytes) = (now, (self.bytes + more).min(most));
    }
}

/// Ends when the last of its clones goes.
#[derive(Clone)]
pub(crate) struct Outbox(Arc<Shared>);

#[derive(Default)]
struct Shared {
    traffic: Traffic,
    waiting: Mutex<Waiting>,
    wake: Notify,
}

impl Outbox {
    pub(crate) fn interval(&self, udp: u64) -> (u64, [u64; LANES]) {
        self.0.traffic.interval(udp)
    }
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> [u64; LANES] { self.0.traffic.snapshot() }

    pub(crate) fn direct(&self, conn: &quinn::Connection, lane: Lane, b: Bytes) {
        let size = b.len();
        if conn.send_datagram(b).is_ok() { self.0.traffic.add(lane, size); }
    }

    /// `gather`: how long the first of some waits for others.
    pub(crate) fn new(conn: quinn::Connection, gather: Duration) -> Self {
        let shared = Arc::new(Shared::default());
        let weak = Arc::downgrade(&shared);
        tokio::spawn(async move {
            let empty = conn.datagram_send_buffer_space();
            let mut allowed = Allowed { at: Instant::now(), bytes: LEAST };
            loop {
                // Held only for a moment, so it ends with the connection or its peer.
                let Some(s) = weak.upgrade() else { return };
                let _ = tokio::time::timeout(Duration::from_secs(1), s.wake.notified()).await;
                if conn.close_reason().is_some() {
                    return;
                }
                tokio::time::sleep(gather).await;
                loop {
                    let path = conn.stats().path;
                    allowed.refill(Instant::now(), path.cwnd as f64 / path.rtt.as_secs_f64().max(0.001));
                    let mut held = empty.saturating_sub(conn.datagram_send_buffer_space());
                    let mut left = false;
                    while allowed.bytes > 0.0 {
                        // Not moving: what waits here can still be replaced.
                        if held >= QUIC_HOLDS / 2 {
                            left = true;
                            break;
                        }
                        let Some((kind, next)) = s.waiting.lock().unwrap_or_else(PoisonError::into_inner).take() else { break };
                        allowed.bytes -= next.len() as f64 + 30.0;
                        held += next.len() + 32;
                        #[cfg(test)]
                        if gather == GATHER { crate::server::crowd_meter::note(None, &next); }
                        let size = next.len();
                        if conn.send_datagram(next).is_ok() {
                            let lane = match kind {
                                Kind::State(Thing::Player(_), _) => Lane::Player,
                                Kind::State(Thing::Object(_), _) => Lane::Object,
                                Kind::Pose(Thing::Player(_)) => Lane::Pose,
                                Kind::Pose(Thing::Object(_)) => Lane::NpcPose,
                            };
                            s.traffic.add(lane, size);
                        }
                    }
                    left |= allowed.bytes <= 0.0 && !s.waiting.lock().unwrap_or_else(PoisonError::into_inner).items.is_empty();
                    if !left || conn.close_reason().is_some() {
                        break;
                    }
                    tokio::time::sleep(TURN).await;
                }
            }
        });
        Outbox(shared)
    }

    pub(crate) fn send(&self, kind: Kind, datagram: Bytes) {
        self.0.waiting.lock().unwrap_or_else(PoisonError::into_inner).put(kind, datagram);
        self.0.wake.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::PlayerState;

    fn state(id: u32, health: i16) -> Kind {
        Kind::State(Thing::Player(id), said(&PlayerState { health, ..Default::default() }))
    }

    #[test]
    fn the_newest_place_goes_in_the_turn_of_the_old_one() {
        let mut w = Waiting::default();
        w.put(state(1, 100), Bytes::from_static(b"a"));
        w.put(state(2, 100), Bytes::from_static(b"b"));
        w.put(Kind::Pose(Thing::Player(1)), Bytes::from_static(b"p"));
        w.put(state(1, 100), Bytes::from_static(b"c"));
        assert_eq!(w.take().unwrap().1, "c");
        w.put(state(1, 100), Bytes::from_static(b"d"));
        for want in ["b", "p", "d"] {
            assert_eq!(w.take().unwrap().1, want);
        }
        assert!(w.take().is_none() && w.newest.is_empty());
    }

    #[test]
    fn a_hit_is_never_replaced() {
        let mut w = Waiting::default();
        for (health, what) in [(100, "a"), (60, "b"), (60, "c"), (100, "d")] {
            w.put(state(1, health), Bytes::copy_from_slice(what.as_bytes()));
        }
        for want in ["a", "c", "d"] {
            assert_eq!(w.take().unwrap().1, want);
        }
    }

    #[test]
    fn takeoff_flag_changes_are_never_coalesced_away() {
        use crate::proto::flags;
        let mut w = Waiting::default();
        let grounded = Kind::State(Thing::Player(1), said(&PlayerState { flags: flags::RUNNING, ..Default::default() }));
        let climb = Kind::State(Thing::Player(1), said(&PlayerState { flags: flags::CLIMBING, ..Default::default() }));
        let vault = Kind::State(Thing::Player(1), said(&PlayerState { flags: flags::VAULTING, ..Default::default() }));
        let air = Kind::State(Thing::Player(1), said(&PlayerState { flags: flags::IN_AIR, ..Default::default() }));
        w.put(grounded, Bytes::from_static(b"run"));
        w.put(climb, Bytes::from_static(b"climb"));
        w.put(vault, Bytes::from_static(b"vault"));
        w.put(air, Bytes::from_static(b"air"));
        w.put(grounded, Bytes::from_static(b"land"));
        for want in ["run", "climb", "vault", "air", "land"] {
            assert_eq!(w.take().unwrap().1, want);
        }
    }

    #[test]
    fn it_takes_its_share_and_no_more() {
        let now = Instant::now();
        let mut a = Allowed { at: now, bytes: 0.0 };
        let mut sent = 0.0;
        for turn in 1..=200 {
            a.refill(now + TURN * turn, 1_000_000.0);
            sent += std::mem::take(&mut a.bytes);
        }
        assert!((740_000.0..=760_000.0).contains(&sent), "{sent}");
        a.refill(now + Duration::from_secs(60), 1_000_000.0);
        assert!(a.bytes <= 22_500.0, "a quiet time is not saved up");
    }

    #[test]
    fn said_distinguishes_absent_all_off_and_active_lights() {
        use crate::proto::{VehicleLights, light_flags};
        let absent = PlayerState { vehicle: 1, ..Default::default() };
        let all_off = PlayerState { lights: Some(VehicleLights::default()), ..absent };
        let on = PlayerState {
            lights: Some(VehicleLights { flags: light_flags::HEADLIGHTS, siren: 0 }),
            ..absent
        };
        assert_ne!(said(&absent), said(&all_off));
        assert_ne!(said(&all_off), said(&on));
    }

    #[test]
    fn said_distinguishes_absent_active_and_target_changes_in_combat_state() {
        use crate::proto::{CombatState, combat_flags};
        let absent = PlayerState {
            health: 200,
            ..Default::default()
        };
        let idle = PlayerState {
            combat: Some(CombatState::default()),
            ..absent
        };
        let targeting_a = PlayerState {
            combat: Some(CombatState {
                flags: combat_flags::IN_COMBAT,
                target: 1,
            }),
            ..absent
        };
        let targeting_b = PlayerState {
            combat: Some(CombatState {
                flags: combat_flags::IN_COMBAT,
                target: 2,
            }),
            ..absent
        };
        let dirty = PlayerState {
            combat: Some(CombatState {
                flags: 0xFF,
                target: 2,
            }),
            ..absent
        };
        let sanitized = PlayerState {
            combat: Some(CombatState {
                flags: combat_flags::ALL,
                target: 2,
            }),
            ..absent
        };
        assert_ne!(said(&absent), said(&idle));
        assert_ne!(said(&idle), said(&targeting_a));
        assert_ne!(said(&targeting_a), said(&targeting_b));
        assert_eq!(said(&dirty), said(&sanitized));

        let mut w = Waiting::default();
        w.put(
            Kind::State(Thing::Object(7), said(&absent)),
            Bytes::from_static(b"idle"),
        );
        w.put(
            Kind::State(Thing::Object(7), said(&targeting_a)),
            Bytes::from_static(b"target1"),
        );
        w.put(
            Kind::State(Thing::Object(7), said(&targeting_b)),
            Bytes::from_static(b"target2"),
        );
        for want in ["idle", "target1", "target2"] {
            assert_eq!(w.take().unwrap().1, want);
        }
    }
}
