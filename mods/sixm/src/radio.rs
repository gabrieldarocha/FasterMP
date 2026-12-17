// Portions ported from GotTwoApples (https://github.com/TideOPL/GotTwoApples), mp/src/sync/vehicles/radio.rs, by TideOPL, GPL-3.0-or-later.
//! Car radio sync: station, power, song and playback position on shared and
//! driven vehicles.
//!
//! Reads and writes each vehicle's `'RADIO'` emitter directly (no `scrThread`,
//! never touches personal/phone radio). The driver's game sends on any enable,
//! station or track change or `> 1500 ms` time jump, and heartbeats every
//! `2500 ms` while ON (`5000 ms` while OFF). Receivers push a priority-4
//! emitter override (matching the player's own radio wheel so ownership
//! handoff needs no cleanup) with a `750 ms` passenger-exit restore grace and
//! `2000 ms` periodic re-verify.
//!
//! Because `audRadioStation` is a singleton per station, a single-authority
//! pass picks at most one remote car per station to drive track forcing and
//! drift seeking: a station the local player is driving with is never
//! hijacked; otherwise a car the local player sits in as passenger wins, else
//! the nearest audible car within `35 m`.
//!
//! Title addresses are for one build (`STAMP` / `SIZE` below) and every entry
//! point is byte-checked before calling; another build leaves radio sync idle.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use larp_mod_api::{Guid, Mod, game};
use larp_net::{
    Client, EntityRef, MAX_RADIO_TRACK_TIME_MS, ObjectKind, PARKED_TAG, PlayerState,
    RADIO_ENABLED, RADIO_HAS_TRACK, UNRESOLVED_SEAT_PARENT, VehicleRadio, View, flags,
};

use crate::{objects, puppets, world};

/// `joaat("OFF")` — the title's "radio off" station hash.
pub const HASH_RADIO_OFF: u32 = 0x077E_9145;
/// Sentinel passed to `radio_mgr_find_station_by_hash` for a random unlocked
/// station; never a real synced station hash.
pub const HASH_RADIO_RANDOM: u32 = 0xEBE2_3568;
/// Periodic car radio heartbeat while radio is ON (ms).
pub const RADIO_HEARTBEAT_ON_MS: f64 = 2500.0;
/// Periodic car radio heartbeat while radio is OFF (ms).
pub const RADIO_HEARTBEAT_OFF_MS: f64 = 5000.0;
/// Track-time discontinuity that triggers an immediate radio send (ms).
pub const RADIO_TIME_JUMP_MS: i64 = 1500;
/// Periodic emitter re-verification interval (ms).
pub const RADIO_REVERIFY_MS: f64 = 2000.0;
/// Grace window after leaving a remote car as passenger where any emitter
/// reset is restored immediately (ms).
pub const RADIO_POST_EXIT_MS: f64 = 750.0;
/// Maximum distance (m) at which a non-seated remote car can claim station
/// track authority.
pub const RADIO_AUDIBLE_RANGE_M: f32 = 35.0;
/// Drift threshold (s) before seeking on the same song.
pub const RADIO_SEEK_THRESHOLD_S: f64 = 2.0;
/// Minimum interval (ms) between seeks on the same station.
pub const RADIO_SEEK_COOLDOWN_MS: f64 = 4000.0;
/// Minimum interval (ms) after forcing a track on a station.
pub const RADIO_FORCE_COOLDOWN_MS: f64 = 3000.0;
/// Do not seek when within this many seconds of the end of the current track.
pub const RADIO_NEAR_END_GUARD_S: f64 = 2.0;
/// Upper bound (ms) on latency compensation applied to received track times;
/// an older track time is not corrected at all.
pub const RADIO_MAX_LATENCY_COMP_MS: i32 = 5000;
/// Fixed upper cap (s) on playback offsets when a track's length is unknown (1 hour).
pub const RADIO_MAX_TRACK_TIME_S: f64 = (MAX_RADIO_TRACK_TIME_MS as f64) / 1000.0;
/// Burst of emitter re-tunes one peer may trigger before steady-state throttling.
pub const RADIO_PEER_RETUNE_BURST: f64 = 3.0;
/// Refill interval (ms) per emitter re-tune token for one peer (1/s steady state).
pub const RADIO_PEER_RETUNE_REFILL_MS: f64 = 1000.0;
/// Burst of forced track enqueues one peer may trigger across stations.
pub const RADIO_PEER_FORCE_BURST: f64 = 2.0;
/// Refill interval (ms) per forced track token for one peer (1 per 3 s steady state).
pub const RADIO_PEER_FORCE_REFILL_MS: f64 = 3000.0;
/// Most car radio datagrams sent at once (the server takes 24 a second).
pub const RADIO_SEND_BURST: f64 = 8.0;
/// Refill interval (ms) per send token: 12 a second, so no second holds more
/// than `8 + 12 = 20` sends, under the server's 24.
pub const RADIO_SEND_REFILL_MS: f64 = 1000.0 / 12.0;
/// Received radio state older than this (twice the OFF heartbeat) is no longer
/// applied: not the station or power, not the track.
pub const RADIO_STALE: Duration = Duration::from_secs(10);
/// Minimum interval between game-thread radio sync ticks.
const TICK_EVERY: Duration = Duration::from_millis(50);

// ---------------------------------------------------------------------------
// Pure radio state machines (unit-tested without the game)
// ---------------------------------------------------------------------------

/// Whether a player's latest state shows them driving (`IN_VEHICLE | DRIVER`,
/// seat `-1`).
pub fn is_driver_state(state: &PlayerState) -> bool {
    let driving = flags::IN_VEHICLE | flags::DRIVER;
    state.vehicle != 0 && state.seat == -1 && state.flags & driving == driving
}

/// Whether a player's latest state shows them sitting in shared vehicle
/// `object_id` as a passenger (not driver).
pub fn is_passenger_in_object(state: &PlayerState, object_id: u32) -> bool {
    state.seat_parent == object_id
        && state.flags & flags::IN_VEHICLE != 0
        && !is_driver_state(state)
}

/// Whether a player's latest state shows them driving shared vehicle `object_id`.
pub fn is_driver_of_object(state: &PlayerState, object_id: u32) -> bool {
    state.seat_parent == object_id && is_driver_state(state)
}

/// Validates and clamps a playback offset (seconds) before it reaches the
/// engine. Rejects NaN, infinity and negative values; caps at the track's
/// known duration (leaving a 0.5 s tail margin when `dur_s > 0.5`) or
/// [`RADIO_MAX_TRACK_TIME_S`] when duration is unknown.
pub fn clamp_track_time_s(target_s: f64, known_dur_s: Option<f64>) -> Option<f64> {
    if !target_s.is_finite() || target_s < 0.0 {
        return None;
    }
    let cap = match known_dur_s {
        Some(dur_s) if dur_s.is_finite() && dur_s > 0.0 => {
            let bounded = dur_s.min(RADIO_MAX_TRACK_TIME_S);
            if bounded > 0.5 { bounded - 0.5 } else { bounded }
        }
        _ => RADIO_MAX_TRACK_TIME_S,
    };
    let clamped = target_s.clamp(0.0, cap);
    Some(if clamped == 0.0 { 0.0 } else { clamped })
}

/// Validates resolved pointers, offset and the station's clock before clearing
/// the station queue and enqueuing a forced track: `(sound, list, offset_s,
/// clock_s)`. `station_sound_ptr` must come strictly from `station_find_sound`
/// on the target station (no global lookup fallback). Without a readable clock
/// the queue is kept and only the station is synced.
pub fn validate_track_enqueue(
    station_sound_ptr: usize,
    list_ptr: usize,
    target_s: f64,
    start_clock_s: Option<f64>,
    min_addr: usize,
) -> Option<(usize, usize, f64, f64)> {
    if station_sound_ptr < min_addr || list_ptr < min_addr {
        return None;
    }
    let clock_s = start_clock_s.filter(|c| c.is_finite() && *c >= 0.0)?;
    let safe_target_s = clamp_track_time_s(target_s, None)?;
    Some((station_sound_ptr, list_ptr, safe_target_s, clock_s))
}

/// Per-peer token bucket limiting how often one peer can force emitter
/// re-tunes or track-enqueue retunes on our client.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PeerRetuneLimiter {
    burst: f64,
    refill_ms: f64,
    tokens: f64,
    last_allow_ms: Option<f64>,
}

impl Default for PeerRetuneLimiter {
    fn default() -> Self {
        Self::new(RADIO_PEER_RETUNE_BURST, RADIO_PEER_RETUNE_REFILL_MS)
    }
}

impl PeerRetuneLimiter {
    pub const fn new(burst: f64, refill_ms: f64) -> Self {
        Self {
            burst,
            refill_ms,
            tokens: burst,
            last_allow_ms: None,
        }
    }

    pub const fn for_track_force() -> Self {
        Self::new(RADIO_PEER_FORCE_BURST, RADIO_PEER_FORCE_REFILL_MS)
    }

    /// Our own send budget, kept under the server's per-second radio limit.
    pub const fn for_radio_send() -> Self {
        Self::new(RADIO_SEND_BURST, RADIO_SEND_REFILL_MS)
    }

    /// Consumes one token if available at `now_ms`. Rejects non-finite
    /// timestamps and never mutates state when denying.
    pub fn allow(&mut self, now_ms: f64) -> bool {
        if !now_ms.is_finite() || self.refill_ms <= 0.0 || self.burst < 1.0 {
            return false;
        }
        let available = match self.last_allow_ms {
            None => self.tokens,
            Some(prev) => {
                let elapsed = (now_ms - prev).max(0.0);
                (self.tokens + elapsed / self.refill_ms).min(self.burst)
            }
        };
        if available < 1.0 {
            return false;
        }
        self.tokens = available - 1.0;
        self.last_allow_ms = Some(self.last_allow_ms.map_or(now_ms, |p| p.max(now_ms)));
        true
    }
}

/// Candidate remote radio state before local-ownership, driver-role and
/// handle-deduplication filtering.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RemoteRadioSource {
    pub target: EntityRef,
    pub peer: u32,
    /// Local vehicle handle, if resolved. For `EntityRef::Player`, this must
    /// come only from the player's driver replica (`puppets::driver_car`),
    /// never from `p.riding`.
    pub guid: Option<Guid>,
    /// Whether the sender is an eligible driver/controller for this car
    /// (never a passenger).
    pub sender_is_driver: bool,
    /// Whether this vehicle is owned or controlled locally.
    pub owned_by_local: bool,
    pub pos: [f32; 3],
    pub desired: VehicleRadio,
    pub recv_age: Duration,
    pub one_way: Duration,
}

/// Selected remote vehicle ready for emitter and station-authority sync.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RemoteRadioTarget {
    pub target: EntityRef,
    pub peer: u32,
    pub guid: Guid,
    pub pos: [f32; 3],
    pub desired: VehicleRadio,
    pub recv_age: Duration,
    pub one_way: Duration,
}

/// Filters remote radio states down to vehicles the local player neither
/// drives nor owns/controls, taking state only from each car's driver (never a
/// passenger) and no older than [`RADIO_STALE`], and deduplicating
/// deterministically by vehicle handle so a stale passenger entry cannot
/// shadow a live driver.
pub fn select_remote_radio_targets(
    me: u32,
    local_driver_veh: Option<Guid>,
    owned_or_controlled: &HashSet<Guid>,
    sources: &[RemoteRadioSource],
) -> Vec<RemoteRadioTarget> {
    let mut eligible: Vec<RemoteRadioTarget> = sources
        .iter()
        .filter_map(|s| {
            if s.peer == me || s.owned_by_local || !s.sender_is_driver || s.recv_age > RADIO_STALE {
                return None;
            }
            let guid = s.guid?;
            if local_driver_veh == Some(guid) || owned_or_controlled.contains(&guid) {
                return None;
            }
            Some(RemoteRadioTarget {
                target: s.target,
                peer: s.peer,
                guid,
                pos: s.pos,
                desired: s.desired,
                recv_age: s.recv_age,
                one_way: s.one_way,
            })
        })
        .collect();

    eligible.sort_by_key(|t| match t.target {
        EntityRef::Object(id) => (0u8, id),
        EntityRef::Player(id) => (1u8, id),
    });

    let mut seen_guids: HashSet<Guid> = HashSet::new();
    eligible.retain(|t| seen_guids.insert(t.guid));
    eligible
}

/// Whether `station_hash` names a concrete station of the game (not zero,
/// `"OFF"`, the random-station sentinel, or the server's own station, which
/// `server_radio` plays and the game's radio in those cars doesn't).
#[inline]
pub const fn is_concrete_station_hash(station_hash: u32) -> bool {
    station_hash != 0
        && station_hash != HASH_RADIO_OFF
        && station_hash != HASH_RADIO_RANDOM
        && station_hash != larp_net::proto::SERVER_STATION_HASH
}

/// Normalizes a raw emitter reading into a wire [`VehicleRadio`].
pub fn normalize_radio_reading(
    enabled: bool,
    station_hash: u32,
    track: Option<(u32, u32, f64)>,
) -> VehicleRadio {
    if !enabled || !is_concrete_station_hash(station_hash) {
        return VehicleRadio::default();
    }
    let mut rad = VehicleRadio {
        flags: RADIO_ENABLED,
        station_hash,
        track_list_hash: 0,
        track_sound_hash: 0,
        track_time_ms: 0,
    };
    if let Some((list_hash, sound_hash, cur_s)) = track
        && list_hash != 0
        && sound_hash != 0
        && let Some(clamped_s) = clamp_track_time_s(cur_s, None)
    {
        rad.flags |= RADIO_HAS_TRACK;
        rad.track_list_hash = list_hash;
        rad.track_sound_hash = sound_hash;
        rad.track_time_ms = (clamped_s * 1000.0).min(f64::from(MAX_RADIO_TRACK_TIME_MS)) as u32;
    }
    rad
}

/// Decides when to send a [`VehicleRadio`] datagram: immediately on first
/// read, any enable/station/track change, or `> 1500 ms` track-time jump;
/// otherwise every `2500 ms` while ON (`5000 ms` while OFF).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RadioSendTracker {
    last_sent: Option<(VehicleRadio, f64)>,
}

impl RadioSendTracker {
    /// The reading to send now, if one is due. Changes nothing: only
    /// [`Self::sent`] does, once it has gone out.
    pub fn due(&self, read: Option<VehicleRadio>, now_ms: f64) -> Option<VehicleRadio> {
        let r = read?;
        let due = match self.last_sent {
            None => true,
            Some((prev, prev_t)) => {
                let changed = r.enabled() != prev.enabled()
                    || r.station_hash != prev.station_hash
                    || r.has_track() != prev.has_track()
                    || r.track_sound_hash != prev.track_sound_hash
                    || r.track_list_hash != prev.track_list_hash;
                let elapsed_ms = (now_ms - prev_t).max(0.0);
                let time_jumped = r.has_track() && prev.has_track() && {
                    let expected = i64::from(prev.track_time_ms) + elapsed_ms.round() as i64;
                    (i64::from(r.track_time_ms) - expected).abs() > RADIO_TIME_JUMP_MS
                };
                let heartbeat = if r.enabled() {
                    RADIO_HEARTBEAT_ON_MS
                } else {
                    RADIO_HEARTBEAT_OFF_MS
                };
                changed || time_jumped || elapsed_ms >= heartbeat
            }
        };
        due.then_some(r)
    }

    /// Records a reading as sent.
    pub fn sent(&mut self, r: VehicleRadio, now_ms: f64) {
        self.last_sent = Some((r, now_ms));
    }
}

/// Picks the due radio updates to send this tick within `budget`: the car we
/// sit in first, then the rest round-robin from just after the last one sent
/// (`cursor`), so the same cars cannot miss every time. Only those picked are
/// marked as sent; the rest stay due for the next tick.
pub fn pick_radio_sends(
    trackers: &mut HashMap<EntityRef, RadioSendTracker>,
    reads: &[(EntityRef, Option<VehicleRadio>)],
    occupied: Option<EntityRef>,
    cursor: &mut Option<EntityRef>,
    budget: &mut PeerRetuneLimiter,
    now_ms: f64,
) -> Vec<(EntityRef, VehicleRadio)> {
    let mut due: Vec<(EntityRef, VehicleRadio)> = reads
        .iter()
        .filter_map(|&(t, read)| Some((t, trackers.entry(t).or_default().due(read, now_ms)?)))
        .collect();
    due.sort_by_key(|&(t, _)| (Some(t) != occupied, t));
    let first = usize::from(due.first().is_some_and(|&(t, _)| Some(t) == occupied));
    if let Some(last) = *cursor {
        let rest = &mut due[first..];
        let next = rest
            .iter()
            .position(|&(t, _)| t > last)
            .unwrap_or(rest.len());
        rest.rotate_left(next);
    }
    let mut out = Vec::new();
    for (t, r) in due {
        if !budget.allow(now_ms) {
            break;
        }
        trackers.entry(t).or_default().sent(r, now_ms);
        if Some(t) != occupied {
            *cursor = Some(t);
        }
        out.push((t, r));
    }
    out
}

/// Emitter-level action to apply to a remote vehicle copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RadioEmitterAction {
    None,
    TurnOff,
    TuneOn(u32),
}

/// Per-copy-car radio emitter apply state (edge-triggered with periodic
/// re-verify and post-exit passenger recovery).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RadioApply {
    pub applied_enabled: Option<bool>,
    pub applied_station: u32,
    pub last_apply_ms: Option<f64>,
    pub was_passenger: bool,
    pub post_exit_until_ms: f64,
}

impl RadioApply {
    /// Decides whether to push a priority-4 radio override onto this copy
    /// car's emitter, enforcing the per-peer re-tune rate limiter on
    /// peer-driven changes and periodic re-verifies while keeping local
    /// passenger-exit recovery immediate.
    pub fn plan_emitter(
        &mut self,
        desired: &VehicleRadio,
        local_enabled: bool,
        local_station: u32,
        is_passenger_now: bool,
        now_ms: f64,
        peer_limiter: &mut PeerRetuneLimiter,
    ) -> RadioEmitterAction {
        if !now_ms.is_finite() {
            return RadioEmitterAction::None;
        }
        let want_on = desired.enabled() && is_concrete_station_hash(desired.station_hash);
        let want_station = if want_on { desired.station_hash } else { 0 };
        let exited_passenger = self.was_passenger && !is_passenger_now;
        self.was_passenger = is_passenger_now;
        if exited_passenger {
            self.post_exit_until_ms = now_ms + RADIO_POST_EXIT_MS;
        }
        let mismatch = (want_on != local_enabled) || (want_on && want_station != local_station);
        let desired_changed = self.applied_enabled != Some(want_on)
            || (want_on && self.applied_station != want_station);
        let in_post_exit = now_ms <= self.post_exit_until_ms;
        let reverify_due = self
            .last_apply_ms
            .is_none_or(|t| now_ms - t >= RADIO_REVERIFY_MS);

        if !mismatch {
            self.applied_enabled = Some(want_on);
            self.applied_station = want_station;
            return RadioEmitterAction::None;
        }
        let local_exit_recovery = !desired_changed && (exited_passenger || in_post_exit);
        if local_exit_recovery {
            self.applied_enabled = Some(want_on);
            self.applied_station = want_station;
            self.last_apply_ms = Some(now_ms);
            return if want_on {
                RadioEmitterAction::TuneOn(want_station)
            } else {
                RadioEmitterAction::TurnOff
            };
        }
        if desired_changed || reverify_due {
            if !peer_limiter.allow(now_ms) {
                return RadioEmitterAction::None;
            }
            self.applied_enabled = Some(want_on);
            self.applied_station = want_station;
            self.last_apply_ms = Some(now_ms);
            return if want_on {
                RadioEmitterAction::TuneOn(want_station)
            } else {
                RadioEmitterAction::TurnOff
            };
        }
        RadioEmitterAction::None
    }
}

/// Candidate remote vehicle copy competing for track/position authority on a
/// shared station.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RadioStationCandidate {
    pub target: EntityRef,
    pub peer: u32,
    pub entity: usize,
    pub station_hash: u32,
    pub radio: VehicleRadio,
    pub sent_ms: u32,
    pub dist_m: f32,
    pub local_passenger: bool,
}

/// Selects at most one winning remote copy per `station_hash` to drive
/// track/position sync:
/// 1. Never hijacks a station the local player is actively driving with.
/// 2. A copy car the local player sits in as passenger always wins.
/// 3. Otherwise the nearest audible copy within [`RADIO_AUDIBLE_RANGE_M`].
pub fn pick_station_authority(
    candidates: &[RadioStationCandidate],
    local_driver_station: Option<u32>,
) -> Vec<RadioStationCandidate> {
    let mut winners: Vec<RadioStationCandidate> = Vec::new();
    for &c in candidates {
        if !c.radio.enabled()
            || !c.radio.has_track()
            || !is_concrete_station_hash(c.station_hash)
            || c.radio.track_sound_hash == 0
            || c.radio.track_list_hash == 0
        {
            continue;
        }
        if local_driver_station == Some(c.station_hash) {
            continue;
        }
        if !c.local_passenger && (!c.dist_m.is_finite() || c.dist_m > RADIO_AUDIBLE_RANGE_M) {
            continue;
        }
        match winners
            .iter_mut()
            .find(|w| w.station_hash == c.station_hash)
        {
            None => winners.push(c),
            Some(w) => {
                let c_beats_w = (c.local_passenger && !w.local_passenger)
                    || (c.local_passenger == w.local_passenger && c.dist_m < w.dist_m);
                if c_beats_w {
                    *w = c;
                }
            }
        }
    }
    winners
}

/// Per-station track force / seek hysteresis state.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RadioTrackState {
    pub last_track_sound: u32,
    pub last_track_force_ms: Option<f64>,
    pub last_seek_ms: Option<f64>,
}

/// Track-level action to apply to a winning `audRadioStation*`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RadioTrackAction {
    None,
    ForceTrack {
        list_hash: u32,
        sound_hash: u32,
        target_s: f64,
    },
    Seek {
        target_s: f64,
        drift_s: f64,
    },
}

/// Estimates when the sender sampled a track timestamp on our monotonic ms
/// clock, folding in one-way transit latency and local receive age. `None`
/// past [`RADIO_MAX_LATENCY_COMP_MS`]: the position can no longer be carried
/// forward, so it is not corrected (after packet loss a playing track would
/// otherwise seek backwards).
pub fn estimated_sent_ms(now_ms: u32, recv_age: Duration, one_way: Duration) -> Option<u32> {
    let age_ms = recv_age.saturating_add(one_way).as_millis();
    (age_ms <= RADIO_MAX_LATENCY_COMP_MS as u128).then(|| now_ms.wrapping_sub(age_ms as u32))
}

/// Latency-compensated playback position (seconds) from a received track time.
pub fn compute_target_s(track_time_ms: u32, sent_ms: u32, clock_ms: u32) -> f64 {
    let latency_ms = (clock_ms.wrapping_sub(sent_ms) as i32).clamp(0, RADIO_MAX_LATENCY_COMP_MS);
    (f64::from(track_time_ms) + f64::from(latency_ms)) / 1000.0
}

/// Decides whether to force a different song or seek on the current song for a
/// shared station, enforcing hysteresis, cooldowns, retune deferral, and the
/// near-end guard.
///
/// `local_track` is `Some((local_sound_hash, local_time_s, local_dur_s))` when
/// a music track is playing locally, or `None` during DJ talk / ads / silence
/// or when it cannot be read: then the queue is kept and only the station is
/// synced.
pub fn plan_track_sync(
    state: &mut RadioTrackState,
    remote: &VehicleRadio,
    sent_ms: u32,
    clock_ms: u32,
    local_track: Option<(u32, f64, f64)>,
    retuning: bool,
    now_ms: f64,
    peer_limiter: &mut PeerRetuneLimiter,
) -> RadioTrackAction {
    if retuning
        || !now_ms.is_finite()
        || !remote.enabled()
        || !remote.has_track()
        || remote.track_sound_hash == 0
        || remote.track_list_hash == 0
    {
        return RadioTrackAction::None;
    }
    let raw_target_s = compute_target_s(remote.track_time_ms, sent_ms, clock_ms);
    let Some(capped_target_s) = clamp_track_time_s(raw_target_s, None) else {
        return RadioTrackAction::None;
    };
    if let Some((local_sound, local_s, dur_s)) = local_track
        && local_sound == remote.track_sound_hash
    {
        if !local_s.is_finite() || local_s < 0.0 {
            return RadioTrackAction::None;
        }
        let known_dur = (dur_s.is_finite() && dur_s > 0.0).then_some(dur_s);
        if let Some(d) = known_dur
            && raw_target_s >= d - RADIO_NEAR_END_GUARD_S
        {
            return RadioTrackAction::None;
        }
        let Some(clamped_target) = clamp_track_time_s(raw_target_s, known_dur) else {
            return RadioTrackAction::None;
        };
        let drift_s = clamped_target - local_s;
        if drift_s.abs() <= RADIO_SEEK_THRESHOLD_S {
            return RadioTrackAction::None;
        }
        let seek_ready = state
            .last_seek_ms
            .is_none_or(|t| now_ms - t >= RADIO_SEEK_COOLDOWN_MS);
        let force_ready = state
            .last_track_force_ms
            .is_none_or(|t| now_ms - t >= RADIO_FORCE_COOLDOWN_MS);
        if seek_ready && force_ready {
            state.last_seek_ms = Some(now_ms);
            return RadioTrackAction::Seek {
                target_s: clamped_target,
                drift_s,
            };
        }
        return RadioTrackAction::None;
    }

    if local_track.is_none() {
        return RadioTrackAction::None;
    }
    let force_ready = state
        .last_track_force_ms
        .is_none_or(|t| now_ms - t >= RADIO_FORCE_COOLDOWN_MS);
    if force_ready && peer_limiter.allow(now_ms) {
        state.last_track_force_ms = Some(now_ms);
        state.last_seek_ms = Some(now_ms);
        state.last_track_sound = remote.track_sound_hash;
        return RadioTrackAction::ForceTrack {
            list_hash: remote.track_list_hash,
            sound_hash: remote.track_sound_hash,
            target_s: capped_target_s,
        };
    }
    RadioTrackAction::None
}

// ---------------------------------------------------------------------------
// Session-scoped controller state
// ---------------------------------------------------------------------------

struct RadioState {
    started: Instant,
    last_tick: Option<Instant>,
    seq: u32,
    send_trackers: HashMap<EntityRef, RadioSendTracker>,
    send_budget: PeerRetuneLimiter,
    send_cursor: Option<EntityRef>,
    apply_states: HashMap<EntityRef, RadioApply>,
    peer_retunes: HashMap<u32, PeerRetuneLimiter>,
    peer_track_forces: HashMap<u32, PeerRetuneLimiter>,
    stations: Vec<(u32, RadioTrackState)>,
    warned_mask: u32,
    log_window: Option<(Instant, u32)>,
}

impl Default for RadioState {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            last_tick: None,
            seq: 0,
            send_trackers: HashMap::new(),
            send_budget: PeerRetuneLimiter::for_radio_send(),
            send_cursor: None,
            apply_states: HashMap::new(),
            peer_retunes: HashMap::new(),
            peer_track_forces: HashMap::new(),
            stations: Vec::new(),
            warned_mask: 0,
            log_window: None,
        }
    }
}

impl RadioState {
    fn warn_once(&mut self, bit: u8, logs: &mut Vec<String>, msg: &str) {
        let mask = 1u32 << bit;
        if self.warned_mask & mask == 0 {
            self.warned_mask |= mask;
            logs.push(format!("radio: {msg}"));
        }
    }

    fn log_rate_limited(&mut self, now: Instant, logs: &mut Vec<String>, msg: String) {
        let (since, count) = self.log_window.get_or_insert((now, 0));
        if now.saturating_duration_since(*since) >= Duration::from_secs(10) {
            *since = now;
            *count = 0;
        }
        if *count < 24 {
            *count += 1;
            logs.push(format!("radio: {msg}"));
        }
    }
}

static RADIO: LazyLock<Mutex<RadioState>> = LazyLock::new(|| Mutex::new(RadioState::default()));

/// Clears all session-scoped radio tracking state on disconnect or rejoin.
pub fn reset() {
    *RADIO.lock().unwrap_or_else(|e| e.into_inner()) = RadioState::default();
}

/// Game-thread radio tick: samples our owned/driven vehicles to send updates,
/// and applies received radio states to remote vehicle copies.
pub fn tick(m: &Mod, client: &Client, view: &View) {
    let Some(me) = view.id else { return };
    if !world::screen_faded_in(m) {
        return;
    }
    let now = Instant::now();
    {
        let mut st = RADIO.lock().unwrap_or_else(|e| e.into_inner());
        if st
            .last_tick
            .is_some_and(|t| now.saturating_duration_since(t) < TICK_EVERY)
        {
            return;
        }
        st.last_tick = Some(now);
    }

    #[cfg(windows)]
    tick_windows(m, client, view, me, now);
    #[cfg(not(windows))]
    let _ = (m, client, view, me, now);
}

// ---------------------------------------------------------------------------
// Verified title offsets, entry bytes, and Windows engine bindings
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod engine {
    use std::sync::OnceLock;

    use larp_mod_api::Guid;
    use larp_net::VehicleRadio;

    use super::{is_concrete_station_hash, normalize_radio_reading};

    pub(super) const USER_MIN_ADDR: usize = 0x1_0000;
    const ENTITY_TYPE_OFF: usize = 0x30;
    const ENTITY_TYPE_VEHICLE: u8 = 2;

    // Build headers for game_scarlett_master.exe 1.0.2.1 (same as outfit.rs / paint_factory.rs).
    const STAMP: u32 = 0x6AF7_83D4;
    const SIZE: u32 = 0x0B06_D000;

    // Struct offsets verified statically against 1.0.2.1 (GotTwoApples docs/research/radio/NOTES.md).
    // Live-confirmation notes carried over (not yet verified in game):
    // - Confirm whether `start_clock_s` vs `0.0` in `RadioTrackRequest` gives the smoothest transition.
    // - Confirm exterior 3D audibility on remote copies when standing outside the car.
    // - Confirm `station_find_sound` skips cleanly when a peer's track list is locked locally.
    pub(super) const RADIO_MGR_IS_DRIVER_OFF: usize = 0xFFF;
    const RADIO_EMITTER_ACTIVE_STATION_OFF: usize = 0x1C0;
    const RADIO_EMITTER_TUNED_HASH_OFF: usize = 0x380;
    const RADIO_EMITTER_RETUNE_STATE_OFF: usize = 0x38C;
    const RADIO_EMITTER_IS_ON_OFF: usize = 0x3D7;
    pub(super) const RADIO_STATION_ID_OFF: usize = 0x08;
    const RADIO_STATION_SETTINGS_OFF: usize = 0x360;
    const RADIO_TRACK_LIST_SETTINGS_OFF: usize = 0x2F0;
    const RADIO_TRACK_SOUND_SETTINGS_OFF: usize = 0x2F8;
    const RADIO_META_NAME_HASH_OFF: usize = 0x08;
    pub(super) const RADIO_META_TYPE_TRACK_LIST: u32 = 0x1C;
    pub(super) const RADIO_PRIO_PLAYER_WHEEL: i32 = 4;
    pub(super) const RADIO_STATE_ON: u64 = 0x0000_0001_0000_0001;
    pub(super) const RADIO_STATE_OFF: u64 = 0x0000_0002_0000_0002;

    /// `g_RadioAudioEntity` pointer singleton (`0x04C0_8390` loads `[rip + 0x5f54a61]`).
    pub(super) const RVA_G_RADIO_AUDIO_ENTITY: usize = 0x0AB5_CDF8;
    const G_RADIO_REF: (usize, [u8; 14]) = (
        0x04C0_8390,
        [
            0x48, 0x8B, 0x05, 0x61, 0x4A, 0xF5, 0x05, 0x8B, 0x80, 0x64, 0x09, 0x00, 0x00, 0xC3,
        ],
    );
    /// `Guid` -> `CEntity*` resolver (same as `paint_factory.rs`).
    const RVA_RESOLVE: usize = 0x00D3_5050;
    const RESOLVE_BYTES: [u8; 8] = [0x56, 0x48, 0x83, 0xEC, 0x20, 0xE8, 0x76, 0x22];

    // Direct zero-scrThread radio RVAs and their verified 1.0.2.1 entry bytes.
    pub(super) const RVA_VEH_HAS_RADIO_PLAYER: usize = 0x0512_3680;
    const BYTES_VEH_HAS_RADIO_PLAYER: [u8; 16] = [
        0x48, 0x83, 0xEC, 0x28, 0x48, 0x85, 0xC9, 0x74, 0x33, 0x8B, 0x89, 0x9C, 0x00, 0x00, 0x00,
        0xE8,
    ];
    pub(super) const RVA_VEH_GET_EMITTER_CONST: usize = 0x04FD_45C0;
    const BYTES_VEH_GET_EMITTER_CONST: [u8; 16] = [
        0x48, 0x83, 0xEC, 0x28, 0x48, 0x85, 0xC9, 0x74, 0x3E, 0x8B, 0x89, 0x9C, 0x00, 0x00, 0x00,
        0xE8,
    ];
    pub(super) const RVA_VEH_GET_EMITTER_MUT: usize = 0x0183_B510;
    const BYTES_VEH_GET_EMITTER_MUT: [u8; 16] = [
        0x56, 0x57, 0x48, 0x83, 0xEC, 0x28, 0x48, 0x85, 0xC9, 0x0F, 0x84, 0x89, 0x00, 0x00, 0x00,
        0x48,
    ];
    pub(super) const RVA_RADIO_MGR_FIND_STATION_BY_HASH: usize = 0x009C_9040;
    const BYTES_RADIO_MGR_FIND_STATION_BY_HASH: [u8; 16] = [
        0x56, 0x48, 0x83, 0xEC, 0x20, 0x81, 0xFA, 0x68, 0x35, 0xE2, 0xEB, 0x75, 0x30, 0x48, 0x8B,
        0x05,
    ];
    pub(super) const RVA_RADIO_OVERRIDE_CTOR: usize = 0x014E_4890;
    const BYTES_RADIO_OVERRIDE_CTOR: [u8; 16] = [
        0xC5, 0xF8, 0x28, 0x0D, 0x98, 0x73, 0xC7, 0x04, 0xC5, 0xF8, 0x57, 0xC0, 0x48, 0xC7, 0x41,
        0x20,
    ];
    pub(super) const RVA_RADIO_EMITTER_PUSH_OVERRIDE: usize = 0x014E_4FC0;
    const BYTES_RADIO_EMITTER_PUSH_OVERRIDE: [u8; 16] = [
        0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC,
        0x08,
    ];
    const RVA_STATION_GET_CURRENT_TRACK: usize = 0x0510_3000;
    const BYTES_STATION_GET_CURRENT_TRACK: [u8; 8] =
        [0xE9, 0x2B, 0x00, 0x00, 0x00, 0xCC, 0xCC, 0xCC];
    const RVA_TRACK_GET_CURRENT_TIME: usize = 0x051D_3B90;
    const BYTES_TRACK_GET_CURRENT_TIME: [u8; 16] = [
        0x56, 0x57, 0x48, 0x83, 0xEC, 0x38, 0xC5, 0xF8, 0x29, 0x74, 0x24, 0x20, 0xC5, 0xFB, 0x10,
        0xB1,
    ];
    const RVA_TRACK_GET_DURATION: usize = 0x04FC_4550;
    const BYTES_TRACK_GET_DURATION: [u8; 16] = [
        0x48, 0x83, 0xEC, 0x38, 0xC5, 0xF8, 0x29, 0x74, 0x24, 0x20, 0xC5, 0xFB, 0x10, 0xB1, 0x50,
        0x03,
    ];
    pub(super) const RVA_STATION_CLOCK_LOOKUP: usize = 0x051D_3C40;
    const BYTES_STATION_CLOCK_LOOKUP: [u8; 8] = [0xE9, 0x0B, 0x00, 0x00, 0x00, 0xCC, 0xCC, 0xCC];
    pub(super) const RVA_STATION_SKIP_CURRENT_TRACK_TO_TIME: usize = 0x0246_0B30;
    const BYTES_STATION_SKIP_CURRENT_TRACK_TO_TIME: [u8; 16] = [
        0x56, 0x57, 0x48, 0x83, 0xEC, 0x38, 0xC5, 0xF8, 0x29, 0x74, 0x24, 0x20, 0xC5, 0xF9, 0x28,
        0xF1,
    ];
    pub(super) const RVA_STATION_FIND_SOUND: usize = 0x0246_07A0;
    const BYTES_STATION_FIND_SOUND: [u8; 16] = [
        0x56, 0x48, 0x83, 0xEC, 0x20, 0x4C, 0x89, 0xC6, 0xE8, 0xF3, 0x00, 0x00, 0x00, 0x48, 0x85,
        0xC0,
    ];
    pub(super) const RVA_STATION_CLEAR_QUEUE: usize = 0x0243_03A0;
    const BYTES_STATION_CLEAR_QUEUE: [u8; 16] = [
        0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20, 0x48, 0x8D, 0xB1, 0x58, 0x01, 0x00, 0x00, 0x48,
        0x89,
    ];
    pub(super) const RVA_STATION_ENQUEUE_TRACK: usize = 0x0245_E150;
    const BYTES_STATION_ENQUEUE_TRACK: [u8; 16] = [
        0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x20, 0x48, 0x89, 0xD7, 0x48, 0x89,
        0xCE,
    ];
    pub(super) const RVA_TRACK_REQ_CTOR: usize = 0x009B_2EC0;
    const BYTES_TRACK_REQ_CTOR: [u8; 16] = [
        0x56, 0x48, 0x83, 0xEC, 0x20, 0x48, 0x89, 0xCE, 0xE8, 0x23, 0x00, 0x00, 0x00, 0xC5, 0xF8,
        0x57,
    ];
    pub(super) const RVA_GET_GAME_DAT_MGR: usize = 0x04DD_B100;
    const BYTES_GET_GAME_DAT_MGR: [u8; 16] = [
        0x48, 0x63, 0xC1, 0x48, 0x8D, 0x15, 0x96, 0x32, 0x87, 0x02, 0x48, 0x8B, 0x04, 0xC2, 0xC3,
        0xCC,
    ];
    pub(super) const RVA_GAME_DAT_LOOKUP_CLASS: usize = 0x04E7_E0F0;
    const BYTES_GAME_DAT_LOOKUP_CLASS: [u8; 16] = [
        0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20, 0x45, 0x31, 0xC9, 0x44, 0x89, 0xC7, 0x48, 0x89,
        0xCB,
    ];

    #[repr(C, align(16))]
    struct GuidWords([u64; 2]);

    #[repr(C, align(16))]
    pub(super) struct RadioOverrideBuf(pub(super) [u8; 0x40]);

    #[repr(C, align(16))]
    pub(super) struct RadioTrackReqBuf(pub(super) [u8; 0x50]);

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn ReadProcessMemory(
            process: isize,
            at: *const u8,
            to: *mut u8,
            size: usize,
            got: *mut usize,
        ) -> i32;
    }

    /// Reads plain data from this process, failing cleanly on unmapped memory.
    pub(super) fn read_mem<T: Copy>(at: usize) -> Option<T> {
        let len = size_of::<T>();
        if at < USER_MIN_ADDR || at.checked_add(len).is_none() {
            return None;
        }
        let mut value = std::mem::MaybeUninit::<T>::uninit();
        let mut got = 0usize;
        // SAFETY: copies `len` bytes from our own process into `value`.
        let ok = unsafe {
            ReadProcessMemory(
                -1,
                at as *const u8,
                value.as_mut_ptr().cast(),
                len,
                &mut got,
            )
        };
        // SAFETY: every byte was initialized when `ok != 0 && got == len`.
        (ok != 0 && got == len).then(|| unsafe { value.assume_init() })
    }

    #[derive(Clone, Copy)]
    pub(super) struct Caps {
        pub(super) read_ok: bool,
        pub(super) emitter_ok: bool,
        pub(super) track_read_ok: bool,
        pub(super) track_dur_ok: bool,
        pub(super) track_seek_ok: bool,
        pub(super) track_force_ok: bool,
        pub(super) track_clock_ok: bool,
    }

    fn pe_matches(base: usize) -> bool {
        let Some(pe_off) = read_mem::<u32>(base + 0x3C).filter(|&off| off <= 0x300) else {
            return false;
        };
        let Some(pe) = base.checked_add(pe_off as usize) else {
            return false;
        };
        read_mem::<[u8; 2]>(base) == Some(*b"MZ")
            && read_mem::<[u8; 4]>(pe) == Some(*b"PE\0\0")
            && read_mem::<u32>(pe + 8) == Some(STAMP)
            && read_mem::<u32>(pe + 80) == Some(SIZE)
    }

    /// Verifies the build headers and every radio entry point once per run.
    pub(super) fn caps() -> Option<Caps> {
        static CAPS: OnceLock<Option<Caps>> = OnceLock::new();
        *CAPS.get_or_init(|| {
            let base = crate::pool::title()?;
            if !pe_matches(base)
                || !crate::pool::matches_code(G_RADIO_REF.0, &G_RADIO_REF.1)
                || !crate::pool::matches_code(RVA_RESOLVE, &RESOLVE_BYTES)
            {
                return None;
            }
            let read_ok =
                crate::pool::matches_code(RVA_VEH_HAS_RADIO_PLAYER, &BYTES_VEH_HAS_RADIO_PLAYER)
                    && crate::pool::matches_code(
                        RVA_VEH_GET_EMITTER_CONST,
                        &BYTES_VEH_GET_EMITTER_CONST,
                    );
            let emitter_ok = read_ok
                && crate::pool::matches_code(RVA_VEH_GET_EMITTER_MUT, &BYTES_VEH_GET_EMITTER_MUT)
                && crate::pool::matches_code(
                    RVA_RADIO_MGR_FIND_STATION_BY_HASH,
                    &BYTES_RADIO_MGR_FIND_STATION_BY_HASH,
                )
                && crate::pool::matches_code(RVA_RADIO_OVERRIDE_CTOR, &BYTES_RADIO_OVERRIDE_CTOR)
                && crate::pool::matches_code(
                    RVA_RADIO_EMITTER_PUSH_OVERRIDE,
                    &BYTES_RADIO_EMITTER_PUSH_OVERRIDE,
                );
            let track_read_ok = crate::pool::matches_code(
                RVA_STATION_GET_CURRENT_TRACK,
                &BYTES_STATION_GET_CURRENT_TRACK,
            ) && crate::pool::matches_code(
                RVA_TRACK_GET_CURRENT_TIME,
                &BYTES_TRACK_GET_CURRENT_TIME,
            );
            let track_dur_ok =
                crate::pool::matches_code(RVA_TRACK_GET_DURATION, &BYTES_TRACK_GET_DURATION);
            let track_seek_ok = crate::pool::matches_code(
                RVA_STATION_SKIP_CURRENT_TRACK_TO_TIME,
                &BYTES_STATION_SKIP_CURRENT_TRACK_TO_TIME,
            );
            let track_clock_ok =
                crate::pool::matches_code(RVA_STATION_CLOCK_LOOKUP, &BYTES_STATION_CLOCK_LOOKUP);
            let dat_mgr_ok =
                crate::pool::matches_code(RVA_GET_GAME_DAT_MGR, &BYTES_GET_GAME_DAT_MGR)
                    && crate::pool::matches_code(
                        RVA_GAME_DAT_LOOKUP_CLASS,
                        &BYTES_GAME_DAT_LOOKUP_CLASS,
                    );
            let track_force_ok =
                crate::pool::matches_code(RVA_STATION_FIND_SOUND, &BYTES_STATION_FIND_SOUND)
                    && crate::pool::matches_code(
                        RVA_STATION_CLEAR_QUEUE,
                        &BYTES_STATION_CLEAR_QUEUE,
                    )
                    && crate::pool::matches_code(
                        RVA_STATION_ENQUEUE_TRACK,
                        &BYTES_STATION_ENQUEUE_TRACK,
                    )
                    && crate::pool::matches_code(RVA_TRACK_REQ_CTOR, &BYTES_TRACK_REQ_CTOR)
                    && dat_mgr_ok;
            Some(Caps {
                read_ok,
                emitter_ok,
                track_read_ok,
                track_dur_ok,
                track_seek_ok,
                track_force_ok,
                track_clock_ok,
            })
        })
    }

    /// Resolves a vehicle `Guid` to its `CVehicle*` under the native lock.
    ///
    /// # Safety
    /// Caller holds the title's native lock on the game thread and `caps()`
    /// succeeded.
    pub(super) unsafe fn resolve_vehicle(base: usize, car: Guid) -> Option<usize> {
        if car.low == 0 {
            return None;
        }
        let words = GuidWords([car.low, car.high]);
        // SAFETY: `RESOLVE_BYTES` checked in `caps()`; caller holds native lock.
        let resolve: extern "system" fn(*const GuidWords) -> usize =
            unsafe { std::mem::transmute(base + RVA_RESOLVE) };
        let entity = resolve(&words);
        if entity < USER_MIN_ADDR {
            return None;
        }
        (read_mem::<u8>(entity + ENTITY_TYPE_OFF) == Some(ENTITY_TYPE_VEHICLE)).then_some(entity)
    }

    /// Turns `veh`'s radio off with a player-wheel-priority override; whether
    /// the emitter took it, or `None` without an emitter.
    ///
    /// # Safety
    /// Caller holds the native lock on the game thread, `caps.emitter_ok`,
    /// and `veh` is a live `CVehicle*`.
    pub(super) unsafe fn push_radio_off(base: usize, veh: usize) -> Option<bool> {
        // SAFETY: entry bytes verified in `caps()`; caller holds native lock.
        let get_emitter_mut: extern "system" fn(usize) -> usize =
            unsafe { std::mem::transmute(base + RVA_VEH_GET_EMITTER_MUT) };
        let override_ctor: extern "system" fn(*mut u8) -> *mut u8 =
            unsafe { std::mem::transmute(base + RVA_RADIO_OVERRIDE_CTOR) };
        let push_override: extern "system" fn(usize, *const u8) -> u8 =
            unsafe { std::mem::transmute(base + RVA_RADIO_EMITTER_PUSH_OVERRIDE) };
        let em = get_emitter_mut(veh);
        if em < USER_MIN_ADDR {
            return None;
        }
        let mut ov = RadioOverrideBuf([0u8; 0x40]);
        override_ctor(ov.0.as_mut_ptr());
        ov.0[0x00..0x08].copy_from_slice(&0u64.to_le_bytes());
        ov.0[0x20..0x28].copy_from_slice(&RADIO_STATE_OFF.to_le_bytes());
        ov.0[0x28..0x2C].copy_from_slice(&RADIO_PRIO_PLAYER_WHEEL.to_le_bytes());
        ov.0[0x2C..0x30].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        ov.0[0x38] |= 0x40;
        Some(push_override(em, ov.0.as_ptr()) != 0)
    }

    /// # Safety
    /// Caller holds the native lock on the game thread, `caps.read_ok`, and
    /// `veh` is a live `CVehicle*`.
    pub(super) unsafe fn veh_has_radio(base: usize, veh: usize) -> bool {
        if veh < USER_MIN_ADDR {
            return false;
        }
        // SAFETY: entry bytes verified in `caps()`.
        let f: extern "system" fn(usize) -> u8 =
            unsafe { std::mem::transmute(base + RVA_VEH_HAS_RADIO_PLAYER) };
        f(veh) != 0
    }

    /// Reads a live vehicle's radio emitter without creating one:
    /// `(emitter_ptr, enabled, station_hash, station_ptr, retuning)`.
    ///
    /// # Safety
    /// Caller holds the native lock on the game thread, `caps.read_ok`, and
    /// `veh` is a live `CVehicle*`.
    pub(super) unsafe fn read_emitter_radio_state(
        base: usize,
        veh: usize,
    ) -> Option<(usize, bool, u32, usize, bool)> {
        if veh < USER_MIN_ADDR {
            return None;
        }
        // SAFETY: entry bytes verified in `caps()`.
        let f: extern "system" fn(usize) -> usize =
            unsafe { std::mem::transmute(base + RVA_VEH_GET_EMITTER_CONST) };
        let em = f(veh);
        if em < USER_MIN_ADDR {
            return Some((0, false, 0, 0, false));
        }
        let enabled = read_mem::<u8>(em + RADIO_EMITTER_IS_ON_OFF).unwrap_or(0) != 0;
        let station_ptr = read_mem::<usize>(em + RADIO_EMITTER_ACTIVE_STATION_OFF).unwrap_or(0);
        let active_hash = if station_ptr >= USER_MIN_ADDR {
            read_mem::<usize>(station_ptr + RADIO_STATION_SETTINGS_OFF)
                .filter(|&s| s >= USER_MIN_ADDR)
                .and_then(|s| read_mem::<u32>(s + RADIO_META_NAME_HASH_OFF))
                .unwrap_or(0)
        } else {
            0
        };
        let tuned_hash = read_mem::<u32>(em + RADIO_EMITTER_TUNED_HASH_OFF).unwrap_or(0);
        let station_hash = if active_hash != 0 {
            active_hash
        } else {
            tuned_hash
        };
        let retuning = read_mem::<u32>(em + RADIO_EMITTER_RETUNE_STATE_OFF).unwrap_or(0) == 3;
        Some((em, enabled, station_hash, station_ptr, retuning))
    }

    /// Reads the active music track on `station_ptr`:
    /// `(list_hash, sound_hash, cur_s, dur_s)`. Returns `None` during DJ talk,
    /// ads, or when track RVAs are unavailable.
    ///
    /// # Safety
    /// Caller holds the native lock on the game thread and `station_ptr` is a
    /// live `audRadioStation*`.
    pub(super) unsafe fn read_station_current_track(
        base: usize,
        caps: Caps,
        station_ptr: usize,
    ) -> Option<(u32, u32, f64, f64)> {
        if !caps.track_read_ok || station_ptr < USER_MIN_ADDR {
            return None;
        }
        // SAFETY: entry bytes verified in `caps()`.
        let get_trk: extern "system" fn(usize) -> usize =
            unsafe { std::mem::transmute(base + RVA_STATION_GET_CURRENT_TRACK) };
        let trk = get_trk(station_ptr);
        if trk < USER_MIN_ADDR {
            return None;
        }
        let list_ptr = read_mem::<usize>(trk + RADIO_TRACK_LIST_SETTINGS_OFF)
            .filter(|&p| p >= USER_MIN_ADDR)?;
        let sound_ptr = read_mem::<usize>(trk + RADIO_TRACK_SOUND_SETTINGS_OFF)
            .filter(|&p| p >= USER_MIN_ADDR)?;
        let list_hash = read_mem::<u32>(list_ptr + RADIO_META_NAME_HASH_OFF).filter(|&h| h != 0)?;
        let sound_hash =
            read_mem::<u32>(sound_ptr + RADIO_META_NAME_HASH_OFF).filter(|&h| h != 0)?;

        // SAFETY: entry bytes verified in `caps()`.
        let get_time: extern "system" fn(usize) -> f64 =
            unsafe { std::mem::transmute(base + RVA_TRACK_GET_CURRENT_TIME) };
        let cur_s = get_time(trk);
        if !cur_s.is_finite() {
            return None;
        }
        let dur_s = if caps.track_dur_ok {
            // SAFETY: entry bytes verified in `caps()`.
            let get_dur: extern "system" fn(usize) -> f64 =
                unsafe { std::mem::transmute(base + RVA_TRACK_GET_DURATION) };
            let d = get_dur(trk);
            if d.is_finite() && d > 0.0 { d } else { 0.0 }
        } else {
            0.0
        };
        Some((list_hash, sound_hash, cur_s.max(0.0), dur_s))
    }

    /// Samples a live vehicle's radio directly from its emitter.
    ///
    /// # Safety
    /// Caller holds the native lock on the game thread and `veh` is a live
    /// `CVehicle*`.
    pub(super) unsafe fn read_vehicle_radio(
        base: usize,
        caps: Caps,
        veh: usize,
    ) -> Option<VehicleRadio> {
        if !caps.read_ok || !unsafe { veh_has_radio(base, veh) } {
            return None;
        }
        let (_, enabled, station_hash, station_ptr, _) =
            unsafe { read_emitter_radio_state(base, veh) }?;
        let track = if enabled && is_concrete_station_hash(station_hash) {
            unsafe { read_station_current_track(base, caps, station_ptr) }
                .map(|(list_hash, sound_hash, cur_s, _)| (list_hash, sound_hash, cur_s))
        } else {
            None
        };
        Some(normalize_radio_reading(enabled, station_hash, track))
    }
}

#[cfg(windows)]
fn tick_windows(m: &Mod, client: &Client, view: &View, me: u32, now: Instant) {
    let Some(caps) = engine::caps() else {
        return;
    };

    // Gather all handle & coordinate queries via natives before taking the
    // title's native lock.
    let player = game::player_ped(m);
    let local_pos = player
        .and_then(|p| game::coords(m, p))
        .map(|c| [c.x, c.y, c.z]);
    let cur_veh = player.and_then(|p| world::vehicle_of(m, p));
    let at_wheel = match (player, cur_veh) {
        (Some(p), Some(v)) => world::seat_occupant(m, v, -1) == Some(Some(p)),
        _ => false,
    };

    // 1. Owned/controlled vehicles: never let remote radio touch any of these,
    // and sample the ones we are authoritative for.
    let mut owned_sources: Vec<(EntityRef, Guid)> = Vec::new();
    let mut owned_or_controlled: HashSet<Guid> = HashSet::new();
    let mut seen_send_guids: HashSet<Guid> = HashSet::new();
    let local_driver_veh = at_wheel.then_some(cur_veh).flatten();
    if let Some(v) = local_driver_veh {
        owned_or_controlled.insert(v);
        match objects::object_id_for_vehicle(v) {
            Some(oid) => {
                if view.objects.get(&oid).is_some_and(|o| o.owner == me)
                    && seen_send_guids.insert(v)
                {
                    owned_sources.push((EntityRef::Object(oid), v));
                }
            }
            None => {
                if seen_send_guids.insert(v) {
                    owned_sources.push((EntityRef::Player(0), v));
                }
            }
        }
    }
    let tracked_parked: HashSet<EntityRef> = {
        let st = RADIO.lock().unwrap_or_else(|e| e.into_inner());
        st.send_trackers.keys().copied().collect()
    };
    for (&oid, net) in &view.objects {
        if net.kind != ObjectKind::Vehicle || net.owner != me {
            continue;
        }
        let Some(g) = objects::seat_vehicle(oid) else {
            continue;
        };
        owned_or_controlled.insert(g);
        let target = EntityRef::Object(oid);
        let parked = net.tag & PARKED_TAG != 0 && net.street.is_none();
        if parked && !tracked_parked.contains(&target) {
            continue;
        }
        // Never publish radio for a shared car while sitting in it as passenger.
        if cur_veh == Some(g) && !at_wheel {
            continue;
        }
        if seen_send_guids.insert(g) {
            owned_sources.push((target, g));
        }
    }

    // The car we sit in goes first when sends are short.
    let occupied = owned_sources
        .iter()
        .find(|&&(_, g)| cur_veh == Some(g))
        .map(|&(t, _)| t);

    // 2. Remote vehicle copies with a received radio state.
    let mut remote_candidates: Vec<RemoteRadioSource> = Vec::new();
    for (&oid, &(_seq, radio, recv_at)) in &view.object_radios {
        let Some(net) = view.objects.get(&oid) else {
            continue;
        };
        if net.kind != ObjectKind::Vehicle || net.owner == me {
            continue;
        }
        let guid = objects::seat_vehicle(oid);
        let owner_is_passenger = view
            .states
            .get(&net.owner)
            .is_some_and(|(s, _)| is_passenger_in_object(s, oid));
        let other_driving = view
            .states
            .iter()
            .any(|(&pid, (s, _))| pid != net.owner && is_driver_of_object(s, oid));
        let pos = guid
            .and_then(|g| game::coords(m, g))
            .map(|c| [c.x, c.y, c.z])
            .or_else(|| view.object_states.get(&oid).map(|(s, _)| s.pos))
            .unwrap_or(net.pos);
        let one_way = view
            .player_rtt
            .get(&net.owner)
            .copied()
            .or(view.server_rtt)
            .map_or(Duration::ZERO, |r| r / 2);
        remote_candidates.push(RemoteRadioSource {
            target: EntityRef::Object(oid),
            peer: net.owner,
            guid,
            sender_is_driver: !owner_is_passenger && !other_driving,
            owned_by_local: guid.is_some_and(crate::is_ours),
            pos,
            desired: radio,
            recv_age: now.saturating_duration_since(recv_at),
            one_way,
        });
    }
    for (&pid, &(_seq, radio, recv_at)) in &view.player_radios {
        if pid == me {
            continue;
        }
        let driver_state = view.states.get(&pid).is_some_and(|(s, _)| {
            is_driver_state(s)
                && (s.seat_parent == 0 || s.seat_parent == UNRESOLVED_SEAT_PARENT)
        });
        let guid = puppets::driver_car(pid);
        let pos = guid
            .and_then(|g| game::coords(m, g))
            .map(|c| [c.x, c.y, c.z])
            .or_else(|| view.states.get(&pid).map(|(s, _)| s.pos))
            .unwrap_or([0.0; 3]);
        let one_way = view
            .player_rtt
            .get(&pid)
            .copied()
            .or(view.server_rtt)
            .map_or(Duration::ZERO, |r| r / 2);
        remote_candidates.push(RemoteRadioSource {
            target: EntityRef::Player(pid),
            peer: pid,
            guid,
            sender_is_driver: driver_state,
            owned_by_local: guid.is_some_and(|g| crate::is_ours(g) || objects::is_object(g)),
            pos,
            desired: radio,
            recv_age: now.saturating_duration_since(recv_at),
            one_way,
        });
    }
    let remote_inputs = select_remote_radio_targets(
        me,
        local_driver_veh,
        &owned_or_controlled,
        &remote_candidates,
    );

    let mut outgoing: Vec<(EntityRef, u32, VehicleRadio)> = Vec::new();
    let mut logs: Vec<String> = Vec::new();

    {
        let mut guard = RADIO.lock().unwrap_or_else(|e| e.into_inner());
        let st = &mut *guard;
        let now_ms = now.saturating_duration_since(st.started).as_secs_f64() * 1000.0;
        let clock_ms = now.saturating_duration_since(st.started).as_millis() as u32;

        // Prune send trackers for vehicles we no longer drive/own.
        let active_owned: HashSet<EntityRef> = owned_sources.iter().map(|(t, _)| *t).collect();
        st.send_trackers.retain(|t, _| active_owned.contains(t));
        // Prune apply states for remote cars no longer present.
        let active_remote: HashSet<EntityRef> = remote_inputs.iter().map(|c| c.target).collect();
        st.apply_states.retain(|t, _| active_remote.contains(t));
        // Prune per-peer rate limiters for players no longer connected.
        st.peer_retunes.retain(|pid, _| view.players.contains_key(pid));
        st.peer_track_forces.retain(|pid, _| view.players.contains_key(pid));

        let _ = crate::pool::with_native_lock(|base| {
            // Send path: sample our owned/driven vehicles directly.
            if caps.read_ok {
                let mut reads: Vec<(EntityRef, Option<VehicleRadio>)> = Vec::new();
                for &(target, guid) in &owned_sources {
                    // SAFETY: native lock held on game thread; `caps()` verified entry bytes.
                    let Some(veh) = (unsafe { engine::resolve_vehicle(base, guid) }) else {
                        continue;
                    };
                    let mut read = unsafe { engine::read_vehicle_radio(base, caps, veh) };
                    // A car tuned to the server's station says so instead, with
                    // the game's own radio in it off.
                    let game_on = read.is_some_and(|r| r.enabled());
                    let driving = at_wheel && cur_veh == Some(guid);
                    match crate::server_radio::reading(guid, game_on, driving, now) {
                        crate::server_radio::Reading::Game => {}
                        crate::server_radio::Reading::Station { off } => {
                            read = Some(crate::server_radio::station_radio());
                            if off && caps.emitter_ok {
                                // SAFETY: as above; `caps()` verified the override entry bytes.
                                let ok = unsafe { engine::push_radio_off(base, veh) };
                                st.log_rate_limited(now, &mut logs, format!("server station: game radio of {target} off (ok={ok:?})"));
                            }
                        }
                        crate::server_radio::Reading::Untune => {
                            logs.push(format!("server station: {target} untuned, a game station was picked"));
                        }
                    }
                    reads.push((target, read));
                }
                crate::server_radio::read_cars(&owned_sources.iter().map(|&(_, g)| g).collect::<Vec<_>>(), now);
                let picked = pick_radio_sends(
                    &mut st.send_trackers,
                    &reads,
                    occupied,
                    &mut st.send_cursor,
                    &mut st.send_budget,
                    now_ms,
                );
                for (target, radio) in picked {
                    st.seq = crate::net::rising_seq(st.seq);
                    outgoing.push((target, st.seq, radio));
                }
            } else if !owned_sources.is_empty() {
                st.warn_once(
                    0,
                    &mut logs,
                    "emitter read RVAs mismatched; radio send disabled",
                );
            }

            if remote_inputs.is_empty() {
                return;
            }
            if !caps.emitter_ok {
                st.warn_once(
                    1,
                    &mut logs,
                    "emitter apply RVAs mismatched; radio receive disabled",
                );
                return;
            }
            let Some(radio_mgr) =
                engine::read_mem::<usize>(base + engine::RVA_G_RADIO_AUDIO_ENTITY)
                    .filter(|&p| p >= engine::USER_MIN_ADDR)
            else {
                return;
            };

            let cur_veh_ptr = cur_veh
                .and_then(|g| unsafe { engine::resolve_vehicle(base, g) })
                .unwrap_or(0);
            let is_local_driver =
                engine::read_mem::<u8>(radio_mgr + engine::RADIO_MGR_IS_DRIVER_OFF).unwrap_or(0)
                    != 0
                    || (cur_veh_ptr >= engine::USER_MIN_ADDR && at_wheel);

            // SAFETY: entry bytes verified in `caps()`; native lock held on game thread.
            let find_station: extern "system" fn(usize, u32) -> usize =
                unsafe { std::mem::transmute(base + engine::RVA_RADIO_MGR_FIND_STATION_BY_HASH) };
            let get_emitter_mut: extern "system" fn(usize) -> usize =
                unsafe { std::mem::transmute(base + engine::RVA_VEH_GET_EMITTER_MUT) };
            let override_ctor: extern "system" fn(*mut u8) -> *mut u8 =
                unsafe { std::mem::transmute(base + engine::RVA_RADIO_OVERRIDE_CTOR) };
            let push_override: extern "system" fn(usize, *const u8) -> u8 =
                unsafe { std::mem::transmute(base + engine::RVA_RADIO_EMITTER_PUSH_OVERRIDE) };

            let mut candidates: Vec<RadioStationCandidate> = Vec::new();

            // Step A: per-car priority-4 emitter sync.
            for input in &remote_inputs {
                let Some(entity) = (unsafe { engine::resolve_vehicle(base, input.guid) }) else {
                    continue;
                };
                if is_local_driver && entity == cur_veh_ptr {
                    continue;
                }
                if !unsafe { engine::veh_has_radio(base, entity) } {
                    continue;
                }
                let Some((_, local_enabled, local_station, _, _)) =
                    (unsafe { engine::read_emitter_radio_state(base, entity) })
                else {
                    continue;
                };
                let is_passenger = cur_veh == Some(input.guid) && !at_wheel && !is_local_driver;
                let action = {
                    let limiter = st.peer_retunes.entry(input.peer).or_default();
                    let apply = st.apply_states.entry(input.target).or_default();
                    apply.plan_emitter(
                        &input.desired,
                        local_enabled,
                        local_station,
                        is_passenger,
                        now_ms,
                        limiter,
                    )
                };
                match action {
                    RadioEmitterAction::TuneOn(st_hash) => {
                        let st_ptr = find_station(radio_mgr, st_hash);
                        if st_ptr >= engine::USER_MIN_ADDR {
                            let em = get_emitter_mut(entity);
                            if em >= engine::USER_MIN_ADDR {
                                let mut ov = engine::RadioOverrideBuf([0u8; 0x40]);
                                override_ctor(ov.0.as_mut_ptr());
                                ov.0[0x00..0x08].copy_from_slice(&(st_ptr as u64).to_le_bytes());
                                ov.0[0x20..0x28]
                                    .copy_from_slice(&engine::RADIO_STATE_ON.to_le_bytes());
                                ov.0[0x28..0x2C].copy_from_slice(
                                    &engine::RADIO_PRIO_PLAYER_WHEEL.to_le_bytes(),
                                );
                                ov.0[0x2C..0x30].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
                                ov.0[0x38] |= 0x40;
                                let ok = push_override(em, ov.0.as_ptr()) != 0;
                                st.log_rate_limited(
                                    now,
                                    &mut logs,
                                    format!(
                                        "applied {} ON station {st_hash:#010x} (passenger={is_passenger}, ok={ok})",
                                        input.target
                                    ),
                                );
                            }
                        }
                    }
                    RadioEmitterAction::TurnOff => {
                        // SAFETY: entry bytes verified in `caps()`; native lock held on game thread.
                        if let Some(ok) = unsafe { engine::push_radio_off(base, entity) } {
                            st.log_rate_limited(
                                now,
                                &mut logs,
                                format!(
                                    "applied {} OFF (passenger={is_passenger}, ok={ok})",
                                    input.target
                                ),
                            );
                        }
                    }
                    RadioEmitterAction::None => {}
                }

                if input.desired.enabled()
                    && input.desired.has_track()
                    && is_concrete_station_hash(input.desired.station_hash)
                    && input.recv_age <= RADIO_STALE
                    && let Some(sent_ms) =
                        estimated_sent_ms(clock_ms, input.recv_age, input.one_way)
                {
                    let dist_m = local_pos.map_or(f32::INFINITY, |lp| {
                        let dx = lp[0] - input.pos[0];
                        let dy = lp[1] - input.pos[1];
                        let dz = lp[2] - input.pos[2];
                        (dx * dx + dy * dy + dz * dz).sqrt()
                    });
                    candidates.push(RadioStationCandidate {
                        target: input.target,
                        peer: input.peer,
                        entity,
                        station_hash: input.desired.station_hash,
                        radio: input.desired,
                        sent_ms,
                        dist_m,
                        local_passenger: is_passenger,
                    });
                }
            }

            if candidates.is_empty() {
                return;
            }

            // Step B: single-authority track & playback position sync.
            let local_driver_station = if is_local_driver
                && cur_veh_ptr >= engine::USER_MIN_ADDR
                && let Some((_, on, st_hash, _, _)) =
                    (unsafe { engine::read_emitter_radio_state(base, cur_veh_ptr) })
                && on
                && is_concrete_station_hash(st_hash)
            {
                Some(st_hash)
            } else {
                None
            };

            let winners = pick_station_authority(&candidates, local_driver_station);
            for w in winners {
                let station_ptr = find_station(radio_mgr, w.station_hash);
                if station_ptr < engine::USER_MIN_ADDR {
                    continue;
                }
                let Some((_, _, _, em_station_ptr, retuning)) =
                    (unsafe { engine::read_emitter_radio_state(base, w.entity) })
                else {
                    continue;
                };
                if retuning || em_station_ptr != station_ptr {
                    continue;
                }
                let local_track =
                    unsafe { engine::read_station_current_track(base, caps, station_ptr) }
                        .map(|(_, s, cur_s, dur_s)| (s, cur_s, dur_s));

                let action = {
                    let st_state = match st.stations.iter_mut().find(|(h, _)| *h == w.station_hash)
                    {
                        Some((_, s)) => s,
                        None => {
                            if st.stations.len() >= 64 {
                                st.stations.remove(0);
                            }
                            st.stations
                                .push((w.station_hash, RadioTrackState::default()));
                            &mut st.stations.last_mut().unwrap().1
                        }
                    };
                    let force_limiter = st
                        .peer_track_forces
                        .entry(w.peer)
                        .or_insert_with(PeerRetuneLimiter::for_track_force);
                    plan_track_sync(
                        st_state,
                        &w.radio,
                        w.sent_ms,
                        clock_ms,
                        local_track,
                        retuning,
                        now_ms,
                        force_limiter,
                    )
                };

                match action {
                    RadioTrackAction::ForceTrack {
                        list_hash,
                        sound_hash,
                        target_s,
                    } => {
                        if !caps.track_force_ok {
                            st.warn_once(
                                2,
                                &mut logs,
                                "track-enqueue RVAs mismatched; station-only sync active",
                            );
                            continue;
                        }
                        // Only enqueue tracks verified to belong to this station's
                        // own track list; never fall back to global audio lookups.
                        // SAFETY: entry bytes verified in `caps()`.
                        let find_sound: extern "system" fn(usize, u32, *const u32) -> usize =
                            unsafe { std::mem::transmute(base + engine::RVA_STATION_FIND_SOUND) };
                        let sound_ptr = find_sound(station_ptr, list_hash, &sound_hash);
                        if sound_ptr < engine::USER_MIN_ADDR {
                            continue;
                        }

                        let get_mgr: extern "system" fn(u32) -> usize =
                            unsafe { std::mem::transmute(base + engine::RVA_GET_GAME_DAT_MGR) };
                        let mgr = get_mgr(2);
                        let list_ptr = if mgr >= engine::USER_MIN_ADDR {
                            let lookup_typed: extern "system" fn(usize, u32, u32) -> usize = unsafe {
                                std::mem::transmute(base + engine::RVA_GAME_DAT_LOOKUP_CLASS)
                            };
                            lookup_typed(mgr, list_hash, engine::RADIO_META_TYPE_TRACK_LIST)
                        } else {
                            0
                        };

                        let start_clock_s = if caps.track_clock_ok
                            && let Some(station_id) = engine::read_mem::<u16>(
                                station_ptr + engine::RADIO_STATION_ID_OFF,
                            ) {
                            let clk_lookup: extern "system" fn(u16) -> usize = unsafe {
                                std::mem::transmute(base + engine::RVA_STATION_CLOCK_LOOKUP)
                            };
                            let p = clk_lookup(station_id);
                            (p >= engine::USER_MIN_ADDR)
                                .then(|| engine::read_mem::<f64>(p))
                                .flatten()
                        } else {
                            None
                        };

                        let Some((sound_ptr, list_ptr, safe_target_s, start_clock_s)) =
                            validate_track_enqueue(
                                sound_ptr,
                                list_ptr,
                                target_s,
                                start_clock_s,
                                engine::USER_MIN_ADDR,
                            )
                        else {
                            st.log_rate_limited(
                                now,
                                &mut logs,
                                format!(
                                    "station {:#010x} ({}) track or clock unreadable; queue kept, station-only sync",
                                    w.station_hash, w.target
                                ),
                            );
                            continue;
                        };

                        let mut req = engine::RadioTrackReqBuf([0u8; 0x50]);
                        let req_ctor: extern "system" fn(*mut u8) -> *mut u8 =
                            unsafe { std::mem::transmute(base + engine::RVA_TRACK_REQ_CTOR) };
                        req_ctor(req.0.as_mut_ptr());

                        req.0[0x00..0x08].copy_from_slice(&start_clock_s.to_le_bytes());
                        req.0[0x10..0x18].copy_from_slice(&(list_ptr as u64).to_le_bytes());
                        req.0[0x18..0x20].copy_from_slice(&(sound_ptr as u64).to_le_bytes());
                        req.0[0x38..0x40].copy_from_slice(&safe_target_s.to_le_bytes());

                        let clear_q: extern "system" fn(usize) = unsafe {
                            std::mem::transmute(base + engine::RVA_STATION_CLEAR_QUEUE)
                        };
                        let enqueue: extern "system" fn(usize, *const u8) -> usize = unsafe {
                            std::mem::transmute(base + engine::RVA_STATION_ENQUEUE_TRACK)
                        };
                        clear_q(station_ptr);
                        let ok = enqueue(station_ptr, req.0.as_ptr()) >= engine::USER_MIN_ADDR;
                        st.log_rate_limited(
                            now,
                            &mut logs,
                            format!(
                                "station {:#010x} ({}) forced track {sound_hash:#010x} @ {safe_target_s:.2}s (ok={ok})",
                                w.station_hash, w.target
                            ),
                        );
                    }
                    RadioTrackAction::Seek { target_s, drift_s } => {
                        if !caps.track_seek_ok {
                            st.warn_once(
                                3,
                                &mut logs,
                                "track-seek RVA mismatched; drift seek disabled",
                            );
                            continue;
                        }
                        let known_dur = local_track
                            .and_then(|(_, _, d)| (d.is_finite() && d > 0.0).then_some(d));
                        let Some(safe_target_s) = clamp_track_time_s(target_s, known_dur) else {
                            continue;
                        };
                        // SAFETY: entry bytes verified in `caps()`.
                        let skip_to: extern "system" fn(usize, f64) -> u8 = unsafe {
                            std::mem::transmute(
                                base + engine::RVA_STATION_SKIP_CURRENT_TRACK_TO_TIME,
                            )
                        };
                        let ok = skip_to(station_ptr, safe_target_s) != 0;
                        st.log_rate_limited(
                            now,
                            &mut logs,
                            format!(
                                "station {:#010x} ({}) seek -> {safe_target_s:.2}s (drift {:+.0} ms, ok={ok})",
                                w.station_hash,
                                w.target,
                                drift_s * 1000.0
                            ),
                        );
                    }
                    RadioTrackAction::None => {}
                }
            }
        });
    }

    for (target, seq, radio) in outgoing {
        client.send_radio(target, seq, radio);
    }
    for line in logs {
        m.log(&line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song_radio(station: u32, track: u32, time_ms: u32) -> VehicleRadio {
        VehicleRadio {
            flags: RADIO_ENABLED | RADIO_HAS_TRACK,
            station_hash: station,
            track_list_hash: 0x2222,
            track_sound_hash: track,
            track_time_ms: time_ms,
        }
    }

    #[test]
    fn radio_normalization_maps_off_hash_and_valid_tracks() {
        let off = normalize_radio_reading(true, HASH_RADIO_OFF, Some((1, 2, 12.5)));
        assert!(!off.enabled());
        assert!(!off.has_track());
        assert_eq!(off.station_hash, 0);

        let random_sentinel = normalize_radio_reading(true, HASH_RADIO_RANDOM, Some((1, 2, 12.5)));
        assert!(!random_sentinel.enabled());
        assert!(!random_sentinel.has_track());
        assert_eq!(random_sentinel.station_hash, 0);

        let dj_talk = normalize_radio_reading(true, 0xAAAA, None);
        assert!(dj_talk.enabled());
        assert!(!dj_talk.has_track());
        assert_eq!(dj_talk.station_hash, 0xAAAA);

        let music = normalize_radio_reading(true, 0xAAAA, Some((0x11, 0x22, 42.75)));
        assert!(music.enabled());
        assert!(music.has_track());
        assert_eq!(music.track_list_hash, 0x11);
        assert_eq!(music.track_sound_hash, 0x22);
        assert_eq!(music.track_time_ms, 42_750);

        let nan_track = normalize_radio_reading(true, 0xAAAA, Some((0x11, 0x22, f64::NAN)));
        assert!(nan_track.enabled());
        assert!(!nan_track.has_track());

        let neg_track = normalize_radio_reading(true, 0xAAAA, Some((0x11, 0x22, -5.0)));
        assert!(neg_track.enabled());
        assert!(!neg_track.has_track());

        let huge_track = normalize_radio_reading(true, 0xAAAA, Some((0x11, 0x22, 999_999.0)));
        assert!(huge_track.has_track());
        assert_eq!(huge_track.track_time_ms, MAX_RADIO_TRACK_TIME_MS);
    }

    /// One reading through a tracker, sent whenever it is due.
    fn step(t: &mut RadioSendTracker, read: Option<VehicleRadio>, now_ms: f64) -> Option<VehicleRadio> {
        let due = t.due(read, now_ms);
        if let Some(r) = due {
            t.sent(r, now_ms);
        }
        due
    }

    #[test]
    fn radio_send_tracker_handles_heartbeats_changes_and_time_jumps() {
        let mut tracker = RadioSendTracker::default();

        // First read sends immediately.
        let r0 = song_radio(0x1111, 0x3333, 10_000);
        assert_eq!(step(&mut tracker, Some(r0), 1000.0), Some(r0));

        // Normal playback advancement within 2500 ms ON heartbeat is suppressed.
        assert_eq!(
            step(&mut tracker, Some(song_radio(0x1111, 0x3333, 11_000)), 2000.0),
            None
        );
        assert_eq!(
            step(&mut tracker, Some(song_radio(0x1111, 0x3333, 12_400)), 3400.0),
            None
        );

        // Periodic ON heartbeat at 2500 ms.
        let r_hb = song_radio(0x1111, 0x3333, 12_500);
        assert_eq!(step(&mut tracker, Some(r_hb), 3500.0), Some(r_hb));

        // Track-time jump > 1500 ms triggers immediate send.
        let r_jump = song_radio(0x1111, 0x3333, 16_000);
        assert_eq!(step(&mut tracker, Some(r_jump), 4000.0), Some(r_jump));

        // Station change triggers immediate send.
        let r_st = song_radio(0x9999, 0x3333, 16_100);
        assert_eq!(step(&mut tracker, Some(r_st), 4100.0), Some(r_st));

        // Track change triggers immediate send.
        let r_trk = song_radio(0x9999, 0x4444, 0);
        assert_eq!(step(&mut tracker, Some(r_trk), 4200.0), Some(r_trk));

        // Power off triggers immediate send, then waits 5000 ms for OFF heartbeat.
        let r_off = VehicleRadio::default();
        assert_eq!(step(&mut tracker, Some(r_off), 4300.0), Some(r_off));
        assert_eq!(step(&mut tracker, Some(r_off), 8000.0), None);
        assert_eq!(step(&mut tracker, Some(r_off), 9300.0), Some(r_off));
    }

    #[test]
    fn radio_emitter_apply_handles_edges_reverify_and_passenger_exit_grace() {
        let mut apply = RadioApply::default();
        let mut limiter = PeerRetuneLimiter::default();
        let want = song_radio(0xCAFE, 0xBEEF, 5_000);

        // Initial mismatch -> tunes ON.
        assert_eq!(
            apply.plan_emitter(&want, false, 0, true, 100.0, &mut limiter),
            RadioEmitterAction::TuneOn(0xCAFE)
        );
        // Once local emitter matches -> no-op.
        assert_eq!(
            apply.plan_emitter(&want, true, 0xCAFE, true, 200.0, &mut limiter),
            RadioEmitterAction::None
        );
        // Passenger exits and game resets emitter to OFF -> immediate post-exit restore.
        assert_eq!(
            apply.plan_emitter(&want, false, 0, false, 250.0, &mut limiter),
            RadioEmitterAction::TuneOn(0xCAFE)
        );
        // Still inside 750 ms grace window -> restores again if game resets it once more.
        assert_eq!(
            apply.plan_emitter(&want, false, 0, false, 950.0, &mut limiter),
            RadioEmitterAction::TuneOn(0xCAFE)
        );
        // After post-exit grace expires, mismatch waits for 2000 ms re-verify.
        assert_eq!(
            apply.plan_emitter(&want, false, 0, false, 1500.0, &mut limiter),
            RadioEmitterAction::None
        );
        assert_eq!(
            apply.plan_emitter(&want, false, 0, false, 2950.0, &mut limiter),
            RadioEmitterAction::TuneOn(0xCAFE)
        );
        // Turning radio OFF emits TurnOff immediately.
        let off = VehicleRadio::default();
        assert_eq!(
            apply.plan_emitter(&off, true, 0xCAFE, false, 3000.0, &mut limiter),
            RadioEmitterAction::TurnOff
        );
        // The random-station sentinel is never passed as a concrete TuneOn target.
        let random_req = song_radio(HASH_RADIO_RANDOM, 0xBEEF, 5_000);
        assert_eq!(
            apply.plan_emitter(&random_req, true, 0xCAFE, false, 3100.0, &mut limiter),
            RadioEmitterAction::None
        );
        assert_eq!(
            apply.plan_emitter(&random_req, true, 0xCAFE, false, 5000.0, &mut limiter),
            RadioEmitterAction::TurnOff
        );
    }

    #[test]
    fn station_authority_prefers_passenger_respects_local_driver_and_range() {
        let st_a = 0x1001;
        let st_b = 0x2002;
        let st_c = 0x3003;
        let candidates = vec![
            RadioStationCandidate {
                target: EntityRef::Object(1),
                peer: 1,
                entity: 0x10000,
                station_hash: st_a,
                radio: song_radio(st_a, 11, 5000),
                sent_ms: 1000,
                dist_m: 10.0,
                local_passenger: false,
            },
            RadioStationCandidate {
                target: EntityRef::Object(2),
                peer: 2,
                entity: 0x20000,
                station_hash: st_a,
                radio: song_radio(st_a, 22, 6000),
                sent_ms: 1000,
                dist_m: 50.0, // > 35 m, but passenger always wins.
                local_passenger: true,
            },
            RadioStationCandidate {
                target: EntityRef::Player(3),
                peer: 3,
                entity: 0x30000,
                station_hash: st_b,
                radio: song_radio(st_b, 33, 7000),
                sent_ms: 1000,
                dist_m: 40.0, // > 35 m and not passenger -> ignored.
                local_passenger: false,
            },
            RadioStationCandidate {
                target: EntityRef::Object(4),
                peer: 4,
                entity: 0x40000,
                station_hash: st_c,
                radio: song_radio(st_c, 44, 7000),
                sent_ms: 1000,
                dist_m: 25.0,
                local_passenger: false,
            },
            RadioStationCandidate {
                target: EntityRef::Object(5),
                peer: 5,
                entity: 0x50000,
                station_hash: st_c,
                radio: song_radio(st_c, 55, 7000),
                sent_ms: 1000,
                dist_m: 12.0, // Closer within 35 m wins for st_c.
                local_passenger: false,
            },
        ];

        let winners = pick_station_authority(&candidates, None);
        assert_eq!(winners.len(), 2);
        assert_eq!(winners[0].target, EntityRef::Object(2));
        assert_eq!(winners[1].target, EntityRef::Object(5));

        // If local player is driving with station A, never hijack station A.
        let winners_blocked = pick_station_authority(&candidates, Some(st_a));
        assert_eq!(winners_blocked.len(), 1);
        assert_eq!(winners_blocked[0].target, EntityRef::Object(5));
    }

    #[test]
    fn track_sync_enforces_latency_comp_drift_threshold_cooldowns_and_near_end_guard() {
        let mut st = RadioTrackState::default();
        let mut limiter = PeerRetuneLimiter::for_track_force();
        let remote = song_radio(0x1111, 0x5555, 10_000);

        // Retuning defers all track actions.
        assert_eq!(
            plan_track_sync(
                &mut st,
                &remote,
                1_000,
                1_200,
                Some((0x9999, 5.0, 180.0)),
                true,
                1000.0,
                &mut limiter
            ),
            RadioTrackAction::None
        );

        // Different track -> ForceTrack with 200 ms latency compensation (10.2 s).
        assert_eq!(
            plan_track_sync(
                &mut st,
                &remote,
                1_000,
                1_200,
                Some((0x9999, 5.0, 180.0)),
                false,
                1000.0,
                &mut limiter
            ),
            RadioTrackAction::ForceTrack {
                list_hash: 0x2222,
                sound_hash: 0x5555,
                target_s: 10.2,
            }
        );

        // Inside 3000 ms force cooldown -> suppressed.
        assert_eq!(
            plan_track_sync(
                &mut st,
                &remote,
                1_000,
                1_200,
                Some((0x9999, 5.0, 180.0)),
                false,
                2000.0,
                &mut limiter
            ),
            RadioTrackAction::None
        );

        // Same track, small drift (<= 2.0 s) -> no seek.
        assert_eq!(
            plan_track_sync(
                &mut st,
                &remote,
                1_000,
                1_200,
                Some((0x5555, 9.0, 180.0)),
                false,
                6000.0,
                &mut limiter
            ),
            RadioTrackAction::None
        );

        // Same track, large drift (> 2.0 s) after cooldown -> Seek.
        match plan_track_sync(
            &mut st,
            &remote,
            1_000,
            1_200,
            Some((0x5555, 4.0, 180.0)),
            false,
            6000.0,
            &mut limiter,
        ) {
            RadioTrackAction::Seek { target_s, drift_s } => {
                assert!((target_s - 10.2).abs() < 1e-6);
                assert!((drift_s - 6.2).abs() < 1e-6);
            }
            other => panic!("expected Seek, got {other:?}"),
        }

        // Inside 4000 ms seek cooldown -> suppressed.
        assert_eq!(
            plan_track_sync(
                &mut st,
                &remote,
                1_000,
                1_200,
                Some((0x5555, 4.0, 180.0)),
                false,
                8000.0,
                &mut limiter
            ),
            RadioTrackAction::None
        );

        // Near-end guard: within 2 s of track end -> never seek.
        let near_end = song_radio(0x1111, 0x5555, 178_500);
        assert_eq!(
            plan_track_sync(
                &mut st,
                &near_end,
                1_000,
                1_200,
                Some((0x5555, 170.0, 180.0)),
                false,
                20_000.0,
                &mut limiter
            ),
            RadioTrackAction::None
        );
    }

    #[test]
    fn latency_compensation_clamps_and_wraps() {
        // Normal estimate: 150 ms receive age + 75 ms one-way = 225 ms.
        let sent = estimated_sent_ms(
            10_000,
            Duration::from_millis(150),
            Duration::from_millis(75),
        )
        .unwrap();
        assert!((compute_target_s(20_000, sent, 10_000) - 20.225).abs() < 1e-6);

        // Up to 5000 ms is compensated; past it, nothing is.
        let edge = estimated_sent_ms(
            10_000,
            Duration::from_millis(4_800),
            Duration::from_millis(200),
        );
        assert!((compute_target_s(20_000, edge.unwrap(), 10_000) - 25.0).abs() < 1e-6);
        assert_eq!(
            estimated_sent_ms(
                10_000,
                Duration::from_millis(4_801),
                Duration::from_millis(200)
            ),
            None
        );
        assert_eq!(
            estimated_sent_ms(10_000, Duration::from_secs(30), Duration::from_millis(200)),
            None
        );

        // Wrapping 32-bit clock around u32::MAX.
        let wrapped =
            estimated_sent_ms(50, Duration::from_millis(100), Duration::from_millis(50)).unwrap();
        assert!((compute_target_s(5_000, wrapped, 50) - 5.15).abs() < 1e-6);

        // Negative delta clamps to 0.
        assert!((compute_target_s(5_000, 1_500, 1_000) - 5.0).abs() < 1e-6);
    }

    #[test]
    fn a_playing_track_never_seeks_backwards_while_packets_stop_and_resume() {
        // The sender's song plays on at real time; so does ours. A sample taken
        // at `sampled_ms` arrives `one_way` later; we tick every 50 ms.
        let one_way = Duration::from_millis(60);
        let song = |sampled_ms: u32| song_radio(0x1111, 0x5555, sampled_ms);
        let mut st = RadioTrackState::default();
        let mut limiter = PeerRetuneLimiter::for_track_force();
        let mut last: Option<(u32, u32)> = None;
        let mut checked = (0, 0);
        for clock_ms in (200..30_000u32).step_by(50) {
            // Packets every 200 ms, except none from 5 s to 17 s: past the window
            // the old code aimed at 5 s after the last sample, 7 s behind us.
            if clock_ms % 200 == 0 && !(5_000..17_000).contains(&clock_ms) {
                let sampled_ms = clock_ms - 60;
                last = Some((sampled_ms, clock_ms));
            }
            let Some((sampled_ms, arrived_ms)) = last else {
                continue;
            };
            let local = Some((0x5555, f64::from(clock_ms) / 1000.0, 180.0));
            let recv_age = Duration::from_millis(u64::from(clock_ms - arrived_ms));
            let Some(sent_ms) = estimated_sent_ms(clock_ms, recv_age, one_way) else {
                checked.1 += 1;
                continue;
            };
            checked.0 += 1;
            let action = plan_track_sync(
                &mut st,
                &song(sampled_ms),
                sent_ms,
                clock_ms,
                local,
                false,
                f64::from(clock_ms),
                &mut limiter,
            );
            assert_eq!(action, RadioTrackAction::None, "at {clock_ms} ms");
        }
        // Some ticks fell past the window and were skipped; most were checked.
        assert!(checked.1 > 100 && checked.0 > 300, "{checked:?}");

        // A real drift is still corrected inside the window, forwards.
        let mut st = RadioTrackState::default();
        let sent_ms = estimated_sent_ms(10_000, Duration::from_millis(4_000), one_way).unwrap();
        match plan_track_sync(
            &mut st,
            &song(5_940),
            sent_ms,
            10_000,
            Some((0x5555, 6.0, 180.0)),
            false,
            10_000.0,
            &mut limiter,
        ) {
            RadioTrackAction::Seek { drift_s, .. } => assert!((drift_s - 4.0).abs() < 1e-6),
            other => panic!("expected a seek, got {other:?}"),
        }
    }

    fn guid(low: u64) -> Guid {
        Guid { low, high: 1 }
    }

    fn remote_source(
        target: EntityRef,
        peer: u32,
        guid: Option<Guid>,
        sender_is_driver: bool,
        owned_by_local: bool,
        station: u32,
    ) -> RemoteRadioSource {
        RemoteRadioSource {
            target,
            peer,
            guid,
            sender_is_driver,
            owned_by_local,
            pos: [0.0; 3],
            desired: song_radio(station, 0x4444, 5_000),
            recv_age: Duration::from_millis(50),
            one_way: Duration::from_millis(20),
        }
    }

    #[test]
    fn remote_selection_never_retunes_local_driver_or_owned_car_with_passenger() {
        let our_car = guid(100);
        let owned_parked = guid(101);
        let remote_car = guid(200);
        let owned: HashSet<Guid> = [our_car, owned_parked].into_iter().collect();

        // Scenario A: remote passenger (peer 2) rides in our car with a stale
        // radio state. Rejected by driver_car=None, sender_is_driver=false, AND
        // local_driver_veh/owned_or_controlled guards.
        let passenger_none_guid = remote_source(EntityRef::Player(2), 2, None, false, false, 0xAAA1);
        let passenger_same_guid =
            remote_source(EntityRef::Player(2), 2, Some(our_car), false, false, 0xAAA1);
        let spoofed_driver_on_our_car =
            remote_source(EntityRef::Player(2), 2, Some(our_car), true, false, 0xAAA2);
        let remote_on_our_owned_parked =
            remote_source(EntityRef::Player(3), 3, Some(owned_parked), true, false, 0xAAA3);
        let locally_controlled =
            remote_source(EntityRef::Player(4), 4, Some(remote_car), true, true, 0xAAA4);

        let selected = select_remote_radio_targets(
            1,
            Some(our_car),
            &owned,
            &[
                passenger_none_guid,
                passenger_same_guid,
                spoofed_driver_on_our_car,
                remote_on_our_owned_parked,
                locally_controlled,
            ],
        );
        assert!(selected.is_empty(), "expected no targets, got {selected:?}");
    }

    #[test]
    fn remote_selection_blocks_driving_a_car_another_player_last_drove() {
        let taken_car = guid(300);
        let other_car = guid(301);
        let owned: HashSet<Guid> = [taken_car].into_iter().collect();

        // Scenario B: local player sits at the wheel of another player's
        // private replica OR a shared car still owned by peer 2 before handoff.
        let sources = [
            remote_source(EntityRef::Player(2), 2, Some(taken_car), true, false, 0xBBB1),
            remote_source(EntityRef::Object(9), 2, Some(taken_car), true, false, 0xBBB2),
            // Another unrelated remote car still syncs normally.
            remote_source(EntityRef::Player(3), 3, Some(other_car), true, false, 0xBBB3),
        ];

        let selected = select_remote_radio_targets(1, Some(taken_car), &owned, &sources);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].target, EntityRef::Player(3));
        assert_eq!(selected[0].guid, other_car);
    }

    #[test]
    fn remote_selection_stale_passenger_never_shadows_live_driver() {
        let car = guid(400);
        let owned = HashSet::new();

        // Scenario C: peer 2 has a stale passenger state and peer 3 is the live
        // driver of the same car. Regardless of input order, peer 3 wins.
        let stale_passenger = remote_source(EntityRef::Player(2), 2, Some(car), false, false, 0xCCC1);
        let live_driver = remote_source(EntityRef::Player(3), 3, Some(car), true, false, 0xCCC2);

        for order in [[stale_passenger, live_driver], [live_driver, stale_passenger]] {
            let selected = select_remote_radio_targets(1, None, &owned, &order);
            assert_eq!(selected.len(), 1);
            assert_eq!(selected[0].target, EntityRef::Player(3));
            assert_eq!(selected[0].desired.station_hash, 0xCCC2);
        }

        // Driver-state predicates distinguish driver vs passenger vs on foot.
        let driver = PlayerState {
            vehicle: 0x1234,
            seat: -1,
            seat_parent: 7,
            flags: flags::IN_VEHICLE | flags::DRIVER,
            ..PlayerState::default()
        };
        let passenger = PlayerState {
            vehicle: 0x1234,
            seat: 0,
            seat_parent: 7,
            flags: flags::IN_VEHICLE,
            ..PlayerState::default()
        };
        let foot = PlayerState::default();
        assert!(is_driver_state(&driver));
        assert!(is_driver_of_object(&driver, 7));
        assert!(!is_passenger_in_object(&driver, 7));
        assert!(!is_driver_state(&passenger));
        assert!(!is_driver_of_object(&passenger, 7));
        assert!(is_passenger_in_object(&passenger, 7));
        assert!(!is_driver_state(&foot));
        assert!(!is_passenger_in_object(&foot, 7));
    }

    #[test]
    fn track_time_validation_clamps_range_and_rejects_nan_and_negative() {
        assert_eq!(clamp_track_time_s(f64::NAN, None), None);
        assert_eq!(clamp_track_time_s(f64::INFINITY, Some(180.0)), None);
        assert_eq!(clamp_track_time_s(f64::NEG_INFINITY, None), None);
        assert_eq!(clamp_track_time_s(-0.001, Some(180.0)), None);
        assert_eq!(clamp_track_time_s(-10.0, None), None);
        assert_eq!(clamp_track_time_s(0.0, None), Some(0.0));
        assert_eq!(
            clamp_track_time_s(f64::from(u32::MAX), None),
            Some(RADIO_MAX_TRACK_TIME_S)
        );
        assert_eq!(clamp_track_time_s(500.0, Some(180.0)), Some(179.5));
        assert_eq!(clamp_track_time_s(500.0, Some(0.3)), Some(0.3));
        assert_eq!(clamp_track_time_s(500.0, Some(f64::NAN)), Some(500.0));
        assert_eq!(
            clamp_track_time_s(10_000.0, Some(20_000.0)),
            Some(RADIO_MAX_TRACK_TIME_S - 0.5)
        );

        // `plan_track_sync` clamps absurd network timestamps (u32::MAX ms)
        // on ForceTrack and on Seek with unknown duration, and skips Seek near end.
        let absurd = song_radio(0x1111, 0x5555, u32::MAX);
        let mut st = RadioTrackState::default();
        let mut lim = PeerRetuneLimiter::for_track_force();
        assert_eq!(
            plan_track_sync(&mut st, &absurd, 1_000, 1_200, Some((0x9999, 5.0, 180.0)), false, 1000.0, &mut lim),
            RadioTrackAction::ForceTrack {
                list_hash: 0x2222,
                sound_hash: 0x5555,
                target_s: RADIO_MAX_TRACK_TIME_S,
            }
        );
        assert_eq!(
            plan_track_sync(&mut st, &absurd, 1_000, 1_200, Some((0x5555, 5.0, 180.0)), false, 6000.0, &mut lim),
            RadioTrackAction::None
        );
        match plan_track_sync(&mut st, &absurd, 1_000, 1_200, Some((0x5555, 5.0, 0.0)), false, 6000.0, &mut lim) {
            RadioTrackAction::Seek { target_s, .. } => assert_eq!(target_s, RADIO_MAX_TRACK_TIME_S),
            other => panic!("expected clamped Seek, got {other:?}"),
        }
        // Rejects non-finite local playback time or clock.
        assert_eq!(
            plan_track_sync(&mut st, &absurd, 1_000, 1_200, Some((0x5555, f64::NAN, 0.0)), false, 12_000.0, &mut lim),
            RadioTrackAction::None
        );
        assert_eq!(
            plan_track_sync(&mut st, &absurd, 1_000, 1_200, Some((0x9999, 5.0, 180.0)), false, f64::NAN, &mut lim),
            RadioTrackAction::None
        );
    }

    #[test]
    fn track_enqueue_validation_blocks_unverified_station_lookups_and_bad_offsets() {
        let min = 0x1_0000;
        let clk = Some(12.0);
        // Missing station-verified sound pointer (no global fallback) -> apply nothing.
        assert_eq!(validate_track_enqueue(0, 0x2_0000, 10.0, clk, min), None);
        assert_eq!(validate_track_enqueue(0x2_0000, 0, 10.0, clk, min), None);
        // Invalid offsets -> apply nothing.
        assert_eq!(validate_track_enqueue(0x2_0000, 0x3_0000, f64::NAN, clk, min), None);
        assert_eq!(validate_track_enqueue(0x2_0000, 0x3_0000, -1.0, clk, min), None);
        // Valid pointers + oversized offset -> clamped to RADIO_MAX_TRACK_TIME_S.
        assert_eq!(
            validate_track_enqueue(0x2_0000, 0x3_0000, 99_999.0, clk, min),
            Some((0x2_0000, 0x3_0000, RADIO_MAX_TRACK_TIME_S, 12.0))
        );
    }

    #[test]
    fn unreadable_clock_or_track_keeps_the_queue_and_syncs_the_station_only() {
        let min = 0x1_0000;
        // No clock, or a broken one: never clear the queue (no `0` start).
        assert_eq!(validate_track_enqueue(0x2_0000, 0x3_0000, 10.0, None, min), None);
        assert_eq!(validate_track_enqueue(0x2_0000, 0x3_0000, 10.0, Some(f64::NAN), min), None);
        assert_eq!(validate_track_enqueue(0x2_0000, 0x3_0000, 10.0, Some(-1.0), min), None);
        assert_eq!(
            validate_track_enqueue(0x2_0000, 0x3_0000, 10.0, Some(0.0), min),
            Some((0x2_0000, 0x3_0000, 10.0, 0.0))
        );

        // Current track unreadable: no force, no cooldown or token spent.
        let mut st = RadioTrackState::default();
        let mut limiter = PeerRetuneLimiter::for_track_force();
        let remote = song_radio(0x1111, 0x5555, 10_000);
        assert_eq!(
            plan_track_sync(&mut st, &remote, 1_000, 1_200, None, false, 1000.0, &mut limiter),
            RadioTrackAction::None
        );
        assert_eq!(st, RadioTrackState::default());
        // Once it reads, the force goes ahead at once.
        assert!(matches!(
            plan_track_sync(
                &mut st,
                &remote,
                1_000,
                1_200,
                Some((0x9999, 5.0, 180.0)),
                false,
                1050.0,
                &mut limiter
            ),
            RadioTrackAction::ForceTrack { sound_hash: 0x5555, .. }
        ));
    }

    #[test]
    fn stale_radio_state_is_not_applied_to_the_station_or_power() {
        let fresh = remote_source(EntityRef::Object(1), 2, Some(guid(10)), true, false, 0x1111);
        let mut old = remote_source(EntityRef::Object(3), 4, Some(guid(11)), true, false, 0x1111);
        old.recv_age = RADIO_STALE + Duration::from_millis(1);
        let mut edge = remote_source(EntityRef::Object(5), 6, Some(guid(12)), true, false, 0x1111);
        edge.recv_age = RADIO_STALE;
        let picked = select_remote_radio_targets(99, None, &HashSet::new(), &[fresh, old, edge]);
        let targets: Vec<EntityRef> = picked.iter().map(|t| t.target).collect();
        assert_eq!(targets, vec![EntityRef::Object(1), EntityRef::Object(5)]);

        // A stale driver entry does not shadow a fresh one for the same car.
        let mut stale_same = remote_source(EntityRef::Object(0), 7, Some(guid(10)), true, false, 0x1111);
        stale_same.recv_age = Duration::from_secs(60);
        let picked = select_remote_radio_targets(99, None, &HashSet::new(), &[stale_same, fresh]);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].target, EntityRef::Object(1));
    }

    #[test]
    fn radio_sends_go_round_robin_within_the_budget_occupied_car_first() {
        let mut trackers: HashMap<EntityRef, RadioSendTracker> = HashMap::new();
        let mut cursor = None;
        let mut budget = PeerRetuneLimiter::for_radio_send();
        let occupied = Some(EntityRef::Player(0));
        // Station-only readings: due on the first read, then only by heartbeat.
        let on = |station| Some(VehicleRadio { flags: RADIO_ENABLED, station_hash: station, ..Default::default() });
        let mut reads: Vec<(EntityRef, Option<VehicleRadio>)> =
            (1..=30).map(|id| (EntityRef::Object(id), on(0x1111))).collect();
        reads.push((EntityRef::Player(0), on(0x2222)));

        // 31 cars due at once, burst of 8: ours first, then 7 others.
        let first = pick_radio_sends(&mut trackers, &reads, occupied, &mut cursor, &mut budget, 0.0);
        assert_eq!(first.len(), RADIO_SEND_BURST as usize);
        assert_eq!(first[0].0, EntityRef::Player(0));
        let first_ids: Vec<EntityRef> = first[1..].iter().map(|s| s.0).collect();
        assert_eq!(first_ids, (1..=7).map(EntityRef::Object).collect::<Vec<_>>());
        // Those not sent were not marked: still due.
        assert!(trackers[&EntityRef::Object(8)].due(reads[7].1, 0.0).is_some());
        assert!(trackers[&EntityRef::Object(1)].due(reads[0].1, 0.0).is_none());

        // Every 50 ms tick until just before the first heartbeat (2500 ms):
        // every car goes out once, none twice, and no second holds more than
        // the server takes (24).
        let mut sent: Vec<(EntityRef, f64)> = first.iter().map(|s| (s.0, 0.0)).collect();
        let mut now = 0.0;
        while now < 2400.0 {
            now += 50.0;
            for (t, _) in pick_radio_sends(&mut trackers, &reads, occupied, &mut cursor, &mut budget, now) {
                assert!(!sent.iter().any(|s| s.0 == t), "{t} sent again before the rest");
                sent.push((t, now));
            }
        }
        assert_eq!(sent.len(), reads.len(), "every car sent before its heartbeat");
        for &(_, t0) in &sent {
            let in_second = sent.iter().filter(|s| s.1 >= t0 && s.1 < t0 + 1000.0).count();
            assert!(in_second <= 20, "{in_second} sends in one second");
        }
        let order: Vec<EntityRef> = sent[1..].iter().map(|s| s.0).collect();
        assert_eq!(order, (1..=30).map(EntityRef::Object).collect::<Vec<_>>());

        // Round-robin starts after the cursor and wraps, ours still first.
        let mut trackers: HashMap<EntityRef, RadioSendTracker> = HashMap::new();
        let mut cursor = Some(EntityRef::Object(10));
        let mut budget = PeerRetuneLimiter::new(3.0, 1000.0);
        let picked = pick_radio_sends(&mut trackers, &reads, occupied, &mut cursor, &mut budget, 0.0);
        let ids: Vec<EntityRef> = picked.iter().map(|s| s.0).collect();
        assert_eq!(ids, vec![EntityRef::Player(0), EntityRef::Object(11), EntityRef::Object(12)]);
        assert_eq!(cursor, Some(EntityRef::Object(12)));
        let mut trackers: HashMap<EntityRef, RadioSendTracker> = HashMap::new();
        let mut cursor = Some(EntityRef::Object(30));
        let mut budget = PeerRetuneLimiter::new(2.0, 1000.0);
        let picked = pick_radio_sends(&mut trackers, &reads, occupied, &mut cursor, &mut budget, 0.0);
        let ids: Vec<EntityRef> = picked.iter().map(|s| s.0).collect();
        assert_eq!(ids, vec![EntityRef::Player(0), EntityRef::Object(1)]);
    }

    #[test]
    fn peer_retune_rate_limiter_throttles_spam_and_converges_after_refill() {
        let mut apply = RadioApply::default();
        let mut peer_a = PeerRetuneLimiter::default();
        let mut peer_b = PeerRetuneLimiter::default();

        // Peer A uses its 3-retune burst rapidly.
        assert_eq!(
            apply.plan_emitter(&song_radio(0x1001, 1, 0), false, 0, false, 100.0, &mut peer_a),
            RadioEmitterAction::TuneOn(0x1001)
        );
        assert_eq!(
            apply.plan_emitter(&song_radio(0x1002, 1, 0), true, 0x1001, false, 150.0, &mut peer_a),
            RadioEmitterAction::TuneOn(0x1002)
        );
        assert_eq!(
            apply.plan_emitter(&song_radio(0x1003, 1, 0), true, 0x1002, false, 200.0, &mut peer_a),
            RadioEmitterAction::TuneOn(0x1003)
        );
        // 4th rapid re-tune is throttled; `applied_station` remains 0x1003.
        assert_eq!(
            apply.plan_emitter(&song_radio(0x1004, 1, 0), true, 0x1003, false, 250.0, &mut peer_a),
            RadioEmitterAction::None
        );
        assert_eq!(
            apply.plan_emitter(&song_radio(0x1005, 1, 0), true, 0x1003, false, 900.0, &mut peer_a),
            RadioEmitterAction::None
        );
        // Independent peer B is unaffected by peer A's throttle.
        let mut apply_b = RadioApply::default();
        assert_eq!(
            apply_b.plan_emitter(&song_radio(0x2001, 1, 0), false, 0, false, 250.0, &mut peer_b),
            RadioEmitterAction::TuneOn(0x2001)
        );
        // Once 1000 ms refills a token for peer A, it immediately converges to 0x1005.
        assert_eq!(
            apply.plan_emitter(&song_radio(0x1005, 1, 0), true, 0x1003, false, 1200.0, &mut peer_a),
            RadioEmitterAction::TuneOn(0x1005)
        );
        // Non-finite or backward timestamps never allow or mint free tokens.
        assert!(!peer_a.allow(f64::NAN));
        assert!(!peer_a.allow(f64::INFINITY));
        assert!(!peer_a.allow(500.0));

        // Per-peer track-force limiter prevents one peer from hopping stations
        // to spam queue clears across multiple stations.
        let mut force_lim = PeerRetuneLimiter::for_track_force();
        let mut st1 = RadioTrackState::default();
        let mut st2 = RadioTrackState::default();
        let mut st3 = RadioTrackState::default();
        assert!(matches!(
            plan_track_sync(&mut st1, &song_radio(1, 10, 5_000), 100, 100, Some((0x9999, 5.0, 180.0)), false, 100.0, &mut force_lim),
            RadioTrackAction::ForceTrack { .. }
        ));
        assert!(matches!(
            plan_track_sync(&mut st2, &song_radio(2, 20, 5_000), 100, 100, Some((0x9999, 5.0, 180.0)), false, 200.0, &mut force_lim),
            RadioTrackAction::ForceTrack { .. }
        ));
        assert_eq!(
            plan_track_sync(&mut st3, &song_radio(3, 30, 5_000), 100, 100, Some((0x9999, 5.0, 180.0)), false, 300.0, &mut force_lim),
            RadioTrackAction::None
        );
        assert!(matches!(
            plan_track_sync(&mut st3, &song_radio(3, 30, 5_000), 100, 100, Some((0x9999, 5.0, 180.0)), false, 3300.0, &mut force_lim),
            RadioTrackAction::ForceTrack { .. }
        ));
    }
}
