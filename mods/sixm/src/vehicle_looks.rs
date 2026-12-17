// Portions ported from GotTwoApples (https://github.com/TideOPL/GotTwoApples), crates/gottwoapples-game/src/vehicle/read.rs, crates/gottwoapples-game/src/vehicle/apply.rs, and mp/src/sync/vehicles.rs, by TideOPL, GPL-3.0-or-later.
//! Full vehicle appearance synchronization: mod kit, preset, and up to 256
//! fitted `(slot_hash, item_hash)` mod items (paint, liveries, lightbars, and
//! body mods) for manually spawned, street-enrolled, parked, and traffic
//! vehicles.
//!
//! Looks from other players are untrusted. Before they reach
//! `_ADD_MOD_ITEM_TO_VEHICLE`, the same guards as the 4-slot paint path apply
//! (`docs/vehicle-paint-sync.md`, `vehicle_paint.rs`):
//! - the writer path's entry bytes match (`paint_factory::writer_supported`);
//! - every item sits in the slot its sender named in this title's own catalog,
//!   and an item in a paint slot resolves to a catalog paint; others are dropped;
//! - the copy's fitted kit matches the sender's;
//! - the copy reads back stopped and empty. A moving or occupied copy waits:
//!   it is checked every second for 3 minutes, then every 10 seconds.
//!
//! A police or taxi version of a car is one of its presets, with a mod kit of
//! its own. When the kits differ, `_APPLY_VEHICLE_PRESET_BY_HASH` puts the
//! sender's preset on first. It makes its own checks (title+0x3815BE0, read in
//! 1.0.2.1): the hash is looked up in the game's preset catalog, and an entry
//! that is off or of another model gives the model's default preset instead,
//! so a made-up hash from another player only gives the plain car.
//!
//! `_REMOVE_MOD_ITEM_FROM_VEHICLE` is never called from remote looks: a part
//! the owner took off stays on copies.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use larp_mod_api::natives as n;
use larp_mod_api::{Args, Guid, Mod};
use larp_net::{
    Client, MAX_VEHICLE_LOOKS_PARTS, VEHICLE_LOOKS_SLOT_PAINT_PRIMARY,
    VEHICLE_LOOKS_SLOT_PAINT_SECONDARY, VEHICLE_LOOKS_SLOT_PAINT_TERTIARY,
    VEHICLE_LOOKS_SLOT_PAINT_TRIM, VehicleLooks,
};

/// Poll interval while the local player drives an owned vehicle.
const VEHICLE_LOOKS_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Poll interval for every other owned vehicle.
const VEHICLE_LOOKS_IDLE_POLL_INTERVAL: Duration = Duration::from_millis(2500);
/// Stability debounce window before emitting mid-drive mod/paint revisions.
const VEHICLE_LOOKS_DEBOUNCE: Duration = Duration::from_millis(400);
/// Coalescing window before re-sending the active vehicle's looks to newcomers.
const VEHICLE_LOOKS_NEWCOMER_RESEND_COALESCE: Duration = Duration::from_millis(250);
/// Retry interval while a copy's model, draw handler, or mod component streams in.
const VEHICLE_LOOKS_NOT_READY_RETRY: Duration = Duration::from_millis(250);
/// Readiness checks before giving up on a copy's current looks version.
const VEHICLE_LOOKS_MAX_NOT_READY_TRIES: u8 = 40;
/// Retry interval after a pass whose items did not all read back yet.
const VEHICLE_LOOKS_RETRY_INTERVAL: Duration = Duration::from_secs(2);
/// Fast retry interval for initial passes on law vehicles while held stopped.
const VEHICLE_LOOKS_FAST_RETRY_INTERVAL: Duration = Duration::from_millis(250);
/// Apply passes per looks version on a copy before logging once and stopping.
const VEHICLE_LOOKS_MAX_APPLY_TRIES: u8 = 5;

/// Preset hashes recorded in `crates/larp-mod-api/natives/ours.json`
/// (`_APPLY_VEHICLE_PRESET_BY_HASH`) whose body is not drawn (Tempesta `0x1f500350`).
/// Never dispatched from remote data.
const KNOWN_BODYLESS_PRESETS: [u32; 1] = [0x1F50_0350];
/// Wait between checks while a copy is moving or occupied.
const VEHICLE_LOOKS_DEFER_RETRY: Duration = Duration::from_secs(1);
/// Checks at [`VEHICLE_LOOKS_DEFER_RETRY`] before slowing down (3 minutes).
const VEHICLE_LOOKS_MAX_DEFERS: u8 = 180;
/// Wait between checks after that, for as long as the copy stays moving or
/// occupied (a long drive, NPC traffic). A check is a speed read and seat reads.
const VEHICLE_LOOKS_SLOW_DEFER_RETRY: Duration = Duration::from_secs(10);
/// First resend of a revision the server has not echoed; doubles per try.
const VEHICLE_LOOKS_RESEND_FIRST: Duration = Duration::from_secs(1);
/// Longest wait between resends of an unconfirmed revision.
const VEHICLE_LOOKS_RESEND_MAX: Duration = Duration::from_secs(16);
/// Client-side send budget, half the server's allowance (burst 24, one per 150 ms),
/// so a mass handover never runs into the server dropping sends.
const SEND_BURST: f32 = 12.0;
const SEND_EVERY: Duration = Duration::from_millis(300);

const PAINT_SLOTS: [u32; 4] = [
    VEHICLE_LOOKS_SLOT_PAINT_PRIMARY,
    VEHICLE_LOOKS_SLOT_PAINT_SECONDARY,
    VEHICLE_LOOKS_SLOT_PAINT_TERTIARY,
    VEHICLE_LOOKS_SLOT_PAINT_TRIM,
];

const MAX_LOCAL_VERSION_CACHE: usize = 256;
const MAX_APPLIES_PER_FRAME: u8 = 2;
const MAX_BACKGROUND_APPLIES_PER_FRAME: u8 = 1;

static FRAME_APPLIES: AtomicU8 = AtomicU8::new(0);
static FRAME_BG_APPLIES: AtomicU8 = AtomicU8::new(0);
static NEWCOMER_EPOCH: AtomicU64 = AtomicU64::new(0);
static NEWCOMER_AT: Mutex<Option<Instant>> = Mutex::new(None);
static PACER: Mutex<Pacer> = Mutex::new(Pacer::new());

/// Resets the per-frame apply cap at the start of each game tick.
pub(crate) fn begin_frame() {
    FRAME_APPLIES.store(0, Ordering::Relaxed);
    FRAME_BG_APPLIES.store(0, Ordering::Relaxed);
}

/// Records that another player joined so active owned vehicles schedule a
/// coalesced newcomer resend without bumping their looks version.
pub(crate) fn note_newcomer_joined() {
    *NEWCOMER_AT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    NEWCOMER_EPOCH.fetch_add(1, Ordering::Release);
}

/// Clears session-scoped markers on connect/disconnect.
pub(crate) fn reset_session() {
    begin_frame();
    *NEWCOMER_AT.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *PACER.lock().unwrap_or_else(|e| e.into_inner()) = Pacer::new();
}

fn current_newcomer() -> (u64, Option<Instant>) {
    let epoch = NEWCOMER_EPOCH.load(Ordering::Acquire);
    let at = *NEWCOMER_AT.lock().unwrap_or_else(|e| e.into_inner());
    (epoch, at)
}

fn take_frame_budget(priority: bool) -> bool {
    let total = FRAME_APPLIES.load(Ordering::Relaxed);
    if total >= MAX_APPLIES_PER_FRAME {
        return false;
    }
    if !priority && FRAME_BG_APPLIES.load(Ordering::Relaxed) >= MAX_BACKGROUND_APPLIES_PER_FRAME {
        return false;
    }
    FRAME_APPLIES.store(total + 1, Ordering::Relaxed);
    if !priority {
        FRAME_BG_APPLIES.fetch_add(1, Ordering::Relaxed);
    }
    true
}

/// Token bucket shared by every looks send of this client.
#[derive(Clone, Copy, Debug)]
struct Pacer {
    tokens: f32,
    at: Option<Instant>,
}

impl Pacer {
    const fn new() -> Self {
        Self {
            tokens: SEND_BURST,
            at: None,
        }
    }

    fn take(&mut self, now: Instant) -> bool {
        if let Some(at) = self.at {
            let gained = now.saturating_duration_since(at).as_secs_f32() / SEND_EVERY.as_secs_f32();
            self.tokens = (self.tokens + gained).min(SEND_BURST);
        }
        self.at = Some(now);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

fn paced(now: Instant) -> bool {
    PACER.lock().unwrap_or_else(|e| e.into_inner()).take(now)
}

/// Add/remove diff computed by [`plan_vehicle_looks_fit`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VehicleLooksFitPlan {
    pub add: Vec<u32>,
    pub remove: Vec<u32>,
}

impl VehicleLooksFitPlan {
    #[inline]
    pub fn is_done(&self) -> bool {
        self.add.is_empty() && self.remove.is_empty()
    }
}

/// Computes the add/remove diff needed to make `have` match `want`.
///
/// - `add` preserves `want.parts` order (paint & livery first) and skips zero or
///   already-fitted items.
/// - `remove` lists items only when `!keep_extra && want.parts_complete`, and
///   skips items whose non-zero slot an item in `want.parts` will overwrite.
pub fn plan_vehicle_looks_fit(
    want: &VehicleLooks,
    have: &VehicleLooks,
    keep_extra: bool,
) -> VehicleLooksFitPlan {
    let mut add = Vec::new();
    for &(_, item) in &want.parts {
        if item != 0 && !have.parts.iter().any(|&(_, i)| i == item) && !add.contains(&item) {
            add.push(item);
        }
    }
    let mut remove = Vec::new();
    if !keep_extra && want.parts_complete {
        for &(slot, item) in &have.parts {
            let wanted = want
                .parts
                .iter()
                .any(|&(s, i)| i == item || (slot != 0 && s == slot));
            if item != 0 && !wanted && !remove.contains(&item) {
                remove.push(item);
            }
        }
    }
    VehicleLooksFitPlan { add, remove }
}

/// Remote looks reduced to what this client may write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VettedLooks {
    pub looks: VehicleLooks,
    /// Items refused: unknown to the local catalog, in another slot than the
    /// sender said, not a paint in a paint slot, or a second item for one slot.
    pub dropped: usize,
}

/// Checks every remote item against the receiving title's catalog.
///
/// `slot_of` resolves an item to its catalog slot; `paint_ok` says whether an
/// item resolves to a catalog paint. The preset is cleared: it never drives a
/// native from remote data. Returns `None` for a payload outside the wire limits.
pub fn vet_remote_looks(
    want: &VehicleLooks,
    slot_of: impl Fn(u32) -> Option<u32>,
    paint_ok: impl Fn(u32) -> bool,
) -> Option<VettedLooks> {
    if want.version == 0 || want.model == 0 || want.parts.len() > MAX_VEHICLE_LOOKS_PARTS {
        return None;
    }
    let mut parts: Vec<(u32, u32)> = Vec::with_capacity(want.parts.len());
    let mut dropped = 0;
    for &(slot, item) in &want.parts {
        let known = slot != 0
            && item != 0
            && item != u32::MAX
            && !parts.iter().any(|&(s, i)| s == slot || i == item)
            && slot_of(item) == Some(slot)
            && (!PAINT_SLOTS.contains(&slot) || paint_ok(item));
        if known {
            parts.push((slot, item));
        } else {
            dropped += 1;
        }
    }
    Some(VettedLooks {
        looks: VehicleLooks {
            version: want.version,
            model: want.model,
            kit: want.kit,
            preset: 0,
            parts,
            parts_complete: want.parts_complete && dropped == 0,
            extras_mask: want.extras_mask,
            dirt_level: want.dirt_level,
            spawn_preset: None,
        },
        dropped,
    })
}

/// The paint path's rule: only a copy positively read as stopped and empty is
/// written. Anything unknown waits.
pub fn copy_writable(speed: Option<f32>, empty: Option<bool>) -> Result<(), &'static str> {
    match (speed, empty) {
        (Some(v), _) if !(0.0..0.15).contains(&v) => Err("moving"),
        (_, Some(false)) => Err("occupied"),
        (Some(_), Some(true)) => Ok(()),
        _ => Err("unreadable"),
    }
}

/// Looks that only name a preset: what the server stores for a car a script
/// spawned in a version of its model, until its owner's game sends the rest.
#[inline]
pub fn names_version(looks: &VehicleLooks) -> bool {
    looks.kit == 0 && looks.parts.is_empty() && looks.preset != 0 && looks.preset != u32::MAX
}

/// Whether the copy needs the sender's preset: only a car a script spawned in
/// a version ever gets one, as the server stored it (the version alone, or
/// the owner's full look after it, which keeps `spawn_preset`). Looks read off
/// a player's own car keep main's rule: a copy of another kit is skipped.
fn wants_preset(want: &VehicleLooks, have: &VehicleLooks) -> bool {
    want.preset != have.preset
        && (names_version(want)
            || want.spawn_preset == Some(want.preset) && !kit_matches(want.kit, have.kit))
}

/// Picks the preset hash to dispatch before part fitting, if any.
///
/// - Rejects [`KNOWN_BODYLESS_PRESETS`] unconditionally.
/// - Preserves [`wants_preset`] for script-spawned versions and late-joiner `spawn_preset` looks.
/// - When `allow_same_kit_preset` is set (remote law vehicles), also swaps the preset
///   across kits or within the same kit so pursuit cruisers match their owner's livery
///   and variant even without a script `spawn_preset`.
fn select_preset(
    want: &VehicleLooks,
    have: &VehicleLooks,
    allow_same_kit_preset: bool,
) -> Option<u32> {
    if KNOWN_BODYLESS_PRESETS.contains(&want.preset) {
        return None;
    }
    if wants_preset(want, have) {
        return Some(want.preset);
    }
    if allow_same_kit_preset
        && want.preset != 0
        && want.preset != u32::MAX
        && want.preset != have.preset
    {
        return Some(want.preset);
    }
    None
}

/// Items are only fitted on a copy whose kit is the sender's.
#[inline]
pub fn kit_matches(want: u32, have: u32) -> bool {
    want != 0 && want != u32::MAX && want == have
}

/// `true` when `have` holds all of `want` and nothing else: the same kit, every
/// part, no extra part, and neither side truncated. The preset is compared only
/// when it is all `want` names.
pub fn holds_exactly(want: &VehicleLooks, have: &VehicleLooks) -> bool {
    if names_version(want) {
        return want.preset == have.preset;
    }
    want.parts_complete
        && have.parts_complete
        && kit_matches(want.kit, have.kit)
        && plan_vehicle_looks_fit(want, have, false).is_done()
}

/// Splits dispatched items into the number a readback shows fitted and those
/// still awaited. The add native returns nothing, so this is its only result.
fn split_confirmed(dispatched: &[u32], fitted: &VehicleLooks) -> (usize, Vec<u32>) {
    let mut confirmed = 0;
    let mut waiting = Vec::new();
    for &item in dispatched {
        if fitted.parts.iter().any(|&(_, i)| i == item) {
            confirmed += 1;
        } else if !waiting.contains(&item) {
            waiting.push(item);
        }
    }
    (confirmed, waiting)
}

/// Detailed result of one [`apply_detailed`] pass on a live road/bike vehicle copy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VehicleLooksApplyReport {
    pub kit: u32,
    /// Remote items the local catalog refused.
    pub dropped: usize,
    /// Add calls made this pass.
    pub dispatched: usize,
    /// Add calls the native invoker could not make.
    pub dispatch_failed: usize,
    /// Dispatched items (this pass or earlier) that a readback shows fitted.
    pub confirmed: usize,
    /// Dispatched items not read back yet.
    pub awaiting: Vec<u32>,
    /// The siren was on when items were dispatched and has not been turned
    /// back on since the last of them landed: carried to the next pass.
    pub siren_on: bool,
    pub dirt_applied: bool,
    pub siren_reasserted: bool,
    pub remaining_missing: usize,
    /// Fitted items the owner's car lacks, left alone (no removal from remote data).
    pub extra_kept: usize,
    /// Every vetted item reads back fitted.
    pub converged: bool,
    /// The copy holds the full remote looks (see [`holds_exactly`]).
    pub exact: bool,
    /// The preset was asked for and does not read back yet.
    pub preset_waits: bool,
    /// Preset hash already dispatched while waiting for it to stream in.
    pub preset_dispatched: Option<u32>,
}

/// Outcome returned by [`apply_detailed`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VehicleLooksApplyOutcome {
    /// Terminal skip (invalid payload, class, kit, or a writer this build cannot verify).
    Skipped(&'static str),
    /// The copy is moving, occupied, or unreadable: nothing was written.
    Deferred(&'static str),
    /// Copy is not ready yet (model streaming, draw handler missing, or mod component null).
    NotReady {
        model_loaded: bool,
        has_draw_handler: bool,
        has_mod_comp: bool,
    },
    /// Attempted apply (or confirmed already converged) against the live mod component.
    Applied(VehicleLooksApplyReport),
}

/// Reads a live road/bike vehicle's kit, preset, and fitted `(slot, item)` parts.
pub(crate) fn read(m: &Mod, car: Guid, model: u64) -> Option<VehicleLooks> {
    if !car.is_some() || model == 0 {
        return None;
    }
    if crate::flight::kind(m, model) != crate::flight::Kind::Ground {
        return None;
    }
    if crate::world::existence(m, car) != Some(true)
        || crate::world::model_of(m, car) != Some(model)
    {
        return None;
    }
    let snap = crate::paint_factory::inspect_mod_comp(car)?;
    if !snap.road_or_bike || snap.comp == 0 {
        return None;
    }
    let looks = snapshot_to_looks(model, &snap);
    (!looks.is_empty()).then_some(looks)
}

fn snapshot_to_looks(model: u64, snap: &crate::paint_factory::ModCompSnapshot) -> VehicleLooks {
    VehicleLooks {
        version: 0,
        model,
        kit: snap.kit,
        preset: snap.preset,
        parts: snap.parts.clone(),
        parts_complete: snap.parts_complete,
        extras_mask: None,
        dirt_level: None,
        spawn_preset: None,
    }
    .canonicalized()
}

/// `Some(true)` when every seat reads empty, `Some(false)` when one is taken.
fn seats_empty(m: &Mod, car: Guid) -> Option<bool> {
    let count = m
        .call(
            n::GET_VEHICLE_MAX_NUMBER_OF_PASSENGERS,
            &Args::new().guid(car),
        )
        .map(|r| r.int())
        .and_then(crate::world::capped_passengers)?;
    let mut unknown = false;
    for seat in -1..count {
        match crate::world::seat_occupant(m, car, seat) {
            Some(None) => {}
            Some(Some(_)) => return Some(false),
            None => unknown = true,
        }
    }
    (!unknown).then_some(true)
}

/// The only native the siren re-assert calls on a copy. The siren pattern
/// (`_SET_EMERGENCY_VEHICLE_SIREN_STATE`) and `SET_SIREN_WITH_NO_DRIVER` are
/// left alone: forcing a pattern would replace the one the copy had.
const SIREN_REASSERT: u64 = n::SET_VEHICLE_SIREN;

/// Turns an emergency vehicle's siren back on after a fitted item (a
/// lightbar) mutated its mod component while it was on.
fn reassert_siren(m: &Mod, car: Guid) -> bool {
    m.native_exists(SIREN_REASSERT)
        && m.call(SIREN_REASSERT, &Args::new().guid(car).bool(true))
            .is_some()
}

/// The writes and reads one apply pass makes on a copy that passed the guards.
trait CopyMods {
    /// `IS_VEHICLE_SIREN_ON`; `false` when it can't be read.
    fn siren_on(&mut self) -> bool;
    /// `_ADD_MOD_ITEM_TO_VEHICLE`. It returns nothing: `true` only says the
    /// call was made.
    fn add(&mut self, item: u32) -> bool;
    /// `_APPLY_VEHICLE_PRESET_BY_HASH`: `true` only says the call was made.
    fn apply_preset(&mut self, preset: u32) -> bool;
    fn set_dirt(&mut self, level: f32) -> bool;
    /// The fitted looks now, read from the mod component.
    fn read(&mut self) -> Option<VehicleLooks>;
    fn reassert_siren(&mut self) -> bool;
}

/// The live copy, through the natives and the mod component reader.
struct LiveCopy<'a> {
    m: &'a Mod,
    car: Guid,
    model: u64,
}

impl CopyMods for LiveCopy<'_> {
    fn siren_on(&mut self) -> bool {
        self.m.native_exists(n::IS_VEHICLE_SIREN_ON)
            && self
                .m
                .call(n::IS_VEHICLE_SIREN_ON, &Args::new().guid(self.car))
                .is_some_and(|r| r.bool())
    }

    fn add(&mut self, item: u32) -> bool {
        self.m
            .call(
                n::_ADD_MOD_ITEM_TO_VEHICLE,
                &Args::new().guid(self.car).uint(item),
            )
            .is_some()
    }

    fn apply_preset(&mut self, preset: u32) -> bool {
        preset != 0
            && !KNOWN_BODYLESS_PRESETS.contains(&preset)
            && crate::paint_factory::preset_supported()
            && self.m.native_exists(n::_APPLY_VEHICLE_PRESET_BY_HASH)
            && self
                .m
                .call(
                    n::_APPLY_VEHICLE_PRESET_BY_HASH,
                    &Args::new().guid(self.car).uint(preset),
                )
                .is_some()
    }

    fn set_dirt(&mut self, level: f32) -> bool {
        self.m.native_exists(n::SET_VEHICLE_DIRT_LEVEL)
            && self
                .m
                .call(
                    n::SET_VEHICLE_DIRT_LEVEL,
                    &Args::new().guid(self.car).float(level),
                )
                .is_some()
    }

    fn read(&mut self) -> Option<VehicleLooks> {
        crate::paint_factory::inspect_mod_comp(self.car)
            .filter(|s| s.road_or_bike && s.comp != 0)
            .map(|s| snapshot_to_looks(self.model, &s))
    }

    fn reassert_siren(&mut self) -> bool {
        reassert_siren(self.m, self.car)
    }
}

/// Fits a remote look's vetted items (paint, livery, lightbar, body mods) and
/// optional dirt level on a live, stopped, empty road/bike vehicle copy.
///
/// `awaiting` and `siren_on` carry items dispatched by earlier passes and the
/// siren state from before them: the add native queues its work, so its result
/// may only show on a later readback.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_detailed(
    m: &Mod,
    car: Guid,
    model: u64,
    want: &VehicleLooks,
    awaiting: &[u32],
    siren_on: bool,
    allow_same_kit_preset: bool,
    preset_dispatched: Option<u32>,
) -> VehicleLooksApplyOutcome {
    if !car.is_some() || model == 0 {
        return VehicleLooksApplyOutcome::Skipped("invalid vehicle handle or model");
    }
    if want.model != 0 && want.model != model {
        return VehicleLooksApplyOutcome::Skipped("looks model mismatch");
    }
    if want.parts.len() > MAX_VEHICLE_LOOKS_PARTS {
        return VehicleLooksApplyOutcome::Skipped("too many parts");
    }
    let road = crate::flight::kind(m, model) == crate::flight::Kind::Ground;
    if !road && !names_version(want) {
        return VehicleLooksApplyOutcome::Skipped("non-road vehicle class");
    }
    if !crate::paint_factory::looks_supported() {
        return VehicleLooksApplyOutcome::Skipped("mod component reader unavailable on this build");
    }
    if !crate::paint_factory::writer_supported() {
        return VehicleLooksApplyOutcome::Skipped("fitted-item writer not verified on this build");
    }
    if !m.native_exists(n::_ADD_MOD_ITEM_TO_VEHICLE) {
        return VehicleLooksApplyOutcome::Skipped("add mod item native unavailable");
    }
    if crate::world::existence(m, car) != Some(true)
        || crate::world::model_of(m, car) != Some(model)
    {
        return VehicleLooksApplyOutcome::NotReady {
            model_loaded: false,
            has_draw_handler: false,
            has_mod_comp: false,
        };
    }
    let speed = m
        .call(n::GET_ENTITY_SPEED, &Args::new().guid(car))
        .map(|r| r.float());
    // A preset changes the car's kit, so like parts it waits for a stopped,
    // confirmed-empty copy.
    if let Err(why) = copy_writable(speed, seats_empty(m, car)) {
        return VehicleLooksApplyOutcome::Deferred(why);
    }

    let model_loaded = !m.native_exists(n::HAS_MODEL_LOADED)
        || m.call(n::HAS_MODEL_LOADED, &Args::new().u64(model))
            .is_some_and(|r| r.bool());
    let snap = crate::paint_factory::inspect_mod_comp(car);
    if let Some(ref s) = snap
        && !s.road_or_bike
        && !names_version(want)
    {
        return VehicleLooksApplyOutcome::Skipped("non-road vehicle class");
    }
    // A boat's or aircraft's parts can't be read here: its preset is asked for
    // once and not confirmed.
    if let Some(ref s) = snap
        && !s.road_or_bike
        && s.has_draw_handler
        && model_loaded
    {
        if KNOWN_BODYLESS_PRESETS.contains(&want.preset) {
            return VehicleLooksApplyOutcome::Skipped("bodyless preset");
        }
        let sent = LiveCopy { m, car, model }.apply_preset(want.preset);
        // A call that did not go out is tried again; one that did is not read.
        return VehicleLooksApplyOutcome::Applied(VehicleLooksApplyReport {
            converged: sent,
            dispatch_failed: usize::from(!sent),
            ..VehicleLooksApplyReport::default()
        });
    }
    let has_draw_handler = snap.as_ref().is_some_and(|s| s.has_draw_handler);
    let has_mod_comp = snap.as_ref().is_some_and(|s| s.comp != 0);
    let Some(snap) = snap.filter(|_| model_loaded && has_draw_handler && has_mod_comp) else {
        return VehicleLooksApplyOutcome::NotReady {
            model_loaded,
            has_draw_handler,
            has_mod_comp,
        };
    };
    let have = snapshot_to_looks(model, &snap);
    let paint_ok = |item| crate::vehicle_paint::catalog_rgb(m, item).is_some();
    fit_copy(
        &mut LiveCopy { m, car, model },
        want,
        have,
        awaiting,
        siren_on,
        allow_same_kit_preset,
        preset_dispatched,
        crate::paint_factory::catalog_slot,
        paint_ok,
    )
}

/// The part of [`apply_detailed`] after the guards: puts the sender's preset on
/// when the copy needs it, then checks the kit, vets the
/// items against the catalog (`slot_of`, `paint_ok`), fits the missing ones on
/// `copy` and confirms them by readback. `have` is the copy's reading at the
/// start of the pass.
///
/// A fitted item resets the mod component, which turns the siren off. The
/// siren state read before the first dispatch is carried from pass to pass
/// until the siren has been turned back on after the last awaited item
/// landed. An item that lands on a later frame shows in `have`, after the
/// siren already went off, so the siren is never read again to decide this.
#[allow(clippy::too_many_arguments)]
fn fit_copy(
    copy: &mut impl CopyMods,
    want: &VehicleLooks,
    have: VehicleLooks,
    awaiting: &[u32],
    siren_on: bool,
    allow_same_kit_preset: bool,
    preset_dispatched: Option<u32>,
    slot_of: impl Fn(u32) -> Option<u32>,
    paint_ok: impl Fn(u32) -> bool,
) -> VehicleLooksApplyOutcome {
    let (mut have, mut siren_on) = (have, siren_on);
    let mut tried_siren_reassert = false;
    let mut siren_reasserted = false;
    if let Some(target_preset) = select_preset(want, &have, allow_same_kit_preset) {
        siren_on |= copy.siren_on();
        let already_sent = preset_dispatched == Some(target_preset);
        let sent = already_sent || copy.apply_preset(target_preset);
        let kit_differed = !names_version(want) && !kit_matches(want.kit, have.kit);
        let landed = |now: &VehicleLooks| {
            now.preset == target_preset || (kit_differed && kit_matches(want.kit, now.kit))
        };
        match copy.read() {
            Some(now) if sent && landed(&now) => have = now,
            _ => {
                return VehicleLooksApplyOutcome::Applied(VehicleLooksApplyReport {
                    kit: have.kit,
                    dispatch_failed: usize::from(!sent),
                    awaiting: awaiting.to_vec(),
                    siren_on,
                    remaining_missing: want.parts.len(),
                    preset_waits: true,
                    preset_dispatched: sent.then_some(target_preset),
                    ..VehicleLooksApplyReport::default()
                });
            }
        }
        if siren_on {
            tried_siren_reassert = true;
            siren_reasserted = copy.reassert_siren();
            siren_on = !siren_reasserted;
        }
    }
    if names_version(want) {
        if siren_on && !tried_siren_reassert {
            siren_reasserted = copy.reassert_siren();
            siren_on = !siren_reasserted;
        }
        return VehicleLooksApplyOutcome::Applied(VehicleLooksApplyReport {
            kit: have.kit,
            siren_on,
            siren_reasserted,
            converged: true,
            exact: true,
            ..VehicleLooksApplyReport::default()
        });
    }
    if !kit_matches(want.kit, have.kit) {
        return VehicleLooksApplyOutcome::Skipped("kit differs and the preset did not bring it");
    }
    let Some(vetted) = vet_remote_looks(want, slot_of, paint_ok) else {
        return VehicleLooksApplyOutcome::Skipped("looks outside the wire limits");
    };

    let mut report = VehicleLooksApplyReport {
        kit: have.kit,
        dropped: vetted.dropped,
        ..VehicleLooksApplyReport::default()
    };
    let (confirmed_before, mut waiting) = split_confirmed(awaiting, &have);
    let plan = plan_vehicle_looks_fit(&vetted.looks, &have, true);

    if !plan.add.is_empty() {
        let was_on = copy.siren_on();
        // Each item replaces whatever its slot held.
        for &item in &plan.add {
            if copy.add(item) {
                report.dispatched += 1;
                if !waiting.contains(&item) {
                    waiting.push(item);
                }
            } else {
                report.dispatch_failed += 1;
            }
        }
        siren_on |= was_on && report.dispatched > 0;
    }

    if let Some(dirt_u8) = want.dirt_level
        && copy.set_dirt((f32::from(dirt_u8) / 255.0).clamp(0.0, 1.0))
    {
        report.dirt_applied = true;
    }

    let after = if plan.add.is_empty() {
        Some(have)
    } else {
        copy.read()
    };
    let Some(after) = after else {
        report.awaiting = waiting;
        report.siren_on = siren_on;
        report.remaining_missing = plan.add.len();
        return VehicleLooksApplyOutcome::Applied(report);
    };
    let (confirmed_after, waiting) = split_confirmed(&waiting, &after);
    report.confirmed = confirmed_before + confirmed_after;
    report.remaining_missing = plan_vehicle_looks_fit(&vetted.looks, &after, true)
        .add
        .len();
    report.extra_kept = plan_vehicle_looks_fit(&vetted.looks, &after, false)
        .remove
        .len();
    report.converged = report.remaining_missing == 0;
    report.exact = vetted.dropped == 0 && holds_exactly(want, &after);
    // Turn it back on when an item landed, and once nothing is awaited any
    // more until a call goes through.
    let mut reasserted_now = false;
    if siren_on && (report.confirmed > 0 || (waiting.is_empty() && !tried_siren_reassert)) {
        reasserted_now = copy.reassert_siren();
    }
    report.siren_reasserted = siren_reasserted || reasserted_now;
    report.siren_on = siren_on && (!waiting.is_empty() || !reasserted_now);
    report.awaiting = waiting;
    VehicleLooksApplyOutcome::Applied(report)
}

/// Where a newly owned vehicle stands against the looks the server stored for it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Handover {
    /// Our own looks, or none stored: changes are sent as revisions.
    #[default]
    Clear,
    /// Handed a car whose stored looks came from someone else: the copy is
    /// brought to them before anything is sent.
    Reconciling,
    /// The copy never fully took the stored looks: they stay as stored and
    /// nothing is sent while we own it.
    Held,
}

/// A revision the server has not echoed yet.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Unconfirmed {
    wire: VehicleLooks,
    tries: u8,
    next_at: Option<Instant>,
}

fn resend_backoff(tries: u8) -> Duration {
    let doublings = u32::from(tries.saturating_sub(1)).min(8);
    (VEHICLE_LOOKS_RESEND_FIRST * (1 << doublings)).min(VEHICLE_LOOKS_RESEND_MAX)
}

/// Local vehicle looks poller, debounced change detector, handover guard, and
/// reliable sender for one owned vehicle.
///
/// Emits immediately on the first non-empty reading of a car with no stored
/// looks, debounces rapid edits while driving, resends a revision with backoff
/// until the server's stored version echoes it, and keeps versions monotonic
/// across exits, re-entries, and ownership handovers.
#[derive(Clone, Debug)]
pub struct LocalVehicleLooksTracker {
    poll_interval: Duration,
    debounce: Duration,
    active_object_id: Option<u32>,
    active_model: u64,
    next_poll_at: Option<Instant>,
    /// The object `next_poll_at` was set for: another one is read at once,
    /// this one not before its time, even while nothing of it was sent.
    polled_object: Option<u32>,
    /// Highest version seen from the server or sent, per object.
    versions: HashMap<u32, u32>,
    /// The reading changes are compared with, for the current ownership and
    /// copy: our last send, or the copy read after a confirmed handover.
    last_sent_canon: Option<VehicleLooks>,
    last_sent_wire: Option<VehicleLooks>,
    pending_change: Option<(VehicleLooks, Instant)>,
    newcomer_resend_at: Option<Instant>,
    newcomer_seen: u64,
    handover: Handover,
    reconcile: RemoteVehicleLooksState,
    unconfirmed: Option<Unconfirmed>,
    /// Work the car's remote fit still owed when it became ours (items sent and
    /// unconfirmed, a siren to turn back on), for the handover to finish.
    carried: Option<(Vec<u32>, bool)>,
}

impl Default for LocalVehicleLooksTracker {
    fn default() -> Self {
        Self::new(VEHICLE_LOOKS_POLL_INTERVAL, VEHICLE_LOOKS_DEBOUNCE)
    }
}

impl LocalVehicleLooksTracker {
    pub fn new(poll_interval: Duration, debounce: Duration) -> Self {
        Self {
            poll_interval,
            debounce,
            active_object_id: None,
            active_model: 0,
            next_poll_at: None,
            polled_object: None,
            versions: HashMap::new(),
            last_sent_canon: None,
            last_sent_wire: None,
            pending_change: None,
            newcomer_resend_at: None,
            newcomer_seen: 0,
            handover: Handover::Clear,
            reconcile: RemoteVehicleLooksState::default(),
            unconfirmed: None,
            carried: None,
        }
    }

    /// Updates polling interval (faster while locally driven, slower otherwise).
    pub fn set_poll_interval(&mut self, interval: Duration) {
        self.poll_interval = interval;
    }

    /// Takes in the server's stored `NetObject::looks` for an owned object whose
    /// copy is a `model`.
    ///
    /// - A stored version at or above an unconfirmed send confirms it.
    /// - Versions never regress.
    /// - Stored looks for this model, while we hold no reference reading for
    ///   this ownership (a handover, or the car coming back to a former
    ///   author whose copy may have been recreated stock), start reconciling:
    ///   nothing is sent until the copy fully holds them. Who sent the stored
    ///   version does not matter.
    /// - So do stored looks that are not what we sent but are as new as it
    ///   (a server script set them): they win over a reading of ours, a
    ///   revision still waiting to be sent, and a copy that gave up on older
    ///   stored looks. A newer set while reconciling replaces the target.
    pub fn sync_baseline(&mut self, object_id: u32, model: u64, baseline: Option<&VehicleLooks>) {
        let Some(base) = baseline else { return };
        if self
            .unconfirmed
            .as_ref()
            .is_some_and(|u| u.wire.model == base.model && base.version >= u.wire.version)
        {
            self.unconfirmed = None;
        }
        let seen = self.versions.entry(object_id).or_insert(0);
        let fresh = base.version > *seen;
        if fresh {
            *seen = base.version;
        }
        let no_reference = self.last_sent_canon.is_none() && self.unconfirmed.is_none();
        // The server stamps the spawn's preset on what it keeps: that alone is
        // no change from what we sent.
        let set_over_ours = self.last_sent_wire.as_ref().is_some_and(|sent| {
            sent.model == base.model && base.version >= sent.version
                && *sent != VehicleLooks { spawn_preset: sent.spawn_preset, ..base.clone() }
        });
        let start = match self.handover {
            Handover::Clear => no_reference || set_over_ours,
            Handover::Held => fresh,
            Handover::Reconciling => {
                if fresh && base.model == model {
                    self.reconcile.accept(0, base);
                }
                false
            }
        };
        if start && base.model == model {
            self.handover = Handover::Reconciling;
            self.reconcile = RemoteVehicleLooksState::default();
            self.reconcile.accept(0, base);
            if let Some(owed) = self.carried.take() {
                self.reconcile.inherit(owed);
            }
            self.active_object_id = Some(object_id);
            self.active_model = base.model;
            self.last_sent_canon = None;
            self.last_sent_wire = None;
            self.pending_change = None;
            self.newcomer_resend_at = None;
            self.unconfirmed = None;
        }
    }

    /// The car just became ours while its remote fit still owed work on the
    /// same copy: the handover's reconcile takes it over, so a siren muted by a
    /// lightbar the remote fit sent is still turned back on.
    pub fn carry_owed(&mut self, owed: Option<(Vec<u32>, bool)>) {
        let Some(owed) = owed else { return };
        if self.handover == Handover::Reconciling {
            self.reconcile.inherit(owed);
        } else {
            self.carried = Some(owed);
        }
    }

    /// Ends a handover (reconciling or held) that was about another model than
    /// the car now driven, such as an NPC that changed cars. Otherwise it
    /// would wait for a car that never comes back, and send nothing again.
    pub fn follow_model(&mut self, model: u64) {
        if self.handover != Handover::Clear && self.active_model != model {
            self.on_leave_driver_seat();
        }
    }

    /// `true` while a handed-over copy is being brought to the stored looks.
    #[inline]
    pub fn reconciling(&self) -> bool {
        self.handover == Handover::Reconciling
    }

    /// `true` once a handed-over copy failed to take the stored looks.
    #[cfg_attr(not(test), allow(dead_code))]
    #[inline]
    pub fn held(&self) -> bool {
        self.handover == Handover::Held
    }

    /// Ends a handover. `Some(reading)` is a reading of the copy taken after a
    /// confirmed full apply: it becomes the reference later changes are
    /// compared with, and the stored version becomes ours. `None` keeps the
    /// stored looks and sends nothing for as long as we own the car.
    pub fn finish_handover(
        &mut self,
        object_id: u32,
        reading: Option<&VehicleLooks>,
        now: Instant,
    ) {
        if self.handover != Handover::Reconciling {
            return;
        }
        let stored = self.reconcile.desired.take();
        self.reconcile = RemoteVehicleLooksState::default();
        let (Some(reading), Some(stored)) = (reading, stored) else {
            self.handover = Handover::Held;
            return;
        };
        // Looks that only named a version are no reference: the next reading
        // differs from them, so the car's own paint and parts go out.
        let mut canon = if names_version(&stored) { &stored } else { reading }.canonicalized();
        canon.version = 0;
        canon.spawn_preset = None;
        canon.model = stored.model;
        let seen = self.versions.entry(object_id).or_insert(0);
        *seen = (*seen).max(stored.version);
        self.handover = Handover::Clear;
        self.active_object_id = Some(object_id);
        self.active_model = stored.model;
        self.last_sent_canon = Some(canon);
        self.last_sent_wire = Some(stored);
        self.next_poll_at = Some(now + self.poll_interval);
    }

    /// Clears per-car state when the object stops being ours, keeping the
    /// per-object monotonic version numbers.
    pub fn on_leave_driver_seat(&mut self) {
        self.active_object_id = None;
        self.active_model = 0;
        self.next_poll_at = None;
        self.polled_object = None;
        self.last_sent_canon = None;
        self.last_sent_wire = None;
        self.pending_change = None;
        self.newcomer_resend_at = None;
        self.handover = Handover::Clear;
        self.reconcile = RemoteVehicleLooksState::default();
        self.unconfirmed = None;
        self.carried = None;
    }

    /// Latest transmitted looks snapshot for the currently tracked vehicle, if any.
    #[cfg_attr(not(test), allow(dead_code))]
    #[inline]
    pub fn last_sent(&self) -> Option<&VehicleLooks> {
        self.last_sent_wire.as_ref()
    }

    /// Returns `true` when it is time to read the local vehicle's mod component.
    /// Never while a send waits for the server, or during or after a handover
    /// that has not been confirmed.
    #[inline]
    pub fn poll_due(&self, object_id: Option<u32>, now: Instant) -> bool {
        if self.handover != Handover::Clear || self.unconfirmed.is_some() {
            return false;
        }
        // A car never sent (a stock street car reads as nothing) is not the
        // active one: without `polled_object` it was read every frame, for
        // every such car we own (80 owned cars: 1.5 ms a frame, 2026-12-16).
        if object_id.is_some() && self.active_object_id != object_id && self.polled_object != object_id {
            return true;
        }
        self.next_poll_at.is_none_or(|t| now >= t)
    }

    /// Records a poll attempt, so an unreadable car is not read every frame.
    pub fn mark_polled(&mut self, object_id: Option<u32>, now: Instant) {
        self.polled_object = object_id;
        self.next_poll_at = Some(now + self.poll_interval);
    }

    /// Schedules a coalesced re-send (same version) when a newcomer joins the session.
    pub fn on_newcomer_joined(&mut self, now: Instant) {
        if self.last_sent_wire.is_some() && self.newcomer_resend_at.is_none() {
            self.newcomer_resend_at = Some(now + VEHICLE_LOOKS_NEWCOMER_RESEND_COALESCE);
        }
    }

    /// Returns a due newcomer re-send without bumping `version`, within the
    /// send budget. Dropped while a revision waits for the server: that send
    /// reaches the newcomer too.
    pub fn take_newcomer_resend(
        &mut self,
        now: Instant,
        pace: impl FnOnce(Instant) -> bool,
    ) -> Option<VehicleLooks> {
        let due = self.newcomer_resend_at?;
        if now < due {
            return None;
        }
        if self.unconfirmed.is_some() || self.handover != Handover::Clear {
            self.newcomer_resend_at = None;
            return None;
        }
        if !pace(now) {
            return None;
        }
        self.newcomer_resend_at = None;
        self.last_sent_wire.clone()
    }

    /// Returns the unconfirmed revision when its (re)send is due and the send
    /// budget allows, backing off 1 s, 2 s, 4 s ... up to 16 s between tries.
    pub fn take_send(
        &mut self,
        now: Instant,
        pace: impl FnOnce(Instant) -> bool,
    ) -> Option<VehicleLooks> {
        let unconfirmed = self.unconfirmed.as_mut()?;
        if unconfirmed.next_at.is_some_and(|t| now < t) || !pace(now) {
            return None;
        }
        unconfirmed.tries = unconfirmed.tries.saturating_add(1);
        unconfirmed.next_at = Some(now + resend_backoff(unconfirmed.tries));
        Some(unconfirmed.wire.clone())
    }

    fn next_version(&mut self, object_id: u32) -> u32 {
        if self.versions.len() >= MAX_LOCAL_VERSION_CACHE && !self.versions.contains_key(&object_id)
        {
            self.versions.clear();
        }
        let slot = self.versions.entry(object_id).or_insert(0);
        *slot = slot.wrapping_add(1).max(1);
        *slot
    }

    fn emit(&mut self, object_id: u32, model: u64, canon: VehicleLooks) -> VehicleLooks {
        let mut wire = canon.clone();
        wire.version = self.next_version(object_id);
        self.active_object_id = Some(object_id);
        self.active_model = model;
        self.last_sent_canon = Some(canon);
        self.last_sent_wire = Some(wire.clone());
        self.pending_change = None;
        self.newcomer_resend_at = None;
        self.unconfirmed = Some(Unconfirmed {
            wire: wire.clone(),
            tries: 0,
            next_at: None,
        });
        wire
    }

    /// Feeds one live [`VehicleLooks`] reading for `(object_id, model)` at `now`.
    ///
    /// - First non-empty reading for a vehicle emits immediately.
    /// - Subsequent changes emit once after remaining stable for the debounce.
    /// - Unchanged or transient all-empty readings return `None`, and so does
    ///   every reading during or after an unconfirmed handover.
    ///
    /// An emitted revision is also queued for [`Self::take_send`].
    pub fn observe(
        &mut self,
        object_id: u32,
        model: u64,
        reading: &VehicleLooks,
        now: Instant,
    ) -> Option<VehicleLooks> {
        self.next_poll_at = Some(now + self.poll_interval);
        if object_id == 0 || model == 0 || self.handover != Handover::Clear {
            return None;
        }
        let mut canon = reading.canonicalized();
        canon.version = 0;
        canon.model = model;
        if canon.is_empty() {
            return None;
        }

        let switched_vehicle =
            self.active_object_id != Some(object_id) || self.active_model != model;
        if switched_vehicle || self.last_sent_canon.is_none() {
            return Some(self.emit(object_id, model, canon));
        }

        if self.last_sent_canon.as_ref() == Some(&canon) {
            self.pending_change = None;
            return None;
        }

        match &self.pending_change {
            Some((prev_pending, since)) if prev_pending == &canon => {
                if now.saturating_duration_since(*since) >= self.debounce {
                    Some(self.emit(object_id, model, canon))
                } else {
                    None
                }
            }
            _ if self.debounce.is_zero() => Some(self.emit(object_id, model, canon)),
            _ => {
                self.pending_change = Some((canon, now));
                None
            }
        }
    }
}

/// Result of recording one [`VehicleLooksApplyOutcome`] on a [`RemoteVehicleLooksState`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteLooksStepResult {
    /// Single diagnostic log line emitted on convergence, terminal failure, or skip
    /// (`None` during normal retries so logs never spam).
    pub log_line: Option<String>,
    pub counted_applied: bool,
    pub counted_failed: bool,
}

/// Per-copy receiver/apply controller for remote [`VehicleLooks`] snapshots.
#[derive(Clone, Debug, Default)]
pub struct RemoteVehicleLooksState {
    bound_guid: Option<Guid>,
    desired: Option<VehicleLooks>,
    desired_owner: u32,
    applied_version: Option<u32>,
    apply_tries: u8,
    not_ready_tries: u8,
    defer_tries: u8,
    next_try_at: Option<Instant>,
    done: bool,
    exact: bool,
    logged_terminal: bool,
    /// The copy stayed moving or occupied through the fast checks (logged once).
    logged_slow: bool,
    awaiting: Vec<u32>,
    siren_on: bool,
    allow_same_kit_preset: bool,
    fast_retry: bool,
    preset_dispatched: Option<u32>,
}

impl RemoteVehicleLooksState {
    #[inline]
    pub fn desired(&self) -> Option<&VehicleLooks> {
        self.desired.as_ref()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    #[inline]
    pub const fn applied_version(&self) -> Option<u32> {
        self.applied_version
    }

    #[inline]
    pub const fn is_done(&self) -> bool {
        self.done
    }

    /// `true` once this copy has no pending initial apply (finished, skipped,
    /// invalid, or already dispatched an apply pass).
    #[cfg(test)]
    #[inline]
    pub(crate) fn is_settled(&self) -> bool {
        self.done || self.desired.is_none() || self.apply_tries > 0
    }

    /// `true` once a law vehicle copy has finished its full preset kit-swap +
    /// part-fit sequence (or terminated/skipped), never releasing early while a
    /// preset or first-pass lightbar/livery fit is still pending.
    #[inline]
    pub(crate) fn is_law_settled(&self) -> bool {
        self.done || self.desired.is_none()
    }

    /// Hands over the work still owed on this copy (when the car changes role).
    pub fn take_owed(&mut self) -> Option<(Vec<u32>, bool)> {
        self.owes_work()
            .then(|| (std::mem::take(&mut self.awaiting), std::mem::replace(&mut self.siren_on, false)))
    }

    /// Takes over work another state owed on the same copy.
    fn inherit(&mut self, (awaiting, siren_on): (Vec<u32>, bool)) {
        for item in awaiting {
            if !self.awaiting.contains(&item) {
                self.awaiting.push(item);
            }
        }
        self.siren_on |= siren_on;
    }

    /// Items sent and not yet confirmed, or a siren still to turn back on.
    #[inline]
    pub fn owes_work(&self) -> bool {
        self.siren_on || !self.awaiting.is_empty()
    }

    /// `true` when the last finished pass left the copy holding the full looks.
    #[inline]
    pub const fn exact(&self) -> bool {
        self.exact
    }

    /// Resets apply progress automatically whenever the local copy handle changes
    /// (spawn, respawn, or vehicle replacement).
    pub fn sync_entity(&mut self, car: Guid) {
        if self.bound_guid != Some(car) {
            self.bound_guid = Some(car);
            self.reset_for_spawn();
        }
    }

    /// Ingests an incoming [`VehicleLooks`] from `owner_id`. Returns `true` if the
    /// look is newer (or from a new owner / model) and arms application on the copy.
    /// A payload outside the wire limits is ignored.
    pub fn accept(&mut self, owner_id: u32, looks: &VehicleLooks) -> bool {
        if looks.version == 0 || looks.model == 0 || looks.parts.len() > MAX_VEHICLE_LOOKS_PARTS {
            return false;
        }
        let is_newer = match &self.desired {
            None => true,
            Some(prev) => {
                owner_id != self.desired_owner
                    || looks.model != prev.model
                    || looks.version > prev.version
            }
        };
        if !is_newer {
            return false;
        }
        self.desired = Some(looks.clone());
        self.desired_owner = owner_id;
        self.restart();
        true
    }

    /// Resets apply progress after a spawn, respawn, or replacement while keeping
    /// `desired` so the newly materialized copy immediately receives its looks.
    pub fn reset_for_spawn(&mut self) {
        self.restart();
        self.awaiting.clear();
        self.siren_on = false;
    }

    /// Re-arms the apply for a new version on the same copy. Items still
    /// queued on it, and the siren state from before they were sent, stay
    /// carried: they can still land and turn its siren off.
    fn restart(&mut self) {
        self.applied_version = None;
        self.apply_tries = 0;
        self.not_ready_tries = 0;
        self.defer_tries = 0;
        self.next_try_at = None;
        self.done = false;
        self.exact = false;
        self.logged_terminal = false;
        self.logged_slow = false;
        self.preset_dispatched = None;
    }

    /// Returns `true` when an apply pass is due for a live copy of `copy_model` at `now`.
    pub fn is_due(&self, copy_model: u64, now: Instant) -> bool {
        if self.done {
            return false;
        }
        let Some(ref want) = self.desired else {
            return false;
        };
        if want.model != 0 && copy_model != 0 && want.model != copy_model {
            return false;
        }
        self.next_try_at.is_none_or(|t| now >= t)
    }

    fn terminal(&mut self, res: &mut RemoteLooksStepResult, line: impl FnOnce() -> String) {
        self.done = true;
        if !self.logged_terminal {
            self.logged_terminal = true;
            res.counted_failed = true;
            res.log_line = Some(line());
        }
    }

    /// Processes the outcome of one [`apply_detailed`] pass and updates retry/log state.
    pub fn record_outcome(
        &mut self,
        object_id: u32,
        outcome: VehicleLooksApplyOutcome,
        now: Instant,
    ) -> RemoteLooksStepResult {
        let mut res = RemoteLooksStepResult::default();
        let (ver, want_summary) = match &self.desired {
            Some(w) => {
                let [p1, p2, p3, trim, livery] = w.paint_and_livery();
                (
                    w.version,
                    format!(
                        "v={} kit={:#x} preset={:#x} parts={} paint={p1:#x}/{p2:#x}/{p3:#x} trim={trim:#x} livery={livery:#x}",
                        w.version,
                        w.kit,
                        w.preset,
                        w.parts.len(),
                    ),
                )
            }
            None => (0, "none".to_owned()),
        };

        match outcome {
            VehicleLooksApplyOutcome::Skipped(reason) => {
                self.exact = false;
                self.terminal(&mut res, || {
                    format!("vehicle_looks: object {object_id} skipped ({want_summary}): {reason}")
                });
            }
            VehicleLooksApplyOutcome::Deferred(why) => {
                self.defer_tries = self.defer_tries.saturating_add(1);
                if self.defer_tries >= VEHICLE_LOOKS_MAX_DEFERS {
                    self.exact = false;
                    if !self.logged_slow {
                        self.logged_slow = true;
                        let tries = self.defer_tries;
                        res.log_line = Some(format!(
                            "vehicle_looks: object {object_id} waiting ({want_summary}): copy not stopped and empty after {tries} checks (last: {why}); checking every {}s",
                            VEHICLE_LOOKS_SLOW_DEFER_RETRY.as_secs()
                        ));
                    }
                    self.next_try_at = Some(now + VEHICLE_LOOKS_SLOW_DEFER_RETRY);
                } else {
                    self.next_try_at = Some(now + VEHICLE_LOOKS_DEFER_RETRY);
                }
            }
            VehicleLooksApplyOutcome::NotReady {
                model_loaded,
                has_draw_handler,
                has_mod_comp,
            } => {
                self.not_ready_tries = self.not_ready_tries.saturating_add(1);
                if self.not_ready_tries >= VEHICLE_LOOKS_MAX_NOT_READY_TRIES {
                    self.exact = false;
                    let tries = self.not_ready_tries;
                    self.terminal(&mut res, || {
                        format!(
                            "vehicle_looks: object {object_id} failed ({want_summary}): copy never became ready after {tries} checks (model_loaded={model_loaded} draw_handler={has_draw_handler} mod_comp={has_mod_comp})"
                        )
                    });
                } else {
                    self.next_try_at = Some(now + VEHICLE_LOOKS_NOT_READY_RETRY);
                }
            }
            VehicleLooksApplyOutcome::Applied(report) => {
                self.apply_tries = self.apply_tries.saturating_add(1);
                self.awaiting = report.awaiting.clone();
                // Kept until the siren is back on, however many passes that takes.
                self.siren_on = report.siren_on;
                self.preset_dispatched = if report.preset_waits {
                    report.preset_dispatched
                } else {
                    None
                };
                let out_of_tries = self.apply_tries >= VEHICLE_LOOKS_MAX_APPLY_TRIES;
                if report.converged && (!self.siren_on || out_of_tries) {
                    self.done = true;
                    self.exact = report.exact;
                    self.applied_version = Some(ver);
                    if !self.logged_terminal {
                        self.logged_terminal = true;
                        res.counted_applied = true;
                        res.log_line = Some(format!(
                            "vehicle_looks: object {object_id} applied ({want_summary}): kit={:#x} confirmed={} dropped={} extra_kept={} exact={} dirt={} siren_reasserted={} tries={}",
                            report.kit,
                            report.confirmed,
                            report.dropped,
                            report.extra_kept,
                            u8::from(report.exact),
                            u8::from(report.dirt_applied),
                            u8::from(report.siren_reasserted),
                            self.apply_tries,
                        ));
                    }
                } else if out_of_tries {
                    self.exact = false;
                    let tries = self.apply_tries;
                    self.terminal(&mut res, || {
                        format!(
                            "vehicle_looks: object {object_id} partial ({want_summary}): kit={:#x} confirmed={} dispatched={} dispatch_failed={} dropped={} remaining_missing={} extra_kept={} after {tries} tries",
                            report.kit,
                            report.confirmed,
                            report.dispatched,
                            report.dispatch_failed,
                            report.dropped,
                            report.remaining_missing,
                            report.extra_kept,
                        )
                    });
                } else if report.preset_waits {
                    self.next_try_at = Some(now + VEHICLE_LOOKS_NOT_READY_RETRY);
                } else {
                    let retry = if self.fast_retry && self.apply_tries <= 2 {
                        VEHICLE_LOOKS_FAST_RETRY_INTERVAL
                    } else {
                        VEHICLE_LOOKS_RETRY_INTERVAL
                    };
                    self.next_try_at = Some(now + retry);
                }
            }
        }
        res
    }

    /// Runs one apply pass when due and within the frame budget.
    fn step(
        &mut self,
        m: &Mod,
        object_id: u32,
        car: Guid,
        model: u64,
        priority: bool,
        now: Instant,
    ) -> RemoteLooksStepResult {
        if !self.is_due(model, now) || !take_frame_budget(priority) {
            return RemoteLooksStepResult::default();
        }
        self.run(m, object_id, car, model, now)
    }

    /// Runs one apply pass now; the caller checked it is due and took the budget.
    fn run(
        &mut self,
        m: &Mod,
        object_id: u32,
        car: Guid,
        model: u64,
        now: Instant,
    ) -> RemoteLooksStepResult {
        let allow_same_kit_preset = self.allow_same_kit_preset;
        let preset_dispatched = self.preset_dispatched;
        let step = self.pass(object_id, now, |want, awaiting, siren_on| {
            apply_detailed(
                m,
                car,
                model,
                want,
                awaiting,
                siren_on,
                allow_same_kit_preset,
                preset_dispatched,
            )
        });
        if let Some(ref line) = step.log_line {
            m.log(line);
        }
        step
    }

    /// One apply pass: hands `apply` the desired looks with the items and
    /// siren state carried from earlier passes, and records its outcome.
    fn pass(
        &mut self,
        object_id: u32,
        now: Instant,
        apply: impl FnOnce(&VehicleLooks, &[u32], bool) -> VehicleLooksApplyOutcome,
    ) -> RemoteLooksStepResult {
        let Some(want) = self.desired.as_ref() else {
            return RemoteLooksStepResult::default();
        };
        let outcome = apply(want, &self.awaiting, self.siren_on);
        self.record_outcome(object_id, outcome, now)
    }
}

/// Brings a handed-over copy to the stored looks before anything is sent.
fn reconcile(
    m: &Mod,
    tracker: &mut LocalVehicleLooksTracker,
    object_id: u32,
    car: Guid,
    model: u64,
    now: Instant,
) {
    if !tracker.reconcile.is_due(model, now) || !take_frame_budget(false) {
        return;
    }
    let preset_dispatched = tracker.reconcile.preset_dispatched;
    let held = reconcile_step(
        tracker,
        object_id,
        now,
        || read(m, car, model),
        |want, awaiting, siren_on| {
            apply_detailed(
                m,
                car,
                model,
                want,
                awaiting,
                siren_on,
                false,
                preset_dispatched,
            )
        },
        |line| m.log(line),
    );
    if let Some(version) = held {
        m.log(&format!(
            "vehicle_looks: object {object_id} handed over before its copy took the stored looks (v{version}); keeping them, sending nothing while we own it",
        ));
    }
}

/// One reconcile pass on a handed-over copy. Returns the stored version when
/// the handover ends without the copy holding it (kept, nothing sent).
fn reconcile_step(
    tracker: &mut LocalVehicleLooksTracker,
    object_id: u32,
    now: Instant,
    mut read: impl FnMut() -> Option<VehicleLooks>,
    apply: impl FnOnce(&VehicleLooks, &[u32], bool) -> VehicleLooksApplyOutcome,
    mut log: impl FnMut(&str),
) -> Option<u32> {
    let Some(stored) = tracker.reconcile.desired().cloned() else {
        tracker.finish_handover(object_id, None, now);
        return None;
    };
    // Reading is safe on any car: a copy that already holds the stored looks
    // is adopted as it is, even while someone drives it. Not while an earlier
    // pass still owes work on it: items it sent may have turned the siren off,
    // and that is put right before the handover ends.
    if !tracker.reconcile.owes_work()
        && let Some(reading) = read()
        && holds_exactly(&stored, &reading)
    {
        tracker.finish_handover(object_id, Some(&reading), now);
        return None;
    }
    if let Some(line) = tracker.reconcile.pass(object_id, now, apply).log_line {
        log(&line);
    }
    if !tracker.reconcile.is_done() {
        return None;
    }
    // A version the copy would not take is nobody's paint to keep: what the car
    // became is sent instead.
    let version = names_version(&stored);
    let reading = (version || tracker.reconcile.exact())
        .then(&mut read)
        .flatten()
        .filter(|r| version || holds_exactly(&stored, r));
    tracker.finish_handover(object_id, reading.as_ref(), now);
    reading.is_none().then_some(stored.version)
}

/// Polls an owned vehicle's looks and sends revisions over `client`: debounced
/// change detection, a handover guard, paced sends retried until the server's
/// stored version echoes them, and coalesced newcomer resends.
#[allow(clippy::too_many_arguments)]
pub(crate) fn drive_local(
    m: &Mod,
    client: &Client,
    tracker: &mut LocalVehicleLooksTracker,
    object_id: u32,
    car: Guid,
    model: u64,
    baseline: Option<&VehicleLooks>,
    active_driver: bool,
) {
    let now = Instant::now();
    tracker.follow_model(model);
    tracker.sync_baseline(object_id, model, baseline);
    if tracker.reconciling() {
        reconcile(m, tracker, object_id, car, model, now);
        return;
    }
    tracker.set_poll_interval(if active_driver {
        VEHICLE_LOOKS_POLL_INTERVAL
    } else {
        VEHICLE_LOOKS_IDLE_POLL_INTERVAL
    });

    if active_driver {
        let (epoch, at) = current_newcomer();
        if epoch != tracker.newcomer_seen {
            tracker.newcomer_seen = epoch;
            if let Some(joined_at) = at {
                tracker.on_newcomer_joined(joined_at);
            }
        }
        if let Some(resend) = tracker.take_newcomer_resend(now, paced) {
            client.vehicle_looks(object_id, resend);
        }
    }

    if tracker.poll_due(Some(object_id), now) {
        tracker.mark_polled(Some(object_id), now);
        if let Some(reading) = read(m, car, model) {
            let _ = tracker.observe(object_id, model, &reading, now);
        }
    }
    if let Some(wire) = tracker.take_send(now, paced) {
        client.vehicle_looks(object_id, wire);
    }
}

/// Drives remote looks application on a live vehicle copy (manual, street, parked,
/// or traffic) with readiness retries, stopped-and-empty deferral, readback
/// convergence, and per-frame apply throttling.
#[allow(clippy::too_many_arguments)]
pub(crate) fn drive_remote(
    m: &Mod,
    state: &mut RemoteVehicleLooksState,
    object_id: u32,
    owner_id: u32,
    car: Guid,
    model: u64,
    looks: &VehicleLooks,
    priority: bool,
    is_law: bool,
) -> RemoteLooksStepResult {
    state.allow_same_kit_preset = is_law;
    state.fast_retry = is_law;
    state.sync_entity(car);
    state.accept(owner_id, looks);
    state.step(m, object_id, car, model, priority, Instant::now())
}

#[cfg(test)]
mod tests {
    use super::*;
    use larp_net::{VEHICLE_LOOKS_SLOT_LIVERY, VEHICLE_LOOKS_SLOT_STICKER};

    const LIGHTBAR_SLOT: u32 = 0x8cb8_1681;

    fn make_looks(kit: u32, preset: u32, parts: Vec<(u32, u32)>) -> VehicleLooks {
        VehicleLooks {
            version: 0,
            model: 0x1234,
            kit,
            preset,
            parts,
            parts_complete: true,
            extras_mask: None,
            dirt_level: None,
            spawn_preset: None,
        }
        .canonicalized()
    }

    fn versioned(version: u32, looks: &VehicleLooks) -> VehicleLooks {
        VehicleLooks {
            version,
            ..looks.clone()
        }
    }

    /// A small stand-in catalog: item -> slot, and which items are paints.
    fn catalog(item: u32) -> Option<u32> {
        match item {
            0xA0..=0xAF => Some(VEHICLE_LOOKS_SLOT_PAINT_PRIMARY),
            0xB0..=0xBF => Some(VEHICLE_LOOKS_SLOT_LIVERY),
            0xC0..=0xCF => Some(LIGHTBAR_SLOT),
            0xE0..=0xEF => Some(VEHICLE_LOOKS_SLOT_PAINT_PRIMARY), // in a paint slot, not a paint
            _ => None,
        }
    }

    fn paint(item: u32) -> bool {
        (0xA0..=0xAF).contains(&item)
    }

    #[test]
    fn plan_fit_adds_missing_and_lists_unwanted_extras() {
        let want = make_looks(
            0x100,
            0x200,
            vec![
                (VEHICLE_LOOKS_SLOT_PAINT_PRIMARY, 0xA1),
                (VEHICLE_LOOKS_SLOT_LIVERY, 0xB1),
                (LIGHTBAR_SLOT, 0xC1),
            ],
        );
        let have = make_looks(
            0x100,
            0x199,
            vec![
                (VEHICLE_LOOKS_SLOT_PAINT_PRIMARY, 0xA0), // overwritten by 0xA1 -> not removed
                (0x9999, 0xD9),                           // extra slot -> removed
            ],
        );
        let plan = plan_vehicle_looks_fit(&want, &have, false);
        assert_eq!(plan.add, vec![0xA1, 0xB1, 0xC1]);
        assert_eq!(plan.remove, vec![0xD9]);
        assert!(!plan.is_done());

        // `keep_extra = true` or `parts_complete = false` suppresses removals.
        assert!(plan_vehicle_looks_fit(&want, &have, true).remove.is_empty());
        let mut partial_want = want.clone();
        partial_want.parts_complete = false;
        assert!(
            plan_vehicle_looks_fit(&partial_want, &have, false)
                .remove
                .is_empty()
        );

        // Identical looks converge cleanly; the preset alone is no work.
        assert!(plan_vehicle_looks_fit(&want, &want, false).is_done());
        let other_preset = VehicleLooks {
            preset: 0x999,
            ..want.clone()
        };
        assert!(plan_vehicle_looks_fit(&other_preset, &want, false).is_done());
    }

    #[test]
    fn vetting_drops_hostile_unknown_and_wrong_slot_hashes_and_the_preset() {
        let mut want = make_looks(
            0x100,
            0xDEAD_BEEF,
            vec![
                (VEHICLE_LOOKS_SLOT_PAINT_PRIMARY, 0xA1), // a paint in its slot: kept
                (VEHICLE_LOOKS_SLOT_LIVERY, 0xB1),        // a livery in its slot: kept
                (LIGHTBAR_SLOT, 0xC1),                    // a lightbar in its slot: kept
                (VEHICLE_LOOKS_SLOT_STICKER, 0xB2),       // a livery labelled as a sticker
                (VEHICLE_LOOKS_SLOT_PAINT_SECONDARY, 0xE1), // not a paint, wrong slot
                (0x7777_7777, 0x1234_5678),               // unknown to the catalog
                (0, 0xC2),                                // no slot
                (LIGHTBAR_SLOT, u32::MAX),                // the unreadable marker
            ],
        );
        want.version = 3;
        want.model = 0x1234;
        let vetted = vet_remote_looks(&want, catalog, paint).expect("within limits");
        assert_eq!(
            vetted.looks.parts,
            vec![
                (VEHICLE_LOOKS_SLOT_PAINT_PRIMARY, 0xA1),
                (VEHICLE_LOOKS_SLOT_LIVERY, 0xB1),
                (LIGHTBAR_SLOT, 0xC1),
            ]
        );
        assert_eq!(vetted.dropped, 5);
        assert_eq!(
            vetted.looks.preset, 0,
            "the preset is not a part: it goes on before them"
        );
        assert!(
            !vetted.looks.parts_complete,
            "dropped items make the set incomplete"
        );

        // An item in a paint slot must also be a catalog paint.
        let fake_paint = VehicleLooks {
            parts: vec![(VEHICLE_LOOKS_SLOT_PAINT_PRIMARY, 0xE1)],
            ..want.clone()
        };
        let vetted = vet_remote_looks(&fake_paint, catalog, paint).unwrap();
        assert!(vetted.looks.parts.is_empty());
        assert_eq!(vetted.dropped, 1);

        // Two items claimed for one slot: only the first is kept.
        let doubled = VehicleLooks {
            parts: vec![(LIGHTBAR_SLOT, 0xC1), (LIGHTBAR_SLOT, 0xC2)],
            ..want.clone()
        };
        let vetted = vet_remote_looks(&doubled, catalog, paint).unwrap();
        assert_eq!(vetted.looks.parts, vec![(LIGHTBAR_SLOT, 0xC1)]);

        // Without a catalog, nothing is written.
        let vetted = vet_remote_looks(&want, |_| None, |_| true).unwrap();
        assert!(vetted.looks.parts.is_empty());
        assert_eq!(vetted.dropped, want.parts.len());

        // The client re-checks the wire limits instead of trusting the server.
        let flood = VehicleLooks {
            parts: (0..=MAX_VEHICLE_LOOKS_PARTS as u32)
                .map(|i| (LIGHTBAR_SLOT, 0xC0 + i))
                .collect(),
            ..want.clone()
        };
        assert!(vet_remote_looks(&flood, catalog, paint).is_none());
        assert!(
            vet_remote_looks(
                &VehicleLooks {
                    version: 0,
                    ..want.clone()
                },
                catalog,
                paint
            )
            .is_none()
        );
        assert!(vet_remote_looks(&VehicleLooks { model: 0, ..want }, catalog, paint).is_none());
        let mut state = RemoteVehicleLooksState::default();
        assert!(!state.accept(2, &flood));
    }

    #[test]
    fn only_stopped_empty_copies_with_the_senders_kit_are_written() {
        assert_eq!(copy_writable(Some(0.0), Some(true)), Ok(()));
        assert_eq!(copy_writable(Some(0.1), Some(true)), Ok(()));
        assert_eq!(copy_writable(Some(0.2), Some(true)), Err("moving"));
        assert_eq!(copy_writable(Some(25.0), Some(false)), Err("moving"));
        assert_eq!(copy_writable(Some(f32::NAN), Some(true)), Err("moving"));
        assert_eq!(copy_writable(Some(-1.0), Some(true)), Err("moving"));
        assert_eq!(copy_writable(Some(0.0), Some(false)), Err("occupied"));
        assert_eq!(copy_writable(None, Some(true)), Err("unreadable"));
        assert_eq!(copy_writable(Some(0.0), None), Err("unreadable"));
        assert_eq!(copy_writable(None, None), Err("unreadable"));

        assert!(kit_matches(0x100, 0x100));
        assert!(!kit_matches(0x100, 0x200));
        assert!(!kit_matches(0, 0));
        assert!(!kit_matches(u32::MAX, u32::MAX));
    }

    #[test]
    fn exactness_needs_every_part_no_extras_and_the_same_kit() {
        let want = make_looks(
            0x100,
            0x200,
            vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB1), (LIGHTBAR_SLOT, 0xC1)],
        );
        assert!(holds_exactly(&want, &want));
        // With a kit and parts named, the preset is not compared.
        assert!(holds_exactly(
            &want,
            &VehicleLooks {
                preset: 0x300,
                ..want.clone()
            }
        ));
        let missing = make_looks(0x100, 0x200, vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB1)]);
        assert!(!holds_exactly(&want, &missing));
        let extra = make_looks(
            0x100,
            0x200,
            vec![
                (VEHICLE_LOOKS_SLOT_LIVERY, 0xB1),
                (LIGHTBAR_SLOT, 0xC1),
                (0x9999, 0xD9),
            ],
        );
        assert!(!holds_exactly(&want, &extra));
        assert!(!holds_exactly(
            &want,
            &VehicleLooks {
                kit: 0x101,
                ..want.clone()
            }
        ));
        let truncated = VehicleLooks {
            parts_complete: false,
            ..want.clone()
        };
        assert!(!holds_exactly(&truncated, &want));
        assert!(!holds_exactly(&want, &truncated));
    }

    #[test]
    fn readback_is_the_only_confirmation_of_the_void_add_native() {
        let fitted = make_looks(0x100, 0, vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB1)]);
        assert_eq!(split_confirmed(&[], &fitted), (0, vec![]));
        assert_eq!(split_confirmed(&[0xB1], &fitted), (1, vec![]));
        assert_eq!(
            split_confirmed(&[0xB1, 0xC1, 0xC1], &fitted),
            (1, vec![0xC1])
        );
    }

    #[test]
    fn a_car_that_reads_as_nothing_waits_its_turn() {
        let mut tracker = LocalVehicleLooksTracker::default();
        tracker.set_poll_interval(VEHICLE_LOOKS_IDLE_POLL_INTERVAL);
        let t0 = Instant::now();
        // A stock car: read, nothing to observe or send.
        assert!(tracker.poll_due(Some(7), t0));
        tracker.mark_polled(Some(7), t0);
        assert!(!tracker.poll_due(Some(7), t0 + Duration::from_millis(16)), "not every frame");
        assert!(!tracker.poll_due(Some(7), t0 + VEHICLE_LOOKS_IDLE_POLL_INTERVAL - Duration::from_millis(1)));
        assert!(tracker.poll_due(Some(7), t0 + VEHICLE_LOOKS_IDLE_POLL_INTERVAL));
        // Another car is read at once.
        assert!(tracker.poll_due(Some(8), t0 + Duration::from_millis(16)));
        // Leaving the car forgets it: read at once when it is ours again.
        tracker.on_leave_driver_seat();
        assert!(tracker.poll_due(Some(7), t0 + Duration::from_millis(32)));
    }

    #[test]
    fn local_tracker_debounces_mid_drive_changes_resends_to_newcomers_and_keeps_monotonic_versions()
    {
        let t0 = Instant::now();
        let mut tracker = LocalVehicleLooksTracker::default();
        let id = 42;
        let model = 0x3d45_e1e6_9ec0_9232;
        let pace_ok = |_| true;

        let stock = make_looks(0x10, 0x20, vec![(VEHICLE_LOOKS_SLOT_PAINT_PRIMARY, 0x1001)]);
        let repainted_a = make_looks(0x10, 0x20, vec![(VEHICLE_LOOKS_SLOT_PAINT_PRIMARY, 0x1002)]);
        let repainted_b = make_looks(
            0x10,
            0x20,
            vec![
                (VEHICLE_LOOKS_SLOT_PAINT_PRIMARY, 0x1002),
                (VEHICLE_LOOKS_SLOT_PAINT_SECONDARY, 0x2002),
            ],
        );

        // 1. First non-empty reading of a car with no stored looks emits v1 at once.
        assert!(tracker.poll_due(Some(id), t0));
        let v1 = tracker
            .observe(id, model, &stock, t0)
            .expect("first look emits");
        assert_eq!(v1.version, 1);
        assert_eq!(tracker.take_send(t0, pace_ok), Some(v1.clone()));
        // No re-read while the server has not echoed it.
        assert!(!tracker.poll_due(Some(id), t0 + Duration::from_secs(10)));
        tracker.sync_baseline(id, model, Some(&v1));
        assert!(!tracker.reconciling(), "our own echo is not a handover");
        assert!(tracker.poll_due(Some(id), t0 + VEHICLE_LOOKS_POLL_INTERVAL));

        // 2. Unchanged reading emits nothing.
        assert!(
            tracker
                .observe(id, model, &stock, t0 + Duration::from_millis(500))
                .is_none()
        );

        // 3. Rapid mid-drive change starts debounce, flickering resets debounce timer.
        let t1 = t0 + Duration::from_millis(1000);
        assert!(tracker.observe(id, model, &repainted_a, t1).is_none());
        let t2 = t1 + Duration::from_millis(200);
        assert!(tracker.observe(id, model, &repainted_b, t2).is_none());
        assert!(
            tracker
                .observe(id, model, &repainted_b, t2 + Duration::from_millis(300))
                .is_none()
        );
        let v2 = tracker
            .observe(id, model, &repainted_b, t2 + VEHICLE_LOOKS_DEBOUNCE)
            .expect("debounced change emits");
        assert_eq!(v2.version, 2);
        assert_eq!(v2.parts, repainted_b.parts);
        assert_eq!(tracker.last_sent(), Some(&v2));
        assert_eq!(
            tracker.take_send(t2 + VEHICLE_LOOKS_DEBOUNCE, pace_ok),
            Some(v2.clone())
        );
        tracker.sync_baseline(id, model, Some(&v2));

        // 4. Newcomer join schedules coalesced resend with SAME version (v2).
        let join_at = t0 + Duration::from_secs(3);
        tracker.on_newcomer_joined(join_at);
        assert!(
            tracker
                .take_newcomer_resend(join_at + Duration::from_millis(100), pace_ok)
                .is_none()
        );
        // Out of send budget: it waits instead of being lost.
        assert!(
            tracker
                .take_newcomer_resend(join_at + VEHICLE_LOOKS_NEWCOMER_RESEND_COALESCE, |_| false)
                .is_none()
        );
        let resend = tracker
            .take_newcomer_resend(join_at + VEHICLE_LOOKS_NEWCOMER_RESEND_COALESCE, pace_ok)
            .expect("coalesced newcomer resend fires");
        assert_eq!(resend, v2);
        assert!(
            tracker
                .take_newcomer_resend(join_at + Duration::from_secs(1), pace_ok)
                .is_none()
        );

        // 5. Losing and regaining the car preserves monotonic versions (v3).
        tracker.on_leave_driver_seat();
        let v3 = tracker
            .observe(id, model, &repainted_b, t0 + Duration::from_secs(5))
            .expect("re-entry emits v3");
        assert_eq!(v3.version, 3);
    }

    #[test]
    fn unconfirmed_sends_retry_with_backoff_until_the_server_echoes_them() {
        let t0 = Instant::now();
        let id = 7;
        let model = 0x55;
        let mut tracker = LocalVehicleLooksTracker::default();
        let looks = make_looks(0x10, 0, vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB1)]);
        let v1 = tracker.observe(id, model, &looks, t0).expect("emits");

        // Out of budget: nothing is sent and nothing is lost.
        assert_eq!(tracker.take_send(t0, |_| false), None);
        assert_eq!(tracker.take_send(t0, |_| true), Some(v1.clone()));
        // The server dropped it: resent after 1 s, 2 s, 4 s, 8 s, 16 s, 16 s.
        let mut at = t0;
        for wait in [1, 2, 4, 8, 16, 16] {
            let wait = Duration::from_secs(wait);
            assert_eq!(
                tracker.take_send(at + wait - Duration::from_millis(1), |_| true),
                None
            );
            assert_eq!(tracker.take_send(at + wait, |_| true), Some(v1.clone()));
            at += wait;
        }
        // A stale echo (older version) does not confirm it.
        tracker.sync_baseline(
            id,
            model,
            Some(&VehicleLooks {
                version: 0,
                ..v1.clone()
            }),
        );
        assert!(
            tracker
                .take_send(at + Duration::from_secs(16), |_| true)
                .is_some()
        );
        // The echo does: no more sends, and reading resumes.
        tracker.sync_baseline(id, model, Some(&v1));
        assert_eq!(
            tracker.take_send(at + Duration::from_secs(60), |_| true),
            None
        );
        assert!(tracker.poll_due(Some(id), at + Duration::from_secs(60)));
        assert!(!tracker.reconciling());
    }

    #[test]
    fn handover_before_the_copy_took_the_stored_looks_never_overwrites_them() {
        let t0 = Instant::now();
        let id = 9;
        let model = 0xC09;
        // A's cruiser: preset + livery + lightbar, stored as v5.
        let cruiser = make_looks(
            0x77,
            0x88,
            vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB1), (LIGHTBAR_SLOT, 0xC1)],
        );
        let stored = VehicleLooks {
            version: 5,
            model,
            ..cruiser.clone()
        };
        // B's copy fitted the livery but not the lightbar.
        let partial = VehicleLooks {
            model,
            ..make_looks(0x77, 0x88, vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB1)])
        };

        let mut b = LocalVehicleLooksTracker::default();
        b.sync_baseline(id, model, Some(&stored));
        assert!(b.reconciling());
        assert!(!b.poll_due(Some(id), t0));
        // B's differing reading right after the handover sends nothing.
        for s in 0..10 {
            let at = t0 + Duration::from_secs(s);
            assert!(b.observe(id, model, &partial, at).is_none());
            assert_eq!(b.take_send(at, |_| true), None);
            assert_eq!(b.take_newcomer_resend(at, |_| true), None);
        }
        // The copy never converged: the stored looks are kept for good.
        b.finish_handover(id, None, t0 + Duration::from_secs(11));
        assert!(b.held());
        b.sync_baseline(id, model, Some(&stored));
        assert!(
            b.held(),
            "the same stored version does not restart anything"
        );
        for s in 12..20 {
            let at = t0 + Duration::from_secs(s);
            assert!(!b.poll_due(Some(id), at));
            assert!(b.observe(id, model, &partial, at).is_none());
            assert_eq!(b.take_send(at, |_| true), None);
        }

        // Once the car leaves and comes back, a confirmed full apply ends it.
        b.on_leave_driver_seat();
        b.sync_baseline(id, model, Some(&stored));
        assert!(b.reconciling());
        let full = VehicleLooks {
            model,
            ..cruiser.clone()
        };
        b.finish_handover(id, Some(&full), t0 + Duration::from_secs(30));
        assert!(!b.reconciling() && !b.held());
        // The reading taken after the apply is the reference: no send for it.
        let after = t0 + Duration::from_secs(40);
        assert!(b.observe(id, model, &full, after).is_none());
        assert_eq!(b.take_send(after, |_| true), None);
        // A real change afterwards is a revision above the stored version.
        let repainted = VehicleLooks {
            model,
            ..make_looks(
                0x77,
                0x88,
                vec![
                    (VEHICLE_LOOKS_SLOT_PAINT_PRIMARY, 0xA2),
                    (VEHICLE_LOOKS_SLOT_LIVERY, 0xB1),
                    (LIGHTBAR_SLOT, 0xC1),
                ],
            )
        };
        assert!(b.observe(id, model, &repainted, after).is_none());
        let v6 = b
            .observe(id, model, &repainted, after + VEHICLE_LOOKS_DEBOUNCE)
            .expect("a real change is sent");
        assert_eq!(v6.version, 6);
        assert!(
            v6.parts.contains(&(LIGHTBAR_SLOT, 0xC1)),
            "the lightbar survives"
        );

        // Stored looks of another model (an NPC that changed cars) are no handover.
        let mut npc = LocalVehicleLooksTracker::default();
        npc.sync_baseline(id, model + 1, Some(&stored));
        assert!(!npc.reconciling());
        let own = npc
            .observe(id, model + 1, &partial, t0)
            .expect("its own car");
        assert_eq!(own.version, 6);
    }

    #[test]
    fn looks_a_script_sets_win_over_the_owners_own_readings_and_unsent_edits() {
        let t0 = Instant::now();
        let id = 9;
        let model = 0xC09;
        let mut owner = LocalVehicleLooksTracker::default();
        let first = VehicleLooks {
            model,
            ..make_looks(0x77, 0x88, vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB1)])
        };
        let v1 = owner
            .observe(id, model, &first, t0)
            .expect("the first reading is sent");
        // The server's echo of our own send is no one else's set.
        owner.sync_baseline(id, model, Some(&v1));
        assert!(!owner.reconciling() && !owner.held());
        let edited = VehicleLooks {
            model,
            ..make_looks(0x77, 0x88, vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB2)])
        };
        let later = t0 + Duration::from_secs(5);
        assert!(
            owner.observe(id, model, &edited, later).is_none(),
            "an edit waits out its debounce"
        );

        // A script sets other looks, the next version.
        let set = VehicleLooks {
            version: 2,
            model,
            ..make_looks(0x55, 0, vec![(VEHICLE_LOOKS_SLOT_PAINT_PRIMARY, 0xA1)])
        };
        owner.sync_baseline(id, model, Some(&set));
        assert!(owner.reconciling());
        // Nothing of ours is sent while the copy is brought to it, not even the edit that waited.
        let at = later + VEHICLE_LOOKS_DEBOUNCE;
        assert!(owner.observe(id, model, &edited, at).is_none());
        assert_eq!(owner.take_send(at, |_| true), None);
        assert_eq!(owner.take_newcomer_resend(at, |_| true), None);
        assert!(!owner.poll_due(Some(id), at));

        // Once the copy holds them, they are the reference: no send for them.
        let held = VehicleLooks {
            model,
            ..set.clone()
        };
        owner.finish_handover(id, Some(&held), at);
        assert!(!owner.reconciling() && !owner.held());
        let after = at + Duration::from_secs(3);
        assert!(owner.observe(id, model, &held, after).is_none());
        assert_eq!(owner.take_send(after, |_| true), None);
        // The owner's next real change is a revision above the script's.
        assert!(owner.observe(id, model, &edited, after).is_none());
        let v3 = owner
            .observe(id, model, &edited, after + VEHICLE_LOOKS_DEBOUNCE)
            .expect("a change after it is sent");
        assert_eq!(v3.version, 3);
    }

    #[test]
    fn a_revision_waiting_for_the_server_gives_way_to_a_set_of_the_same_or_a_newer_version() {
        let t0 = Instant::now();
        let id = 9;
        let model = 0xC09;
        let ours = VehicleLooks {
            model,
            ..make_looks(0x77, 0x88, vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB1)])
        };
        let set_at = |version, item| VehicleLooks {
            version,
            model,
            ..make_looks(0x55, 0, vec![(VEHICLE_LOOKS_SLOT_PAINT_PRIMARY, item)])
        };

        // The server held a script's v1 when ours (also v1) was sent: it keeps its own.
        let mut owner = LocalVehicleLooksTracker::default();
        let wire = owner.observe(id, model, &ours, t0).unwrap();
        assert_eq!(wire.version, 1);
        owner.sync_baseline(id, model, Some(&set_at(1, 0xA1)));
        assert!(owner.reconciling());
        assert_eq!(
            owner.take_send(t0 + Duration::from_secs(9), |_| true),
            None,
            "the unsent revision is dropped"
        );

        // An older stored version, while a newer revision of ours waits, is only the server being behind.
        let mut owner = LocalVehicleLooksTracker::new(VEHICLE_LOOKS_POLL_INTERVAL, Duration::ZERO);
        let v1 = owner.observe(id, model, &ours, t0).unwrap();
        owner.sync_baseline(id, model, Some(&v1));
        let changed = VehicleLooks {
            model,
            ..make_looks(0x77, 0x88, vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB2)])
        };
        let v2 = owner
            .observe(id, model, &changed, t0)
            .expect("sent at once without a debounce");
        assert_eq!(v2.version, 2);
        owner.sync_baseline(id, model, Some(&set_at(1, 0xA1)));
        assert!(!owner.reconciling());
        // A set that took the same version as the one waiting is the one the server kept.
        owner.sync_baseline(id, model, Some(&set_at(2, 0xA1)));
        assert!(owner.reconciling());
    }

    #[test]
    fn the_servers_echo_of_our_own_look_on_a_spawned_version_is_not_an_override() {
        let t0 = Instant::now();
        let (id, model) = (9, 0xC09);
        let tuned = VehicleLooks { model, ..make_looks(0x900, 0x99, vec![(LIGHTBAR_SLOT, 0xC1)]) };
        let mut owner = LocalVehicleLooksTracker::new(VEHICLE_LOOKS_POLL_INTERVAL, Duration::ZERO);
        let sent = owner.observe(id, model, &tuned, t0).unwrap();
        assert_eq!(sent.spawn_preset, None);
        // The server stamps the spawn's preset on what it keeps and echoes that.
        owner.sync_baseline(id, model, Some(&VehicleLooks { spawn_preset: Some(0x99), ..sent.clone() }));
        assert!(!owner.reconciling(), "our own look came back: nothing to undo");
        // A real set from a script, as new as ours, still wins.
        owner.sync_baseline(id, model, Some(&VehicleLooks {
            spawn_preset: Some(0x99), model, ..versioned(1, &make_looks(0x900, 0x99, vec![(LIGHTBAR_SLOT, 0xC2)]))
        }));
        assert!(owner.reconciling());
    }

    #[test]
    fn a_newer_set_replaces_what_a_copy_is_brought_to_and_ends_a_give_up() {
        let t0 = Instant::now();
        let id = 9;
        let model = 0xC09;
        let set_at = |version, item| VehicleLooks {
            version,
            model,
            ..make_looks(0x55, 0, vec![(VEHICLE_LOOKS_SLOT_PAINT_PRIMARY, item)])
        };
        let mut owner = LocalVehicleLooksTracker::default();
        owner.sync_baseline(id, model, Some(&set_at(5, 0xA1)));
        assert!(owner.reconciling());
        // Another set arrives before the copy has taken the first.
        owner.sync_baseline(id, model, Some(&set_at(6, 0xA2)));
        assert_eq!(
            owner
                .reconcile
                .desired()
                .map(|l| (l.version, l.parts.clone())),
            Some((6, vec![(VEHICLE_LOOKS_SLOT_PAINT_PRIMARY, 0xA2)]))
        );
        // The same version again changes nothing.
        owner.sync_baseline(id, model, Some(&set_at(6, 0xA3)));
        assert_eq!(owner.reconcile.desired().map(|l| l.version), Some(6));
        assert_eq!(owner.reconcile.desired().map(|l| l.parts[0].1), Some(0xA2));

        // A copy that gave up on one set tries the next.
        owner.finish_handover(id, None, t0);
        assert!(owner.held());
        owner.sync_baseline(id, model, Some(&set_at(6, 0xA2)));
        assert!(owner.held());
        owner.sync_baseline(id, model, Some(&set_at(7, 0xA4)));
        assert!(owner.reconciling());
        assert_eq!(owner.reconcile.desired().map(|l| l.version), Some(7));

        // Looks of another model are no set for this car.
        let mut npc = LocalVehicleLooksTracker::default();
        let own = VehicleLooks {
            model: model + 1,
            ..make_looks(0x77, 0x88, vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB1)])
        };
        npc.observe(id, model + 1, &own, t0).unwrap();
        npc.sync_baseline(id, model + 1, Some(&set_at(9, 0xA1)));
        assert!(!npc.reconciling());
    }

    #[test]
    fn mass_handover_sends_stay_under_the_server_allowance() {
        // The server's allowance: burst 24, one more every 150 ms; over it, a send is dropped.
        struct Server {
            tokens: f32,
            at: Instant,
            dropped: usize,
            stored: HashMap<u32, u32>,
        }
        impl Server {
            fn receive(&mut self, now: Instant, id: u32, version: u32) {
                let gained = now.saturating_duration_since(self.at).as_secs_f32() / 0.150;
                self.tokens = (self.tokens + gained).min(24.0);
                self.at = now;
                if self.tokens >= 1.0 {
                    self.tokens -= 1.0;
                    self.stored.insert(id, version);
                } else {
                    self.dropped += 1;
                }
            }
        }

        let t0 = Instant::now();
        let mut server = Server {
            tokens: 24.0,
            at: t0,
            dropped: 0,
            stored: HashMap::new(),
        };
        let mut pacer = Pacer::new();
        let model = 0x99;
        let cars = 40;
        let mut trackers: Vec<LocalVehicleLooksTracker> = (0..cars)
            .map(|_| LocalVehicleLooksTracker::default())
            .collect();
        let looks = make_looks(0x10, 0, vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB1)]);
        // Every car is handed to us in one tick and has no stored looks yet.
        for (id, t) in trackers.iter_mut().enumerate() {
            assert!(t.observe(id as u32 + 1, model, &looks, t0).is_some());
        }
        let mut now = t0;
        for _ in 0..(30 * 60) {
            for (id, t) in trackers.iter_mut().enumerate() {
                let id = id as u32 + 1;
                let stored = server.stored.get(&id).map(|&version| VehicleLooks {
                    version,
                    model,
                    ..looks.clone()
                });
                t.sync_baseline(id, model, stored.as_ref());
                if let Some(wire) = t.take_send(now, |at| pacer.take(at)) {
                    server.receive(now, id, wire.version);
                }
            }
            now += Duration::from_millis(16);
        }
        assert_eq!(
            server.dropped, 0,
            "paced sends never hit the server's limit"
        );
        assert_eq!(
            server.stored.len(),
            cars,
            "every car's looks reached the server"
        );
    }

    #[test]
    fn remote_state_handles_readiness_deferral_convergence_and_respawn() {
        let t0 = Instant::now();
        let mut remote = RemoteVehicleLooksState::default();
        let cop_model = 0xC09_0001;
        let car1 = Guid { low: 1, high: 100 };
        let car2 = Guid { low: 1, high: 200 };
        let mut want = make_looks(0x77, 0x88, vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xAAAA_0002)]);
        want.version = 1;
        want.model = cop_model;

        remote.sync_entity(car1);
        assert!(remote.accept(2, &want));
        // Duplicate same version from same owner is ignored.
        assert!(!remote.accept(2, &want));
        assert!(remote.is_due(cop_model, t0));

        // 1. NotReady schedules a 250 ms retry without logging.
        assert!(!remote.is_settled());
        let nr = remote.record_outcome(
            9,
            VehicleLooksApplyOutcome::NotReady {
                model_loaded: false,
                has_draw_handler: false,
                has_mod_comp: false,
            },
            t0,
        );
        assert!(nr.log_line.is_none());
        assert!(!remote.is_done());
        assert!(!remote.is_settled());
        assert!(!remote.is_due(cop_model, t0 + Duration::from_millis(100)));
        assert!(remote.is_due(cop_model, t0 + VEHICLE_LOOKS_NOT_READY_RETRY));

        // 2. A moving or occupied copy waits a second per check, then slows down
        //    (see `deferred_past_three_minutes_still_applies_once_parked_and_empty`).
        let mut t = t0;
        for _ in 0..3 {
            let s = remote.record_outcome(9, VehicleLooksApplyOutcome::Deferred("moving"), t);
            assert!(s.log_line.is_none());
            assert!(!remote.is_due(cop_model, t + Duration::from_millis(999)));
            assert!(remote.is_due(cop_model, t + VEHICLE_LOOKS_DEFER_RETRY));
            t += VEHICLE_LOOKS_DEFER_RETRY;
        }
        // A new version re-arms it.
        assert!(remote.accept(2, &versioned(2, &want)));
        assert!(remote.is_due(cop_model, t));

        // 3. Items dispatched but not yet read back are carried to the next pass.
        let queued = VehicleLooksApplyReport {
            kit: 0x77,
            dispatched: 1,
            awaiting: vec![0xAAAA_0002],
            siren_on: true,
            remaining_missing: 1,
            ..VehicleLooksApplyReport::default()
        };
        let s = remote.record_outcome(9, VehicleLooksApplyOutcome::Applied(queued), t);
        assert!(s.log_line.is_none());
        assert!(remote.is_settled());
        assert_eq!(remote.awaiting, vec![0xAAAA_0002]);
        assert!(remote.siren_on);
        assert!(remote.is_due(cop_model, t + VEHICLE_LOOKS_RETRY_INTERVAL));

        // 4. The readback confirms it: done, logged once, siren re-asserted.
        let report = VehicleLooksApplyReport {
            kit: 0x77,
            confirmed: 1,
            siren_reasserted: true,
            converged: true,
            exact: true,
            ..VehicleLooksApplyReport::default()
        };
        let step = remote.record_outcome(
            9,
            VehicleLooksApplyOutcome::Applied(report),
            t + VEHICLE_LOOKS_RETRY_INTERVAL,
        );
        assert!(step.counted_applied);
        assert!(!step.counted_failed);
        assert_eq!(remote.applied_version(), Some(2));
        assert!(remote.is_done() && remote.exact());
        assert!(remote.awaiting.is_empty() && !remote.siren_on);
        let line = step.log_line.expect("logs applied summary");
        assert!(
            line.contains("applied")
                && line.contains("confirmed=1")
                && line.contains("siren_reasserted=1"),
            "{line}"
        );

        // 5. Respawning the copy (new Guid) re-arms apply for the retained desired looks.
        remote.sync_entity(car2);
        assert!(!remote.is_done());
        assert!(remote.is_due(cop_model, t + Duration::from_secs(10)));

        // 6. Exhausted partial retries log exactly once and stop retrying.
        let mut fail_state = RemoteVehicleLooksState::default();
        fail_state.accept(2, &want);
        let partial = VehicleLooksApplyReport {
            remaining_missing: 1,
            ..VehicleLooksApplyReport::default()
        };
        let mut t = t0;
        for idx in 0..VEHICLE_LOOKS_MAX_APPLY_TRIES {
            let s =
                fail_state.record_outcome(9, VehicleLooksApplyOutcome::Applied(partial.clone()), t);
            if idx + 1 < VEHICLE_LOOKS_MAX_APPLY_TRIES {
                assert!(!fail_state.is_done());
                assert!(s.log_line.is_none());
            } else {
                assert!(fail_state.is_done() && !fail_state.exact());
                assert!(s.counted_failed);
                assert!(s.log_line.is_some());
            }
            t += VEHICLE_LOOKS_RETRY_INTERVAL;
        }
        // No double-logging on subsequent terminal outcome.
        assert!(
            fail_state
                .record_outcome(9, VehicleLooksApplyOutcome::Skipped("non-road"), t)
                .log_line
                .is_none()
        );
    }

    #[test]
    fn former_author_regaining_a_recreated_stock_copy_applies_the_stored_looks() {
        let t0 = Instant::now();
        let id = 11;
        let model = 0xC0FE;
        let custom = VehicleLooks {
            model,
            ..make_looks(
                0x77,
                0,
                vec![
                    (VEHICLE_LOOKS_SLOT_PAINT_PRIMARY, 0xA2),
                    (VEHICLE_LOOKS_SLOT_LIVERY, 0xB1),
                ],
            )
        };
        let stock = VehicleLooks {
            model,
            ..make_looks(0x77, 0, vec![(VEHICLE_LOOKS_SLOT_PAINT_PRIMARY, 0xA0)])
        };

        // B owns the car and sends four revisions (v1..v4), each echoed by the server.
        let mut b = LocalVehicleLooksTracker::new(Duration::ZERO, Duration::ZERO);
        let mut stored = None;
        for (i, looks) in [&stock, &custom, &stock, &custom].into_iter().enumerate() {
            let at = t0 + Duration::from_secs(i as u64);
            b.sync_baseline(id, model, stored.as_ref());
            if let Some(wire) = b.observe(id, model, looks, at) {
                assert_eq!(b.take_send(at, |_| true), Some(wire.clone()));
                stored = Some(wire);
            }
        }
        let stored = stored.expect("B's sends were stored");
        assert_eq!(stored.version, 4);
        assert_eq!(stored.parts, custom.parts);
        b.sync_baseline(id, model, Some(&stored));
        assert!(!b.reconciling(), "our own echo is not a handover");

        // B walks away; A drives the car; B's copy is recreated stock.
        b.on_leave_driver_seat();
        // A disconnects and the car comes back to B with B's own stored version.
        b.sync_baseline(id, model, Some(&stored));
        assert!(
            b.reconciling(),
            "no reference reading for this ownership: reconcile, whoever sent it"
        );
        assert_eq!(
            b.reconcile.desired(),
            Some(&stored),
            "the stored looks are what gets applied"
        );
        for s in 10..20 {
            let at = t0 + Duration::from_secs(s);
            assert!(!b.poll_due(Some(id), at));
            assert!(
                b.observe(id, model, &stock, at).is_none(),
                "stock is never sent"
            );
            assert_eq!(b.take_send(at, |_| true), None);
            assert_eq!(b.take_newcomer_resend(at, |_| true), None);
            b.sync_baseline(id, model, Some(&stored));
        }
        // Once the copy reads back the stored looks, it is the reference: no send.
        b.finish_handover(id, Some(&custom), t0 + Duration::from_secs(20));
        assert!(!b.reconciling() && !b.held());
        let after = t0 + Duration::from_secs(21);
        assert!(b.observe(id, model, &custom, after).is_none());
        assert_eq!(b.take_send(after, |_| true), None);
        // A later change goes above the stored version.
        let v5 = b
            .observe(id, model, &stock, after)
            .expect("a real change is sent");
        assert_eq!(v5.version, 5);
    }

    #[test]
    fn deferred_past_three_minutes_still_applies_once_parked_and_empty() {
        let t0 = Instant::now();
        let model = 0xCA7;
        let mut want = make_looks(0x77, 0, vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB1)]);
        want.version = 1;
        want.model = model;
        let mut remote = RemoteVehicleLooksState::default();
        remote.sync_entity(Guid { low: 1, high: 300 });
        assert!(remote.accept(2, &want));

        // Driven for 10 minutes: a check a second for 3 minutes, logged once, then
        // a check every 10 seconds. It is never given up.
        let mut t = t0;
        let mut logs = 0;
        let mut checks = Vec::new();
        while t < t0 + Duration::from_secs(600) {
            if remote.is_due(model, t) {
                checks.push(t.duration_since(t0).as_secs());
                let s = remote.record_outcome(5, VehicleLooksApplyOutcome::Deferred("occupied"), t);
                assert!(!s.counted_failed && !s.counted_applied);
                if let Some(line) = s.log_line {
                    logs += 1;
                    assert!(
                        line.contains("waiting") && line.contains("every 10s"),
                        "{line}"
                    );
                }
                assert!(!remote.is_done());
            }
            t += Duration::from_millis(250);
        }
        assert_eq!(logs, 1, "logged once, not every check");
        // Checks at 0, 1, ..., 179 s, then 189, 199, ..., 599 s.
        let fast = u64::from(VEHICLE_LOOKS_MAX_DEFERS);
        let expected: Vec<u64> = (0..fast)
            .chain((fast + 9..600).step_by(VEHICLE_LOOKS_SLOW_DEFER_RETRY.as_secs() as usize))
            .collect();
        assert_eq!(checks, expected);

        // Parked and empty: the next slow check applies it.
        let last = t0 + Duration::from_secs(*checks.last().unwrap());
        let at = last + VEHICLE_LOOKS_SLOW_DEFER_RETRY;
        assert!(!remote.is_due(model, at - Duration::from_millis(1)));
        assert!(remote.is_due(model, at));
        let applied = VehicleLooksApplyReport {
            kit: 0x77,
            confirmed: 1,
            converged: true,
            exact: true,
            ..VehicleLooksApplyReport::default()
        };
        let s = remote.record_outcome(5, VehicleLooksApplyOutcome::Applied(applied), at);
        assert!(s.counted_applied);
        assert!(s.log_line.expect("logs the apply").contains("applied"));
        assert!(remote.is_done() && remote.exact());
        assert_eq!(remote.applied_version(), Some(1));
    }

    #[test]
    fn siren_reassert_only_turns_the_siren_on() {
        assert_eq!(SIREN_REASSERT, n::SET_VEHICLE_SIREN);
        assert_ne!(SIREN_REASSERT, n::_SET_EMERGENCY_VEHICLE_SIREN_STATE);
        assert_ne!(SIREN_REASSERT, n::SET_SIREN_WITH_NO_DRIVER);
    }

    /// A copy whose added items land only when the test says so (the add
    /// native queues its work), and whose siren goes off when one does.
    #[derive(Default)]
    struct FakeCopy {
        looks: VehicleLooks,
        queued: Vec<u32>,
        siren: bool,
        reasserts: usize,
        /// Re-asserts that fail before one goes through.
        reassert_failures: usize,
        /// The presets the game has for this model, with their kits.
        presets: Vec<(u32, u32)>,
    }

    impl FakeCopy {
        /// The queued work for `items` runs on the game's side.
        fn land(&mut self, items: &[u32]) {
            for &item in items {
                if !self.queued.contains(&item) {
                    continue;
                }
                self.queued.retain(|&i| i != item);
                let slot = catalog(item).expect("a catalog item");
                self.looks.parts.retain(|&(s, _)| s != slot);
                self.looks.parts.push((slot, item));
                self.siren = false;
            }
            self.looks = self.looks.canonicalized();
        }
    }

    impl CopyMods for FakeCopy {
        fn siren_on(&mut self) -> bool {
            self.siren
        }
        fn add(&mut self, item: u32) -> bool {
            self.queued.push(item);
            true
        }
        fn apply_preset(&mut self, preset: u32) -> bool {
            if let Some(&(preset, kit)) = self.presets.iter().find(|p| p.0 == preset) {
                self.looks = make_looks(kit, preset, vec![(VEHICLE_LOOKS_SLOT_PAINT_PRIMARY, 0xA1)]);
            }
            true
        }
        fn set_dirt(&mut self, _level: f32) -> bool {
            true
        }
        fn read(&mut self) -> Option<VehicleLooks> {
            Some(self.looks.clone())
        }
        fn reassert_siren(&mut self) -> bool {
            if self.reassert_failures > 0 {
                self.reassert_failures -= 1;
                return false;
            }
            self.reasserts += 1;
            self.siren = true;
            true
        }
    }

    fn plain_copy() -> FakeCopy {
        FakeCopy {
            looks: make_looks(0x100, 0x10, vec![(VEHICLE_LOOKS_SLOT_PAINT_PRIMARY, 0xA2)]),
            queued: Vec::new(),
            siren: false,
            reasserts: 0,
            reassert_failures: 0,
            presets: vec![(0x10, 0x100), (0x99, 0x900)],
        }
    }

    fn fit(copy: &mut FakeCopy, want: &VehicleLooks) -> VehicleLooksApplyOutcome {
        let have = copy.looks.clone();
        fit_copy(copy, want, have, &[], false, false, None, catalog, paint)
    }

    #[test]
    fn a_police_version_goes_on_by_name_and_with_its_own_kit() {
        // What the server stores for a car spawned in a version.
        let named = VehicleLooks { version: 1, model: 0x1234, preset: 0x99, ..Default::default() };
        assert!(names_version(&named));
        assert!(!names_version(&make_looks(0x100, 0x99, Vec::new())));
        let mut copy = plain_copy();
        let VehicleLooksApplyOutcome::Applied(r) = fit(&mut copy, &named) else { panic!() };
        assert!(r.converged && r.exact);
        assert!(holds_exactly(&named, &copy.looks));
        assert_eq!(copy.looks.kit, 0x900);

        // A player's own car read off the street, on a copy of another kit: no
        // preset from that, the copy is skipped as before.
        let full = versioned(2, &make_looks(0x900, 0x99, vec![(LIGHTBAR_SLOT, 0xC1)]));
        let mut copy = plain_copy();
        assert!(matches!(fit(&mut copy, &full), VehicleLooksApplyOutcome::Skipped(_)));
        assert_eq!((copy.looks.kit, copy.looks.preset, copy.queued.len()), (0x100, 0x10, 0));

        // The same kit: the preset is left alone, parts do it.
        let mut copy = plain_copy();
        fit(&mut copy, &versioned(1, &make_looks(0x100, 0x77, vec![(LIGHTBAR_SLOT, 0xC1)])));
        assert_eq!(copy.looks.preset, 0x10);
    }

    #[test]
    fn a_late_joiner_gets_the_spawn_version_from_the_owners_whole_car() {
        // The owner's whole car after its version went on, as the server keeps
        // it: a copy of another kit puts the version on first, then the parts.
        let full = VehicleLooks { spawn_preset: Some(0x99), ..versioned(2, &make_looks(0x900, 0x99, vec![(LIGHTBAR_SLOT, 0xC1)])) };
        let mut copy = plain_copy();
        assert!(matches!(fit(&mut copy, &full), VehicleLooksApplyOutcome::Applied(_)));
        assert_eq!((copy.looks.kit, copy.looks.preset), (0x900, 0x99));
        assert!(copy.queued.contains(&0xC1) || copy.looks.parts.contains(&(LIGHTBAR_SLOT, 0xC1)));

        // A copy already in that version: no preset again.
        let mut copy = plain_copy();
        copy.apply_preset(0x99);
        let before = copy.looks.clone();
        fit(&mut copy, &full);
        assert_eq!((copy.looks.kit, copy.looks.preset), (before.kit, before.preset));
    }

    #[test]
    fn a_version_put_off_then_replaced_by_the_whole_car_still_goes_on() {
        let t0 = Instant::now();
        let mut copy = plain_copy();
        let mut remote = RemoteVehicleLooksState::default();
        remote.accept(2, &VehicleLooks { version: 1, model: 0x1234, preset: 0x99, spawn_preset: Some(0x99), ..Default::default() });
        // Not fitted yet (the copy was occupied); the owner's whole car arrives.
        let full = VehicleLooks { model: 0x1234, spawn_preset: Some(0x99), ..versioned(2, &make_looks(0x900, 0x99, vec![(LIGHTBAR_SLOT, 0xC1)])) };
        remote.accept(2, &full);
        for i in 0..20 {
            let at = t0 + Duration::from_secs(i);
            if remote.is_due(0x1234, at) { fit_frame(&mut remote, &mut copy, at); }
        }
        assert_eq!((copy.looks.kit, copy.looks.preset), (0x900, 0x99));
    }

    #[test]
    fn a_made_up_version_is_given_up_on_and_changes_nothing() {
        let t0 = Instant::now();
        let mut copy = plain_copy();
        let mut remote = RemoteVehicleLooksState::default();
        remote.accept(2, &VehicleLooks { version: 1, model: 0x1234, preset: 0xBAD, ..Default::default() });
        for i in 0..20 {
            let at = t0 + Duration::from_secs(i);
            if remote.is_due(0x1234, at) { fit_frame(&mut remote, &mut copy, at); }
        }
        assert!(remote.is_done() && !remote.exact());
        assert_eq!(copy.looks, plain_copy().looks);
    }

    #[test]
    fn the_holder_sends_the_whole_car_after_its_version_is_on() {
        let t0 = Instant::now();
        let named = VehicleLooks { version: 1, model: 0x1234, preset: 0x99, ..Default::default() };
        let copy = std::cell::RefCell::new(plain_copy());
        let mut tracker = LocalVehicleLooksTracker::default();
        tracker.sync_baseline(5, 0x1234, Some(&named));
        assert!(tracker.reconciling());
        for i in 0..3 {
            reconcile_step(&mut tracker, 5, t0 + Duration::from_secs(i), || Some(copy.borrow().looks.clone()),
                |want, _, _| fit(&mut copy.borrow_mut(), want), |_| {});
        }
        assert!(!tracker.reconciling());
        let car = copy.borrow().looks.clone();
        let later = t0 + Duration::from_secs(10);
        assert!(tracker.observe(5, 0x1234, &car, later).is_none(), "debounced first");
        let sent = tracker.observe(5, 0x1234, &car, later + VEHICLE_LOOKS_DEBOUNCE).expect("the full looks");
        assert_eq!((sent.version, sent.kit, sent.parts.len()), (2, 0x900, 1));
    }

    /// One frame's apply pass on `copy`, through the production pass and fit.
    fn fit_frame(
        remote: &mut RemoteVehicleLooksState,
        copy: &mut FakeCopy,
        at: Instant,
    ) -> RemoteLooksStepResult {
        let allow_same_kit_preset = remote.allow_same_kit_preset;
        let preset_dispatched = remote.preset_dispatched;
        remote.pass(7, at, |want, awaiting, siren_on| {
            let have = copy.read().expect("readable");
            fit_copy(
                copy,
                want,
                have,
                awaiting,
                siren_on,
                allow_same_kit_preset,
                preset_dispatched,
                catalog,
                paint,
            )
        })
    }

    fn police_copy(model: u64) -> FakeCopy {
        FakeCopy {
            looks: VehicleLooks {
                model,
                ..make_looks(0x77, 0, vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB0)])
            },
            siren: true,
            ..FakeCopy::default()
        }
    }

    #[test]
    fn a_lightbar_confirmed_on_a_later_frame_still_turns_the_siren_back_on() {
        let t0 = Instant::now();
        let model = 0xC09;
        let want = VehicleLooks {
            version: 1,
            model,
            ..make_looks(
                0x77,
                0,
                vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB1), (LIGHTBAR_SLOT, 0xC1)],
            )
        };
        let mut copy = police_copy(model);
        let mut remote = RemoteVehicleLooksState::default();
        remote.sync_entity(Guid { low: 1, high: 400 });
        assert!(remote.accept(2, &want));

        // Frame 1: both items are sent with the siren on; neither has landed.
        let mut t = t0;
        let s = fit_frame(&mut remote, &mut copy, t);
        assert!(s.log_line.is_none());
        assert_eq!(copy.queued, vec![0xB1, 0xC1]);
        assert_eq!(remote.awaiting, vec![0xB1, 0xC1]);
        assert!(
            remote.siren_on,
            "the siren was on before the items were sent"
        );
        assert_eq!(copy.reasserts, 0);

        // The livery lands between frames and turns the siren off.
        copy.land(&[0xB1]);
        assert!(!copy.siren);
        t += VEHICLE_LOOKS_RETRY_INTERVAL;
        assert!(remote.is_due(model, t));
        // Frame 2: the siren now reads off, but the carried state turns it back
        // on. The lightbar is still awaited, so the state stays carried.
        let s = fit_frame(&mut remote, &mut copy, t);
        assert!(s.log_line.is_none());
        assert!(copy.siren && copy.reasserts == 1);
        assert_eq!(remote.awaiting, vec![0xC1]);
        assert!(remote.siren_on);

        // Frame 3: someone sits in the copy. Nothing is written, nothing is lost.
        t += VEHICLE_LOOKS_RETRY_INTERVAL;
        let s = remote.pass(7, t, |_, _, _| {
            VehicleLooksApplyOutcome::Deferred("occupied")
        });
        assert!(s.log_line.is_none());
        assert!(remote.siren_on && remote.awaiting == vec![0xC1]);

        // The lightbar, the last awaited item, lands on a later frame: siren off.
        copy.land(&[0xC1]);
        assert!(!copy.siren);
        // Frame 4: the readback at the start of the pass confirms it. The first
        // re-assert fails: not done, the state is still carried.
        copy.reassert_failures = 1;
        t += VEHICLE_LOOKS_DEFER_RETRY;
        assert!(remote.is_due(model, t));
        let s = fit_frame(&mut remote, &mut copy, t);
        assert!(s.log_line.is_none() && !s.counted_applied);
        assert!(!copy.siren, "the call did not go through");
        assert!(remote.awaiting.is_empty());
        assert!(remote.siren_on, "carried until the siren is back on");
        assert!(!remote.is_done());

        // Frame 5: the re-assert goes through. Done, logged once.
        t += VEHICLE_LOOKS_RETRY_INTERVAL;
        assert!(remote.is_due(model, t));
        let s = fit_frame(&mut remote, &mut copy, t);
        assert!(copy.siren && copy.reasserts == 2);
        assert!(!remote.siren_on && remote.is_done() && remote.exact());
        assert!(s.counted_applied);
        let line = s.log_line.expect("logs the apply");
        assert!(line.contains("siren_reasserted=1"), "{line}");
        assert!(copy.queued.is_empty());
    }

    #[test]
    fn a_new_version_keeps_the_siren_owed_for_items_still_queued_on_the_copy() {
        let t0 = Instant::now();
        let model = 0xC09;
        let v1 = VehicleLooks {
            version: 1,
            model,
            ..make_looks(0x77, 0, vec![(LIGHTBAR_SLOT, 0xC1)])
        };
        let mut copy = police_copy(model);
        let mut remote = RemoteVehicleLooksState::default();
        remote.sync_entity(Guid { low: 1, high: 500 });
        assert!(remote.accept(2, &v1));
        let _ = fit_frame(&mut remote, &mut copy, t0);
        assert_eq!(remote.awaiting, vec![0xC1]);

        // v2 arrives (a dirt change) before the lightbar lands on the copy.
        let v2 = VehicleLooks {
            version: 2,
            dirt_level: Some(40),
            ..v1.clone()
        };
        assert!(remote.accept(2, &v2));
        assert!(remote.siren_on && remote.awaiting == vec![0xC1]);
        copy.land(&[0xC1]);
        let t = t0 + Duration::from_millis(16);
        assert!(remote.is_due(model, t));
        let s = fit_frame(&mut remote, &mut copy, t);
        assert!(copy.siren, "v2's pass turns the siren back on");
        assert!(remote.is_done() && remote.applied_version() == Some(2));
        assert!(s.log_line.expect("logs").contains("siren_reasserted=1"));

        // A new copy entity starts clean: nothing it carries came from the old one.
        assert!(remote.accept(2, &VehicleLooks { version: 3, ..v1 }));
        let _ = fit_frame(&mut remote, &mut police_copy(model), t);
        assert!(remote.siren_on);
        remote.sync_entity(Guid { low: 2, high: 500 });
        assert!(!remote.siren_on && remote.awaiting.is_empty());
    }

    #[test]
    fn a_handover_with_a_lightbar_confirmed_later_turns_the_siren_back_on_first() {
        let t0 = Instant::now();
        let npc = 31;
        let model = 0xC09;
        let stored = VehicleLooks {
            version: 3,
            model,
            ..make_looks(
                0x77,
                0,
                vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB1), (LIGHTBAR_SLOT, 0xC1)],
            )
        };
        // Handed over a police copy (siren on) that differs: reconciling.
        let mut copy = police_copy(model);
        let mut t = LocalVehicleLooksTracker::default();
        t.follow_model(model);
        t.sync_baseline(npc, model, Some(&stored));
        assert!(t.reconciling());
        let step = |t: &mut LocalVehicleLooksTracker, copy: &mut FakeCopy, at| {
            let reading = copy.read();
            let preset_dispatched = t.reconcile.preset_dispatched;
            reconcile_step(
                t,
                npc,
                at,
                || reading.clone(),
                |want, awaiting, siren_on| {
                    let have = copy.read().expect("readable");
                    fit_copy(
                        copy,
                        want,
                        have,
                        awaiting,
                        siren_on,
                        false,
                        preset_dispatched,
                        catalog,
                        paint,
                    )
                },
                |_| {},
            )
        };

        // Pass 1 sends both items with the siren on; nothing has landed yet.
        let mut at = t0;
        assert_eq!(step(&mut t, &mut copy, at), None);
        assert_eq!(copy.queued, vec![0xB1, 0xC1]);
        assert!(t.reconciling());

        // Both land before the next pass, and landing turns the siren off. The
        // parts now match exactly, but the siren is still owed.
        copy.land(&[0xB1, 0xC1]);
        assert!(!copy.siren);
        at += VEHICLE_LOOKS_RETRY_INTERVAL;
        assert!(t.reconcile.is_due(model, at));
        assert_eq!(step(&mut t, &mut copy, at), None);
        assert!(copy.siren && copy.reasserts == 1, "the siren was dropped at handover");
        // The handover ends only now, adopting the copy as it reads.
        assert!(!t.reconciling() && !t.held());
        assert!(t.poll_due(Some(npc), at + Duration::from_secs(60)));
    }

    #[test]
    fn a_siren_owed_by_the_remote_fit_is_restored_after_the_car_becomes_ours() {
        let t0 = Instant::now();
        let npc = 41;
        let model = 0xC09;
        let stored = VehicleLooks {
            version: 5,
            model,
            ..make_looks(0x77, 0, vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB0), (LIGHTBAR_SLOT, 0xC1)])
        };
        // Someone else owns the car: our copy's remote fit sends the lightbar
        // with the siren on; it has not landed yet.
        let mut copy = police_copy(model);
        let mut receiver = RemoteVehicleLooksState::default();
        receiver.sync_entity(Guid { low: 1, high: 700 });
        assert!(receiver.accept(2, &stored));
        let _ = fit_frame(&mut receiver, &mut copy, t0);
        assert_eq!(copy.queued, vec![0xC1]);
        assert!(receiver.siren_on && receiver.awaiting == vec![0xC1]);

        // The car becomes ours: the owed work moves to the local tracker.
        let mut sender = LocalVehicleLooksTracker::default();
        sender.carry_owed(receiver.take_owed());
        assert!(!receiver.owes_work());
        sender.follow_model(model);
        sender.sync_baseline(npc, model, Some(&stored));
        assert!(sender.reconciling());

        // The lightbar lands just after the switch and mutes the siren. The
        // parts now match the stored looks, but the siren is still owed.
        copy.land(&[0xC1]);
        assert!(!copy.siren);
        let at = t0 + VEHICLE_LOOKS_RETRY_INTERVAL;
        let reading = copy.read();
        let preset_dispatched = sender.reconcile.preset_dispatched;
        let held = reconcile_step(
            &mut sender,
            npc,
            at,
            || reading.clone(),
            |want, awaiting, siren_on| {
                let have = copy.read().expect("readable");
                fit_copy(
                    &mut copy,
                    want,
                    have,
                    awaiting,
                    siren_on,
                    false,
                    preset_dispatched,
                    catalog,
                    paint,
                )
            },
            |_| {},
        );
        assert_eq!(held, None);
        assert!(copy.siren && copy.reasserts == 1, "the owed siren was lost at the role change");
        assert!(!sender.reconciling() && !sender.held());
    }

    #[test]
    fn a_handover_ends_when_the_npc_changes_to_another_model() {
        let t0 = Instant::now();
        let npc = 21;
        let sedan = 0x5ED;
        let van = 0x7A9;
        let stored = VehicleLooks {
            version: 4,
            model: sedan,
            ..make_looks(0x77, 0, vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB1)])
        };
        let van_looks = make_looks(0x88, 0, vec![(VEHICLE_LOOKS_SLOT_PAINT_PRIMARY, 0xA3)]);

        // Handed over while driving the sedan whose copy differs: reconciling.
        let mut t = LocalVehicleLooksTracker::default();
        t.follow_model(sedan);
        t.sync_baseline(npc, sedan, Some(&stored));
        assert!(t.reconciling());
        // The same car keeps it reconciling.
        t.follow_model(sedan);
        t.sync_baseline(npc, sedan, Some(&stored));
        assert!(t.reconciling());

        // The NPC takes a van: the sedan's handover ends and the van is sent.
        t.follow_model(van);
        t.sync_baseline(npc, van, Some(&stored));
        assert!(!t.reconciling() && !t.held());
        assert!(t.poll_due(Some(npc), t0));
        let v5 = t
            .observe(npc, van, &van_looks, t0)
            .expect("the van is sent");
        assert_eq!((v5.version, v5.model), (5, van));

        // A held handover (the copy never took the stored looks) ends the same way.
        let mut h = LocalVehicleLooksTracker::default();
        h.sync_baseline(npc, sedan, Some(&stored));
        h.finish_handover(npc, None, t0);
        assert!(h.held());
        h.follow_model(sedan);
        assert!(h.held());
        h.follow_model(van);
        h.sync_baseline(npc, van, Some(&stored));
        assert!(!h.held() && !h.reconciling());
        assert!(h.observe(npc, van, &van_looks, t0).is_some());
    }

    #[test]
    fn pacer_allows_a_burst_then_one_send_per_interval() {
        let t0 = Instant::now();
        let mut pacer = Pacer::new();
        for _ in 0..SEND_BURST as usize {
            assert!(pacer.take(t0));
        }
        assert!(!pacer.take(t0));
        assert!(!pacer.take(t0 + SEND_EVERY / 2));
        assert!(pacer.take(t0 + SEND_EVERY + Duration::from_millis(1)));
        assert!(!pacer.take(t0 + SEND_EVERY + Duration::from_millis(2)));
    }

    #[test]
    fn frame_budget_caps_background_and_total_applies_per_frame() {
        begin_frame();
        assert!(take_frame_budget(false));
        // Second background apply in the same frame is deferred, while a priority car still fits.
        assert!(!take_frame_budget(false));
        assert!(take_frame_budget(true));
        // Total per-frame cap reached.
        assert!(!take_frame_budget(true));
        begin_frame();
        assert!(take_frame_budget(true));
        assert!(take_frame_budget(true));
        assert!(!take_frame_budget(false));
    }

    #[test]
    fn known_bodyless_preset_is_never_dispatched_and_same_kit_swaps_are_law_only() {
        const MODEL: u64 = 0xC09_0001;
        const CIV_KIT: u32 = 0x100;
        const POL_KIT: u32 = 0x900;
        const CIV_PRESET: u32 = 0x10;
        const POL_PRESET_A: u32 = 0x91;
        const POL_PRESET_B: u32 = 0x92;
        const BODYLESS: u32 = 0x1F50_0350;

        assert_eq!(KNOWN_BODYLESS_PRESETS, [BODYLESS]);

        let have = |kit: u32, preset: u32| VehicleLooks {
            model: MODEL,
            ..make_looks(kit, preset, Vec::new())
        };

        // Street cross-kit looks without spawn_preset keep #472's rule for non-law
        // copies (None) while law copies (allow_same_kit_preset = true) still swap.
        let cross_kit_want = VehicleLooks {
            version: 1,
            model: MODEL,
            ..make_looks(POL_KIT, POL_PRESET_A, Vec::new())
        };
        assert_eq!(
            select_preset(&cross_kit_want, &have(CIV_KIT, CIV_PRESET), false),
            None
        );
        assert_eq!(
            select_preset(&cross_kit_want, &have(CIV_KIT, CIV_PRESET), true),
            Some(POL_PRESET_A)
        );
        // Script-spawned cross-kit looks (spawn_preset stamped by the server) work
        // regardless of allow_same_kit_preset.
        let spawned_cross_kit = VehicleLooks {
            spawn_preset: Some(POL_PRESET_A),
            ..cross_kit_want
        };
        assert_eq!(
            select_preset(&spawned_cross_kit, &have(CIV_KIT, CIV_PRESET), false),
            Some(POL_PRESET_A)
        );
        assert_eq!(
            select_preset(&spawned_cross_kit, &have(CIV_KIT, CIV_PRESET), true),
            Some(POL_PRESET_A)
        );

        // Same-kit preset swap: non-law leaves preset alone, law swaps preset.
        let same_kit_want = VehicleLooks {
            version: 1,
            model: MODEL,
            ..make_looks(POL_KIT, POL_PRESET_B, Vec::new())
        };
        assert_eq!(
            select_preset(&same_kit_want, &have(POL_KIT, POL_PRESET_A), false),
            None
        );
        assert_eq!(
            select_preset(&same_kit_want, &have(POL_KIT, POL_PRESET_A), true),
            Some(POL_PRESET_B)
        );
        // Already matching preset returns None even when allow_same_kit_preset is true.
        assert_eq!(
            select_preset(&same_kit_want, &have(POL_KIT, POL_PRESET_B), true),
            None
        );

        // Missing or sentinel preset returns None even across kits.
        for bad_preset in [0, u32::MAX] {
            let want_missing = VehicleLooks {
                version: 1,
                model: MODEL,
                ..make_looks(POL_KIT, bad_preset, Vec::new())
            };
            for allow_same_kit in [false, true] {
                assert_eq!(
                    select_preset(&want_missing, &have(CIV_KIT, CIV_PRESET), allow_same_kit),
                    None
                );
            }
        }

        // KNOWN_BODYLESS_PRESETS (0x1f500350) is never selected or dispatched for cross-kit,
        // same-kit, or names_version looks.
        struct RecordingCopy {
            looks: VehicleLooks,
            presets_applied: Vec<u32>,
        }
        impl CopyMods for RecordingCopy {
            fn siren_on(&mut self) -> bool {
                false
            }
            fn add(&mut self, _item: u32) -> bool {
                true
            }
            fn apply_preset(&mut self, preset: u32) -> bool {
                self.presets_applied.push(preset);
                true
            }
            fn set_dirt(&mut self, _level: f32) -> bool {
                true
            }
            fn read(&mut self) -> Option<VehicleLooks> {
                Some(self.looks.clone())
            }
            fn reassert_siren(&mut self) -> bool {
                true
            }
        }

        for &bodyless in &KNOWN_BODYLESS_PRESETS {
            let want_cross_kit = VehicleLooks {
                version: 1,
                model: MODEL,
                spawn_preset: Some(bodyless),
                ..make_looks(POL_KIT, bodyless, Vec::new())
            };
            let want_same_kit = VehicleLooks {
                version: 1,
                model: MODEL,
                ..make_looks(CIV_KIT, bodyless, Vec::new())
            };
            let want_named = VehicleLooks {
                version: 1,
                model: MODEL,
                preset: bodyless,
                ..Default::default()
            };
            assert!(names_version(&want_named));

            for want in [&want_cross_kit, &want_same_kit, &want_named] {
                for allow_same_kit in [false, true] {
                    assert_eq!(
                        select_preset(want, &have(CIV_KIT, CIV_PRESET), allow_same_kit),
                        None
                    );
                    let mut copy = RecordingCopy {
                        looks: have(CIV_KIT, CIV_PRESET),
                        presets_applied: Vec::new(),
                    };
                    let current = copy.looks.clone();
                    let _ = fit_copy(
                        &mut copy,
                        want,
                        current,
                        &[],
                        false,
                        allow_same_kit,
                        None,
                        catalog,
                        paint,
                    );
                    assert!(
                        copy.presets_applied.is_empty(),
                        "bodyless preset {bodyless:#x} must never be dispatched"
                    );
                }
            }
        }
    }

    struct AsyncPresetCopy {
        looks: VehicleLooks,
        presets_applied: Vec<u32>,
        added: Vec<u32>,
        pending_kit: Option<(u32, u32)>,
        immediate_kit: Option<(u32, u32)>,
        queue_parts: bool,
    }

    impl AsyncPresetCopy {
        fn new(looks: VehicleLooks, target_kit: u32) -> Self {
            Self {
                looks,
                presets_applied: Vec::new(),
                added: Vec::new(),
                pending_kit: None,
                immediate_kit: Some((target_kit, 0)),
                queue_parts: false,
            }
        }

        fn land_parts(&mut self) {
            for &item in &self.added {
                if let Some(slot) = catalog(item) {
                    self.looks.parts.retain(|&(s, _)| s != slot);
                    self.looks.parts.push((slot, item));
                }
            }
            self.looks = self.looks.canonicalized();
        }
    }

    impl CopyMods for AsyncPresetCopy {
        fn siren_on(&mut self) -> bool {
            false
        }
        fn add(&mut self, item: u32) -> bool {
            self.added.push(item);
            if !self.queue_parts
                && let Some(slot) = catalog(item)
            {
                self.looks.parts.retain(|&(s, _)| s != slot);
                self.looks.parts.push((slot, item));
                self.looks = self.looks.canonicalized();
            }
            true
        }
        fn set_dirt(&mut self, _level: f32) -> bool {
            true
        }
        fn read(&mut self) -> Option<VehicleLooks> {
            Some(self.looks.clone())
        }
        fn reassert_siren(&mut self) -> bool {
            true
        }
        fn apply_preset(&mut self, preset: u32) -> bool {
            self.presets_applied.push(preset);
            if let Some((kit, override_preset)) = self.immediate_kit {
                let p = if override_preset != 0 {
                    override_preset
                } else {
                    preset
                };
                self.pending_kit = Some((kit, p));
            }
            true
        }
    }

    #[test]
    fn law_preset_swaps_dispatch_once_across_async_polls_then_fit_parts_and_settle() {
        const MODEL: u64 = 0xC09_0002;
        const CIV_KIT: u32 = 0x100;
        const POL_KIT: u32 = 0x900;
        const CIV_PRESET: u32 = 0x1001;
        const POL_PRESET: u32 = 0x9001;
        const POL_PRESET_2: u32 = 0x9002;

        let t0 = Instant::now();
        let mut copy = AsyncPresetCopy::new(
            VehicleLooks {
                model: MODEL,
                ..make_looks(CIV_KIT, CIV_PRESET, vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB0)])
            },
            POL_KIT,
        );
        let want = VehicleLooks {
            version: 1,
            model: MODEL,
            ..make_looks(
                POL_KIT,
                POL_PRESET,
                vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB5), (LIGHTBAR_SLOT, 0xC2)],
            )
        };
        let mut remote = RemoteVehicleLooksState {
            allow_same_kit_preset: true,
            fast_retry: true,
            ..RemoteVehicleLooksState::default()
        };
        remote.sync_entity(Guid { low: 1, high: 99 });
        assert!(remote.accept(2, &want));
        assert!(!remote.is_law_settled());

        // Pass 1 (t0): civilian kit differs -> dispatches police preset once and waits.
        let dispatched = remote.preset_dispatched;
        let p1 = remote.pass(42, t0, |w, aw, s| {
            let have = copy.read().unwrap();
            fit_copy(&mut copy, w, have, aw, s, true, dispatched, catalog, paint)
        });
        assert!(!p1.counted_applied);
        assert_eq!(copy.presets_applied, vec![POL_PRESET]);
        assert_eq!(remote.preset_dispatched, Some(POL_PRESET));
        assert!(!remote.is_law_settled());
        assert!(!remote.is_due(MODEL, t0 + Duration::from_millis(100)));
        assert!(remote.is_due(MODEL, t0 + VEHICLE_LOOKS_NOT_READY_RETRY));

        // Pass 2 (t0 + 250 ms): still streaming in -> does NOT re-dispatch the preset.
        let t1 = t0 + VEHICLE_LOOKS_NOT_READY_RETRY;
        let dispatched = remote.preset_dispatched;
        let p2 = remote.pass(42, t1, |w, aw, s| {
            let have = copy.read().unwrap();
            fit_copy(&mut copy, w, have, aw, s, true, dispatched, catalog, paint)
        });
        assert!(!p2.counted_applied);
        assert_eq!(
            copy.presets_applied,
            vec![POL_PRESET],
            "must not re-dispatch while streaming"
        );
        assert_eq!(remote.preset_dispatched, Some(POL_PRESET));
        assert!(!remote.is_law_settled());

        // Async kit swap completes in game before Pass 3.
        let (new_kit, new_preset) = copy.pending_kit.take().unwrap();
        copy.looks.kit = new_kit;
        copy.looks.preset = new_preset;

        // Pass 3 (t0 + 500 ms): kit matches POL_KIT -> fits exact livery & lightbar and settles.
        let t2 = t1 + VEHICLE_LOOKS_NOT_READY_RETRY;
        let dispatched = remote.preset_dispatched;
        let p3 = remote.pass(42, t2, |w, aw, s| {
            let have = copy.read().unwrap();
            fit_copy(&mut copy, w, have, aw, s, true, dispatched, catalog, paint)
        });
        assert!(p3.counted_applied);
        assert!(remote.is_done());
        assert!(remote.is_law_settled());
        assert_eq!(remote.preset_dispatched, None);
        assert_eq!(copy.presets_applied, vec![POL_PRESET]);
        assert_eq!(copy.added, vec![0xB5, 0xC2]);

        // Same-kit law preset swap (v2): waits for preset to land without premature part fitting
        // or re-dispatch, then fits parts once landed.
        let want_v2 = VehicleLooks {
            version: 2,
            model: MODEL,
            ..make_looks(
                POL_KIT,
                POL_PRESET_2,
                vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB6), (LIGHTBAR_SLOT, 0xC3)],
            )
        };
        assert!(remote.accept(2, &want_v2));
        assert!(!remote.is_law_settled());
        let t3 = t2 + Duration::from_secs(1);
        let dispatched = remote.preset_dispatched;
        let s1 = remote.pass(42, t3, |w, aw, s| {
            let have = copy.read().unwrap();
            fit_copy(&mut copy, w, have, aw, s, true, dispatched, catalog, paint)
        });
        assert!(!s1.counted_applied);
        assert_eq!(copy.presets_applied, vec![POL_PRESET, POL_PRESET_2]);
        assert_eq!(remote.preset_dispatched, Some(POL_PRESET_2));
        assert_eq!(
            copy.added,
            vec![0xB5, 0xC2],
            "must wait for same-kit preset before fitting parts"
        );
        // Still streaming on next poll: must not re-dispatch POL_PRESET_2.
        let t4 = t3 + VEHICLE_LOOKS_NOT_READY_RETRY;
        let dispatched = remote.preset_dispatched;
        let s_wait = remote.pass(42, t4, |w, aw, s| {
            let have = copy.read().unwrap();
            fit_copy(&mut copy, w, have, aw, s, true, dispatched, catalog, paint)
        });
        assert!(!s_wait.counted_applied);
        assert_eq!(copy.presets_applied, vec![POL_PRESET, POL_PRESET_2]);
        assert!(!remote.is_law_settled());

        // Complete async swap and verify parts fit.
        let (_, swapped_preset) = copy.pending_kit.take().unwrap();
        copy.looks.preset = swapped_preset;
        let dispatched = remote.preset_dispatched;
        let s2 = remote.pass(42, t4 + VEHICLE_LOOKS_NOT_READY_RETRY, |w, aw, s| {
            let have = copy.read().unwrap();
            fit_copy(&mut copy, w, have, aw, s, true, dispatched, catalog, paint)
        });
        assert!(s2.counted_applied);
        assert!(remote.is_law_settled());
        assert_eq!(remote.preset_dispatched, None);
        assert_eq!(copy.presets_applied, vec![POL_PRESET, POL_PRESET_2]);
        assert_eq!(copy.added, vec![0xB5, 0xC2, 0xB6, 0xC3]);
    }

    #[test]
    fn law_copy_uses_fast_retry_and_stays_unsettled_until_queued_parts_land() {
        const MODEL: u64 = 0xC09_0003;
        const CIV_KIT: u32 = 0x100;
        const POL_KIT: u32 = 0x900;
        const CIV_PRESET: u32 = 0x1001;
        const POL_PRESET: u32 = 0x9001;

        let t0 = Instant::now();
        let want = VehicleLooks {
            version: 1,
            model: MODEL,
            ..make_looks(
                POL_KIT,
                POL_PRESET,
                vec![(VEHICLE_LOOKS_SLOT_LIVERY, 0xB5), (LIGHTBAR_SLOT, 0xC2)],
            )
        };
        let mut copy = AsyncPresetCopy::new(
            VehicleLooks {
                model: MODEL,
                ..make_looks(CIV_KIT, CIV_PRESET, Vec::new())
            },
            POL_KIT,
        );
        copy.queue_parts = true;

        let mut remote = RemoteVehicleLooksState {
            allow_same_kit_preset: true,
            fast_retry: true,
            ..RemoteVehicleLooksState::default()
        };
        // Default state with no desired looks is law-settled.
        assert!(remote.is_law_settled());
        remote.sync_entity(Guid { low: 1, high: 120 });
        assert!(remote.accept(2, &want));
        assert!(!remote.is_law_settled());

        // Pass 1 (t0): dispatches POL_PRESET asynchronously.
        let dispatched = remote.preset_dispatched;
        let _ = remote.pass(55, t0, |w, aw, s| {
            let have = copy.read().unwrap();
            fit_copy(&mut copy, w, have, aw, s, true, dispatched, catalog, paint)
        });
        assert_eq!(copy.presets_applied, vec![POL_PRESET]);
        assert_eq!(remote.preset_dispatched, Some(POL_PRESET));
        assert!(!remote.is_law_settled());

        // Game lands POL_KIT / POL_PRESET before Pass 2.
        let (new_kit, new_preset) = copy.pending_kit.take().unwrap();
        copy.looks.kit = new_kit;
        copy.looks.preset = new_preset;

        // Pass 2 (t0 + 250 ms): kit & preset match -> dispatches queued parts (not yet read back).
        // fast_retry schedules a 250 ms retry (not 2 s), and is_law_settled stays false.
        let t1 = t0 + VEHICLE_LOOKS_NOT_READY_RETRY;
        let dispatched = remote.preset_dispatched;
        let p2 = remote.pass(55, t1, |w, aw, s| {
            let have = copy.read().unwrap();
            fit_copy(&mut copy, w, have, aw, s, true, dispatched, catalog, paint)
        });
        assert!(!p2.counted_applied);
        assert_eq!(remote.preset_dispatched, None);
        assert_eq!(copy.added, vec![0xB5, 0xC2]);
        assert!(remote.is_settled());
        assert!(
            !remote.is_law_settled(),
            "law vehicle must stay unsettled until parts read back converged"
        );
        assert!(!remote.is_due(MODEL, t1 + Duration::from_millis(100)));
        assert!(
            remote.is_due(MODEL, t1 + VEHICLE_LOOKS_FAST_RETRY_INTERVAL),
            "fast_retry must schedule 250 ms retry for law copies"
        );

        // Parts finish streaming in -> Pass 3 confirms and settles.
        copy.land_parts();
        let t2 = t1 + VEHICLE_LOOKS_FAST_RETRY_INTERVAL;
        let dispatched = remote.preset_dispatched;
        let p3 = remote.pass(55, t2, |w, aw, s| {
            let have = copy.read().unwrap();
            fit_copy(&mut copy, w, have, aw, s, true, dispatched, catalog, paint)
        });
        assert!(p3.counted_applied);
        assert!(remote.is_done());
        assert!(remote.is_law_settled());
        assert_eq!(copy.presets_applied, vec![POL_PRESET]);
    }
}
