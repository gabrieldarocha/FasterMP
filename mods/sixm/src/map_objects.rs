//! The objects of a server's map files (`maps` in resource.toml), of server
//! resources (`prop.place` / `prop.remove`, received over `sixm:props1`), and
//! of client scripts (`prop.set`, `prop.hide`), placed in this game.
//!
//! A resource's map files come with its bundle, already checked by the server;
//! they are read again here and nothing in them is trusted. Client scripts may
//! also keep keyed props (`prop.set` / `prop.clear`) and model hides
//! (`prop.hide` / `prop.unhide`), sharing the same streaming placer and game
//! limits. Each object is made when the player comes within its `distance` and
//! removed again beyond it (a little farther, so that walking along the edge
//! does not make and remove it over and over). One the game takes away by
//! itself is made again. Updating a script prop's position, rotation, `solid`
//! or `frozen` with the same model moves the live object in place instead of
//! recreating it. The objects of a resource go when it stops or restarts, and
//! all of them when the player leaves the server.
//!
//! The game makes an object a few frames after it is asked to and says nothing
//! about which one it made: the one found at that place, with that model, that
//! belongs to us and is no other entry's, is the one.
//!
//! A hide entry takes the game's own parts of that model out of a sphere. The
//! game's hide acts only on the parts loaded when it is made (one made far away,
//! or before the place streams out and in again, takes nothing: tested
//! 2026-12-17), so while the player is within [`HIDE_RANGE`] of it it is made
//! again every [`HIDE_REFRESH`] (taken back and made in the same tick: nothing
//! shows in between), and beyond that it is taken back. It never takes objects
//! that scripts made (map files' objects included), so a map can swap a stock
//! part for its own at the same place.

use crate::labels::{Id, IdRef};
use crate::world;
use larp_mod_api::natives as n;
use larp_mod_api::{Args, Guid, Mod, Vector3, game};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The most entries of one resource, as the server allows them, and of all resources.
const PER_RESOURCE: usize = sixm_script::content::MAX_MAP_ENTRIES;
const ALL: usize = 131_072;
/// The most script-placed props (`prop.set`) one resource, and all resources
/// together, may keep. They share [`SHOWN_MAX`] and [`ASK_A_LOOK`] with map files.
pub(crate) const SCRIPT_PER_RESOURCE: usize = 512;
pub(crate) const SCRIPT_ALL: usize = 2048;
/// The wire event carrying server-placed resource props (`prop.place` / `prop.remove`).
pub(crate) const SERVER_EVENT: &str = "sixm:props1";
/// The most server-placed props (`prop.place`) one resource, and all resources
/// together, may keep on the client.
pub(crate) const SERVER_PER_RESOURCE: usize = 512;
pub(crate) const SERVER_ALL: usize = 2048;
const MAX_SERVER_OWNER_BYTES: usize = 64;
/// The most script-placed model hides (`prop.hide`) one resource may keep
/// (sharing [`HIDES_MAX`] with map files).
pub(crate) const SCRIPT_HIDES_PER_RESOURCE: usize = 64;
/// Default streaming distance (m) when `prop.set` omits `distance`.
pub(crate) const DEFAULT_DISTANCE: f64 = 150.0;
/// The most in-place script prop transforms applied in one frame.
const MOVE_A_FRAME: usize = 32;
/// The most released models unloaded in one frame.
const UNLOAD_A_FRAME: usize = 32;
/// The most late-arrival specs probed in one look.
const LATE_A_LOOK: usize = 16;
/// How long a recently deleted object's guid stays barred from re-adoption and retried before giving up.
const DELETE_MAX_ATTEMPTS: u8 = 4;
const DELETE_FAIL_MAX_ATTEMPTS: u8 = 12;
const DELETE_FAIL_RETRY_MAX: Duration = Duration::from_secs(4);
const DELETE_MAX_AGE: Duration = Duration::from_secs(45);
/// Backoff before retrying a failed cleanup native (`DELETE_OBJECT`, `REMOVE_MODEL_HIDE`, model unload).
const CLEANUP_RETRY_AFTER: Duration = Duration::from_millis(500);
const CLEANUP_MAX_ATTEMPTS: u8 = 8;
const CLEANUP_MAX_AGE: Duration = Duration::from_secs(20);
/// Immediate bounded retry attempts during DLL unload before persisting survivors for reload.
const UNLOAD_IMMEDIATE_TRIES: usize = 3;
/// Same-process ledger persisted on DLL unload when any cleanup remains unconfirmed.
const CLEANUP_LEDGER: &str = "map_objects_cleanup.txt";
/// Bounded exponential retry backoff for transiently refused in-place prop updates.
const MOVE_RETRY_BASE: Duration = Duration::from_millis(200);
const MOVE_RETRY_MAX: Duration = Duration::from_secs(2);
const MOVE_MAX_ATTEMPTS: u8 = 10;
/// The farthest from the origin on any axis an entry may sit (m).
const REACH: f64 = 100_000.0;
/// The side of a cell of the entries' grid (m): a look only goes through the cells within reach
/// of the player and the entries in play, however many a map has.
const CELL: f32 = 128.0;
/// The most objects of map files in this game at once: the nearest ones.
const SHOWN_MAX: usize = 400;
/// The most objects asked for in one look (a frame's worth of work).
const ASK_A_LOOK: usize = 4;
/// How often the entries are looked at.
const LOOK_EVERY: Duration = Duration::from_millis(200);
/// An object goes this much beyond its distance (m).
const KEEP_BEYOND: f32 = 25.0;
/// How long the game may take to load a model, or to make an object, before
/// it is asked again (after [`RETRY_AFTER`]).
const LOAD_FOR: Duration = Duration::from_secs(10);
const MAKE_FOR: Duration = Duration::from_secs(6);
const RETRY_AFTER: Duration = Duration::from_secs(5);
/// How far from its place a new object is looked for (m): the game may put
/// a tall model's origin off the place it was asked for.
const FIND_WITHIN: f32 = 2.0;
/// How long an object that turns up for a request given up on is still looked for, to be deleted.
const LATE_FOR: Duration = Duration::from_secs(30);
/// How many shown objects are checked for still being there in one look.
const CHECK_A_LOOK: usize = 32;

/// The most hide entries in this game at once.
const HIDES_MAX: usize = 1024;
/// The most hides applied or taken back in one look.
const HIDE_A_LOOK: usize = 64;
/// A hide is kept while the player is this far beyond its sphere (m).
const HIDE_RANGE: f32 = 500.0;
/// How often a kept hide is made again, for parts that streamed in since.
const HIDE_REFRESH: Duration = Duration::from_secs(2);

/// What a hide needs now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum HideStep {
    Nothing,
    /// Make it (it is not in the game).
    Apply,
    /// Take it back and make it again (parts may have streamed in).
    Refresh,
    /// Take it back (the player is out of range).
    Withdraw,
}

/// `made`: when it was last made, if it is in the game; `near`: the player is
/// within range of it.
pub(crate) fn hide_step(made: Option<Instant>, near: bool, now: Instant) -> HideStep {
    match (made, near) {
        (None, true) => HideStep::Apply,
        (Some(at), true) if now.duration_since(at) >= HIDE_REFRESH => HideStep::Refresh,
        (Some(_), false) => HideStep::Withdraw,
        _ => HideStep::Nothing,
    }
}

/// One hide entry of a map file or `prop.hide`: the game's parts of `model` in the sphere.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct HideSpec {
    pub model: u64,
    pub pos: [f32; 3],
    pub radius: f32,
}

impl HideSpec {
    pub(crate) fn new(model: u64, pos: [f64; 3], radius: f64) -> Result<Self, &'static str> {
        if model == 0 {
            return Err("prop.hide: model is a non-zero 16-hex-digit hash");
        }
        if !pos.iter().all(|v| v.is_finite() && v.abs() <= REACH) {
            return Err("prop.hide: x, y and z must be finite numbers within 100000");
        }
        if !radius.is_finite() || !(0.1..=25.0).contains(&radius) {
            return Err("prop.hide: radius must be a number from 0.1 to 25");
        }
        Ok(Self {
            model,
            pos: pos.map(|v| clean_zero(v as f32)),
            radius: radius as f32,
        })
    }
}

struct Hide {
    owner: String,
    /// Map-file start generation (`0` for `prop.hide`).
    generation: u64,
    /// `None` for `.map.json` entries, `Some(id)` for `prop.hide`.
    key: Option<Id>,
    spec: HideSpec,
    /// When it was last made, while it is in the game.
    made: Option<Instant>,
}

/// One object of a map file or `prop.set`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Spec {
    pub model: u64,
    pub pos: [f32; 3],
    /// Degrees about X, Y and Z.
    pub rotation: [f32; 3],
    pub solid: bool,
    pub frozen: bool,
    pub distance: f32,
}

impl Spec {
    pub(crate) fn new(
        model: u64,
        pos: [f64; 3],
        rotation: [f64; 3],
        solid: bool,
        frozen: bool,
        distance: f64,
    ) -> Result<Self, &'static str> {
        if model == 0 {
            return Err("prop.set: model is a non-zero 16-hex-digit hash");
        }
        if !pos.iter().all(|v| v.is_finite() && v.abs() <= REACH) {
            return Err("prop.set: x, y and z must be finite numbers within 100000");
        }
        if !rotation.iter().all(|v| v.is_finite() && v.abs() <= 360.0) {
            return Err("prop.set: rx, ry and rz must be finite degrees from -360 to 360");
        }
        if !distance.is_finite() || !(1.0..=1000.0).contains(&distance) {
            return Err("prop.set: distance must be a number from 1 to 1000");
        }
        Ok(Self {
            model,
            pos: pos.map(|v| clean_zero(v as f32)),
            rotation: rotation.map(|v| clean_zero(v as f32)),
            solid,
            frozen,
            distance: distance as f32,
        })
    }
}

fn clean_zero(v: f32) -> f32 {
    if v == 0.0 { 0.0 } else { v }
}

/// Parses a 64-bit model hash from Luau (`"0x"`/`"0X"` optional + 16 hex digits, nonzero).
pub(crate) fn parse_script_model(raw: &str) -> Option<u64> {
    let hex = raw
        .strip_prefix("0x")
        .or_else(|| raw.strip_prefix("0X"))
        .unwrap_or(raw);
    if hex.len() != 16 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(hex, 16).ok().filter(|&m| m != 0)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    /// Not in this game.
    Away,
    /// Not in this game; not asked for again before then.
    Wait(Instant),
    Loading(Instant),
    /// `pos` is where `CREATE_OBJECT` was asked for, kept even if `prop.set`
    /// moves `spec.pos` before the game finishes making the object.
    Asked {
        at: Instant,
        pos: [f32; 3],
    },
    /// In the game, together with the last confirmed `frozen`/`solid` flags written to it
    /// (`None` until the corresponding native call succeeds).
    Shown {
        guid: Guid,
        frozen: Option<bool>,
        solid: Option<bool>,
    },
    /// The game has no such model: never asked for.
    Refused,
}

impl State {
    fn guid(self) -> Option<Guid> {
        match self {
            Self::Shown { guid, .. } => Some(guid),
            _ => None,
        }
    }
}

/// Per-component dirty flags for a `Shown` entry whose native write has not yet succeeded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DirtyProps {
    mission: bool,
    coords: bool,
    rotation: bool,
    frozen: bool,
    solid: bool,
}

impl DirtyProps {
    fn any(self) -> bool {
        self.mission || self.coords || self.rotation || self.frozen || self.solid
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Confirmed collision-box installation state for an entry's spawned model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SolidState {
    /// Not requested solid (or not spawned yet).
    #[default]
    NotRequested,
    /// Confirmed solid before `CREATE_OBJECT` (installed boxes or native collision present).
    Ready,
    /// Collision installation transiently failed / drawable not ready yet; retries before spawning solid.
    Pending,
    /// Collision installation permanently refused for this model/run (e.g. off, unsupported build,
    /// no geometry, memory budget full, or `MOST_TRIES` exhausted).
    Refused,
}

#[derive(Clone, Copy, Debug)]
struct PendingDelete {
    guid: Guid,
    model: u64,
    queued_at: Instant,
    last_ask: Option<Instant>,
    cooldown_until: Option<Instant>,
    next_try: Instant,
    ask_attempts: u8,
    fail_attempts: u8,
}

impl PendingDelete {
    fn new(guid: Guid, model: u64, now: Instant) -> Self {
        Self {
            guid,
            model,
            queued_at: now,
            last_ask: None,
            cooldown_until: None,
            next_try: now,
            ask_attempts: 0,
            fail_attempts: 0,
        }
    }

    fn total_attempts(&self) -> u8 {
        self.ask_attempts.saturating_add(self.fail_attempts)
    }
}

fn delete_cooldown_rem(pd: &PendingDelete, now: Instant) -> Duration {
    match (pd.cooldown_until, pd.last_ask) {
        (Some(until), _) => until.saturating_duration_since(now),
        (None, Some(t)) => {
            world::DeleteLedger::AGAIN_AFTER.saturating_sub(now.saturating_duration_since(t))
        }
        (None, None) => Duration::ZERO,
    }
}

fn delete_fail_delay(fail_attempts: u8) -> Duration {
    let shift = u32::from(fail_attempts.saturating_sub(1).min(3));
    CLEANUP_RETRY_AFTER
        .saturating_mul(1u32 << shift)
        .min(DELETE_FAIL_RETRY_MAX)
}

#[derive(Clone, Copy, Debug)]
struct PendingUnhide {
    spec: HideSpec,
    queued_at: Instant,
    next_try: Instant,
    attempts: u8,
}

impl PendingUnhide {
    fn new(spec: HideSpec, now: Instant) -> Self {
        Self {
            spec,
            queued_at: now,
            next_try: now,
            attempts: 0,
        }
    }

    fn failed_once(spec: HideSpec, now: Instant) -> Self {
        Self {
            spec,
            queued_at: now,
            next_try: now + CLEANUP_RETRY_AFTER,
            attempts: 1,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct PendingUnload {
    model: u64,
    queued_at: Instant,
    next_try: Instant,
    attempts: u8,
}

impl PendingUnload {
    fn new(model: u64, now: Instant) -> Self {
        Self {
            model,
            queued_at: now,
            next_try: now,
            attempts: 0,
        }
    }

    fn failed_once(model: u64, now: Instant) -> Self {
        Self {
            model,
            queued_at: now,
            next_try: now + CLEANUP_RETRY_AFTER,
            attempts: 1,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Origin {
    /// Static entry from `.map.json`, retired by `(owner, generation)`.
    MapFile { generation: u64 },
    /// Client-side Luau `prop.set(id, spec)`, scoped to `owner`.
    ClientScript { key: Id },
    /// Authoritative server-placed prop (`prop.place`), keyed by server-assigned `id`.
    ServerProp { id: u64 },
}

struct Entry {
    owner: String,
    origin: Origin,
    spec: Spec,
    state: State,
    /// Per-component native writes still pending on a `Shown` object.
    dirty: DirtyProps,
    /// Earliest instant to retry transiently failed native writes on a `Shown` object.
    dirty_retry_at: Option<Instant>,
    /// Consecutive native-write retry count (for bounded exponential backoff).
    dirty_failures: u8,
    /// Confirmed collision-box installation state from `own_models` before `CREATE_OBJECT`.
    solid_state: SolidState,
}

impl Entry {
    #[cfg(test)]
    fn is_map_file(&self) -> bool {
        matches!(self.origin, Origin::MapFile { .. })
    }

    fn map_generation(&self) -> Option<u64> {
        match self.origin {
            Origin::MapFile { generation } => Some(generation),
            _ => None,
        }
    }

    fn is_client_script(&self) -> bool {
        matches!(self.origin, Origin::ClientScript { .. })
    }

    fn client_key(&self) -> Option<&Id> {
        match &self.origin {
            Origin::ClientScript { key } => Some(key),
            _ => None,
        }
    }

    fn is_server_prop(&self) -> bool {
        matches!(self.origin, Origin::ServerProp { .. })
    }

    fn server_id(&self) -> Option<u64> {
        match self.origin {
            Origin::ServerProp { id } => Some(id),
            _ => None,
        }
    }

    fn map_leaving(&self, leaving: &[(String, u64)]) -> bool {
        self.map_generation()
            .is_some_and(|g| leaves(leaving, &self.owner, g))
    }
}

struct UnloadHandoff {
    m: Mod,
    path: Option<std::path::PathBuf>,
    pid: u32,
    next_write_try: Instant,
}

#[derive(Default)]
struct Placer {
    entries: Vec<Entry>,
    hides: Vec<Hide>,
    /// The (owner, generation) pairs whose map-file entries and hides go at the next looks.
    leaving: Vec<(String, u64)>,
    /// Requests given up on (timed out, or their entry retired): an object that turns up for one
    /// is deleted, until [`LATE_FOR`].
    late: Vec<(Spec, Instant)>,
    /// Objects queued for deletion or awaiting confirmed teardown (with model identity & bounded retry).
    pending_deletes: Vec<PendingDelete>,
    /// Models released by removals/stops, retained until `SET_MODEL_AS_NO_LONGER_NEEDED` succeeds or retries expire.
    pending_unloads: Vec<PendingUnload>,
    /// Active hides removed or replaced, retained until `REMOVE_MODEL_HIDE` succeeds or retries expire.
    pending_unhides: Vec<PendingUnhide>,
    generations: u64,
    looked: Option<Instant>,
    /// Where the existence check goes on from.
    check_from: usize,
    /// Where bounded delete confirmation/retry probes go on from.
    delete_from: usize,
    /// Where bounded `Loading` retries rotate from so stuck `Pending` entries cannot starve ready ones.
    load_from: usize,
    /// Where the hides' look goes on from.
    hide_from: usize,
    /// Where bounded in-place script moves go on from (round-robin fairness).
    move_from: usize,
    /// Where bounded late-object sweeps go on from.
    late_from: usize,
    /// Entry indices by cell ([`CELL`]), and the farthest any entry is wanted from (m).
    grid: std::collections::HashMap<(i32, i32), Vec<u32>>,
    reach: f32,
    /// Entries in play: asked for, loading, shown or waiting. Every other one is away or refused.
    live: Vec<usize>,
    /// Indices into `entries` with `Origin::ClientScript`, so client script lookups never scan map files.
    script_idx: Vec<usize>,
    /// Indices into `entries` with `Origin::ServerProp`, so server prop lookups never scan map files.
    server_idx: Vec<usize>,
    /// Staged snapshot across a multi-chunk `snap` (`reset: true` .. `done: true`).
    /// Committed atomically on `done: true` (pruning replaced entries *before* inserting new ones).
    server_snap: Option<std::collections::BTreeMap<u64, (String, Spec)>>,
    /// Grid cells or max reach changed: rebuild `grid` on the next `look()` (never in `flush_pending`).
    grid_dirty: bool,
    /// `entries` shrank via `retain`: rebuild `live` before the next frame's moves or look.
    live_dirty: bool,
    /// `entries` shrank via `retain`: rebuild `script_idx` before the next client script lookup.
    script_dirty: bool,
    /// `entries` shrank via `retain`: rebuild `server_idx` before the next server prop lookup.
    server_dirty: bool,
    /// At least one `Shown` entry has `dirty.any()` with retries remaining.
    pending_moves: bool,
    /// Active when DLL unload could not confirm a cleanup ledger handoff yet;
    /// keeps remaining receipts alive and defers final DLL unload via `can_unload()`.
    unload_handoff: Option<UnloadHandoff>,
}

fn cell_of(pos: [f32; 3]) -> (i32, i32) {
    ((pos[0] / CELL).floor() as i32, (pos[1] / CELL).floor() as i32)
}

fn rebuild_live(p: &mut Placer) {
    p.live.clear();
    for (i, e) in p.entries.iter().enumerate() {
        if in_play(e.state) {
            p.live.push(i);
        }
    }
    p.live_dirty = false;
}

/// The grid, live list and script/server indices made again from the entries.
fn index(p: &mut Placer) {
    p.grid.clear();
    p.reach = 0.0;
    p.live.clear();
    p.script_idx.clear();
    p.server_idx.clear();
    for (i, e) in p.entries.iter().enumerate() {
        p.grid.entry(cell_of(e.spec.pos)).or_default().push(i as u32);
        p.reach = p.reach.max(e.spec.distance + KEEP_BEYOND);
        if in_play(e.state) {
            p.live.push(i);
        }
        match e.origin {
            Origin::MapFile { .. } => {}
            Origin::ClientScript { .. } => p.script_idx.push(i),
            Origin::ServerProp { .. } => p.server_idx.push(i),
        }
    }
    p.grid_dirty = false;
    p.live_dirty = false;
    p.script_dirty = false;
    p.server_dirty = false;
}

fn ensure_script_idx(p: &mut Placer) {
    if !p.script_dirty {
        return;
    }
    p.script_idx.clear();
    for (i, e) in p.entries.iter().enumerate() {
        if e.is_client_script() {
            p.script_idx.push(i);
        }
    }
    p.script_dirty = false;
}

fn ensure_server_idx(p: &mut Placer) {
    if !p.server_dirty {
        return;
    }
    p.server_idx.clear();
    for (i, e) in p.entries.iter().enumerate() {
        if e.is_server_prop() {
            p.server_idx.push(i);
        }
    }
    p.server_dirty = false;
}

fn push_pending_delete(pending: &mut Vec<PendingDelete>, item: PendingDelete) {
    if pending.iter().any(|d| d.guid == item.guid) {
        return;
    }
    if pending.len() >= SHOWN_MAX * 2 {
        // Prefer evicting the oldest already-asked delete rather than an unattempted item
        // (indices are scrambled by `swap_remove`, so never blindly remove index 0).
        let victim = pending
            .iter()
            .enumerate()
            .min_by_key(|(_, d)| (d.last_ask.is_none(), d.queued_at))
            .map(|(i, _)| i)
            .unwrap_or(0);
        pending.swap_remove(victim);
    }
    pending.push(item);
}

fn queue_delete(pending: &mut Vec<PendingDelete>, guid: Guid, model: u64, now: Instant) {
    push_pending_delete(pending, PendingDelete::new(guid, model, now));
}

fn push_pending_unhide(pending: &mut Vec<PendingUnhide>, item: PendingUnhide) {
    if pending.iter().any(|h| h.spec == item.spec) {
        return;
    }
    if pending.len() >= HIDES_MAX * 2 {
        let victim = pending
            .iter()
            .enumerate()
            .min_by_key(|(_, h)| (std::cmp::Reverse(h.attempts), h.queued_at))
            .map(|(i, _)| i)
            .unwrap_or(0);
        pending.swap_remove(victim);
    }
    pending.push(item);
}

fn queue_unhide(pending: &mut Vec<PendingUnhide>, spec: HideSpec, now: Instant) {
    push_pending_unhide(pending, PendingUnhide::new(spec, now));
}

fn push_pending_unload(pending: &mut Vec<PendingUnload>, item: PendingUnload) {
    if pending.iter().any(|u| u.model == item.model) {
        return;
    }
    if pending.len() >= SHOWN_MAX * 2 {
        let victim = pending
            .iter()
            .enumerate()
            .min_by_key(|(_, u)| (std::cmp::Reverse(u.attempts), u.queued_at))
            .map(|(i, _)| i)
            .unwrap_or(0);
        pending.swap_remove(victim);
    }
    pending.push(item);
}

fn queue_unload(pending: &mut Vec<PendingUnload>, model: u64, now: Instant) {
    push_pending_unload(pending, PendingUnload::new(model, now));
}

/// Whether `h` is an active (non-leaving) hide.
fn is_active_hide(h: &Hide, leaving: &[(String, u64)]) -> bool {
    !(h.key.is_none() && leaves(leaving, &h.owner, h.generation))
}

/// Checks whether any active (non-leaving) hide still owns `spec`. If so, ensures at least one
/// matching active hide has `made = Some(now)` (transferring engine ownership of an already-applied
/// hide) and returns `true`, so callers skip `REMOVE_MODEL_HIDE` without leaking or flickering.
fn adopt_active_hide(
    hides: &mut [Hide],
    leaving: &[(String, u64)],
    spec: HideSpec,
    now: Instant,
) -> bool {
    let mut first_match = None;
    let mut any_made = false;
    for (idx, h) in hides.iter().enumerate() {
        if h.spec == spec && is_active_hide(h, leaving) {
            if first_match.is_none() {
                first_match = Some(idx);
            }
            if h.made.is_some() {
                any_made = true;
                break;
            }
        }
    }
    if let Some(idx) = first_match {
        if !any_made {
            hides[idx].made = Some(now);
        }
        true
    } else {
        false
    }
}

fn model_in_use_in(entries: &[Entry], indices: &[usize], model: u64, skip: Option<usize>) -> bool {
    indices.iter().any(|&j| {
        Some(j) != skip && {
            let e = &entries[j];
            e.spec.model == model && matches!(e.state, State::Loading(_) | State::Asked { .. })
        }
    })
}

fn model_in_use(p: &Placer, model: u64, skip: Option<usize>) -> bool {
    if !p.live_dirty {
        model_in_use_in(&p.entries, &p.live, model, skip)
    } else {
        p.entries.iter().enumerate().any(|(j, e)| {
            Some(j) != skip
                && e.spec.model == model
                && matches!(e.state, State::Loading(_) | State::Asked { .. })
        })
    }
}

fn retire_entry_state(p: &mut Placer, state: State, spec: Spec, now: Instant) {
    match state {
        State::Shown { guid, .. } => queue_delete(&mut p.pending_deletes, guid, spec.model, now),
        State::Asked { pos, .. } => {
            p.late.push((Spec { pos, ..spec }, now));
            queue_unload(&mut p.pending_unloads, spec.model, now);
        }
        State::Loading(_) => queue_unload(&mut p.pending_unloads, spec.model, now),
        State::Away | State::Wait(_) | State::Refused => {}
    }
}

impl Placer {
    fn update_entry_in_place(&mut self, idx: usize, spec: Spec, now: Instant) {
        let old_spec = self.entries[idx].spec;
        if old_spec == spec {
            return;
        }
        let needs_solid_recreate = spec.solid
            && self.entries[idx].solid_state != SolidState::Ready
            && (!old_spec.solid || self.entries[idx].solid_state == SolidState::Pending)
            && matches!(self.entries[idx].state, State::Shown { .. } | State::Asked { .. });
        if old_spec.model != spec.model || needs_solid_recreate {
            let old_state = std::mem::replace(&mut self.entries[idx].state, State::Away);
            self.entries[idx].spec = spec;
            self.entries[idx].dirty.clear();
            self.entries[idx].dirty_retry_at = None;
            self.entries[idx].dirty_failures = 0;
            self.entries[idx].solid_state = SolidState::NotRequested;
            retire_entry_state(self, old_state, old_spec, now);
            if cell_of(old_spec.pos) != cell_of(spec.pos) || old_spec.distance != spec.distance {
                self.grid_dirty = true;
            }
            return;
        }
        // Same model: update in place without deleting/respawning a live object.
        self.entries[idx].spec = spec;
        if cell_of(old_spec.pos) != cell_of(spec.pos) || old_spec.distance != spec.distance {
            self.grid_dirty = true;
        }
        match self.entries[idx].state {
            State::Shown { frozen, solid, .. } => {
                if old_spec.pos != spec.pos {
                    self.entries[idx].dirty.coords = true;
                }
                if old_spec.rotation != spec.rotation {
                    self.entries[idx].dirty.rotation = true;
                }
                self.entries[idx].dirty.frozen = frozen != Some(spec.frozen);
                self.entries[idx].dirty.solid = solid != Some(spec.solid);
                if !spec.solid && self.entries[idx].solid_state == SolidState::Refused {
                    self.entries[idx].solid_state = SolidState::NotRequested;
                }
                if self.entries[idx].dirty.any() {
                    self.entries[idx].dirty_retry_at = None;
                    self.entries[idx].dirty_failures = 0;
                    self.pending_moves = true;
                }
            }
            State::Loading(_) | State::Asked { .. }
                if !spec.solid
                    && matches!(
                        self.entries[idx].solid_state,
                        SolidState::Pending | SolidState::Refused
                    ) =>
            {
                self.entries[idx].solid_state = SolidState::NotRequested;
            }
            State::Wait(_) if dist(old_spec.pos, v3(spec.pos)) > FIND_WITHIN => {
                self.entries[idx].state = State::Away;
                self.entries[idx].solid_state = SolidState::NotRequested;
            }
            State::Wait(_)
                if !spec.solid
                    && matches!(
                        self.entries[idx].solid_state,
                        SolidState::Pending | SolidState::Refused
                    ) =>
            {
                let was_pending = self.entries[idx].solid_state == SolidState::Pending;
                self.entries[idx].solid_state = SolidState::NotRequested;
                if was_pending {
                    self.entries[idx].state = State::Away;
                }
            }
            // `Asked` keeps its original `pos` so `made()` still finds the object
            // being created and `settle()` immediately moves it to the latest `spec`.
            // `Refused` stays refused until the model changes.
            _ => {}
        }
    }

    fn has_global_room(&self) -> bool {
        if self.entries.len() < ALL {
            return true;
        }
        let active_all = if self.leaving.is_empty() {
            self.entries.len()
        } else {
            self.entries
                .iter()
                .filter(|e| !e.map_leaving(&self.leaving))
                .count()
        };
        active_all < ALL
    }

    /// Removes `entries[idx]` via `swap_remove`, keeping `script_idx`, `server_idx`
    /// and `live` consistent without rescanning `entries`. The caller must already
    /// have removed `idx` from its own origin index (`script_idx` or `server_idx`).
    fn remove_entry_at(&mut self, idx: usize, now: Instant) {
        let removed = self.entries.swap_remove(idx);
        let last = self.entries.len();
        if idx != last {
            match self.entries[idx].origin {
                Origin::MapFile { .. } => {}
                Origin::ClientScript { .. } if !self.script_dirty => {
                    if let Some(slot) = self.script_idx.iter_mut().find(|slot| **slot == last) {
                        *slot = idx;
                    }
                }
                Origin::ServerProp { .. } if !self.server_dirty => {
                    if let Some(slot) = self.server_idx.iter_mut().find(|slot| **slot == last) {
                        *slot = idx;
                    }
                }
                _ => {}
            }
            if !self.live_dirty {
                self.live.retain(|&i| i != idx);
                if let Some(slot) = self.live.iter_mut().find(|slot| **slot == last) {
                    *slot = idx;
                }
            }
        } else if !self.live_dirty {
            self.live.retain(|&i| i != idx);
        }
        retire_entry_state(self, removed.state, removed.spec, now);
        self.grid_dirty = true;
    }

    fn set_script_prop(
        &mut self,
        owner: &str,
        id: IdRef<'_>,
        spec: Spec,
        now: Instant,
    ) -> Result<(), &'static str> {
        ensure_script_idx(self);
        let mut owned = 0usize;
        let mut existing = None;
        for &idx in &self.script_idx {
            let e = &self.entries[idx];
            if e.owner == owner {
                owned += 1;
                if e.client_key().is_some_and(|k| id.is(k)) {
                    existing = Some(idx);
                }
            }
        }
        if let Some(idx) = existing {
            self.update_entry_in_place(idx, spec, now);
            return Ok(());
        }
        if owned >= SCRIPT_PER_RESOURCE {
            return Err("prop.set: at most 512 props per resource");
        }
        if self.script_idx.len() >= SCRIPT_ALL {
            return Err("prop.set: at most 2048 props in all");
        }
        if !self.has_global_room() {
            return Err("prop.set: map object limit reached");
        }
        let idx = self.entries.len();
        self.entries.push(Entry {
            owner: owner.to_owned(),
            origin: Origin::ClientScript { key: id.own() },
            spec,
            state: State::Away,
            dirty: DirtyProps::default(),
            dirty_retry_at: None,
            dirty_failures: 0,
            solid_state: SolidState::NotRequested,
        });
        self.script_idx.push(idx);
        if !self.grid_dirty {
            self.grid.entry(cell_of(spec.pos)).or_default().push(idx as u32);
            self.reach = self.reach.max(spec.distance + KEEP_BEYOND);
        }
        Ok(())
    }

    fn clear_script_prop(&mut self, owner: &str, id: IdRef<'_>, now: Instant) -> bool {
        ensure_script_idx(self);
        let Some(pos) = self.script_idx.iter().position(|&idx| {
            let e = &self.entries[idx];
            e.owner == owner && e.client_key().is_some_and(|k| id.is(k))
        }) else {
            return false;
        };
        let idx = self.script_idx.swap_remove(pos);
        self.remove_entry_at(idx, now);
        true
    }

    fn clear_all_script_props(&mut self, owner: &str, now: Instant) -> bool {
        ensure_script_idx(self);
        if !self.script_idx.iter().any(|&idx| self.entries[idx].owner == owner) {
            return false;
        }
        let mut to_retire = Vec::new();
        self.entries.retain(|e| {
            if e.owner == owner && e.is_client_script() {
                to_retire.push((e.state, e.spec));
                false
            } else {
                true
            }
        });
        for (state, spec) in to_retire {
            retire_entry_state(self, state, spec, now);
        }
        self.grid_dirty = true;
        self.live_dirty = true;
        self.script_dirty = true;
        self.server_dirty = true;
        true
    }

    fn set_server_prop(
        &mut self,
        owner: &str,
        id: u64,
        spec: Spec,
        now: Instant,
    ) -> Result<(), &'static str> {
        if id == 0 || owner.is_empty() || owner.len() > MAX_SERVER_OWNER_BYTES {
            return Err("server prop: invalid id or owner");
        }
        ensure_server_idx(self);
        let mut owned = 0usize;
        let mut existing = None;
        for &idx in &self.server_idx {
            let e = &self.entries[idx];
            if e.server_id() == Some(id) {
                existing = Some(idx);
            }
            if e.owner == owner {
                owned += 1;
            }
        }
        if let Some(idx) = existing {
            if self.entries[idx].owner != owner {
                if owned >= SERVER_PER_RESOURCE {
                    return Err("server prop: at most 512 props per resource");
                }
                self.entries[idx].owner = owner.to_owned();
            }
            self.update_entry_in_place(idx, spec, now);
            return Ok(());
        }
        if owned >= SERVER_PER_RESOURCE {
            return Err("server prop: at most 512 props per resource");
        }
        if self.server_idx.len() >= SERVER_ALL {
            return Err("server prop: at most 2048 props in all");
        }
        if !self.has_global_room() {
            return Err("server prop: map object limit reached");
        }
        let idx = self.entries.len();
        self.entries.push(Entry {
            owner: owner.to_owned(),
            origin: Origin::ServerProp { id },
            spec,
            state: State::Away,
            dirty: DirtyProps::default(),
            dirty_retry_at: None,
            dirty_failures: 0,
            solid_state: SolidState::NotRequested,
        });
        self.server_idx.push(idx);
        if !self.grid_dirty {
            self.grid.entry(cell_of(spec.pos)).or_default().push(idx as u32);
            self.reach = self.reach.max(spec.distance + KEEP_BEYOND);
        }
        Ok(())
    }

    fn remove_server_prop(&mut self, id: u64, now: Instant) -> bool {
        ensure_server_idx(self);
        let Some(pos) = self
            .server_idx
            .iter()
            .position(|&idx| self.entries[idx].server_id() == Some(id))
        else {
            return false;
        };
        let idx = self.server_idx.swap_remove(pos);
        self.remove_entry_at(idx, now);
        true
    }

    fn remove_server_props_batch(
        &mut self,
        ids: &std::collections::HashSet<u64>,
        now: Instant,
    ) -> bool {
        if ids.is_empty() {
            return false;
        }
        if ids.len() <= 32 {
            let mut any = false;
            for &id in ids {
                any |= self.remove_server_prop(id, now);
            }
            return any;
        }
        ensure_server_idx(self);
        let any_drop = self.server_idx.iter().any(|&idx| {
            self.entries[idx]
                .server_id()
                .is_some_and(|id| ids.contains(&id))
        });
        if !any_drop {
            return false;
        }
        let mut to_retire = Vec::new();
        self.entries.retain(|e| {
            if let Some(id) = e.server_id()
                && ids.contains(&id)
            {
                to_retire.push((e.state, e.spec));
                false
            } else {
                true
            }
        });
        for (state, spec) in to_retire {
            retire_entry_state(self, state, spec, now);
        }
        self.grid_dirty = true;
        self.live_dirty = true;
        self.script_dirty = true;
        self.server_dirty = true;
        true
    }

    fn retain_server_props(&mut self, keep: &std::collections::HashSet<u64>, now: Instant) -> bool {
        ensure_server_idx(self);
        let any_drop = self.server_idx.iter().any(|&idx| {
            self.entries[idx]
                .server_id()
                .is_some_and(|id| !keep.contains(&id))
        });
        if !any_drop {
            return false;
        }
        let mut to_retire = Vec::new();
        self.entries.retain(|e| {
            if let Some(id) = e.server_id()
                && !keep.contains(&id)
            {
                to_retire.push((e.state, e.spec));
                false
            } else {
                true
            }
        });
        for (state, spec) in to_retire {
            retire_entry_state(self, state, spec, now);
        }
        self.grid_dirty = true;
        self.live_dirty = true;
        self.script_dirty = true;
        self.server_dirty = true;
        true
    }

    fn set_script_hide(
        &mut self,
        owner: &str,
        id: IdRef<'_>,
        spec: HideSpec,
        now: Instant,
    ) -> Result<(), &'static str> {
        let mut owned = 0usize;
        let mut active_all = 0usize;
        let mut existing = None;
        for (i, h) in self.hides.iter().enumerate() {
            if h.key.is_none() && leaves(&self.leaving, &h.owner, h.generation) {
                continue;
            }
            active_all += 1;
            if h.owner == owner && h.key.is_some() {
                owned += 1;
                if h.key.as_ref().is_some_and(|k| id.is(k)) {
                    existing = Some(i);
                }
            }
        }
        if let Some(i) = existing {
            let adopted = self.pending_unhides.iter().any(|q| q.spec == spec);
            if adopted {
                self.pending_unhides.retain(|q| q.spec != spec);
            }
            if self.hides[i].spec == spec {
                if adopted && self.hides[i].made.is_none() {
                    self.hides[i].made = Some(now);
                }
                return Ok(());
            }
            let old = self.hides[i].spec;
            let old_was_made = self.hides[i].made.is_some();
            self.hides[i].spec = spec;
            self.hides[i].made = adopted.then_some(now);
            if old_was_made && !adopt_active_hide(&mut self.hides, &self.leaving, old, now) {
                queue_unhide(&mut self.pending_unhides, old, now);
            }
            return Ok(());
        }
        if owned >= SCRIPT_HIDES_PER_RESOURCE {
            return Err("prop.hide: at most 64 hides per resource");
        }
        if active_all >= HIDES_MAX {
            return Err("prop.hide: at most 1024 hides in all");
        }
        let adopted = self.pending_unhides.iter().any(|q| q.spec == spec);
        if adopted {
            self.pending_unhides.retain(|q| q.spec != spec);
        }
        self.hides.push(Hide {
            owner: owner.to_owned(),
            generation: 0,
            key: Some(id.own()),
            spec,
            made: adopted.then_some(now),
        });
        Ok(())
    }

    fn clear_script_hide(&mut self, owner: &str, id: IdRef<'_>, now: Instant) -> bool {
        let Some(i) = self
            .hides
            .iter()
            .position(|h| h.owner == owner && h.key.as_ref().is_some_and(|k| id.is(k)))
        else {
            return false;
        };
        let removed = self.hides.swap_remove(i);
        if removed.made.is_some() && !adopt_active_hide(&mut self.hides, &self.leaving, removed.spec, now) {
            queue_unhide(&mut self.pending_unhides, removed.spec, now);
        }
        true
    }

    fn clear_all_script_hides(&mut self, owner: &str, now: Instant) -> bool {
        let mut removed = false;
        let mut unhide_old = Vec::new();
        self.hides.retain(|h| {
            if h.owner == owner && h.key.is_some() {
                removed = true;
                if h.made.is_some() {
                    unhide_old.push(h.spec);
                }
                false
            } else {
                true
            }
        });
        for spec in unhide_old {
            if !adopt_active_hide(&mut self.hides, &self.leaving, spec, now) {
                queue_unhide(&mut self.pending_unhides, spec, now);
            }
        }
        removed
    }

    fn release_script(&mut self, owner: &str, now: Instant) {
        self.clear_all_script_props(owner, now);
        self.clear_all_script_hides(owner, now);
    }
}

/// Whether this build has the natives `prop.set` needs to place objects.
pub fn supported(m: &Mod) -> bool {
    m.native_exists(n::CREATE_OBJECT)
        && m.native_exists(n::GET_CLOSEST_OBJECT_OF_TYPE)
        && m.native_exists(n::DELETE_OBJECT)
}

/// Whether this build has the natives `prop.hide` needs.
pub fn hide_supported(m: &Mod) -> bool {
    m.native_exists(n::CREATE_MODEL_HIDE_EXCLUDING_SCRIPT_OBJECTS)
        && m.native_exists(n::REMOVE_MODEL_HIDE)
}

/// Keeps or updates a script-placed prop for `owner` (`prop.set`).
pub(crate) fn set_script_prop(owner: &str, id: IdRef<'_>, spec: Spec) -> Result<(), &'static str> {
    with(|p| p.set_script_prop(owner, id, spec, Instant::now()))
}

/// Clears one script-placed prop of `owner`, or all of them when `id` is `None` (`prop.clear`).
pub(crate) fn clear_script_prop(owner: &str, id: Option<IdRef<'_>>) -> bool {
    let now = Instant::now();
    with(|p| match id {
        Some(id) => p.clear_script_prop(owner, id, now),
        None => p.clear_all_script_props(owner, now),
    })
}

/// Keeps or updates a script-placed model hide for `owner` (`prop.hide`).
pub(crate) fn set_script_hide(
    owner: &str,
    id: IdRef<'_>,
    spec: HideSpec,
) -> Result<(), &'static str> {
    with(|p| p.set_script_hide(owner, id, spec, Instant::now()))
}

/// Clears one script-placed model hide of `owner`, or all of them when `id` is `None` (`prop.unhide`).
pub(crate) fn clear_script_hide(owner: &str, id: Option<IdRef<'_>>) -> bool {
    let now = Instant::now();
    with(|p| match id {
        Some(id) => p.clear_script_hide(owner, id, now),
        None => p.clear_all_script_hides(owner, now),
    })
}

/// Releases all script-placed props and hides of `owner` (stop, restart, or failed start).
pub fn release_script(owner: &str) {
    with(|p| p.release_script(owner, Instant::now()));
}

/// Whether any map-file, client-script, or server-placed prop or hide is held.
pub fn has_any() -> bool {
    with(|p| !p.entries.is_empty() || !p.hides.is_empty() || p.server_snap.is_some())
}

fn parse_server_item(v: &serde_json::Value) -> Option<(u64, &str, Spec)> {
    let o = v.as_object()?;
    let id = o.get("id")?.as_u64().filter(|&id| id > 0)?;
    let owner = o.get("r")?.as_str().filter(|s| {
        !s.is_empty()
            && s.len() <= MAX_SERVER_OWNER_BYTES
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })?;
    let model = parse_script_model(o.get("m")?.as_str()?)?;
    let three = |key: &str| -> Option<[f64; 3]> {
        let a = o.get(key)?.as_array()?;
        if a.len() != 3 {
            return None;
        }
        Some([a[0].as_f64()?, a[1].as_f64()?, a[2].as_f64()?])
    };
    let pos = three("p")?;
    let rot = three("rot")?;
    let solid = o.get("s")?.as_bool()?;
    let frozen = o.get("f")?.as_bool()?;
    let distance = o.get("d")?.as_f64()?;
    let spec = Spec::new(model, pos, rot, solid, frozen, distance).ok()?;
    Some((id, owner, spec))
}

fn stage_server_item(
    staged: &mut std::collections::BTreeMap<u64, (String, Spec)>,
    id: u64,
    owner: &str,
    spec: Spec,
) -> Result<(), &'static str> {
    if let Some((prev_owner, _)) = staged.get(&id) {
        if prev_owner != owner {
            let owned = staged.values().filter(|(o, _)| o == owner).count();
            if owned >= SERVER_PER_RESOURCE {
                return Err("server prop: at most 512 props per resource");
            }
        }
        staged.insert(id, (owner.to_owned(), spec));
        return Ok(());
    }
    if staged.len() >= SERVER_ALL {
        return Err("server prop: at most 2048 props in all");
    }
    let owned = staged.values().filter(|(o, _)| o == owner).count();
    if owned >= SERVER_PER_RESOURCE {
        return Err("server prop: at most 512 props per resource");
    }
    staged.insert(id, (owner.to_owned(), spec));
    Ok(())
}

/// Applies one `sixm:props1` message from the server (`snap`, `set`, or `del`).
/// Every field and array length is bounded and re-checked on the client before
/// entering [`Placer`]. Snapshots stage items until `done: true` and prune
/// replaced entries *before* inserting new ones so full-cap replacements never drop props.
pub(crate) fn apply_server_event(m: &Mod, args: &[serde_json::Value]) {
    let Some(obj) = args.first().and_then(|v| v.as_object()) else {
        return;
    };
    let Some(op) = obj.get("op").and_then(|v| v.as_str()) else {
        return;
    };
    let now = Instant::now();
    let mut logged_err = false;
    with(|p| match op {
        "snap" => {
            let reset = obj.get("reset").and_then(|v| v.as_bool()).unwrap_or(false);
            let done = obj.get("done").and_then(|v| v.as_bool()).unwrap_or(true);
            if reset {
                p.server_snap = Some(std::collections::BTreeMap::new());
            } else if p.server_snap.is_none() {
                return;
            }
            if let Some(items) = obj.get("items").and_then(|v| v.as_array())
                && let Some(staged) = p.server_snap.as_mut()
            {
                for item in items.iter().take(SERVER_ALL) {
                    let Some((id, owner, spec)) = parse_server_item(item) else {
                        if !logged_err {
                            m.log("map objects: ignored malformed server prop in snapshot");
                            logged_err = true;
                        }
                        continue;
                    };
                    if let Err(why) = stage_server_item(staged, id, owner, spec)
                        && !logged_err
                    {
                        m.log(&format!("map objects: [{owner}] {why}"));
                        logged_err = true;
                    }
                }
            }
            if done && let Some(staged) = p.server_snap.take() {
                let keep: std::collections::HashSet<u64> = staged.keys().copied().collect();
                p.retain_server_props(&keep, now);
                for (id, (owner, spec)) in staged {
                    if let Err(why) = p.set_server_prop(&owner, id, spec, now)
                        && !logged_err
                    {
                        m.log(&format!("map objects: [{owner}] {why}"));
                        logged_err = true;
                    }
                }
            }
        }
        "set" => {
            if let Some(items) = obj.get("items").and_then(|v| v.as_array()) {
                for item in items.iter().take(SERVER_ALL) {
                    let Some((id, owner, spec)) = parse_server_item(item) else {
                        if !logged_err {
                            m.log("map objects: ignored malformed server prop");
                            logged_err = true;
                        }
                        continue;
                    };
                    let res = if let Some(staged) = p.server_snap.as_mut() {
                        stage_server_item(staged, id, owner, spec)
                    } else {
                        p.set_server_prop(owner, id, spec, now)
                    };
                    if let Err(why) = res
                        && !logged_err
                    {
                        m.log(&format!("map objects: [{owner}] {why}"));
                        logged_err = true;
                    }
                }
            }
        }
        "del" => {
            if let Some(ids) = obj.get("ids").and_then(|v| v.as_array()) {
                let mut gone = std::collections::HashSet::with_capacity(ids.len().min(SERVER_ALL));
                for v in ids.iter().take(SERVER_ALL) {
                    if let Some(id) = v.as_u64().filter(|&id| id > 0) {
                        gone.insert(id);
                    }
                }
                if let Some(staged) = p.server_snap.as_mut() {
                    for id in gone {
                        staged.remove(&id);
                    }
                } else {
                    p.remove_server_props_batch(&gone, now);
                }
            }
        }
        _ => {}
    });
}

/// Immediately removes every server-placed prop (disconnect / server switch),
/// leaving `.map.json` and client `prop.set` entries untouched. Unconfirmed deletes
/// and failed unloads are retained for bounded retry on subsequent ticks.
pub fn clear_server_props(m: &Mod) {
    let now = Instant::now();
    let (shown, models): (Vec<(Guid, u64)>, Vec<u64>) = with(|p| {
        p.server_snap = None;
        let mut guids = Vec::new();
        let mut models = Vec::new();
        let mut late = Vec::new();
        let mut any = false;
        p.entries.retain(|e| {
            if !e.is_server_prop() {
                return true;
            }
            any = true;
            match e.state {
                State::Shown { guid, .. } => guids.push((guid, e.spec.model)),
                State::Asked { pos, .. } => {
                    late.push((Spec { pos, ..e.spec }, now));
                    models.push(e.spec.model);
                }
                State::Loading(_) => models.push(e.spec.model),
                State::Away | State::Wait(_) | State::Refused => {}
            }
            false
        });
        if any {
            p.grid_dirty = true;
            p.live_dirty = true;
            p.script_dirty = true;
            p.server_dirty = true;
            p.late.extend(late);
        }
        models.sort_unstable();
        models.dedup();
        models.retain(|&model| !model_in_use(p, model, None));
        (guids, models)
    });
    let mut keep_deletes = Vec::new();
    for (g, model) in shown {
        let mut pd = PendingDelete::new(g, model, now);
        match step_delete(m, &mut pd, now) {
            DeleteStep::Keep => keep_deletes.push(pd),
            DeleteStep::ConfirmedGone => {}
            DeleteStep::Exhausted => m.log(&format!(
                "map objects: could not confirm deletion of {:016x} after {} attempt(s)",
                pd.model, pd.total_attempts()
            )),
        }
    }
    let mut keep_unloads = Vec::new();
    for model in models {
        if !unload_model(m, model) {
            keep_unloads.push(PendingUnload::failed_once(model, now));
        }
    }
    if !keep_deletes.is_empty() || !keep_unloads.is_empty() {
        with(|p| {
            for pd in keep_deletes {
                push_pending_delete(&mut p.pending_deletes, pd);
            }
            for ul in keep_unloads {
                if !model_in_use(p, ul.model, None) {
                    push_pending_unload(&mut p.pending_unloads, ul);
                }
            }
        });
    }
}

/// Retires any live server-placed props owned by `owners` back to `State::Away` so they respawn
/// with freshly activated server custom models and grown collision boxes.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn recreate_server_props_for(owners: &[String]) {
    if owners.is_empty() {
        return;
    }
    let now = Instant::now();
    with(|p| {
        let mut to_retire = Vec::new();
        for e in &mut p.entries {
            if !e.is_server_prop() || !owners.iter().any(|o| o == &e.owner) {
                continue;
            }
            if matches!(e.state, State::Away | State::Refused) {
                continue;
            }
            let old_state = std::mem::replace(&mut e.state, State::Away);
            e.solid_state = SolidState::NotRequested;
            e.dirty.clear();
            e.dirty_retry_at = None;
            e.dirty_failures = 0;
            to_retire.push((old_state, e.spec));
        }
        if !to_retire.is_empty() {
            for (state, spec) in to_retire {
                retire_entry_state(p, state, spec, now);
            }
            p.live_dirty = true;
        }
    });
}

#[cfg(test)]
pub(crate) fn script_counts(owner: &str) -> (usize, usize) {
    with(|p| {
        let props = p
            .entries
            .iter()
            .filter(|e| e.owner == owner && e.is_client_script())
            .count();
        let hides = p
            .hides
            .iter()
            .filter(|h| h.owner == owner && h.key.is_some())
            .count();
        (props, hides)
    })
}

fn in_play(s: State) -> bool {
    !matches!(s, State::Away | State::Refused)
}

/// The entries a look goes through: those in play and those in the cells within reach of `me`,
/// in order, once each.
fn near(p: &Placer, me: Vector3) -> Vec<usize> {
    let mut out = p.live.clone();
    let r = (p.reach / CELL).ceil() as i32 + 1;
    let (cx, cy) = cell_of([me.x, me.y, 0.0]);
    for x in cx - r..=cx + r {
        for y in cy - r..=cy + r {
            if let Some(list) = p.grid.get(&(x, y)) {
                out.extend(list.iter().map(|&i| i as usize));
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

static PLACER: Mutex<Option<Placer>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Placer) -> R) -> R {
    let mut p = PLACER.lock().unwrap_or_else(|e| e.into_inner());
    f(p.get_or_insert_with(Placer::default))
}

/// Reads one map file: its objects and hides. `None` for a file that breaks
/// the server's rules.
pub(crate) fn parse(text: &str) -> Option<(Vec<Spec>, Vec<HideSpec>)> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    if v.get("version")?.as_u64()? != 1 {
        return None;
    }
    let num = |v: &serde_json::Value| v.as_f64().filter(|x| x.is_finite());
    let three = |v: Option<&serde_json::Value>, max: f64| -> Option<[f32; 3]> {
        let a = v?.as_array()?;
        if a.len() != 3 {
            return None;
        }
        let mut out = [0.0; 3];
        for (o, x) in out.iter_mut().zip(a) {
            let x = num(x).filter(|x| x.abs() <= max)?;
            *o = x as f32;
        }
        Some(out)
    };
    let none = Vec::new();
    let list = |key: &str| match v.get(key) {
        Some(o) => o.as_array(),
        None => Some(&none),
    };
    let model = |o: &serde_json::Value| {
        let m = o.get("model")?.as_str()?.strip_prefix("0x").filter(|s| s.len() == 16)?;
        u64::from_str_radix(m, 16).ok().filter(|&m| m != 0)
    };
    let objects = list("objects")?;
    let mut out = Vec::new();
    for o in objects {
        let model = model(o)?;
        let distance = num(o.get("distance")?).filter(|d| (1.0..=1000.0).contains(d))? as f32;
        out.push(Spec {
            model,
            pos: three(o.get("pos"), 100_000.0)?,
            rotation: three(o.get("rotation"), 360.0)?,
            solid: o.get("solid")?.as_bool()?,
            frozen: o.get("frozen")?.as_bool()?,
            distance,
        });
    }
    let mut hides = Vec::new();
    for h in list("hide")? {
        hides.push(HideSpec {
            model: model(h)?,
            pos: three(h.get("pos"), 100_000.0)?,
            radius: num(h.get("radius")?).filter(|r| (0.1..=25.0).contains(r))? as f32,
        });
    }
    Some((out, hides))
}

/// The map files of a resource that starts: its objects from now on, in
/// place of any it had (`files`: the declared map files, path to text).
pub fn load<'a>(m: &Mod, owner: &str, files: impl IntoIterator<Item = (&'a String, &'a String)>) {
    let mut specs = Vec::new();
    let mut hides = Vec::new();
    for (path, text) in files {
        match parse(text) {
            Some((s, h)) => {
                specs.extend(s);
                hides.extend(h);
            }
            None => m.log(&format!("map objects: [{owner}] {path} is not a map file this game takes")),
        }
    }
    specs.truncate(PER_RESOURCE);
    with(|p| {
        // A restart: the old objects go over the next looks, the new come in.
        retire(p, owner);
        p.generations += 1;
        let generation = p.generations;
        let hide_room = HIDES_MAX.saturating_sub(
            p.hides
                .iter()
                .filter(|h| !(h.key.is_none() && leaves(&p.leaving, &h.owner, h.generation)))
                .count(),
        );
        if hides.len() > hide_room {
            m.log(&format!("map objects: [{owner}] {} hides over this game's limit are left out", hides.len() - hide_room));
            hides.truncate(hide_room);
        }
        if !hides.is_empty() {
            m.log(&format!("map objects: [{owner}] {} hides", hides.len()));
        }
        p.hides.extend(hides.into_iter().map(|spec| Hide {
            owner: owner.to_owned(),
            generation,
            key: None,
            spec,
            made: None,
        }));
        let room = ALL.saturating_sub(
            p.entries
                .iter()
                .filter(|e| !e.map_leaving(&p.leaving))
                .count(),
        );
        if specs.len() > room {
            m.log(&format!("map objects: [{owner}] {} entries over this game's limit are left out", specs.len() - room));
            specs.truncate(room);
        }
        if !specs.is_empty() {
            m.log(&format!("map objects: [{owner}] {} objects", specs.len()));
        }
        p.entries.extend(specs.into_iter().map(|spec| Entry {
            owner: owner.to_owned(),
            origin: Origin::MapFile { generation },
            spec,
            state: State::Away,
            dirty: DirtyProps::default(),
            dirty_retry_at: None,
            dirty_failures: 0,
            solid_state: SolidState::NotRequested,
        }));
        p.grid_dirty = true;
    });
}

/// Whether what `owner` brought with `generation` is on its way out.
fn leaves(leaving: &[(String, u64)], owner: &str, generation: u64) -> bool {
    leaving.iter().any(|(o, g)| o == owner && *g == generation)
}

/// Every generation of `owner`'s map-file entries and hides now: what a stop or
/// a restart retires, and nothing that comes after (leaves client and server script props alone).
fn retire(p: &mut Placer, owner: &str) {
    let mut gens: Vec<u64> = p
        .entries
        .iter()
        .filter(|e| e.owner == owner)
        .filter_map(Entry::map_generation)
        .chain(
            p.hides
                .iter()
                .filter(|h| h.owner == owner && h.key.is_none())
                .map(|h| h.generation),
        )
        .collect();
    gens.sort_unstable();
    gens.dedup();
    for g in gens {
        if !p.leaving.iter().any(|(o, x)| o == owner && *x == g) {
            p.leaving.push((owner.to_owned(), g));
        }
    }
}

/// A resource stops or fails to start: its map-file objects go at the next look.
pub fn release(owner: &str) {
    with(|p| retire(p, owner));
}

/// Extracts every active and already-pending cleanup item without pre-capping,
/// resetting `p` to default. Used by both [`clear`] and [`unload`].
fn take_all_for_cleanup(
    p: &mut Placer,
    now: Instant,
) -> (Vec<PendingDelete>, Vec<PendingUnhide>, Vec<PendingUnload>, Vec<(Spec, Instant)>) {
    let mut deletes = std::mem::take(&mut p.pending_deletes);
    for e in &p.entries {
        if let State::Shown { guid, .. } = e.state
            && !deletes.iter().any(|d| d.guid == guid)
        {
            deletes.push(PendingDelete::new(guid, e.spec.model, now));
        }
    }
    let mut unhides = std::mem::take(&mut p.pending_unhides);
    for h in &p.hides {
        if h.made.is_some() && !unhides.iter().any(|u| u.spec == h.spec) {
            unhides.push(PendingUnhide::new(h.spec, now));
        }
    }
    let mut unloads = std::mem::take(&mut p.pending_unloads);
    for e in &p.entries {
        if matches!(e.state, State::Asked { .. } | State::Loading(_))
            && !unloads.iter().any(|u| u.model == e.spec.model)
        {
            unloads.push(PendingUnload::new(e.spec.model, now));
        }
    }
    let mut late = std::mem::take(&mut p.late);
    late.extend(p.entries.iter().filter_map(|e| {
        if let State::Asked { pos, .. } = e.state {
            Some((Spec { pos, ..e.spec }, now))
        } else {
            None
        }
    }));
    *p = Placer::default();
    (deletes, unhides, unloads, late)
}

/// The player leaves the server: every object goes and every hide is taken
/// back, now. Requests still open are given up: their models released, and an
/// object that turns up for one later is deleted (late spawns and unconfirmed
/// cleanups outlive this so subsequent ticks confirm or retry them).
pub fn clear(m: &Mod) {
    let now = Instant::now();
    let (mut deletes, unhides, unloads) = with(|p| {
        let (deletes, unhides, unloads, late) = take_all_for_cleanup(p, now);
        p.late = late;
        (deletes, unhides, unloads)
    });
    let mut keep_deletes = Vec::new();
    for pd in &mut deletes {
        match step_delete(m, pd, now) {
            DeleteStep::Keep => keep_deletes.push(*pd),
            DeleteStep::ConfirmedGone => {}
            DeleteStep::Exhausted => m.log(&format!(
                "map objects: could not confirm deletion of {:016x} after {} attempt(s)",
                pd.model, pd.total_attempts()
            )),
        }
    }
    let mut keep_unhides = Vec::new();
    for mut uh in unhides {
        if !unhide(m, &uh.spec) {
            uh.attempts = uh.attempts.saturating_add(1);
            uh.next_try = now + CLEANUP_RETRY_AFTER;
            if uh.attempts < CLEANUP_MAX_ATTEMPTS && now.duration_since(uh.queued_at) < CLEANUP_MAX_AGE {
                keep_unhides.push(uh);
            } else {
                m.log(&format!(
                    "map objects: could not restore stock model hide {:016x} after {} attempt(s)",
                    uh.spec.model, uh.attempts
                ));
            }
        }
    }
    let mut keep_unloads = Vec::new();
    for mut ul in unloads {
        if !unload_model(m, ul.model) {
            ul.attempts = ul.attempts.saturating_add(1);
            ul.next_try = now + CLEANUP_RETRY_AFTER;
            if ul.attempts < CLEANUP_MAX_ATTEMPTS && now.duration_since(ul.queued_at) < CLEANUP_MAX_AGE {
                keep_unloads.push(ul);
            } else {
                m.log(&format!(
                    "map objects: could not release model {:016x} after {} attempt(s)",
                    ul.model, ul.attempts
                ));
            }
        }
    }
    if !keep_deletes.is_empty() || !keep_unhides.is_empty() || !keep_unloads.is_empty() {
        with(|p| {
            for pd in keep_deletes {
                push_pending_delete(&mut p.pending_deletes, pd);
            }
            for uh in keep_unhides {
                if !adopt_active_hide(&mut p.hides, &p.leaving, uh.spec, now) {
                    push_pending_unhide(&mut p.pending_unhides, uh);
                }
            }
            for ul in keep_unloads {
                if !model_in_use(p, ul.model, None) {
                    push_pending_unload(&mut p.pending_unloads, ul);
                }
            }
        });
    }
}

#[derive(Default, Debug, PartialEq)]
struct CleanupLedger {
    deletes: Vec<(Guid, u64, u8, u8, u64)>,
    unhides: Vec<(HideSpec, u8)>,
    unloads: Vec<(u64, u8)>,
    late: Vec<(Spec, u64)>,
}

impl CleanupLedger {
    fn is_empty(&self) -> bool {
        self.deletes.is_empty()
            && self.unhides.is_empty()
            && self.unloads.is_empty()
            && self.late.is_empty()
    }
}

fn render_cleanup_ledger(pid: u32, ledger: &CleanupLedger) -> String {
    let mut out = format!("pid {pid}\n");
    for &(guid, model, ask, fail, wait_ms) in &ledger.deletes {
        out.push_str(&format!(
            "del {:x} {:x} {:x} {} {} {}\n",
            guid.low, guid.high, model, ask, fail, wait_ms
        ));
    }
    for &(spec, attempts) in &ledger.unhides {
        out.push_str(&format!(
            "unhide {:x} {:x} {:x} {:x} {:x} {}\n",
            spec.model,
            spec.pos[0].to_bits(),
            spec.pos[1].to_bits(),
            spec.pos[2].to_bits(),
            spec.radius.to_bits(),
            attempts
        ));
    }
    for &(model, attempts) in &ledger.unloads {
        out.push_str(&format!("unload {:x} {}\n", model, attempts));
    }
    for &(spec, rem_ms) in &ledger.late {
        out.push_str(&format!(
            "late {:x} {:x} {:x} {:x} {}\n",
            spec.model,
            spec.pos[0].to_bits(),
            spec.pos[1].to_bits(),
            spec.pos[2].to_bits(),
            rem_ms
        ));
    }
    out
}

fn parse_cleanup_ledger(text: &str, pid: u32) -> CleanupLedger {
    let mut out = CleanupLedger::default();
    let mut lines = text.lines();
    if lines
        .next()
        .and_then(|l| l.strip_prefix("pid "))
        .and_then(|p| p.trim().parse::<u32>().ok())
        != Some(pid)
    {
        return out;
    }
    let hex_u64 = |s: Option<&str>| u64::from_str_radix(s?, 16).ok();
    let hex_f32 = |s: Option<&str>| u32::from_str_radix(s?, 16).ok().map(f32::from_bits);
    let dec_u8 = |s: Option<&str>| s?.parse::<u8>().ok();
    let max_wait_ms = world::DeleteLedger::AGAIN_AFTER.as_millis() as u64;
    let max_late_ms = LATE_FOR.as_millis() as u64;
    for line in lines {
        let mut w = line.split_whitespace();
        match w.next() {
            Some("del") if out.deletes.len() < SHOWN_MAX * 2 => {
                let (Some(low), Some(high), Some(model), Some(ask), Some(fail), Some(wait_ms)) = (
                    hex_u64(w.next()),
                    hex_u64(w.next()),
                    hex_u64(w.next()),
                    dec_u8(w.next()),
                    dec_u8(w.next()),
                    w.next().and_then(|s| s.parse::<u64>().ok()),
                ) else {
                    continue;
                };
                let guid = Guid { low, high };
                let wait_ms = wait_ms.min(max_wait_ms);
                let ask_ok = ask < DELETE_MAX_ATTEMPTS
                    || (ask == DELETE_MAX_ATTEMPTS && wait_ms > 0);
                if guid != Guid::NONE
                    && model != 0
                    && ask_ok
                    && fail < DELETE_FAIL_MAX_ATTEMPTS
                    && !out.deletes.iter().any(|(g, _, _, _, _)| *g == guid)
                {
                    out.deletes.push((guid, model, ask, fail, wait_ms));
                }
            }
            Some("unhide") if out.unhides.len() < HIDES_MAX * 2 => {
                let (Some(model), Some(x), Some(y), Some(z), Some(r), Some(attempts)) = (
                    hex_u64(w.next()),
                    hex_f32(w.next()),
                    hex_f32(w.next()),
                    hex_f32(w.next()),
                    hex_f32(w.next()),
                    dec_u8(w.next()),
                ) else {
                    continue;
                };
                if attempts < CLEANUP_MAX_ATTEMPTS
                    && let Ok(spec) = HideSpec::new(model, [f64::from(x), f64::from(y), f64::from(z)], f64::from(r))
                    && !out.unhides.iter().any(|(s, _)| *s == spec)
                {
                    out.unhides.push((spec, attempts));
                }
            }
            Some("unload") if out.unloads.len() < SHOWN_MAX * 2 => {
                let (Some(model), Some(attempts)) = (hex_u64(w.next()), dec_u8(w.next())) else {
                    continue;
                };
                if model != 0
                    && attempts < CLEANUP_MAX_ATTEMPTS
                    && !out.unloads.iter().any(|(m, _)| *m == model)
                {
                    out.unloads.push((model, attempts));
                }
            }
            Some("late") if out.late.len() < SHOWN_MAX * 2 => {
                let (Some(model), Some(x), Some(y), Some(z), Some(rem_ms)) = (
                    hex_u64(w.next()),
                    hex_f32(w.next()),
                    hex_f32(w.next()),
                    hex_f32(w.next()),
                    w.next().and_then(|s| s.parse::<u64>().ok()),
                ) else {
                    continue;
                };
                let rem_ms = rem_ms.min(max_late_ms);
                if rem_ms > 0
                    && let Ok(spec) = Spec::new(
                        model,
                        [f64::from(x), f64::from(y), f64::from(z)],
                        [0.0; 3],
                        false,
                        true,
                        DEFAULT_DISTANCE,
                    )
                    && !out.late.iter().any(|(s, _)| s.model == spec.model && s.pos == spec.pos)
                {
                    out.late.push((spec, rem_ms));
                }
            }
            _ => {}
        }
    }
    out
}

fn apply_leftovers(p: &mut Placer, ledger: CleanupLedger, now: Instant) {
    for (guid, model, ask_attempts, fail_attempts, wait_ms) in ledger.deletes {
        let ask_ok = ask_attempts < DELETE_MAX_ATTEMPTS
            || (ask_attempts == DELETE_MAX_ATTEMPTS && wait_ms > 0);
        if ask_ok && fail_attempts < DELETE_FAIL_MAX_ATTEMPTS {
            let mut pd = PendingDelete::new(guid, model, now);
            pd.ask_attempts = ask_attempts;
            pd.fail_attempts = fail_attempts;
            if wait_ms > 0 {
                // Preserve DELETE_OBJECT cooldown across a fast DLL reload so we probe
                // for retirement on the next look without issuing a duplicate delete.
                let wait = Duration::from_millis(wait_ms);
                let elapsed = world::DeleteLedger::AGAIN_AFTER.saturating_sub(wait);
                pd.last_ask = Some(now.checked_sub(elapsed).unwrap_or(now));
                pd.cooldown_until = Some(now + wait);
                pd.next_try = now + wait;
            }
            push_pending_delete(&mut p.pending_deletes, pd);
        }
    }
    for (spec, attempts) in ledger.unhides {
        if attempts < CLEANUP_MAX_ATTEMPTS && !adopt_active_hide(&mut p.hides, &p.leaving, spec, now) {
            let mut uh = PendingUnhide::new(spec, now);
            uh.attempts = attempts;
            push_pending_unhide(&mut p.pending_unhides, uh);
        }
    }
    for (model, attempts) in ledger.unloads {
        if attempts < CLEANUP_MAX_ATTEMPTS && !model_in_use(p, model, None) {
            let mut ul = PendingUnload::new(model, now);
            ul.attempts = attempts;
            push_pending_unload(&mut p.pending_unloads, ul);
        }
    }
    for (spec, rem_ms) in ledger.late {
        if p.late.len() >= SHOWN_MAX * 2 {
            break;
        }
        if !p.late.iter().any(|(s, _)| s.model == spec.model && s.pos == spec.pos) {
            let elapsed = LATE_FOR.saturating_sub(Duration::from_millis(rem_ms));
            let since = now.checked_sub(elapsed).unwrap_or(now);
            p.late.push((spec, since));
        }
    }
}

struct UnloadSurvivors {
    deletes: Vec<PendingDelete>,
    unhides: Vec<PendingUnhide>,
    unloads: Vec<PendingUnload>,
    late: Vec<(Spec, Instant)>,
}

impl UnloadSurvivors {
    fn is_empty(&self) -> bool {
        self.deletes.is_empty()
            && self.unhides.is_empty()
            && self.unloads.is_empty()
            && self.late.is_empty()
    }
}

struct UnloadOutcome {
    #[cfg(test)]
    ledger: CleanupLedger,
    survivors: UnloadSurvivors,
    handoff_confirmed: bool,
}

fn build_cleanup_ledger(survivors: &UnloadSurvivors, now: Instant) -> CleanupLedger {
    let mut ledger = CleanupLedger::default();
    let max_wait_ms = world::DeleteLedger::AGAIN_AFTER.as_millis() as u64;
    for pd in &survivors.deletes {
        if ledger.deletes.len() >= SHOWN_MAX * 2 {
            break;
        }
        let wait_ms = delete_cooldown_rem(pd, now)
            .as_millis()
            .min(u128::from(max_wait_ms)) as u64;
        ledger
            .deletes
            .push((pd.guid, pd.model, pd.ask_attempts, pd.fail_attempts, wait_ms));
    }
    for uh in &survivors.unhides {
        if ledger.unhides.len() >= HIDES_MAX * 2 {
            break;
        }
        ledger.unhides.push((uh.spec, uh.attempts));
    }
    for ul in &survivors.unloads {
        if ledger.unloads.len() >= SHOWN_MAX * 2 {
            break;
        }
        ledger.unloads.push((ul.model, ul.attempts));
    }
    for &(spec, since) in &survivors.late {
        if ledger.late.len() >= SHOWN_MAX * 2 {
            break;
        }
        let rem = LATE_FOR
            .saturating_sub(now.saturating_duration_since(since))
            .as_millis() as u64;
        if rem > 0 && !ledger.late.iter().any(|(s, _)| s.model == spec.model && s.pos == spec.pos) {
            ledger.late.push((spec, rem));
        }
    }
    ledger
}

fn write_cleanup_ledger(path: &std::path::Path, pid: u32, ledger: &CleanupLedger) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let data = render_cleanup_ledger(pid, ledger);
    let tmp = path.with_extension(format!("tmp.{pid}"));
    if std::fs::write(&tmp, &data).is_ok() {
        if std::fs::rename(&tmp, path).is_ok() {
            return Ok(());
        }
        let _ = std::fs::remove_file(&tmp);
    }
    std::fs::write(path, &data)
}

fn try_commit_ledger(
    m: &Mod,
    path: Option<&std::path::Path>,
    pid: u32,
    ledger: &CleanupLedger,
    log_defer_reason: bool,
) -> bool {
    if ledger.is_empty() {
        if let Some(p) = path {
            let _ = std::fs::remove_file(p);
        }
        return true;
    }
    let Some(p) = path else {
        if log_defer_reason {
            m.log(&format!(
                "map objects: no data directory to persist {} delete(s), {} unhide(s), {} model unload(s), {} late sweep(s); keeping receipts alive until cleanup settles",
                ledger.deletes.len(),
                ledger.unhides.len(),
                ledger.unloads.len(),
                ledger.late.len()
            ));
        }
        return false;
    };
    match write_cleanup_ledger(p, pid, ledger) {
        Ok(()) => {
            m.log(&format!(
                "map objects: unload kept {} delete(s), {} unhide(s), {} model unload(s), {} late sweep(s) for reload cleanup",
                ledger.deletes.len(),
                ledger.unhides.len(),
                ledger.unloads.len(),
                ledger.late.len()
            ));
            true
        }
        Err(e) => {
            if log_defer_reason {
                m.log(&format!(
                    "map objects: failed to persist reload cleanup ledger ({} delete(s), {} unhide(s), {} model unload(s), {} late sweep(s)): {e}; keeping receipts alive until handoff succeeds or cleanup settles",
                    ledger.deletes.len(),
                    ledger.unhides.len(),
                    ledger.unloads.len(),
                    ledger.late.len()
                ));
            }
            false
        }
    }
}

fn restore_unload_survivors(p: &mut Placer, survivors: UnloadSurvivors, handoff: UnloadHandoff, now: Instant) {
    for pd in survivors.deletes {
        push_pending_delete(&mut p.pending_deletes, pd);
    }
    for uh in survivors.unhides {
        if !adopt_active_hide(&mut p.hides, &p.leaving, uh.spec, now) {
            push_pending_unhide(&mut p.pending_unhides, uh);
        }
    }
    for ul in survivors.unloads {
        if !model_in_use(p, ul.model, None) {
            push_pending_unload(&mut p.pending_unloads, ul);
        }
    }
    for (spec, since) in survivors.late {
        if p.late.len() >= SHOWN_MAX * 2 {
            break;
        }
        if !p.late.iter().any(|(s, _)| s.model == spec.model && s.pos == spec.pos) {
            p.late.push((spec, since));
        }
    }
    p.unload_handoff = Some(handoff);
}

fn unload_drain_outcome(
    m: &Mod,
    mut deletes: Vec<PendingDelete>,
    unhides: Vec<PendingUnhide>,
    unloads: Vec<PendingUnload>,
    mut late: Vec<(Spec, Instant)>,
    path: Option<&std::path::Path>,
    pid: u32,
    now: Instant,
) -> UnloadOutcome {
    // Sweep any late-arriving objects that materialized right before unload.
    let mut taken: Vec<Guid> = deletes.iter().map(|d| d.guid).collect();
    late.retain(|(spec, since)| {
        if LATE_FOR
            .saturating_sub(now.saturating_duration_since(*since))
            .as_millis()
            == 0
        {
            return false;
        }
        if let Some(g) = made(m, spec, &taken) {
            if !deletes.iter().any(|d| d.guid == g) {
                deletes.push(PendingDelete::new(g, spec.model, now));
            }
            taken.push(g);
            return false;
        }
        true
    });

    let mut survivors = UnloadSurvivors {
        deletes: Vec::new(),
        unhides: Vec::new(),
        unloads: Vec::new(),
        late: Vec::new(),
    };
    let max_wait_ms = world::DeleteLedger::AGAIN_AFTER.as_millis() as u64;
    for mut pd in deletes {
        let mut confirmed_gone = false;
        let mut probe_failed = false;
        let mut delete_failed = false;
        let mut asked_this_unload = false;
        for _ in 0..UNLOAD_IMMEDIATE_TRIES {
            match world::existence(m, pd.guid) {
                Some(false) => {
                    confirmed_gone = true;
                    break;
                }
                None => {
                    probe_failed = true;
                    continue;
                }
                Some(true) => {}
            }
            match same_owned_object(m, pd.guid, pd.model) {
                Some(false) => {
                    confirmed_gone = true;
                    break;
                }
                None => {
                    probe_failed = true;
                    continue;
                }
                Some(true) => {}
            }
            probe_failed = false;
            if !delete_cooldown_rem(&pd, now).is_zero() {
                // Already submitted to DELETE_OBJECT within AGAIN_AFTER; keep for reload confirmation/retry.
                break;
            }
            if pd.ask_attempts >= DELETE_MAX_ATTEMPTS || pd.fail_attempts >= DELETE_FAIL_MAX_ATTEMPTS {
                break;
            }
            match world::try_delete_object(m, pd.guid, now) {
                world::DeleteObjectOutcome::Asked => {
                    asked_this_unload = true;
                    pd.last_ask = Some(now);
                    pd.cooldown_until = Some(now + world::DeleteLedger::AGAIN_AFTER);
                    pd.ask_attempts = pd.ask_attempts.saturating_add(1);
                    pd.next_try = now + world::DeleteLedger::AGAIN_AFTER;
                    if world::existence(m, pd.guid) == Some(false) {
                        confirmed_gone = true;
                    }
                    break;
                }
                world::DeleteObjectOutcome::Throttled => {
                    asked_this_unload = true;
                    pd.last_ask = Some(now);
                    if pd.cooldown_until.is_none_or(|until| now >= until) {
                        pd.cooldown_until = Some(now + world::DeleteLedger::AGAIN_AFTER);
                    }
                    pd.next_try = pd.next_try.max(now + world::DeleteLedger::AGAIN_AFTER);
                    break;
                }
                world::DeleteObjectOutcome::Failed => {
                    delete_failed = true;
                }
            }
        }
        if confirmed_gone {
            continue;
        }
        if probe_failed || (!asked_this_unload && delete_failed) {
            pd.fail_attempts = pd.fail_attempts.saturating_add(1);
            pd.next_try = pd.next_try.max(now + delete_fail_delay(pd.fail_attempts));
        } else {
            let rem = delete_cooldown_rem(&pd, now);
            if !rem.is_zero() {
                pd.next_try = pd.next_try.max(now + rem);
            }
        }
        let wait_ms = delete_cooldown_rem(&pd, now)
            .as_millis()
            .min(u128::from(max_wait_ms)) as u64;
        let keep = (pd.ask_attempts < DELETE_MAX_ATTEMPTS
            || (pd.ask_attempts == DELETE_MAX_ATTEMPTS && wait_ms > 0))
            && pd.fail_attempts < DELETE_FAIL_MAX_ATTEMPTS
            && now.saturating_duration_since(pd.queued_at) < DELETE_MAX_AGE;
        if keep && survivors.deletes.len() < SHOWN_MAX * 2 {
            survivors.deletes.push(pd);
        } else if !keep {
            m.log(&format!(
                "map objects: could not confirm deletion of {:016x} before unload after {} attempt(s)",
                pd.model,
                pd.total_attempts()
            ));
        }
    }

    for mut uh in unhides {
        if (0..UNLOAD_IMMEDIATE_TRIES).any(|_| unhide(m, &uh.spec)) {
            continue;
        }
        uh.attempts = uh.attempts.saturating_add(1);
        uh.next_try = now + CLEANUP_RETRY_AFTER;
        let keep = uh.attempts < CLEANUP_MAX_ATTEMPTS
            && now.saturating_duration_since(uh.queued_at) < CLEANUP_MAX_AGE;
        if keep && survivors.unhides.len() < HIDES_MAX * 2 {
            survivors.unhides.push(uh);
        } else if !keep {
            m.log(&format!(
                "map objects: could not restore stock model hide {:016x} before unload after {} attempt(s)",
                uh.spec.model, uh.attempts
            ));
        }
    }

    for mut ul in unloads {
        if (0..UNLOAD_IMMEDIATE_TRIES).any(|_| unload_model(m, ul.model)) {
            continue;
        }
        ul.attempts = ul.attempts.saturating_add(1);
        ul.next_try = now + CLEANUP_RETRY_AFTER;
        let keep = ul.attempts < CLEANUP_MAX_ATTEMPTS
            && now.saturating_duration_since(ul.queued_at) < CLEANUP_MAX_AGE;
        if keep && survivors.unloads.len() < SHOWN_MAX * 2 {
            survivors.unloads.push(ul);
        } else if !keep {
            m.log(&format!(
                "map objects: could not release model {:016x} before unload after {} attempt(s)",
                ul.model, ul.attempts
            ));
        }
    }

    for (spec, since) in late {
        if survivors.late.len() >= SHOWN_MAX * 2 {
            break;
        }
        let rem = LATE_FOR
            .saturating_sub(now.saturating_duration_since(since))
            .as_millis() as u64;
        if rem > 0 && !survivors.late.iter().any(|(s, _)| s.model == spec.model && s.pos == spec.pos) {
            survivors.late.push((spec, since));
        }
    }

    let ledger = build_cleanup_ledger(&survivors, now);
    let handoff_confirmed = try_commit_ledger(m, path, pid, &ledger, true);
    UnloadOutcome {
        #[cfg(test)]
        ledger,
        survivors,
        handoff_confirmed,
    }
}

#[cfg(test)]
fn unload_drain(
    m: &Mod,
    deletes: Vec<PendingDelete>,
    unhides: Vec<PendingUnhide>,
    unloads: Vec<PendingUnload>,
    late: Vec<(Spec, Instant)>,
    path: Option<&std::path::Path>,
    pid: u32,
    now: Instant,
) -> CleanupLedger {
    unload_drain_outcome(m, deletes, unhides, unloads, late, path, pid, now).ledger
}

fn poll_unload_step(
    handoff: &mut UnloadHandoff,
    mut deletes: Vec<PendingDelete>,
    unhides: Vec<PendingUnhide>,
    unloads: Vec<PendingUnload>,
    mut late: Vec<(Spec, Instant)>,
    now: Instant,
) -> Option<UnloadSurvivors> {
    let m = &handoff.m;
    let mut taken: Vec<Guid> = deletes.iter().map(|d| d.guid).collect();
    late.retain(|(spec, since)| {
        if LATE_FOR
            .saturating_sub(now.saturating_duration_since(*since))
            .as_millis()
            == 0
        {
            return false;
        }
        if let Some(g) = made(m, spec, &taken) {
            if !deletes.iter().any(|d| d.guid == g) {
                deletes.push(PendingDelete::new(g, spec.model, now));
            }
            taken.push(g);
            return false;
        }
        true
    });

    let mut keep_deletes = Vec::new();
    for mut pd in deletes {
        match step_delete(m, &mut pd, now) {
            DeleteStep::ConfirmedGone => {}
            DeleteStep::Keep => keep_deletes.push(pd),
            DeleteStep::Exhausted => m.log(&format!(
                "map objects: could not confirm deletion of {:016x} before unload after {} attempt(s)",
                pd.model,
                pd.total_attempts()
            )),
        }
    }

    let mut keep_unhides = Vec::new();
    for mut uh in unhides {
        if now < uh.next_try {
            keep_unhides.push(uh);
            continue;
        }
        if unhide(m, &uh.spec) {
            continue;
        }
        uh.attempts = uh.attempts.saturating_add(1);
        uh.next_try = now + CLEANUP_RETRY_AFTER;
        if uh.attempts < CLEANUP_MAX_ATTEMPTS
            && now.saturating_duration_since(uh.queued_at) < CLEANUP_MAX_AGE
        {
            keep_unhides.push(uh);
        } else {
            m.log(&format!(
                "map objects: could not restore stock model hide {:016x} before unload after {} attempt(s)",
                uh.spec.model, uh.attempts
            ));
        }
    }

    let mut keep_unloads = Vec::new();
    for mut ul in unloads {
        if now < ul.next_try {
            keep_unloads.push(ul);
            continue;
        }
        if unload_model(m, ul.model) {
            continue;
        }
        ul.attempts = ul.attempts.saturating_add(1);
        ul.next_try = now + CLEANUP_RETRY_AFTER;
        if ul.attempts < CLEANUP_MAX_ATTEMPTS
            && now.saturating_duration_since(ul.queued_at) < CLEANUP_MAX_AGE
        {
            keep_unloads.push(ul);
        } else {
            m.log(&format!(
                "map objects: could not release model {:016x} before unload after {} attempt(s)",
                ul.model, ul.attempts
            ));
        }
    }

    let survivors = UnloadSurvivors {
        deletes: keep_deletes,
        unhides: keep_unhides,
        unloads: keep_unloads,
        late,
    };
    if survivors.is_empty() {
        if let Some(p) = handoff.path.as_deref() {
            let _ = std::fs::remove_file(p);
        }
        return None;
    }
    if handoff.path.is_some() && now >= handoff.next_write_try {
        let ledger = build_cleanup_ledger(&survivors, now);
        if try_commit_ledger(m, handoff.path.as_deref(), handoff.pid, &ledger, false) {
            return None;
        }
        handoff.next_write_try = now + CLEANUP_RETRY_AFTER;
    }
    Some(survivors)
}

#[cfg(test)]
fn unload_placer(
    m: &Mod,
    p: &mut Placer,
    path: Option<std::path::PathBuf>,
    pid: u32,
    now: Instant,
) -> bool {
    let (deletes, unhides, unloads, late) = take_all_for_cleanup(p, now);
    let outcome = unload_drain_outcome(m, deletes, unhides, unloads, late, path.as_deref(), pid, now);
    if outcome.handoff_confirmed {
        true
    } else {
        restore_unload_survivors(
            p,
            outcome.survivors,
            UnloadHandoff {
                m: m.clone(),
                path,
                pid,
                next_write_try: now + CLEANUP_RETRY_AFTER,
            },
            now,
        );
        false
    }
}

#[cfg(test)]
fn poll_unload_placer(p: &mut Placer, now: Instant) -> bool {
    let Some(mut handoff) = p.unload_handoff.take() else {
        return true;
    };
    let deletes = std::mem::take(&mut p.pending_deletes);
    let unhides = std::mem::take(&mut p.pending_unhides);
    let unloads = std::mem::take(&mut p.pending_unloads);
    let late = std::mem::take(&mut p.late);
    match poll_unload_step(&mut handoff, deletes, unhides, unloads, late, now) {
        None => true,
        Some(survivors) => {
            restore_unload_survivors(p, survivors, handoff, now);
            false
        }
    }
}

/// FasterMP unloading: extracts active and pending entries/hides in a single pass,
/// runs bounded immediate retries for any unconfirmed cleanup, and hands off surviving
/// receipts to a same-PID ledger. If no data directory is available or writing the
/// ledger fails, remaining receipts are kept alive and [`can_unload`] defers final DLL
/// unload until either handoff is confirmed or every receipt settles.
pub fn unload(m: &Mod) {
    let now = Instant::now();
    let (deletes, unhides, unloads, late) = with(|p| take_all_for_cleanup(p, now));
    let dir = m.data_dir();
    let path = (!dir.as_os_str().is_empty()).then(|| dir.join(CLEANUP_LEDGER));
    let pid = std::process::id();
    let outcome = unload_drain_outcome(m, deletes, unhides, unloads, late, path.as_deref(), pid, now);
    if !outcome.handoff_confirmed {
        with(|p| {
            restore_unload_survivors(
                p,
                outcome.survivors,
                UnloadHandoff {
                    m: m.clone(),
                    path,
                    pid,
                    next_write_try: now + CLEANUP_RETRY_AFTER,
                },
                now,
            );
        });
    }
}

/// Called by the host (`larp_mod_can_unload`) after unload callbacks, before releasing
/// the DLL. Returns `true` immediately when cleanup retired or its reload ledger handoff
/// succeeded; otherwise polls remaining receipts and retries handoff until confirmed or
/// settled within bounded limits.
pub(crate) fn can_unload() -> bool {
    let Some((mut handoff, deletes, unhides, unloads, late)) = with(|p| {
        let handoff = p.unload_handoff.take()?;
        Some((
            handoff,
            std::mem::take(&mut p.pending_deletes),
            std::mem::take(&mut p.pending_unhides),
            std::mem::take(&mut p.pending_unloads),
            std::mem::take(&mut p.late),
        ))
    }) else {
        return true;
    };
    let now = Instant::now();
    match poll_unload_step(&mut handoff, deletes, unhides, unloads, late, now) {
        None => true,
        Some(survivors) => {
            with(|p| restore_unload_survivors(p, survivors, handoff, now));
            false
        }
    }
}

fn load_leftovers_from(m: &Mod, path: &std::path::Path, pid: u32, now: Instant) -> usize {
    let Ok(text) = std::fs::read_to_string(path) else {
        return 0;
    };
    let _ = std::fs::remove_file(path);
    let ledger = parse_cleanup_ledger(&text, pid);
    if ledger.is_empty() {
        return 0;
    }
    let total = ledger.deletes.len() + ledger.unhides.len() + ledger.unloads.len() + ledger.late.len();
    m.log(&format!(
        "map objects: continuing {} delete(s), {} unhide(s), {} model unload(s), {} late sweep(s) from previous load",
        ledger.deletes.len(),
        ledger.unhides.len(),
        ledger.unloads.len(),
        ledger.late.len()
    ));
    with(|p| apply_leftovers(p, ledger, now));
    total
}

/// At DLL load: resumes any unconfirmed map-object cleanup persisted by a previous
/// load in this same game process (discarding ledgers from earlier processes).
pub fn load_leftovers(m: &Mod) {
    let dir = m.data_dir();
    if dir.as_os_str().is_empty() {
        return;
    }
    let _ = load_leftovers_from(m, &dir.join(CLEANUP_LEDGER), std::process::id(), Instant::now());
}

/// Checks whether `g` still identifies our script-owned object of `model`.
/// `Some(false)` means the guid was recycled for another model/entity type/owner.
/// `None` means a native probe transiently failed and identity is uncertain.
fn same_owned_object(m: &Mod, g: Guid, model: u64) -> Option<bool> {
    if world::model_of(m, g)? != model {
        return Some(false);
    }
    let a = Args::new().guid(g);
    if m.call(n::GET_ENTITY_TYPE, &a)?.int() != 3 {
        return Some(false);
    }
    if !m.call(n::DOES_ENTITY_BELONG_TO_THIS_SCRIPT, &Args::new().guid(g).bool(false))?.bool() {
        return Some(false);
    }
    Some(true)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeleteStep {
    /// Engine confirmed entity is gone (or guid now belongs to a different entity).
    ConfirmedGone,
    /// Cleanup still pending confirmation or bounded retry.
    Keep,
    /// Exhausted bounded retry attempts or max age.
    Exhausted,
}

fn step_delete(m: &Mod, pd: &mut PendingDelete, now: Instant) -> DeleteStep {
    match world::existence(m, pd.guid) {
        Some(false) => return DeleteStep::ConfirmedGone,
        None => {
            if now.duration_since(pd.queued_at) >= DELETE_MAX_AGE {
                return DeleteStep::Exhausted;
            }
            // Never pull an existing AGAIN_AFTER retry deadline backwards on a transient probe miss.
            pd.next_try = pd.next_try.max(now + CLEANUP_RETRY_AFTER);
            return DeleteStep::Keep;
        }
        Some(true) => {}
    }
    match same_owned_object(m, pd.guid, pd.model) {
        Some(false) => return DeleteStep::ConfirmedGone,
        None => {
            if now.duration_since(pd.queued_at) >= DELETE_MAX_AGE {
                return DeleteStep::Exhausted;
            }
            pd.next_try = pd.next_try.max(now + CLEANUP_RETRY_AFTER);
            return DeleteStep::Keep;
        }
        Some(true) => {}
    }
    if now < pd.next_try {
        return DeleteStep::Keep;
    }
    if pd.ask_attempts >= DELETE_MAX_ATTEMPTS
        || pd.fail_attempts >= DELETE_FAIL_MAX_ATTEMPTS
        || now.duration_since(pd.queued_at) >= DELETE_MAX_AGE
    {
        return DeleteStep::Exhausted;
    }
    match world::try_delete_object(m, pd.guid, now) {
        world::DeleteObjectOutcome::Asked => {
            pd.last_ask = Some(now);
            pd.cooldown_until = Some(now + world::DeleteLedger::AGAIN_AFTER);
            pd.ask_attempts = pd.ask_attempts.saturating_add(1);
            pd.next_try = now + world::DeleteLedger::AGAIN_AFTER;
            if world::existence(m, pd.guid) == Some(false) {
                DeleteStep::ConfirmedGone
            } else {
                DeleteStep::Keep
            }
        }
        world::DeleteObjectOutcome::Throttled => {
            pd.last_ask = Some(now);
            if pd.cooldown_until.is_none_or(|until| now >= until) {
                pd.cooldown_until = Some(now + world::DeleteLedger::AGAIN_AFTER);
            }
            pd.next_try = pd.next_try.max(now + CLEANUP_RETRY_AFTER);
            if now.duration_since(pd.queued_at) >= DELETE_MAX_AGE {
                DeleteStep::Exhausted
            } else {
                DeleteStep::Keep
            }
        }
        world::DeleteObjectOutcome::Failed => {
            pd.fail_attempts = pd.fail_attempts.saturating_add(1);
            pd.next_try = now + delete_fail_delay(pd.fail_attempts);
            if pd.fail_attempts >= DELETE_FAIL_MAX_ATTEMPTS
                || now.duration_since(pd.queued_at) >= DELETE_MAX_AGE
            {
                DeleteStep::Exhausted
            } else {
                DeleteStep::Keep
            }
        }
    }
}

fn start_delete(m: &Mod, pending: &mut Vec<PendingDelete>, g: Guid, model: u64, now: Instant) {
    if let Some(existing) = pending.iter_mut().find(|d| d.guid == g) {
        if matches!(step_delete(m, existing, now), DeleteStep::ConfirmedGone | DeleteStep::Exhausted) {
            pending.retain(|d| d.guid != g);
        }
        return;
    }
    let mut pd = PendingDelete::new(g, model, now);
    if matches!(step_delete(m, &mut pd, now), DeleteStep::Keep) {
        push_pending_delete(pending, pd);
    }
}

/// The game's call takes the hide's sphere as (place, radius) and a last flag
/// that is read as "apply now" when 0 (title+0x3C06B50, 0x3C35A10).
fn hide(m: &Mod, h: &HideSpec) -> bool {
    m.call(n::CREATE_MODEL_HIDE_EXCLUDING_SCRIPT_OBJECTS, &Args::new().vector(v3(h.pos)).float(h.radius).u64(h.model).int(0))
        .is_some()
}

fn unhide(m: &Mod, h: &HideSpec) -> bool {
    m.call(n::REMOVE_MODEL_HIDE, &Args::new().vector(v3(h.pos)).float(h.radius).u64(h.model).int(0))
        .is_some()
}

/// Which entries to ask for now: the nearest of those wanted, as many as
/// there is room for and at most `budget`. `wanted` is (index, distance).
pub(crate) fn pick(mut wanted: Vec<(usize, f32)>, room: usize, budget: usize) -> Vec<usize> {
    wanted.sort_by(|a, b| a.1.total_cmp(&b.1));
    wanted.into_iter().take(room.min(budget)).map(|(i, _)| i).collect()
}

/// Whether an object at `d` metres with this `distance` is wanted (`shown`:
/// it is in the game now, and stays a little farther).
pub(crate) fn in_reach(d: f32, distance: f32, shown: bool) -> bool {
    d <= distance + if shown { KEEP_BEYOND } else { 0.0 }
}

fn dist(a: [f32; 3], b: Vector3) -> f32 {
    ((a[0] - b.x).powi(2) + (a[1] - b.y).powi(2) + (a[2] - b.z).powi(2)).sqrt()
}

fn v3(a: [f32; 3]) -> Vector3 {
    Vector3::new(a[0], a[1], a[2])
}

/// Slots as title+0x4C129C0 reads them (as `held` makes its objects); the
/// last is the id box's type. Returns whether `CREATE_OBJECT` ran (`Some`).
fn create_object(m: &Mod, s: &Spec) -> bool {
    let args = Args::new().u64(s.model).vector(v3(s.pos)).bool(false).bool(false).bool(false).bool(false).bool(false)
        .int(0).u64(0).u64(world::ID_BOX);
    m.call(n::CREATE_OBJECT, &args).is_some()
}

/// Ensures grown-model boxes and (when `s.solid`) solid collision boxes are prepared
/// before `CREATE_OBJECT`. Returns [`crate::own_models::SolidStatus::RefusedPlacement`]
/// if a keyed model has no verified keyed shape (never falling back to stock placement).
fn prepare_solid_default(m: &Mod, s: &Spec) -> crate::own_models::SolidStatus {
    // A grown shape's boxes first: an object keeps the box it was made with.
    let (grown, grown_solid) = crate::own_models::fit_model(m, s.model);
    if crate::own_models::is_keyed(s.model) && !grown {
        m.log(&format!("map objects: {:016x} has no verified keyed shape; placement refused", s.model));
        return crate::own_models::SolidStatus::RefusedPlacement;
    }
    if !s.solid {
        return crate::own_models::SolidStatus::Ready;
    }
    if grown {
        return grown_solid;
    }
    // A stock model placed solid: collision from its own boxes (placed objects have none).
    crate::own_models::solid_stock(m, s.model)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AskOutcome {
    /// `CREATE_OBJECT` ran and the entry transitioned to `State::Asked`.
    Asked,
    /// Collision installation or `CREATE_OBJECT` is transiently pending: stay in `State::Loading`.
    Pending,
    /// Timed out waiting for collision or `CREATE_OBJECT`, or refused unverified keyed model: moved to `State::Wait`.
    TimedOut,
}

fn try_ask_entry(
    m: &Mod,
    entry: &mut Entry,
    now: Instant,
    load_since: Instant,
    prepare_solid: &mut impl FnMut(&Mod, &Spec) -> crate::own_models::SolidStatus,
) -> AskOutcome {
    let spec = entry.spec;
    let prep = prepare_solid(m, &spec);
    if prep == crate::own_models::SolidStatus::RefusedPlacement {
        entry.solid_state = SolidState::Refused;
        entry.state = State::Wait(now + RETRY_AFTER);
        return AskOutcome::TimedOut;
    }
    let solid_state = if spec.solid {
        match prep {
            crate::own_models::SolidStatus::Ready => SolidState::Ready,
            crate::own_models::SolidStatus::Pending => {
                entry.solid_state = SolidState::Pending;
                if now.duration_since(load_since) > LOAD_FOR {
                    m.log(&format!(
                        "map objects: [{}] {:016x} solid collision not ready in {} s",
                        entry.owner,
                        spec.model,
                        LOAD_FOR.as_secs()
                    ));
                    entry.state = State::Wait(now + RETRY_AFTER);
                    return AskOutcome::TimedOut;
                }
                return AskOutcome::Pending;
            }
            crate::own_models::SolidStatus::Refused | crate::own_models::SolidStatus::RefusedPlacement => {
                SolidState::Refused
            }
        }
    } else {
        SolidState::NotRequested
    };
    if !create_object(m, &spec) {
        entry.solid_state = solid_state;
        if now.duration_since(load_since) > LOAD_FOR {
            entry.state = State::Wait(now + RETRY_AFTER);
            return AskOutcome::TimedOut;
        }
        return AskOutcome::Pending;
    }
    entry.solid_state = solid_state;
    entry.state = State::Asked { at: now, pos: spec.pos };
    AskOutcome::Asked
}

fn closest(m: &Mod, s: &Spec) -> Option<Guid> {
    let args = Args::new().vector(v3(s.pos)).float(FIND_WITHIN).u64(s.model).bool(false).bool(false).bool(false);
    Some(m.call(n::GET_CLOSEST_OBJECT_OF_TYPE, &args)?.guid())
}

/// Where the game has `g`, if it says.
fn at(m: &Mod, g: Guid) -> Option<Vector3> {
    game::coords(m, g)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Site {
    Empty,
    /// Only a recently deleted object of ours stands within [`FIND_WITHIN`]: retry next look.
    Deleting,
    Occupied,
}

fn classify_site(
    closest_guid: Option<Guid>,
    closest_pos: impl FnOnce(Guid) -> Option<Vector3>,
    target_pos: [f32; 3],
    shown: &[Guid],
    doomed: &[Guid],
) -> Site {
    match closest_guid {
        Some(g) if g == Guid::NONE || shown.contains(&g) => Site::Empty,
        Some(g) if doomed.contains(&g) => {
            if closest_pos(g).is_some_and(|v| dist(target_pos, v) > FIND_WITHIN) {
                Site::Empty
            } else {
                Site::Deleting
            }
        }
        Some(g) => {
            if closest_pos(g).is_some_and(|v| dist(target_pos, v) > FIND_WITHIN) {
                Site::Empty
            } else {
                Site::Occupied
            }
        }
        None => Site::Occupied,
    }
}

/// Nothing of `s`'s model within [`FIND_WITHIN`] of its place, other than the map's own objects
/// (`shown`) of other entries: only then is an object asked for there, so what turns up
/// afterwards is the one asked for and never another feature's prop. If the closest object is one
/// of ours currently being deleted (`doomed`), wait one look rather than taking a 5 s backoff.
fn site_status(m: &Mod, s: &Spec, shown: &[Guid], doomed: &[Guid]) -> Site {
    classify_site(closest(m, s), |g| at(m, g), s.pos, shown, doomed)
}

/// The object made for `s`, once the game has it: ours, an object of its model, loose, near its
/// place, and none of `taken` (which includes both `Shown` and doomed/deleting guids).
fn made(m: &Mod, s: &Spec, taken: &[Guid]) -> Option<Guid> {
    let g = closest(m, s)?;
    if g == Guid::NONE || taken.contains(&g) {
        return None;
    }
    let a = Args::new().guid(g);
    (dist(s.pos, at(m, g)?) <= FIND_WITHIN
        && world::model_of(m, g)? == s.model
        && m.call(n::GET_ENTITY_TYPE, &a)?.int() == 3
        && m.call(n::DOES_ENTITY_BELONG_TO_THIS_SCRIPT, &Args::new().guid(g).bool(false))?.bool()
        && m.call(n::GET_ENTITY_ATTACHED_TO, &a)?.guid() == Guid::NONE)
        .then_some(g)
}

/// An object model, not a person's or a car's. `None`: the game didn't say.
fn object_model(m: &Mod, model: u64) -> Option<bool> {
    let one = Args::new().u64(model);
    Some(!m.call(n::IS_MODEL_A_PED, &one)?.bool() && !m.call(n::IS_MODEL_A_VEHICLE, &one)?.bool())
}

/// Another request of the same model near entry `me` still open (asked, an earlier entry
/// loading, or given up on but maybe still coming): the two could find each other's object.
/// Loading entries only hold back later ones, so neighbours that load together go in turn.
fn crowded(p: &Placer, look: &[usize], me: usize) -> bool {
    crowded_in(&p.entries, look, &p.late, me)
}

/// `look`: the entries to compare with; every open request is among them.
fn crowded_in(entries: &[Entry], look: &[usize], late: &[(Spec, Instant)], me: usize) -> bool {
    let s = &entries[me].spec;
    let near = |model: u64, pos: [f32; 3]| model == s.model && dist(pos, v3(s.pos)) <= 2.0 * FIND_WITHIN;
    look.iter().any(|&i| {
        let e = &entries[i];
        i != me
            && match e.state {
                State::Asked { pos, .. } => near(e.spec.model, pos),
                State::Loading(_) if i < me => near(e.spec.model, e.spec.pos),
                _ => false,
            }
    }) || late.iter().any(|(o, _)| near(o.model, o.pos))
}

fn unload_model(m: &Mod, model: u64) -> bool {
    m.call(n::SET_MODEL_AS_NO_LONGER_NEEDED, &Args::new().u64(model)).is_some()
}

fn apply_mission(m: &Mod, g: Guid) -> bool {
    m.call(n::SET_ENTITY_AS_MISSION_ENTITY, &Args::new().guid(g).bool(true).bool(true)).is_some()
}

/// Moves an existing object with exact native slot counts (`SET_ENTITY_COORDS_NO_OFFSET`: 8 slots `v v i i i f`).
fn apply_coords(m: &Mod, g: Guid, pos: [f32; 3]) -> bool {
    m.call(
        n::SET_ENTITY_COORDS_NO_OFFSET,
        &Args::new()
            .guid(g)
            .vector(v3(pos))
            .bool(false)
            .bool(false)
            .int(0)
            .float(0.0),
    )
    .is_some()
}

fn apply_rotation(m: &Mod, g: Guid, rot: [f32; 3]) -> bool {
    world::try_set_rotation(m, g, v3(rot))
}

fn apply_frozen(m: &Mod, g: Guid, frozen: bool) -> bool {
    m.call(n::FREEZE_ENTITY_POSITION, &Args::new().guid(g).bool(frozen)).is_some()
}

/// `SET_ENTITY_COLLISION(Entity, bool, bool, bool)` (5 slots `v i i i`).
fn apply_solid(m: &Mod, g: Guid, solid: bool) -> bool {
    m.call(
        n::SET_ENTITY_COLLISION,
        &Args::new().guid(g).bool(solid).bool(false).bool(false),
    )
    .is_some()
}

/// Puts a new object exactly where and how its entry says, and keeps the
/// game from tidying it away. Returns `(confirmed_frozen, confirmed_solid, failed_components)`.
fn settle(m: &Mod, g: Guid, s: &Spec) -> (Option<bool>, Option<bool>, DirtyProps) {
    let mission_ok = apply_mission(m, g);
    let coords_ok = apply_coords(m, g, s.pos);
    let rot_ok = apply_rotation(m, g, s.rotation);
    let frozen_ok = apply_frozen(m, g, s.frozen);
    let solid_ok = apply_solid(m, g, s.solid);
    let dirty = DirtyProps {
        mission: !mission_ok,
        coords: !coords_ok,
        rotation: !rot_ok,
        frozen: !frozen_ok,
        solid: !solid_ok,
    };
    (frozen_ok.then_some(s.frozen), solid_ok.then_some(s.solid), dirty)
}

fn move_retry_delay(failures: u8) -> Duration {
    let shift = u32::from(failures.saturating_sub(1).min(4));
    let factor = 1u32 << shift;
    MOVE_RETRY_BASE.saturating_mul(factor).min(MOVE_RETRY_MAX)
}

/// The models map files and `prop.set` place, each once.
pub(crate) fn models() -> Vec<u64> {
    with(|p| {
        let mut out: Vec<u64> = p.entries.iter().map(|e| e.spec.model).collect();
        out.sort_unstable();
        out.dedup();
        out
    })
}

/// Drains script-queued removals (retaining any unconfirmed cleanup for bounded retry)
/// and applies bounded in-place moves every frame so dynamic gates and live editors feel
/// immediate without stalling frames or silently losing refused native updates.
fn flush_pending(m: &Mod, p: &mut Placer, now: Instant) {
    if !p.pending_deletes.is_empty() {
        let mut budget = ASK_A_LOOK * 8;
        p.pending_deletes.retain_mut(|pd| {
            if budget == 0 || pd.last_ask.is_some() || now < pd.next_try {
                return true;
            }
            budget -= 1;
            match step_delete(m, pd, now) {
                DeleteStep::ConfirmedGone => false,
                DeleteStep::Keep => true,
                DeleteStep::Exhausted => {
                    m.log(&format!(
                        "map objects: could not confirm deletion of {:016x} after {} attempt(s)",
                        pd.model, pd.total_attempts()
                    ));
                    false
                }
            }
        });
    }
    if !p.pending_unloads.is_empty() {
        let mut budget = UNLOAD_A_FRAME;
        let mut drop_indices = Vec::new();
        for i in 0..p.pending_unloads.len() {
            if budget == 0 {
                break;
            }
            let model = p.pending_unloads[i].model;
            if model_in_use(p, model, None) {
                drop_indices.push(i);
                continue;
            }
            if now < p.pending_unloads[i].next_try {
                continue;
            }
            budget -= 1;
            if unload_model(m, model) {
                drop_indices.push(i);
            } else {
                let u = &mut p.pending_unloads[i];
                u.attempts = u.attempts.saturating_add(1);
                u.next_try = now + CLEANUP_RETRY_AFTER;
                if u.attempts >= CLEANUP_MAX_ATTEMPTS || now.duration_since(u.queued_at) >= CLEANUP_MAX_AGE {
                    m.log(&format!(
                        "map objects: could not release model {:016x} after {} attempt(s)",
                        u.model, u.attempts
                    ));
                    drop_indices.push(i);
                }
            }
        }
        for i in drop_indices.into_iter().rev() {
            p.pending_unloads.swap_remove(i);
        }
    }
    if !p.pending_unhides.is_empty() {
        let mut budget = HIDE_A_LOOK;
        let hides = &mut p.hides;
        let leaving = &p.leaving;
        p.pending_unhides.retain_mut(|uh| {
            if adopt_active_hide(hides, leaving, uh.spec, now) {
                return false;
            }
            if budget == 0 || now < uh.next_try {
                return true;
            }
            budget -= 1;
            if unhide(m, &uh.spec) {
                false
            } else {
                uh.attempts = uh.attempts.saturating_add(1);
                uh.next_try = now + CLEANUP_RETRY_AFTER;
                if uh.attempts >= CLEANUP_MAX_ATTEMPTS || now.duration_since(uh.queued_at) >= CLEANUP_MAX_AGE {
                    m.log(&format!(
                        "map objects: could not restore stock model hide {:016x} after {} attempt(s)",
                        uh.spec.model, uh.attempts
                    ));
                    false
                } else {
                    true
                }
            }
        });
    }
    if !p.pending_moves {
        return;
    }
    if p.live_dirty {
        rebuild_live(p);
    }
    let live_len = p.live.len();
    if live_len == 0 {
        p.pending_moves = false;
        p.move_from = 0;
        return;
    }
    let mut any_retryable = false;
    let mut any_due = false;
    for &i in &p.live {
        let e = &p.entries[i];
        if e.dirty.any() && e.dirty_failures < MOVE_MAX_ATTEMPTS {
            any_retryable = true;
            if e.dirty_retry_at.is_none_or(|at| now >= at) {
                any_due = true;
                break;
            }
        }
    }
    if !any_retryable {
        p.pending_moves = false;
        return;
    }
    if !any_due {
        return;
    }
    let Some(me) = game::player_ped(m).and_then(|ped| game::coords(m, ped)) else {
        return;
    };
    let start = p.move_from % live_len;
    let mut moved = 0usize;
    let mut any_left = false;
    let mut advanced = 0usize;
    for k in 0..live_len {
        let pos = (start + k) % live_len;
        let i = p.live[pos];
        let e = &mut p.entries[i];
        if !e.dirty.any() || e.dirty_failures >= MOVE_MAX_ATTEMPTS {
            advanced = k + 1;
            continue;
        }
        let State::Shown { guid, mut frozen, mut solid } = e.state else {
            e.dirty.clear();
            e.dirty_retry_at = None;
            e.dirty_failures = 0;
            advanced = k + 1;
            continue;
        };
        if e.dirty_retry_at.is_some_and(|at| now < at) {
            any_left = true;
            advanced = k + 1;
            continue;
        }
        if moved >= MOVE_A_FRAME {
            any_left = true;
            break;
        }
        moved += 1;
        advanced = k + 1;
        if !in_reach(dist(e.spec.pos, me), e.spec.distance, true) {
            start_delete(m, &mut p.pending_deletes, guid, e.spec.model, now);
            e.state = State::Away;
            e.solid_state = SolidState::NotRequested;
            e.dirty.clear();
            e.dirty_retry_at = None;
            e.dirty_failures = 0;
            continue;
        }
        match world::existence(m, guid) {
            Some(false) => {
                e.state = State::Away;
                e.solid_state = SolidState::NotRequested;
                e.dirty.clear();
                e.dirty_retry_at = None;
                e.dirty_failures = 0;
                continue;
            }
            None => {
                e.dirty_failures = e.dirty_failures.saturating_add(1);
                if e.dirty_failures >= MOVE_MAX_ATTEMPTS {
                    m.log(&format!(
                        "map objects: [{}] could not apply pending update for {:016x} after {} attempt(s)",
                        e.owner, e.spec.model, e.dirty_failures
                    ));
                    e.dirty_retry_at = None;
                } else {
                    e.dirty_retry_at = Some(now + move_retry_delay(e.dirty_failures));
                    any_left = true;
                }
                continue;
            }
            Some(true) => {}
        }
        match same_owned_object(m, guid, e.spec.model) {
            Some(false) => {
                e.state = State::Away;
                e.solid_state = SolidState::NotRequested;
                e.dirty.clear();
                e.dirty_retry_at = None;
                e.dirty_failures = 0;
                continue;
            }
            None => {
                e.dirty_failures = e.dirty_failures.saturating_add(1);
                if e.dirty_failures >= MOVE_MAX_ATTEMPTS {
                    m.log(&format!(
                        "map objects: [{}] could not apply pending update for {:016x} after {} attempt(s)",
                        e.owner, e.spec.model, e.dirty_failures
                    ));
                    e.dirty_retry_at = None;
                } else {
                    e.dirty_retry_at = Some(now + move_retry_delay(e.dirty_failures));
                    any_left = true;
                }
                continue;
            }
            Some(true) => {}
        }
        if e.dirty.mission && apply_mission(m, guid) {
            e.dirty.mission = false;
        }
        if e.dirty.coords && apply_coords(m, guid, e.spec.pos) {
            e.dirty.coords = false;
        }
        if e.dirty.rotation && apply_rotation(m, guid, e.spec.rotation) {
            e.dirty.rotation = false;
        }
        if e.dirty.frozen {
            if frozen == Some(e.spec.frozen) {
                e.dirty.frozen = false;
            } else if apply_frozen(m, guid, e.spec.frozen) {
                frozen = Some(e.spec.frozen);
                e.dirty.frozen = false;
            }
        }
        if e.dirty.solid {
            if solid == Some(e.spec.solid) {
                e.dirty.solid = false;
            } else if apply_solid(m, guid, e.spec.solid) {
                solid = Some(e.spec.solid);
                e.dirty.solid = false;
            }
        }
        e.state = State::Shown { guid, frozen, solid };
        if e.dirty.any() {
            e.dirty_failures = e.dirty_failures.saturating_add(1);
            if e.dirty_failures >= MOVE_MAX_ATTEMPTS {
                m.log(&format!(
                    "map objects: [{}] could not apply pending update for {:016x} after {} attempt(s)",
                    e.owner, e.spec.model, e.dirty_failures
                ));
                e.dirty_retry_at = None;
            } else {
                e.dirty_retry_at = Some(now + move_retry_delay(e.dirty_failures));
                any_left = true;
            }
        } else {
            e.dirty_retry_at = None;
            e.dirty_failures = 0;
        }
    }
    p.move_from = (start + advanced) % live_len;
    p.pending_moves = any_left;
}

/// Applies queued script prop updates each frame, and looks at all entries
/// every [`LOOK_EVERY`]: makes, finds, keeps and removes.
/// Server-placed props whose owning resource is listed in `defer_server_owners`
/// (its resource bundle is still downloading) stay in `Away` until it arrives or times out.
pub fn tick(m: &Mod, now: Instant, defer_server_owners: &[String]) {
    with(|p| {
        flush_pending(m, p, now);
        if p.looked.is_some_and(|at| now.duration_since(at) < LOOK_EVERY)
            || (p.entries.is_empty()
                && p.hides.is_empty()
                && p.leaving.is_empty()
                && p.late.is_empty()
                && p.pending_deletes.is_empty()
                && p.pending_unhides.is_empty()
                && p.pending_unloads.is_empty())
        {
            return;
        }
        p.looked = Some(now);
        look(m, p, now, defer_server_owners);
    });
}

fn look(m: &Mod, p: &mut Placer, now: Instant, defer_server_owners: &[String]) {
    look_with(m, p, now, defer_server_owners, prepare_solid_default);
}

fn look_with(
    m: &Mod,
    p: &mut Placer,
    now: Instant,
    defer_server_owners: &[String],
    mut prepare_solid: impl FnMut(&Mod, &Spec) -> crate::own_models::SolidStatus,
) {
    // Confirm or retry pending deletes (bounded round-robin probes + identity checks)
    // before checking sites or late spawns.
    if !p.pending_deletes.is_empty() {
        let len = p.pending_deletes.len();
        let start = p.delete_from % len;
        let probes = len.min(CHECK_A_LOOK);
        let mut drop_indices = Vec::new();
        for k in 0..probes {
            let idx = (start + k) % len;
            // For unasked deletes still in retry backoff, wait until `next_try` rather than
            // probing every 200 ms and sliding `next_try` forward.
            if p.pending_deletes[idx].last_ask.is_none() && now < p.pending_deletes[idx].next_try {
                continue;
            }
            match step_delete(m, &mut p.pending_deletes[idx], now) {
                DeleteStep::ConfirmedGone => drop_indices.push(idx),
                DeleteStep::Keep => {}
                DeleteStep::Exhausted => {
                    let pd = p.pending_deletes[idx];
                    m.log(&format!(
                        "map objects: could not confirm deletion of {:016x} after {} attempt(s)",
                        pd.model, pd.total_attempts()
                    ));
                    drop_indices.push(idx);
                }
            }
        }
        if !drop_indices.is_empty() {
            drop_indices.sort_unstable();
            for idx in drop_indices.into_iter().rev() {
                p.pending_deletes.swap_remove(idx);
            }
        }
        p.delete_from = if p.pending_deletes.is_empty() {
            0
        } else {
            (start + probes) % p.pending_deletes.len()
        };
    }
    // Hides: the leaving ones taken back (unless an active hide still owns the same spec),
    // then the rest kept near the player.
    let me = game::player_ped(m).and_then(|ped| game::coords(m, ped));
    let mut budget = HIDE_A_LOOK;
    let leaving = p.leaving.clone();
    let active_specs: Vec<HideSpec> = p
        .hides
        .iter()
        .filter(|h| is_active_hide(h, &leaving))
        .map(|h| h.spec)
        .collect();
    let mut adopted_specs = Vec::new();
    let mut failed_leaving_unhides = Vec::new();
    p.hides.retain(|h| {
        if is_active_hide(h, &leaving) {
            return true;
        }
        if h.made.is_some() {
            if active_specs.contains(&h.spec) {
                adopted_specs.push(h.spec);
                return false;
            }
            if budget == 0 {
                return true;
            }
            budget -= 1;
            if !unhide(m, &h.spec) {
                failed_leaving_unhides.push(h.spec);
            }
        }
        false
    });
    for spec in adopted_specs {
        let _ = adopt_active_hide(&mut p.hides, &leaving, spec, now);
    }
    for spec in failed_leaving_unhides {
        if !adopt_active_hide(&mut p.hides, &leaving, spec, now) {
            push_pending_unhide(&mut p.pending_unhides, PendingUnhide::failed_once(spec, now));
        }
    }
    let count = p.hides.len();
    let mut looked = 0;
    while looked < count && budget > 0 {
        let i = (p.hide_from + looked) % count;
        looked += 1;
        let spec = p.hides[i].spec;
        let made = p.hides[i].made;
        let near = me.is_some_and(|me| dist(spec.pos, me) <= spec.radius + HIDE_RANGE);
        match hide_step(made, near, now) {
            HideStep::Nothing => continue,
            HideStep::Apply => {
                budget -= 1;
                if hide(m, &spec) {
                    p.hides[i].made = Some(now);
                }
            }
            HideStep::Refresh => {
                budget -= 1;
                if unhide(m, &spec) {
                    if hide(m, &spec) {
                        p.hides[i].made = Some(now);
                    } else {
                        p.hides[i].made = None;
                    }
                }
            }
            HideStep::Withdraw => {
                let shared_live = p.hides.iter().enumerate().any(|(j, other)| {
                    j != i && other.spec == spec && other.made.is_some() && is_active_hide(other, &leaving)
                });
                if shared_live {
                    p.hides[i].made = None;
                } else {
                    budget -= 1;
                    if unhide(m, &spec) {
                        p.hides[i].made = None;
                    }
                }
            }
        }
    }
    p.hide_from = if count == 0 { 0 } else { (p.hide_from + looked) % count };
    // Leaving entries: their objects go, a few a look.
    if !p.leaving.is_empty() {
        let leaving = std::mem::take(&mut p.leaving);
        let mut gone = 0;
        let mut late = Vec::new();
        let mut deleting = Vec::new();
        let mut models = Vec::new();
        p.entries.retain(|e| {
            if !e.map_leaving(&leaving) {
                return true;
            }
            match e.state {
                State::Shown { guid, .. } => {
                    if gone >= ASK_A_LOOK * 8 {
                        return true;
                    }
                    gone += 1;
                    deleting.push((guid, e.spec.model));
                }
                // An object may still turn up for it: it's deleted then.
                State::Asked { pos, .. } => {
                    late.push((Spec { pos, ..e.spec }, now));
                    models.push(e.spec.model);
                }
                State::Loading(_) => models.push(e.spec.model),
                _ => {}
            }
            false
        });
        for (guid, model) in deleting {
            start_delete(m, &mut p.pending_deletes, guid, model, now);
        }
        p.grid_dirty = true;
        p.live_dirty = true;
        p.script_dirty = true;
        p.server_dirty = true;
        for model in models {
            queue_unload(&mut p.pending_unloads, model, now);
        }
        p.late.extend(late);
        p.leaving = leaving
            .into_iter()
            .filter(|l| {
                let l = std::slice::from_ref(l);
                p.entries.iter().any(|e| e.map_leaving(l))
                    || p.hides.iter().any(|h| h.key.is_none() && leaves(l, &h.owner, h.generation))
            })
            .collect();
    }
    // Objects that turned up for requests given up on: bounded probe sweep per look.
    if !p.late.is_empty() {
        p.late.retain(|(_, since)| now.duration_since(*since) < LATE_FOR);
        let len = p.late.len();
        if len > 0 {
            if p.live_dirty {
                rebuild_live(p);
            }
            let mut taken: Vec<Guid> = p
                .live
                .iter()
                .filter_map(|&i| p.entries[i].state.guid())
                .chain(p.pending_deletes.iter().map(|d| d.guid))
                .collect();
            let start = p.late_from % len;
            let probes = len.min(LATE_A_LOOK);
            let mut remove = Vec::new();
            for k in 0..probes {
                let idx = (start + k) % len;
                let (spec, _) = p.late[idx];
                if let Some(g) = made(m, &spec, &taken) {
                    start_delete(m, &mut p.pending_deletes, g, spec.model, now);
                    taken.push(g);
                    remove.push(idx);
                }
            }
            if !remove.is_empty() {
                remove.sort_unstable();
                for idx in remove.into_iter().rev() {
                    p.late.swap_remove(idx);
                }
            }
            p.late_from = if p.late.is_empty() {
                0
            } else {
                (start + probes) % p.late.len()
            };
        }
    }
    let Some(me) = me else { return };
    if p.grid_dirty || p.live_dirty {
        index(p);
    }
    let look = near(p, me);
    let len = look.len();
    // Shown: still there (a few a look), still wanted.
    let mut checked = 0;
    for k in 0..len {
        let i = look[(p.check_from + k) % len.max(1)];
        let e = &mut p.entries[i];
        let State::Shown { guid, .. } = e.state else { continue };
        if !in_reach(dist(e.spec.pos, me), e.spec.distance, true) {
            start_delete(m, &mut p.pending_deletes, guid, e.spec.model, now);
            e.state = State::Away;
            e.solid_state = SolidState::NotRequested;
            e.dirty.clear();
            e.dirty_retry_at = None;
            e.dirty_failures = 0;
        } else if checked < CHECK_A_LOOK {
            checked += 1;
            if world::existence(m, guid) == Some(false) {
                e.state = State::Away;
                e.solid_state = SolidState::NotRequested;
                e.dirty.clear();
                e.dirty_retry_at = None;
                e.dirty_failures = 0;
            }
        }
    }
    p.check_from = (p.check_from + CHECK_A_LOOK) % len.max(1);
    let faded_in = world::screen_faded_in(m);
    // Asked or loading: found, loaded, or given up for a while. Asks this look, all told: at
    // most ASK_A_LOOK (rotated via `load_from` so pending entries cannot starve ready siblings).
    let mut busy = 0;
    let mut asks = 0;
    let load_start = if len == 0 { 0 } else { p.load_from % len };
    let mut last_load_pos = None;
    for k in 0..len {
        let pos = (load_start + k) % len;
        let i = look[pos];
        let spec = p.entries[i].spec;
        match p.entries[i].state {
            State::Asked { at, pos } => {
                let asked_spec = Spec { pos, ..spec };
                let taken: Vec<Guid> = look
                    .iter()
                    .filter_map(|&j| p.entries[j].state.guid())
                    .chain(p.pending_deletes.iter().map(|d| d.guid))
                    .collect();
                if let Some(g) = made(m, &asked_spec, &taken) {
                    if !in_reach(dist(spec.pos, me), spec.distance, true) {
                        start_delete(m, &mut p.pending_deletes, g, spec.model, now);
                        p.entries[i].state = State::Away;
                        p.entries[i].solid_state = SolidState::NotRequested;
                        p.entries[i].dirty.clear();
                        p.entries[i].dirty_retry_at = None;
                        p.entries[i].dirty_failures = 0;
                    } else {
                        let (frozen, solid, dirty) = settle(m, g, &spec);
                        p.entries[i].state = State::Shown {
                            guid: g,
                            frozen,
                            solid,
                        };
                        p.entries[i].dirty = dirty;
                        if dirty.any() {
                            p.entries[i].dirty_failures = 1;
                            p.entries[i].dirty_retry_at = Some(now + move_retry_delay(1));
                            p.pending_moves = true;
                        } else {
                            p.entries[i].dirty_retry_at = None;
                            p.entries[i].dirty_failures = 0;
                        }
                    }
                    if !model_in_use_in(&p.entries, &look, spec.model, Some(i)) && !unload_model(m, spec.model) {
                        push_pending_unload(&mut p.pending_unloads, PendingUnload::failed_once(spec.model, now));
                    }
                } else if now.duration_since(at) > MAKE_FOR {
                    m.log(&format!("map objects: [{}] {:016x} at {:?} not found {} s after asking", p.entries[i].owner, spec.model, pos, MAKE_FOR.as_secs()));
                    p.late.push((asked_spec, now));
                    p.entries[i].state = State::Wait(now + RETRY_AFTER);
                    if !model_in_use_in(&p.entries, &look, spec.model, Some(i)) && !unload_model(m, spec.model) {
                        push_pending_unload(&mut p.pending_unloads, PendingUnload::failed_once(spec.model, now));
                    }
                } else {
                    busy += 1;
                }
            }
            State::Loading(since) => {
                if !in_reach(dist(spec.pos, me), spec.distance, false) {
                    // Gone out of reach while it loaded.
                    p.entries[i].state = State::Away;
                    p.entries[i].solid_state = SolidState::NotRequested;
                    if !model_in_use_in(&p.entries, &look, spec.model, Some(i)) && !unload_model(m, spec.model) {
                        push_pending_unload(&mut p.pending_unloads, PendingUnload::failed_once(spec.model, now));
                    }
                } else if !faded_in || asks >= ASK_A_LOOK || crowded(p, &look, i) {
                    // Its turn comes at a later look.
                    busy += 1;
                } else if world::load_model(m, spec.model) {
                    last_load_pos = Some(pos);
                    let shown: Vec<Guid> =
                        look.iter().filter_map(|&j| p.entries[j].state.guid()).collect();
                    let doomed: Vec<Guid> = p.pending_deletes.iter().map(|d| d.guid).collect();
                    match site_status(m, &spec, &shown, &doomed) {
                        Site::Empty => match try_ask_entry(m, &mut p.entries[i], now, since, &mut prepare_solid) {
                            AskOutcome::Asked | AskOutcome::Pending => {
                                asks += 1;
                                busy += 1;
                            }
                            AskOutcome::TimedOut => {
                                asks += 1;
                                if !model_in_use_in(&p.entries, &look, spec.model, Some(i)) && !unload_model(m, spec.model) {
                                    push_pending_unload(&mut p.pending_unloads, PendingUnload::failed_once(spec.model, now));
                                }
                            }
                        },
                        Site::Deleting if now.duration_since(since) <= LOAD_FOR => {
                            asks += 1;
                            busy += 1;
                        }
                        Site::Deleting | Site::Occupied => {
                            p.entries[i].state = State::Wait(now + RETRY_AFTER);
                            if !model_in_use_in(&p.entries, &look, spec.model, Some(i)) && !unload_model(m, spec.model) {
                                push_pending_unload(&mut p.pending_unloads, PendingUnload::failed_once(spec.model, now));
                            }
                        }
                    }
                } else if now.duration_since(since) > LOAD_FOR {
                    m.log(&format!("map objects: [{}] {:016x} not loaded in {} s", p.entries[i].owner, spec.model, LOAD_FOR.as_secs()));
                    p.entries[i].state = State::Wait(now + RETRY_AFTER);
                    if !model_in_use_in(&p.entries, &look, spec.model, Some(i)) && !unload_model(m, spec.model) {
                        push_pending_unload(&mut p.pending_unloads, PendingUnload::failed_once(spec.model, now));
                    }
                } else {
                    busy += 1;
                }
            }
            State::Wait(until) if now >= until => {
                p.entries[i].state = State::Away;
                p.entries[i].solid_state = SolidState::NotRequested;
            }
            _ => {}
        }
    }
    if let Some(pos) = last_load_pos {
        p.load_from = (pos + 1) % len.max(1);
    }
    // Wanted and not in the game: the nearest, within the room left.
    if faded_in {
        let shown_now = look
            .iter()
            .filter(|&&i| matches!(p.entries[i].state, State::Shown { .. }))
            .count();
        let wanted: Vec<(usize, f32)> = look
            .iter()
            .map(|&i| (i, &p.entries[i]))
            .filter(|(_, e)| {
                e.state == State::Away
                    && !(e.is_server_prop() && defer_server_owners.iter().any(|o| o == &e.owner))
            })
            .map(|(i, e)| (i, dist(e.spec.pos, me)))
            .filter(|&(i, d)| in_reach(d, p.entries[i].spec.distance, false))
            .collect();
        let room = SHOWN_MAX.saturating_sub(shown_now + busy + p.pending_deletes.len() + p.late.len());
        let doomed: Vec<Guid> = p.pending_deletes.iter().map(|d| d.guid).collect();
        for i in pick(wanted, room, ASK_A_LOOK.saturating_sub(asks)) {
            let spec = p.entries[i].spec;
            // Only this entry is refused; one the game didn't answer for is tried again later.
            match (world::model_validity(m, spec.model), object_model(m, spec.model)) {
                (Some(true), Some(true)) => {}
                (Some(false), _) => {
                    m.log(&format!("map objects: [{}] the game has no model {:016x}", p.entries[i].owner, spec.model));
                    p.entries[i].state = State::Refused;
                    continue;
                }
                (_, Some(false)) => {
                    m.log(&format!("map objects: [{}] {:016x} is a person's or a car's model, not an object's", p.entries[i].owner, spec.model));
                    p.entries[i].state = State::Refused;
                    continue;
                }
                _ => {
                    p.entries[i].state = State::Wait(now + RETRY_AFTER);
                    continue;
                }
            }
            // Never beside an open request of the same model, never where something of it stands.
            if crowded(p, &look, i) {
                continue;
            }
            let shown: Vec<Guid> =
                look.iter().filter_map(|&j| p.entries[j].state.guid()).collect();
            match site_status(m, &spec, &shown, &doomed) {
                Site::Empty => {}
                Site::Deleting => continue,
                Site::Occupied => {
                    p.entries[i].state = State::Wait(now + RETRY_AFTER);
                    continue;
                }
            }
            p.entries[i].state = State::Loading(now);
            if world::load_model(m, spec.model) {
                if matches!(try_ask_entry(m, &mut p.entries[i], now, now, &mut prepare_solid), AskOutcome::TimedOut)
                    && !model_in_use_in(&p.entries, &look, spec.model, Some(i))
                    && !unload_model(m, spec.model)
                {
                    push_pending_unload(&mut p.pending_unloads, PendingUnload::failed_once(spec.model, now));
                }
            }
        }
    }
    // In play from now on: only entries this look went through can have come into play.
    p.live = look.into_iter().filter(|&i| in_play(p.entries[i].state)).collect();
}

fn format_status(p: &Placer) -> String {
    // entries, shown, loading, asked, waiting, refused, hides, solid_pending, solid_refused
    let mut by: std::collections::BTreeMap<&str, [usize; 9]> = Default::default();
    for h in &p.hides {
        by.entry(h.owner.as_str()).or_default()[6] += usize::from(h.made.is_some());
    }
    for e in &p.entries {
        let c = by.entry(e.owner.as_str()).or_default();
        c[0] += 1;
        match e.solid_state {
            SolidState::Pending => c[7] += 1,
            SolidState::Refused => c[8] += 1,
            SolidState::NotRequested | SolidState::Ready => {}
        }
        c[match e.state {
            State::Shown { .. } => 1,
            State::Loading(_) => 2,
            State::Asked { .. } => 3,
            State::Wait(_) => 4,
            State::Refused => 5,
            State::Away => continue,
        }] += 1;
    }
    if by.is_empty() {
        return "map objects: none".to_owned();
    }
    by.iter()
        .map(|(o, c)| {
            let solid_note = if c[7] > 0 || c[8] > 0 {
                format!(" ({} solid pending, {} solid refused)", c[7], c[8])
            } else {
                String::new()
            };
            format!(
                "map objects: [{o}] {} entries, {} in the game, {} loading, {} asked for, {} waiting, {} refused{solid_note}; {} hides in the game",
                c[0], c[1], c[2], c[3], c[4], c[5], c[6]
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What `mod sixm maps` shows: entries and objects in the game, by resource.
pub fn status() -> String {
    with(|p| format_status(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = r#"{"version":1,"objects":[{"model":"0x29d36e3922988b3d","pos":[10,20,30],"rotation":[0,0,90],"solid":true,"frozen":true,"distance":150}],"hide":[{"model":"0x2222222222222222","pos":[1,2,3],"radius":1}]}"#;

    #[test]
    fn a_map_file_is_read_as_the_server_checks_it() {
        let (objects, hides) = parse(ONE).unwrap();
        assert_eq!(objects, vec![Spec { model: 0x29d3_6e39_2298_8b3d, pos: [10.0, 20.0, 30.0], rotation: [0.0, 0.0, 90.0], solid: true, frozen: true, distance: 150.0 }]);
        assert_eq!(hides, vec![HideSpec { model: 0x2222_2222_2222_2222, pos: [1.0, 2.0, 3.0], radius: 1.0 }]);
        assert_eq!(parse(r#"{"version":1,"hide":[]}"#), Some((vec![], vec![])));
        assert_eq!(parse(r#"{"version":1}"#), Some((vec![], vec![])));
        for bad in [
            ONE.replace("\"version\":1", "\"version\":2"),
            ONE.replace("0x29d36e3922988b3d", "0x29d36e39"),
            ONE.replace("0x29d36e3922988b3d", "0x0000000000000000"),
            ONE.replace("[10,20,30]", "[10,20]"),
            ONE.replace("[10,20,30]", "[10,20,300000]"),
            ONE.replace("[0,0,90]", "[0,0,400]"),
            ONE.replace("\"distance\":150", "\"distance\":0.5"),
            ONE.replace("\"solid\":true", "\"solid\":1"),
            ONE.replace("\"radius\":1", "\"radius\":30"),
            ONE.replace("\"radius\":1", "\"radius\":0.05"),
            ONE.replace("0x2222222222222222", "2222222222222222"),
            ONE.replace("\"hide\":[", "\"hide\":{\"x\":[").replace("}]}", "}]}}"),
            "not json".to_owned(),
        ] {
            assert_eq!(parse(&bad), None, "{bad}");
        }
    }

    #[test]
    fn the_nearest_wanted_are_asked_for_within_room_and_budget() {
        let wanted = vec![(0, 50.0), (1, 5.0), (2, 20.0), (3, 1.0)];
        assert_eq!(pick(wanted.clone(), 10, 2), vec![3, 1]);
        assert_eq!(pick(wanted.clone(), 1, 4), vec![3]);
        assert!(pick(wanted, 0, 4).is_empty());
    }

    #[test]
    fn a_shown_object_stays_a_little_beyond_its_distance() {
        assert!(in_reach(100.0, 100.0, false));
        assert!(!in_reach(101.0, 100.0, false));
        assert!(in_reach(120.0, 100.0, true));
        assert!(!in_reach(100.0 + KEEP_BEYOND + 1.0, 100.0, true));
    }

    #[test]
    fn a_hide_is_kept_fresh_near_the_player_and_taken_back_beyond() {
        let t = Instant::now();
        let later = t + HIDE_REFRESH;
        assert_eq!(hide_step(None, true, t), HideStep::Apply);
        assert_eq!(hide_step(None, false, t), HideStep::Nothing);
        assert_eq!(hide_step(Some(t), true, t + Duration::from_millis(500)), HideStep::Nothing);
        assert_eq!(hide_step(Some(t), true, later), HideStep::Refresh);
        assert_eq!(hide_step(Some(t), false, t), HideStep::Withdraw);
    }

    #[test]
    fn a_restart_replaces_and_a_stop_removes_only_what_was_there() {
        let spec = Spec { model: 1, pos: [0.0; 3], rotation: [0.0; 3], solid: true, frozen: true, distance: 10.0 };
        let entry = |owner: &str, generation| Entry { owner: owner.into(), origin: Origin::MapFile { generation }, spec, state: State::Away, dirty: DirtyProps::default(), dirty_retry_at: None, dirty_failures: 0, solid_state: SolidState::NotRequested };
        let mut p = Placer { entries: vec![entry("a", 1), entry("a", 2), entry("b", 1)], ..Default::default() };
        // Stopped: what "a" has now goes.
        retire(&mut p, "a");
        assert!(leaves(&p.leaving, "a", 1) && leaves(&p.leaving, "a", 2) && !leaves(&p.leaving, "b", 1));
        // Stopped again, then started again before the sweep (as load does: retire, then the
        // new start): the new start stays, and nothing is listed twice.
        retire(&mut p, "a");
        p.entries.push(entry("a", 3));
        assert!(!leaves(&p.leaving, "a", 3));
        assert_eq!(p.leaving.len(), 2, "{:?}", p.leaving);
    }

    #[test]
    fn neighbours_of_one_model_go_in_turn() {
        let now = Instant::now();
        let spec = |x: f32, model: u64| Spec { model, pos: [x, 0.0, 0.0], rotation: [0.0; 3], solid: true, frozen: true, distance: 100.0 };
        let entry = |x: f32, model: u64, state: State| Entry { owner: "r".into(), origin: Origin::MapFile { generation: 1 }, spec: spec(x, model), state, dirty: DirtyProps::default(), dirty_retry_at: None, dirty_failures: 0, solid_state: SolidState::NotRequested };
        // Two loading side by side: the first goes, the second waits for it.
        let e = vec![entry(0.0, 7, State::Loading(now)), entry(1.0, 7, State::Loading(now))];
        assert!(!crowded_in(&e, &(0..e.len()).collect::<Vec<_>>(), &[], 0));
        assert!(crowded_in(&e, &(0..e.len()).collect::<Vec<_>>(), &[], 1));
        // An asked one holds back every neighbour; another model or a far one doesn't.
        let e = vec![entry(0.0, 7, State::Away), entry(1.0, 7, State::Asked { at: now, pos: [1.0, 0.0, 0.0] }), entry(1.0, 8, State::Away), entry(9.0, 7, State::Away)];
        assert!(crowded_in(&e, &(0..e.len()).collect::<Vec<_>>(), &[], 0));
        assert!(!crowded_in(&e, &(0..e.len()).collect::<Vec<_>>(), &[], 2));
        assert!(!crowded_in(&e, &(0..e.len()).collect::<Vec<_>>(), &[], 3));
        // A given-up request may still bring its object: it holds back too.
        let e = vec![entry(0.0, 7, State::Away)];
        assert!(crowded_in(&e, &(0..e.len()).collect::<Vec<_>>(), &[(spec(0.5, 7), now)], 0));
        assert!(!crowded_in(&e, &(0..e.len()).collect::<Vec<_>>(), &[(spec(0.5, 8), now)], 0));
    }

    #[test]
    fn a_look_goes_through_near_entries_and_those_in_play_only() {
        let at = |x: f32, y: f32| Spec { model: 1, pos: [x, y, 0.0], rotation: [0.0; 3], solid: true, frozen: true, distance: 150.0 };
        let mut p = Placer::default();
        // A 100 km line of entries 50 m apart: 2001 of them.
        for k in 0..=2000 {
            p.entries.push(Entry { owner: "a".into(), origin: Origin::MapFile { generation: 1 }, spec: at(k as f32 * 50.0, 0.0), state: State::Away, dirty: DirtyProps::default(), dirty_retry_at: None, dirty_failures: 0, solid_state: SolidState::NotRequested });
        }
        // One shown far behind the player: still looked at, to be taken away.
        p.entries[2000].state = State::Shown { guid: Guid::default(), frozen: Some(true), solid: Some(true) };
        index(&mut p);
        let look = near(&p, v3([10_000.0, 0.0, 0.0]));
        assert!(look.contains(&2000), "in play");
        assert!(look.contains(&200) && look.contains(&197) && look.contains(&203), "within reach");
        // Nothing within reach is left out, and far entries are not gone through.
        let reach = |i: usize| (p.entries[i].spec.pos[0] - 10_000.0).abs() <= p.reach;
        assert!((0..p.entries.len()).filter(|&i| reach(i)).all(|i| look.contains(&i)));
        assert!(look.len() < 40, "{}", look.len());
        assert!(look.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn script_model_hash_accepts_sixteen_hex_with_or_without_prefix() {
        assert_eq!(parse_script_model("0x29d36e3922988b3d"), Some(0x29d3_6e39_2298_8b3d));
        assert_eq!(parse_script_model("0X29D36E3922988B3D"), Some(0x29d3_6e39_2298_8b3d));
        assert_eq!(parse_script_model("29d36e3922988b3d"), Some(0x29d3_6e39_2298_8b3d));
        for bad in ["", "0x", "0x0000000000000000", "0000000000000000", "0x29d36e39", "29d36e3922988b3g", " 29d36e3922988b3d", "+29d36e3922988b3"] {
            assert_eq!(parse_script_model(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn script_prop_updates_in_place_and_model_change_retires_old() {
        let now = Instant::now();
        let mut p = Placer::default();
        let s1 = Spec::new(0x1111, [10.0, 20.0, 30.0], [0.0, 0.0, 0.0], true, true, 150.0).unwrap();
        p.set_script_prop("hq", IdRef::Text("gate"), s1, now).unwrap();
        index(&mut p);
        assert_eq!(p.entries.len(), 1);
        let guid = Guid { low: 42, high: 7 };
        p.entries[0].state = State::Shown { guid, frozen: Some(true), solid: Some(true) };
        p.entries[0].solid_state = SolidState::Ready;

        // Identical values are a pure no-op: no dirty flags, no dirty grid rebuild.
        p.set_script_prop("hq", IdRef::Text("gate"), s1, now).unwrap();
        assert!(!p.entries[0].dirty.any());
        assert!(!p.pending_moves);
        assert!(!p.grid_dirty);
        assert!(!p.live_dirty);

        // Moving/rotating/toggling solid with the same model updates in place without retiring guid.
        let s2 = Spec::new(0x1111, [14.0, 20.0, 30.0], [0.0, 0.0, 90.0], false, true, 150.0).unwrap();
        p.set_script_prop("hq", IdRef::Text("gate"), s2, now).unwrap();
        assert_eq!(p.entries[0].state, State::Shown { guid, frozen: Some(true), solid: Some(true) });
        assert_eq!(p.entries[0].spec, s2);
        assert!(p.entries[0].dirty.coords && p.entries[0].dirty.rotation && p.entries[0].dirty.solid);
        assert!(!p.entries[0].dirty.frozen);
        assert!(p.pending_moves);
        assert!(p.pending_deletes.is_empty());
        assert!(!p.grid_dirty, "same 128 m cell keeps grid valid");
        assert!(!p.live_dirty);

        // Moving across a 128 m cell boundary marks grid dirty for look(), never live_dirty.
        let s3 = Spec::new(0x1111, [200.0, 20.0, 30.0], [0.0, 0.0, 90.0], true, true, 150.0).unwrap();
        p.set_script_prop("hq", IdRef::Text("gate"), s3, now).unwrap();
        assert!(p.grid_dirty);
        assert!(!p.live_dirty, "cell crossing must not force per-frame live/grid rebuild");

        // Changing only streaming distance updates grid_dirty without spurious dirty flags.
        p.entries[0].dirty.clear();
        p.pending_moves = false;
        p.grid_dirty = false;
        let s3b = Spec::new(0x1111, [200.0, 20.0, 30.0], [0.0, 0.0, 90.0], true, true, 250.0).unwrap();
        p.set_script_prop("hq", IdRef::Text("gate"), s3b, now).unwrap();
        assert!(p.grid_dirty);
        assert!(!p.entries[0].dirty.any());
        assert!(!p.pending_moves);

        // Changing model retires the old Guid cleanly and resets entry to Away.
        let s4 = Spec::new(0x2222, [200.0, 20.0, 30.0], [0.0, 0.0, 0.0], true, true, 250.0).unwrap();
        p.set_script_prop("hq", IdRef::Text("gate"), s4, now).unwrap();
        assert_eq!(p.entries[0].state, State::Away);
        assert!(!p.entries[0].dirty.any());
        assert_eq!(p.pending_deletes.iter().map(|d| (d.guid, d.model)).collect::<Vec<_>>(), vec![(guid, 0x1111)]);
    }

    #[test]
    fn moving_asked_script_prop_preserves_original_spawn_pos_for_lookup_and_late_sweep() {
        let now = Instant::now();
        let mut p = Placer::default();
        let origin = [10.0, 20.0, 30.0];
        let s1 = Spec::new(0x1111, [10.0, 20.0, 30.0], [0.0; 3], true, true, 100.0).unwrap();
        p.set_script_prop("hq", IdRef::Number(1), s1, now).unwrap();
        p.entries[0].state = State::Asked { at: now, pos: origin };

        // Script moves the prop before CREATE_OBJECT finishes.
        let moved = Spec::new(0x1111, [50.0, 60.0, 30.0], [0.0, 0.0, 45.0], true, true, 100.0).unwrap();
        p.set_script_prop("hq", IdRef::Number(1), moved, now).unwrap();
        assert_eq!(p.entries[0].state, State::Asked { at: now, pos: origin });
        assert_eq!(p.entries[0].spec, moved);

        // Clearing while Asked schedules late-object deletion at `origin`, not `moved.pos`.
        assert!(p.clear_script_prop("hq", IdRef::Number(1), now));
        assert!(p.entries.is_empty());
        assert_eq!(p.late.len(), 1);
        assert_eq!(p.late[0].0.pos, origin);
        assert_eq!(p.pending_unloads.iter().map(|u| u.model).collect::<Vec<_>>(), vec![0x1111]);
    }

    #[test]
    fn script_props_and_hides_stay_isolated_from_map_files_and_respect_caps() {
        let now = Instant::now();
        let mut p = Placer::default();
        let map_spec = Spec::new(0xaaaa, [0.0; 3], [0.0; 3], true, true, 100.0).unwrap();
        let map_hide = HideSpec::new(0xbbbb, [0.0; 3], 2.0).unwrap();
        p.entries.push(Entry { owner: "hq".into(), origin: Origin::MapFile { generation: 1 }, spec: map_spec, state: State::Away, dirty: DirtyProps::default(), dirty_retry_at: None, dirty_failures: 0, solid_state: SolidState::NotRequested });
        p.hides.push(Hide { owner: "hq".into(), generation: 1, key: None, spec: map_hide, made: Some(now) });

        // Adding a script prop and script hide on the same resource.
        let s = Spec::new(0x1111, [5.0, 5.0, 5.0], [0.0; 3], true, true, 100.0).unwrap();
        let h = HideSpec::new(0x2222, [5.0, 5.0, 5.0], 1.5).unwrap();
        p.set_script_prop("hq", IdRef::Text("a"), s, now).unwrap();
        p.set_script_hide("hq", IdRef::Text("h"), h, now).unwrap();
        p.hides.last_mut().unwrap().made = Some(now);

        // Map-file retire never touches script entries or script hides.
        retire(&mut p, "hq");
        assert!(leaves(&p.leaving, "hq", 1));
        assert!(!leaves(&p.leaving, "hq", 0));

        // Changing an active script hide queues unhide of the old sphere; re-adding cancels it.
        let h2 = HideSpec::new(0x2222, [6.0, 5.0, 5.0], 2.0).unwrap();
        p.set_script_hide("hq", IdRef::Text("h"), h2, now).unwrap();
        assert_eq!(p.pending_unhides.iter().map(|u| u.spec).collect::<Vec<_>>(), vec![h]);
        assert!(p.hides.last().unwrap().made.is_none());
        p.set_script_hide("hq", IdRef::Text("h_again"), h, now).unwrap();
        assert!(p.pending_unhides.is_empty(), "re-adding a queued hide cancels its stale unhide");

        // Releasing script state clears only script props/hides, keeping map-file entries intact.
        p.release_script("hq", now);
        assert_eq!(p.entries.len(), 1);
        assert!(p.entries[0].is_map_file());
        assert_eq!(p.hides.len(), 1);
        assert!(p.hides[0].key.is_none());

        // Per-resource script hide cap (64) enforced, updating existing id allowed.
        for i in 0..SCRIPT_HIDES_PER_RESOURCE as i64 {
            p.set_script_hide("r1", IdRef::Number(i), h, now).unwrap();
        }
        assert!(p.set_script_hide("r1", IdRef::Number(999), h, now).is_err());
        assert!(p.set_script_hide("r1", IdRef::Number(0), h2, now).is_ok());
        assert!(p.clear_script_hide("r1", IdRef::Number(0), now));
        assert!(p.set_script_hide("r1", IdRef::Number(999), h, now).is_ok());
    }

    #[test]
    fn script_props_enforce_per_resource_and_global_caps() {
        let now = Instant::now();
        let mut p = Placer::default();
        let s = Spec::new(0x1111, [1.0, 2.0, 3.0], [0.0; 3], true, true, 100.0).unwrap();
        let s2 = Spec::new(0x1111, [2.0, 2.0, 3.0], [0.0; 3], true, true, 100.0).unwrap();
        for owner in ["r0", "r1", "r2", "r3"] {
            for i in 0..SCRIPT_PER_RESOURCE as i64 {
                p.set_script_prop(owner, IdRef::Number(i), s, now).unwrap();
            }
            // Resource cap reached: new id fails, updating existing id succeeds.
            assert!(p.set_script_prop(owner, IdRef::Number(9999), s, now).is_err());
            assert!(p.set_script_prop(owner, IdRef::Number(0), s2, now).is_ok());
        }
        // Global cap (4 * 512 = 2048) reached: a fifth resource cannot add a new prop.
        assert!(p.set_script_prop("r4", IdRef::Number(0), s, now).is_err());
        // Clearing one opens room for another resource.
        assert!(p.clear_script_prop("r0", IdRef::Number(0), now));
        assert!(p.set_script_prop("r4", IdRef::Number(0), s, now).is_ok());
    }

    #[test]
    fn site_classification_defers_doomed_guids_without_treating_as_occupied() {
        let g_shown = Guid { low: 1, high: 0 };
        let g_doomed = Guid { low: 2, high: 0 };
        let g_foreign = Guid { low: 3, high: 0 };
        let pos = [10.0, 20.0, 30.0];
        let near_v = Some(v3([10.5, 20.0, 30.0]));
        let far_v = Some(v3([20.0, 20.0, 30.0]));

        assert_eq!(classify_site(Some(Guid::NONE), |_| None, pos, &[], &[]), Site::Empty);
        assert_eq!(classify_site(Some(g_shown), |_| near_v, pos, &[g_shown], &[]), Site::Empty);
        assert_eq!(classify_site(Some(g_doomed), |_| near_v, pos, &[], &[g_doomed]), Site::Deleting);
        assert_eq!(classify_site(Some(g_doomed), |_| far_v, pos, &[], &[g_doomed]), Site::Empty);
        assert_eq!(classify_site(Some(g_foreign), |_| near_v, pos, &[], &[g_doomed]), Site::Occupied);
        assert_eq!(classify_site(Some(g_foreign), |_| far_v, pos, &[], &[]), Site::Empty);
        assert_eq!(classify_site(None, |_| None, pos, &[], &[]), Site::Occupied);
    }

    #[test]
    fn model_unload_waits_while_sibling_is_loading_or_asked_and_dedups_queue() {
        let now = Instant::now();
        let mut p = Placer::default();
        let s = Spec::new(0x1111, [1.0, 2.0, 3.0], [0.0; 3], true, true, 100.0).unwrap();
        p.set_script_prop("hq", IdRef::Number(1), s, now).unwrap();
        p.set_script_prop("hq", IdRef::Number(2), s, now).unwrap();
        p.entries[0].state = State::Loading(now);
        p.entries[1].state = State::Asked { at: now, pos: s.pos };
        index(&mut p);

        assert!(model_in_use(&p, 0x1111, Some(0)), "entry 1 is still Asked");
        assert!(model_in_use(&p, 0x1111, Some(1)), "entry 0 is still Loading");
        assert!(!model_in_use(&p, 0x2222, None));

        // Clearing entry 0 queues model 0x1111 once, while entry 1 still keeps it in use.
        assert!(p.clear_script_prop("hq", IdRef::Number(1), now));
        assert_eq!(p.pending_unloads.iter().map(|u| u.model).collect::<Vec<_>>(), vec![0x1111]);
        assert!(model_in_use(&p, 0x1111, None));

        // Clearing entry 1 does not duplicate 0x1111 in pending_unloads, and now it is free to unload.
        assert!(p.clear_script_prop("hq", IdRef::Number(2), now));
        assert_eq!(p.pending_unloads.iter().map(|u| u.model).collect::<Vec<_>>(), vec![0x1111]);
        assert!(!model_in_use(&p, 0x1111, None));
    }

    #[test]
    fn clear_script_prop_updates_script_idx_and_live_in_place_on_swap_remove() {
        let now = Instant::now();
        let mut p = Placer::default();
        let s = Spec::new(0x1111, [1.0, 2.0, 3.0], [0.0; 3], true, true, 100.0).unwrap();
        // Mix map entries and script props so swap_remove moves a live script entry into the hole.
        p.entries.push(Entry { owner: "map".into(), origin: Origin::MapFile { generation: 1 }, spec: s, state: State::Away, dirty: DirtyProps::default(), dirty_retry_at: None, dirty_failures: 0, solid_state: SolidState::NotRequested });
        p.set_script_prop("hq", IdRef::Text("first"), s, now).unwrap();
        p.set_script_prop("hq", IdRef::Text("second"), s, now).unwrap();
        let g1 = Guid { low: 1, high: 0 };
        let g2 = Guid { low: 2, high: 0 };
        p.entries[1].state = State::Shown { guid: g1, frozen: Some(true), solid: Some(true) };
        p.entries[2].state = State::Shown { guid: g2, frozen: Some(true), solid: Some(true) };
        index(&mut p);

        assert!(p.clear_script_prop("hq", IdRef::Text("first"), now));
        assert!(!p.script_dirty, "single clear must not trigger full rescan");
        assert!(!p.live_dirty, "single clear must keep live indices consistent in place");
        assert_eq!(p.script_idx, vec![1]);
        assert_eq!(p.live, vec![1]);
        assert_eq!(p.entries[1].client_key().map(|k| IdRef::Text("second").is(k)), Some(true));
        assert_eq!(p.pending_deletes.iter().map(|d| d.guid).collect::<Vec<_>>(), vec![g1]);

        // Clearing the relocated entry succeeds via the updated script_idx.
        assert!(p.clear_script_prop("hq", IdRef::Text("second"), now));
        assert!(p.script_idx.is_empty());
        assert!(p.live.is_empty());
        assert_eq!(p.pending_deletes.iter().map(|d| d.guid).collect::<Vec<_>>(), vec![g1, g2]);
    }

    #[test]
    fn wait_state_resets_only_when_moved_beyond_find_within() {
        let now = Instant::now();
        let mut p = Placer::default();
        let s1 = Spec::new(0x1111, [10.0, 20.0, 30.0], [0.0; 3], true, true, 100.0).unwrap();
        p.set_script_prop("hq", IdRef::Text("a"), s1, now).unwrap();
        let until = now + RETRY_AFTER;
        p.entries[0].state = State::Wait(until);

        // Micro-nudge within FIND_WITHIN (2.0 m) cannot bypass RETRY_AFTER.
        let nudge = Spec::new(0x1111, [10.5, 20.0, 30.0], [0.0; 3], true, true, 100.0).unwrap();
        p.set_script_prop("hq", IdRef::Text("a"), nudge, now).unwrap();
        assert_eq!(p.entries[0].state, State::Wait(until));

        // Moving strictly past FIND_WITHIN resets Wait to Away so the new spot can spawn.
        let far = Spec::new(0x1111, [15.0, 20.0, 30.0], [0.0; 3], true, true, 100.0).unwrap();
        p.set_script_prop("hq", IdRef::Text("a"), far, now).unwrap();
        assert_eq!(p.entries[0].state, State::Away);
    }

    #[test]
    fn spec_and_hide_validate_bounds_in_f64_before_casting_to_f32() {
        // Values that would round inside the range if truncated to f32 first must be rejected.
        assert!(Spec::new(1, [100_000.003, 0.0, 0.0], [0.0; 3], true, true, 100.0).is_err());
        assert!(Spec::new(1, [0.0; 3], [0.0, 0.0, 360.00001], true, true, 100.0).is_err());
        assert!(Spec::new(1, [0.0; 3], [0.0; 3], true, true, 0.99999998).is_err());
        assert!(Spec::new(1, [0.0; 3], [0.0; 3], true, true, 1000.00003).is_err());
        assert!(Spec::new(1, [f64::NAN, 0.0, 0.0], [0.0; 3], true, true, 100.0).is_err());
        assert!(Spec::new(1, [f64::INFINITY, 0.0, 0.0], [0.0; 3], true, true, 100.0).is_err());
        assert!(HideSpec::new(1, [100_000.003, 0.0, 0.0], 1.0).is_err());
        assert!(HideSpec::new(1, [0.0; 3], 0.099999998).is_err());
        assert!(HideSpec::new(1, [0.0; 3], 25.0000009).is_err());
        // Exact boundary values succeed.
        assert!(Spec::new(1, [-100_000.0, 100_000.0, 0.0], [-360.0, 360.0, 0.0], true, true, 1.0).is_ok());
        assert!(Spec::new(1, [0.0; 3], [0.0; 3], true, true, 1000.0).is_ok());
        assert!(HideSpec::new(1, [100_000.0, -100_000.0, 0.0], 0.1).is_ok());
        assert!(HideSpec::new(1, [0.0; 3], 25.0).is_ok());
    }

    #[test]
    fn shared_global_caps_block_script_props_at_all_and_hides_at_hides_max() {
        let now = Instant::now();
        let mut p = Placer::default();
        let map_spec = Spec::new(0xaaaa, [0.0; 3], [0.0; 3], true, true, 100.0).unwrap();
        let map_hide = HideSpec::new(0xbbbb, [0.0; 3], 1.0).unwrap();

        // Fill HIDES_MAX with map-file hides: script hide must be rejected until room opens.
        p.hides.reserve(HIDES_MAX);
        for _ in 0..HIDES_MAX {
            p.hides.push(Hide { owner: "m".into(), generation: 1, key: None, spec: map_hide, made: None });
        }
        assert!(p.set_script_hide("s", IdRef::Text("h"), map_hide, now).is_err());
        p.hides.pop();
        assert!(p.set_script_hide("s", IdRef::Text("h"), map_hide, now).is_ok());

        // Fill ALL with map-file entries: script prop must be rejected without rescanning when leaving is empty.
        p.entries.reserve(ALL);
        for _ in 0..ALL {
            p.entries.push(Entry { owner: "m".into(), origin: Origin::MapFile { generation: 1 }, spec: map_spec, state: State::Away, dirty: DirtyProps::default(), dirty_retry_at: None, dirty_failures: 0, solid_state: SolidState::NotRequested });
        }
        assert!(p.set_script_prop("s", IdRef::Text("p"), map_spec, now).is_err());
        p.entries.pop();
        assert!(p.set_script_prop("s", IdRef::Text("p"), map_spec, now).is_ok());
    }

    #[test]
    fn server_props_stay_isolated_from_client_and_map_entries_across_swap_remove_and_snapshots() {
        let now = Instant::now();
        let mut p = Placer::default();
        let s1 = Spec::new(0x1111, [1.0, 2.0, 3.0], [0.0; 3], true, true, 150.0).unwrap();
        let s2 = Spec::new(0x2222, [4.0, 5.0, 6.0], [0.0, 0.0, 45.0], true, true, 150.0).unwrap();

        p.entries.push(Entry {
            owner: "hq".into(),
            origin: Origin::MapFile { generation: 1 },
            spec: s1,
            state: State::Away,
            dirty: DirtyProps::default(),
            dirty_retry_at: None,
            dirty_failures: 0,
            solid_state: SolidState::NotRequested,
        });
        p.set_script_prop("hq", IdRef::Number(1), s1, now).unwrap();
        p.set_server_prop("hq", 1, s1, now).unwrap();
        p.set_server_prop("hq", 2, s2, now).unwrap();
        let g_srv1 = Guid { low: 10, high: 0 };
        let g_srv2 = Guid { low: 20, high: 0 };
        p.entries[2].state = State::Shown { guid: g_srv1, frozen: Some(true), solid: Some(true) };
        p.entries[3].state = State::Shown { guid: g_srv2, frozen: Some(true), solid: Some(true) };
        index(&mut p);

        // Removing a client script prop never touches the server prop with numeric id 1 (and patches server_idx!).
        assert!(p.clear_script_prop("hq", IdRef::Number(1), now));
        assert!(!p.server_dirty);
        assert_eq!(p.server_idx.len(), 2);
        assert_eq!(p.entries[p.server_idx[0]].server_id(), Some(1));
        assert_eq!(p.entries[p.server_idx[1]].server_id(), Some(2));

        // Client release_script and map retire never touch server props.
        p.set_script_prop("hq", IdRef::Number(7), s1, now).unwrap();
        p.release_script("hq", now);
        retire(&mut p, "hq");
        assert_eq!(p.entries.iter().filter(|e| e.is_server_prop()).count(), 2);

        // Snapshot retain prunes missing server prop #1 without flickering kept #2.
        let keep = std::collections::HashSet::from([2u64]);
        assert!(p.retain_server_props(&keep, now));
        assert_eq!(p.pending_deletes.iter().map(|d| d.guid).collect::<Vec<_>>(), vec![g_srv1]);
        assert_eq!(p.entries.iter().filter(|e| e.is_server_prop()).count(), 1);
        assert_eq!(
            p.entries.iter().find(|e| e.is_server_prop()).and_then(Entry::server_id),
            Some(2)
        );

        // Removing the last server prop retires its guid cleanly.
        assert!(p.remove_server_prop(2, now));
        assert_eq!(p.pending_deletes.iter().map(|d| d.guid).collect::<Vec<_>>(), vec![g_srv1, g_srv2]);
        assert_eq!(p.entries.iter().filter(|e| e.is_server_prop()).count(), 0);
        // Map file entry stays untouched.
        assert_eq!(p.entries.iter().filter(|e| e.is_map_file()).count(), 1);
    }

    #[test]
    fn server_props_enforce_separate_caps_from_client_props_and_validate_wire_items() {
        let now = Instant::now();
        let mut p = Placer::default();
        let s = Spec::new(0x1111, [1.0, 2.0, 3.0], [0.0; 3], true, true, 150.0).unwrap();
        for i in 1..=(SERVER_PER_RESOURCE as u64) {
            p.set_server_prop("roadblocks", i, s, now).unwrap();
        }
        assert!(p.set_server_prop("roadblocks", 9999, s, now).is_err());
        // Client script on the same resource still has its own 512-prop quota.
        assert!(p.set_script_prop("roadblocks", IdRef::Number(1), s, now).is_ok());

        let good = serde_json::json!({
            "id": 5, "r": "cones", "m": "0x00000000000000b2",
            "p": [1.0, 2.0, 3.0], "rot": [0.0, 0.0, 90.0],
            "s": true, "f": true, "d": 150.0
        });
        assert!(parse_server_item(&good).is_some());
        for bad in [
            serde_json::json!({"id": 0, "r": "cones", "m": "0x00000000000000b2", "p": [0,0,0], "rot": [0,0,0], "s": true, "f": true, "d": 150}),
            serde_json::json!({"id": 1, "r": "", "m": "0x00000000000000b2", "p": [0,0,0], "rot": [0,0,0], "s": true, "f": true, "d": 150}),
            serde_json::json!({"id": 1, "r": "bad\nname", "m": "0x00000000000000b2", "p": [0,0,0], "rot": [0,0,0], "s": true, "f": true, "d": 150}),
            serde_json::json!({"id": 1, "r": "cones", "m": "0x0000000000000000", "p": [0,0,0], "rot": [0,0,0], "s": true, "f": true, "d": 150}),
            serde_json::json!({"id": 1, "r": "cones", "m": "0x00000000000000b2", "p": [200000,0,0], "rot": [0,0,0], "s": true, "f": true, "d": 150}),
        ] {
            assert!(parse_server_item(&bad).is_none(), "{bad}");
        }
        // Reassigning an existing server prop's owner cannot bypass SERVER_PER_RESOURCE.
        p.set_server_prop("other", 5000, s, now).unwrap();
        assert!(p.set_server_prop("roadblocks", 5000, s, now).is_err());
    }

    #[test]
    fn staged_full_cap_snapshot_prunes_before_inserting_and_solid_false_to_true_recreates() {
        let now = Instant::now();
        let mut p = Placer::default();
        let s = Spec::new(0x1111, [1.0, 2.0, 3.0], [0.0; 3], true, true, 150.0).unwrap();
        // Fill resource to full 512 cap with IDs 1..=512.
        for i in 1..=(SERVER_PER_RESOURCE as u64) {
            p.set_server_prop("roadblocks", i, s, now).unwrap();
        }
        // Stage a replacement snapshot with brand-new IDs 1001..=1512 (full cap replacement).
        let mut staged = std::collections::BTreeMap::new();
        for i in 1001..=(1000 + SERVER_PER_RESOURCE as u64) {
            stage_server_item(&mut staged, i, "roadblocks", s).unwrap();
        }
        // Prune first, then upsert — must end with all 512 new props (never 0!).
        let keep: std::collections::HashSet<u64> = staged.keys().copied().collect();
        p.retain_server_props(&keep, now);
        for (id, (owner, spec)) in staged {
            p.set_server_prop(&owner, id, spec, now).unwrap();
        }
        assert_eq!(p.entries.iter().filter(|e| e.is_server_prop()).count(), SERVER_PER_RESOURCE);
        assert!(p.entries.iter().all(|e| e.server_id().is_some_and(|id| id >= 1001)));

        // Non-solid spawn (solid_state == NotRequested) flipped to solid == true retires old guid so ask() installs collision.
        let mut p2 = Placer::default();
        let ghost = Spec::new(0x1111, [1.0, 2.0, 3.0], [0.0; 3], false, true, 150.0).unwrap();
        p2.set_script_prop("hq", IdRef::Text("wall"), ghost, now).unwrap();
        let g = Guid { low: 77, high: 0 };
        p2.entries[0].state = State::Shown { guid: g, frozen: Some(true), solid: Some(false) };
        p2.entries[0].solid_state = SolidState::NotRequested;
        p2.set_script_prop("hq", IdRef::Text("wall"), s, now).unwrap();
        assert_eq!(p2.entries[0].state, State::Away);
        assert_eq!(p2.pending_deletes.iter().map(|d| d.guid).collect::<Vec<_>>(), vec![g]);
    }

    // --- Mock-Mod integration tests for cleanup confirmation/retry, move durability, and solid receipts ---

    mod native_harness {
        use super::*;
        use std::cell::RefCell;
        use std::collections::{HashMap, HashSet};
        use std::ffi::{c_char, c_void};
        use larp_mod_api::{Api, CommandFn, RawPad, RawRow, ScriptStartFn, TickFn, VERSION};

        #[derive(Clone, Debug)]
        pub(super) struct EntityInfo {
            pub(super) exists: bool,
            pub(super) model: u64,
            pub(super) entity_type: i32,
            pub(super) belongs: bool,
            pub(super) pos: [f32; 3],
        }

        pub(super) struct MockHost {
            pub(super) player_pos: [f32; 3],
            pub(super) entities: HashMap<(u64, u64), EntityInfo>,
            pub(super) fail_natives: HashSet<u64>,
            pub(super) fail_counts: HashMap<u64, usize>,
            pub(super) delete_immediately: bool,
            pub(super) calls: Vec<u64>,
            pub(super) logs: Vec<String>,
        }

        impl Default for MockHost {
            fn default() -> Self {
                Self {
                    player_pos: [0.0, 0.0, 0.0],
                    entities: HashMap::new(),
                    fail_natives: HashSet::new(),
                    fail_counts: HashMap::new(),
                    delete_immediately: false,
                    calls: Vec::new(),
                    logs: Vec::new(),
                }
            }
        }

        thread_local! {
            pub(super) static HOST: RefCell<MockHost> = RefCell::new(MockHost::default());
        }

        fn guid_key(args: &[u64]) -> (u64, u64) {
            (args[0], args[1])
        }

        extern "C" fn invoke(hash: u64, args: *const u64, count: u32, out: *mut u64) -> bool {
            HOST.with_borrow_mut(|h| {
                h.calls.push(hash);
                let args = unsafe { std::slice::from_raw_parts(args, count as usize) };
                unsafe { std::ptr::write_bytes(out, 0, 4); }
                if h.fail_natives.contains(&hash) {
                    return false;
                }
                if let Some(left) = h.fail_counts.get_mut(&hash)
                    && *left > 0
                {
                    *left -= 1;
                    return false;
                }
                match hash {
                    n::PLAYER_PED_ID => unsafe {
                        out.write(999);
                        out.add(1).write(1);
                    },
                    n::GET_ENTITY_COORDS => {
                        let pos = if args[0] == 999 && args[1] == 1 {
                            h.player_pos
                        } else if let Some(e) = h.entities.get(&guid_key(args)) {
                            e.pos
                        } else {
                            return false;
                        };
                        unsafe {
                            out.write(u64::from(pos[0].to_bits()));
                            out.add(1).write(u64::from(pos[1].to_bits()));
                            out.add(2).write(u64::from(pos[2].to_bits()));
                        }
                    }
                    n::IS_SCREEN_FADED_IN | n::IS_MODEL_VALID | n::HAS_MODEL_LOADED => unsafe { out.write(1); },
                    n::REQUEST_MODEL => {}
                    n::IS_MODEL_A_PED | n::IS_MODEL_A_VEHICLE => unsafe { out.write(0); },
                    n::GET_CLOSEST_OBJECT_OF_TYPE => {}
                    n::DOES_ENTITY_EXIST => {
                        let exists = h.entities.get(&guid_key(args)).is_some_and(|e| e.exists);
                        unsafe { out.write(u64::from(exists)); }
                    }
                    n::GET_ENTITY_MODEL => {
                        let Some(e) = h.entities.get(&guid_key(args)) else { return false };
                        unsafe { out.write(e.model); }
                    }
                    n::GET_ENTITY_TYPE => {
                        let Some(e) = h.entities.get(&guid_key(args)) else { return false };
                        unsafe { out.write(e.entity_type as u64); }
                    }
                    n::DOES_ENTITY_BELONG_TO_THIS_SCRIPT => {
                        let Some(e) = h.entities.get(&guid_key(args)) else { return false };
                        unsafe { out.write(u64::from(e.belongs)); }
                    }
                    n::DELETE_OBJECT => {
                        let ptr = args[0] as *mut Guid;
                        let g = unsafe { *ptr };
                        if h.delete_immediately
                            && let Some(e) = h.entities.get_mut(&(g.low, g.high))
                        {
                            e.exists = false;
                        }
                        unsafe { ptr.write(Guid::NONE); }
                    }
                    n::SET_MODEL_AS_NO_LONGER_NEEDED
                    | n::REMOVE_MODEL_HIDE
                    | n::CREATE_MODEL_HIDE_EXCLUDING_SCRIPT_OBJECTS
                    | n::CREATE_OBJECT
                    | n::SET_ENTITY_AS_MISSION_ENTITY
                    | n::SET_ENTITY_COORDS_NO_OFFSET
                    | n::SET_ENTITY_ROTATION
                    | n::FREEZE_ENTITY_POSITION
                    | n::SET_ENTITY_COLLISION => {}
                    _ => return false,
                }
                true
            })
        }

        extern "C" fn log_cb(_module: *const c_char, text: *const c_char) {
            if !text.is_null() {
                let s = unsafe { std::ffi::CStr::from_ptr(text) }.to_string_lossy().into_owned();
                HOST.with_borrow_mut(|h| h.logs.push(s));
            }
        }

        macro_rules! unused {
            ($name:ident($($arg:ident: $ty:ty),*) -> $result:ty) => {
                extern "C" fn $name($($arg: $ty),*) -> $result { unreachable!("unexpected host callback") }
            };
        }
        unused!(register(_tick: TickFn, _user: *mut c_void) -> ());
        unused!(key(_key: u32) -> bool);
        unused!(native(_hash: u64) -> bool);
        unused!(ticks() -> u64);
        unused!(command(_name: *const c_char, _command: CommandFn, _user: *mut c_void) -> ());
        unused!(reply(_text: *const c_char) -> ());
        unused!(panel(_surface: u32, _columns: u16, _rows: *const RawRow, _count: u32) -> bool);
        unused!(hide(_surface: u32) -> ());
        unused!(notify(_text: *const c_char, _ms: u32) -> ());
        unused!(toggle(_on: bool) -> ());
        unused!(pad(_out: *mut RawPad) -> bool);
        unused!(data() -> *const c_char);
        unused!(seconds() -> f64);
        unused!(script(_filter: ScriptStartFn, _user: *mut c_void) -> ());
        unused!(typed(_out: *mut u32, _max: u32) -> u32);

        static API: Api = Api {
            size: std::mem::size_of::<Api>() as u32,
            version: VERSION,
            log: log_cb,
            on_tick: register,
            invoke,
            key_pressed: key,
            key_down: key,
            native_exists: native,
            tick_count: ticks,
            on_command: command,
            reply,
            show_panel: panel,
            hide_panel: hide,
            notify,
            capture_input: toggle,
            pad,
            pad_pressed: key,
            data_dir: data,
            on_unload: register,
            seconds,
            on_script_start: script,
            bare_content: toggle,
            want_text: toggle,
            typed,
        };

        pub(super) fn with_mock(host: MockHost) -> Mod {
            HOST.set(host);
            Mod::new(&API, "map-objects-test").unwrap()
        }
    }

    #[test]
    fn pending_deletes_retain_until_confirmed_retry_and_verify_identity() {
        use native_harness::{EntityInfo, HOST, MockHost, with_mock};
        // Unique GUIDs avoid colliding with other tests in world::DELETES.
        let g1 = Guid { low: 0x10_0001, high: 91 };
        let g_recycled = Guid { low: 0x10_0002, high: 91 };
        let g_stubborn = Guid { low: 0x10_0003, high: 91 };
        let model = 0xCAFE_0001;
        let now = Instant::now();

        let mut host = MockHost::default();
        host.entities.insert((g1.low, g1.high), EntityInfo { exists: true, model, entity_type: 3, belongs: true, pos: [1.0, 2.0, 3.0] });
        host.entities.insert((g_recycled.low, g_recycled.high), EntityInfo { exists: true, model, entity_type: 3, belongs: true, pos: [1.0, 2.0, 3.0] });
        host.entities.insert((g_stubborn.low, g_stubborn.high), EntityInfo { exists: true, model, entity_type: 3, belongs: true, pos: [1.0, 2.0, 3.0] });
        host.fail_natives.insert(n::DELETE_OBJECT);
        let m = with_mock(host);

        let mut p = Placer::default();
        queue_delete(&mut p.pending_deletes, g1, model, now);
        // Attempt 1 fails (`DELETE_OBJECT` returns None): must be retained, not discarded.
        flush_pending(&m, &mut p, now);
        assert_eq!(p.pending_deletes.len(), 1);
        assert_eq!(p.pending_deletes[0].fail_attempts, 1);
        assert_eq!(p.pending_deletes[0].ask_attempts, 0);
        assert!(p.pending_deletes[0].last_ask.is_none());

        // Four rapid Failed retries do NOT exhaust in 1.5 s (fail_attempts has its own budget/backoff).
        for _ in 0..3 {
            let fail_t = p.pending_deletes[0].next_try;
            flush_pending(&m, &mut p, fail_t);
        }
        assert_eq!(p.pending_deletes.len(), 1);
        assert_eq!(p.pending_deletes[0].fail_attempts, 4);

        // Allow DELETE_OBJECT now; next retry succeeds (`Asked`),
        // but entity still exists (deferred teardown), so entry stays retained!
        HOST.with_borrow_mut(|h| {
            h.fail_natives.remove(&n::DELETE_OBJECT);
            h.calls.clear();
        });
        let t1 = p.pending_deletes[0].next_try;
        flush_pending(&m, &mut p, t1);
        assert_eq!(p.pending_deletes.len(), 1);
        assert_eq!(p.pending_deletes[0].ask_attempts, 1);
        assert_eq!(p.pending_deletes[0].last_ask, Some(t1));
        let deadline_after_ask = p.pending_deletes[0].next_try;

        // Transient existence-read failure (None) must NEVER pull `next_try` backwards.
        HOST.with_borrow_mut(|h| {
            h.fail_natives.insert(n::DOES_ENTITY_EXIST);
            h.calls.clear();
        });
        look_with(&m, &mut p, t1 + LOOK_EVERY, &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert_eq!(p.pending_deletes[0].next_try, deadline_after_ask, "transient read None must not pull next_try backwards");
        HOST.with_borrow_mut(|h| {
            h.fail_natives.remove(&n::DOES_ENTITY_EXIST);
            h.calls.clear();
        });

        // Still alive past DeleteLedger::AGAIN_AFTER: look_with must retry DELETE_OBJECT.
        let t2 = t1 + world::DeleteLedger::AGAIN_AFTER;
        look_with(&m, &mut p, t2, &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert_eq!(p.pending_deletes.len(), 1);
        assert_eq!(p.pending_deletes[0].ask_attempts, 2);
        assert!(HOST.with_borrow(|h| h.calls.contains(&n::DELETE_OBJECT)));

        // Engine confirms entity is gone -> removed cleanly from pending_deletes.
        HOST.with_borrow_mut(|h| {
            h.entities.get_mut(&(g1.low, g1.high)).unwrap().exists = false;
            h.calls.clear();
        });
        let t3 = t2 + LOOK_EVERY;
        look_with(&m, &mut p, t3, &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert!(p.pending_deletes.is_empty());
        assert!(!HOST.with_borrow(|h| h.calls.contains(&n::DELETE_OBJECT)));

        // Identity check: recycled GUID with different model must NOT be deleted and drops cleanly.
        queue_delete(&mut p.pending_deletes, g_recycled, model, t3);
        HOST.with_borrow_mut(|h| {
            h.entities.get_mut(&(g_recycled.low, g_recycled.high)).unwrap().model = 0xBEEF_9999;
            h.calls.clear();
        });
        flush_pending(&m, &mut p, t3);
        assert!(p.pending_deletes.is_empty());
        assert!(!HOST.with_borrow(|h| h.calls.contains(&n::DELETE_OBJECT)), "recycled guid must never be deleted");

        // Bounded retry exhaustion: stubborn entity stops after DELETE_MAX_ATTEMPTS.
        queue_delete(&mut p.pending_deletes, g_stubborn, model, t3);
        let mut cursor = t3;
        flush_pending(&m, &mut p, cursor);
        for _ in 0..DELETE_MAX_ATTEMPTS {
            cursor += world::DeleteLedger::AGAIN_AFTER;
            look_with(&m, &mut p, cursor, &[], |_, _| crate::own_models::SolidStatus::Ready);
        }
        assert!(p.pending_deletes.is_empty(), "stubborn delete must exhaust bounded retries");

        // Overflow eviction prefers the oldest already-asked item over an unasked item even at slot 0.
        let mut q = Vec::new();
        let fresh_unasked = PendingDelete::new(Guid { low: 1, high: 99 }, model, t3 + Duration::from_secs(10));
        q.push(fresh_unasked);
        let oldest_asked = PendingDelete {
            last_ask: Some(t3),
            ..PendingDelete::new(Guid { low: 2, high: 99 }, model, t3)
        };
        q.push(oldest_asked);
        for k in 3..=(SHOWN_MAX * 2) as u64 {
            q.push(PendingDelete::new(Guid { low: k, high: 99 }, model, t3 + Duration::from_millis(k)));
        }
        assert_eq!(q.len(), SHOWN_MAX * 2);
        push_pending_delete(&mut q, PendingDelete::new(Guid { low: 9999, high: 99 }, model, t3 + Duration::from_secs(20)));
        assert!(q.iter().any(|d| d.guid == fresh_unasked.guid), "fresh unasked delete at slot 0 must not be evicted");
        assert!(!q.iter().any(|d| d.guid == oldest_asked.guid), "oldest already-asked delete should be evicted first");
    }

    #[test]
    fn pending_unhides_and_unloads_retry_until_native_confirms_and_bound_retries() {
        use native_harness::{HOST, MockHost, with_mock};
        let now = Instant::now();
        let mut host = MockHost::default();
        host.fail_natives.insert(n::REMOVE_MODEL_HIDE);
        host.fail_natives.insert(n::SET_MODEL_AS_NO_LONGER_NEEDED);
        let m = with_mock(host);

        let mut p = Placer::default();
        let h = HideSpec::new(0x3333, [1.0, 2.0, 3.0], 2.0).unwrap();
        queue_unhide(&mut p.pending_unhides, h, now);
        queue_unload(&mut p.pending_unloads, 0x4444, now);

        // Attempt 1 fails: both retained.
        flush_pending(&m, &mut p, now);
        assert_eq!(p.pending_unhides.len(), 1);
        assert_eq!(p.pending_unhides[0].attempts, 1);
        assert_eq!(p.pending_unloads.len(), 1);
        assert_eq!(p.pending_unloads[0].attempts, 1);

        // Before backoff: not retried yet.
        HOST.with_borrow_mut(|h| h.calls.clear());
        flush_pending(&m, &mut p, now + Duration::from_millis(100));
        assert!(HOST.with_borrow(|h| h.calls.is_empty()));

        // After backoff with natives succeeding: both confirmed and drained.
        HOST.with_borrow_mut(|h| {
            h.fail_natives.remove(&n::REMOVE_MODEL_HIDE);
            h.fail_natives.remove(&n::SET_MODEL_AS_NO_LONGER_NEEDED);
        });
        flush_pending(&m, &mut p, now + CLEANUP_RETRY_AFTER);
        assert!(p.pending_unhides.is_empty());
        assert!(p.pending_unloads.is_empty());

        // Persistent failure exhausts CLEANUP_MAX_ATTEMPTS cleanly.
        HOST.with_borrow_mut(|h| h.fail_natives.insert(n::REMOVE_MODEL_HIDE));
        let start = now + Duration::from_secs(2);
        queue_unhide(&mut p.pending_unhides, h, start);
        let mut t = start;
        for _ in 0..CLEANUP_MAX_ATTEMPTS {
            flush_pending(&m, &mut p, t);
            t += CLEANUP_RETRY_AFTER;
        }
        assert!(p.pending_unhides.is_empty());
    }

    #[test]
    fn pending_unhides_preserve_ownership_across_rehide_and_map_restarts() {
        use native_harness::{HOST, MockHost, with_mock};
        let now = Instant::now();
        let m = with_mock(MockHost::default());
        let h = HideSpec::new(0x3333, [5.0, 0.0, 0.0], 2.0).unwrap();

        // Case 1: unhide("a") queues PendingUnhide -> hide("b", H) adopts made=Some -> unhide("b") still removes it.
        let mut p = Placer::default();
        p.set_script_hide("hq", IdRef::Text("a"), h, now).unwrap();
        look_with(&m, &mut p, now, &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert!(p.hides[0].made.is_some());
        assert!(p.clear_script_hide("hq", IdRef::Text("a"), now));
        assert_eq!(p.pending_unhides.len(), 1);

        // Before flush runs, script adds "b" with the same HideSpec H: transfers ownership with made=Some.
        p.set_script_hide("hq", IdRef::Text("b"), h, now).unwrap();
        assert!(p.pending_unhides.is_empty());
        assert!(p.hides[0].made.is_some(), "re-hiding must adopt engine ownership so teardown cannot leak");

        // Clearing "b" immediately (without waiting for look_with) MUST re-queue PendingUnhide and run REMOVE_MODEL_HIDE.
        assert!(p.clear_script_hide("hq", IdRef::Text("b"), now));
        assert_eq!(p.pending_unhides.len(), 1);
        HOST.with_borrow_mut(|h| h.calls.clear());
        flush_pending(&m, &mut p, now);
        assert!(p.pending_unhides.is_empty());
        assert!(HOST.with_borrow(|h| h.calls.contains(&n::REMOVE_MODEL_HIDE)));

        // Case 2: Map restart (gen 1 leaving with made=Some, gen 2 active with made=None) hands off H without unhiding.
        let mut p2 = Placer::default();
        p2.hides.push(Hide { owner: "map1".into(), generation: 1, key: None, spec: h, made: Some(now) });
        p2.hides.push(Hide { owner: "map1".into(), generation: 2, key: None, spec: h, made: None });
        p2.leaving.push(("map1".into(), 1));
        HOST.with_borrow_mut(|h| h.calls.clear());
        look_with(&m, &mut p2, now + Duration::from_millis(50), &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert_eq!(p2.hides.len(), 1);
        assert_eq!(p2.hides[0].generation, 2);
        assert!(p2.hides[0].made.is_some());
        assert!(p2.pending_unhides.is_empty());
        assert!(!HOST.with_borrow(|h| h.calls.contains(&n::REMOVE_MODEL_HIDE)), "gen 2 must keep live hide without flicker");

        // Case 3: Stale PendingUnhide(H) is dropped by flush_pending if an active hide now owns H.
        p2.hides[0].made = None;
        queue_unhide(&mut p2.pending_unhides, h, now);
        HOST.with_borrow_mut(|h| h.calls.clear());
        flush_pending(&m, &mut p2, now);
        assert!(p2.pending_unhides.is_empty());
        assert!(p2.hides[0].made.is_some());
        assert!(!HOST.with_borrow(|h| h.calls.contains(&n::REMOVE_MODEL_HIDE)));
    }

    #[test]
    fn in_place_moves_keep_only_failed_components_dirty_and_retry_safely() {
        use native_harness::{EntityInfo, HOST, MockHost, with_mock};
        let guid = Guid { low: 0x20_0001, high: 92 };
        let model = 0x5555;
        let now = Instant::now();

        let mut host = MockHost::default();
        host.entities.insert((guid.low, guid.high), EntityInfo { exists: true, model, entity_type: 3, belongs: true, pos: [5.0, 0.0, 0.0] });
        // Coords + frozen succeed, rotation + solid transiently fail.
        host.fail_natives.insert(n::SET_ENTITY_ROTATION);
        host.fail_natives.insert(n::SET_ENTITY_COLLISION);
        let m = with_mock(host);

        let mut p = Placer::default();
        let s1 = Spec::new(model, [5.0, 0.0, 0.0], [0.0, 0.0, 0.0], true, true, 150.0).unwrap();
        p.set_script_prop("hq", IdRef::Text("gate"), s1, now).unwrap();
        p.entries[0].state = State::Shown { guid, frozen: Some(true), solid: Some(true) };
        p.entries[0].solid_state = SolidState::Ready;
        index(&mut p);

        let s2 = Spec::new(model, [8.0, 0.0, 0.0], [0.0, 0.0, 90.0], false, false, 150.0).unwrap();
        p.set_script_prop("hq", IdRef::Text("gate"), s2, now).unwrap();
        flush_pending(&m, &mut p, now);

        // Coords + frozen cleared & recorded; rotation + solid stay dirty and solid keeps old confirmed state.
        assert!(!p.entries[0].dirty.coords);
        assert!(!p.entries[0].dirty.frozen);
        assert!(p.entries[0].dirty.rotation);
        assert!(p.entries[0].dirty.solid);
        assert_eq!(p.entries[0].state, State::Shown { guid, frozen: Some(false), solid: Some(true) });
        assert!(p.pending_moves);

        // Before backoff elapses: no native calls hammered at all.
        HOST.with_borrow_mut(|h| h.calls.clear());
        flush_pending(&m, &mut p, now + Duration::from_millis(50));
        assert!(HOST.with_borrow(|h| h.calls.is_empty()));
        assert!(p.pending_moves);

        // After backoff with natives recovered: ONLY rotation and collision are retried.
        HOST.with_borrow_mut(|h| {
            h.fail_natives.remove(&n::SET_ENTITY_ROTATION);
            h.fail_natives.remove(&n::SET_ENTITY_COLLISION);
            h.calls.clear();
        });
        flush_pending(&m, &mut p, now + MOVE_RETRY_BASE);
        assert!(!p.entries[0].dirty.any());
        assert!(!p.pending_moves);
        assert_eq!(p.entries[0].state, State::Shown { guid, frozen: Some(false), solid: Some(false) });
        HOST.with_borrow(|h| {
            assert!(h.calls.contains(&n::SET_ENTITY_ROTATION));
            assert!(h.calls.contains(&n::SET_ENTITY_COLLISION));
            assert!(!h.calls.contains(&n::SET_ENTITY_COORDS_NO_OFFSET), "succeeded coords must not be re-sent");
            assert!(!h.calls.contains(&n::FREEZE_ENTITY_POSITION), "succeeded frozen must not be re-sent");
        });

        // Recycled GUID during an in-place move transitions to Away without mutating the foreign entity.
        let s3 = Spec::new(model, [9.0, 0.0, 0.0], [0.0, 0.0, 90.0], false, false, 150.0).unwrap();
        p.set_script_prop("hq", IdRef::Text("gate"), s3, now + Duration::from_secs(1)).unwrap();
        HOST.with_borrow_mut(|h| {
            h.entities.get_mut(&(guid.low, guid.high)).unwrap().model = 0xDEAD;
            h.calls.clear();
        });
        flush_pending(&m, &mut p, now + Duration::from_secs(1));
        assert_eq!(p.entries[0].state, State::Away);
        assert!(!p.entries[0].dirty.any());
        assert!(!HOST.with_borrow(|h| h.calls.contains(&n::SET_ENTITY_COORDS_NO_OFFSET)));

        // settle() also tracks failed components without falsifying frozen/solid receipts.
        HOST.with_borrow_mut(|h| {
            h.fail_natives.insert(n::FREEZE_ENTITY_POSITION);
            h.fail_natives.insert(n::SET_ENTITY_AS_MISSION_ENTITY);
        });
        let (f_ok, s_ok, settle_dirty) = settle(&m, guid, &s1);
        assert_eq!(f_ok, None);
        assert_eq!(s_ok, Some(true));
        assert!(settle_dirty.mission && settle_dirty.frozen);
        assert!(!settle_dirty.coords && !settle_dirty.rotation && !settle_dirty.solid);

        // Permanently refused move native stops retrying after MOVE_MAX_ATTEMPTS without falsifying state.
        let mut p_cap = Placer::default();
        p_cap.set_script_prop("hq", IdRef::Text("stuck"), s1, now).unwrap();
        p_cap.entries[0].state = State::Shown { guid, frozen: Some(true), solid: Some(true) };
        p_cap.entries[0].solid_state = SolidState::Ready;
        index(&mut p_cap);
        HOST.with_borrow_mut(|h| {
            h.entities.get_mut(&(guid.low, guid.high)).unwrap().model = model;
            h.fail_natives.clear();
            h.fail_natives.insert(n::FREEZE_ENTITY_POSITION);
        });
        let s_unfreeze = Spec::new(model, [5.0, 0.0, 0.0], [0.0; 3], true, false, 150.0).unwrap();
        p_cap.set_script_prop("hq", IdRef::Text("stuck"), s_unfreeze, now).unwrap();
        let mut t = now;
        for _ in 0..MOVE_MAX_ATTEMPTS {
            flush_pending(&m, &mut p_cap, t);
            t += MOVE_RETRY_MAX;
        }
        assert!(!p_cap.pending_moves, "retries must be bounded after MOVE_MAX_ATTEMPTS");
        assert!(p_cap.entries[0].dirty.frozen, "unconfirmed component stays dirty");
        assert_eq!(p_cap.entries[0].state, State::Shown { guid, frozen: Some(true), solid: Some(true) });
    }

    #[test]
    fn solid_readiness_requires_confirmed_receipt_retries_pending_and_exposes_refused() {
        use native_harness::{HOST, MockHost, with_mock};
        let now = Instant::now();
        let m = with_mock(MockHost::default());

        let mut p = Placer::default();
        let solid_spec = Spec::new(0x7777, [5.0, 0.0, 0.0], [0.0; 3], true, true, 150.0).unwrap();
        p.set_server_prop("roadblocks", 1, solid_spec, now).unwrap();
        index(&mut p);

        // Look 1: collision installation reports Pending -> must NOT call CREATE_OBJECT; stays Loading + SolidState::Pending.
        look_with(&m, &mut p, now, &[], |_, _| crate::own_models::SolidStatus::Pending);
        assert!(matches!(p.entries[0].state, State::Loading(_)));
        assert_eq!(p.entries[0].solid_state, SolidState::Pending);
        assert!(!HOST.with_borrow(|h| h.calls.contains(&n::CREATE_OBJECT)));
        assert!(format_status(&p).contains("1 solid pending, 0 solid refused"));

        // Look 2: collision installation confirms Ready -> CREATE_OBJECT runs and SolidState::Ready is recorded.
        let t2 = now + LOOK_EVERY;
        look_with(&m, &mut p, t2, &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert!(matches!(p.entries[0].state, State::Asked { .. }));
        assert_eq!(p.entries[0].solid_state, SolidState::Ready);
        assert!(HOST.with_borrow(|h| h.calls.contains(&n::CREATE_OBJECT)));
        assert!(!format_status(&p).contains("solid pending"));

        // Separate entry whose collision installation is permanently Refused -> spawns visually
        // while honestly exposing SolidState::Refused (never inferred as Ready).
        let mut p_ref = Placer::default();
        p_ref.set_server_prop("roadblocks", 2, solid_spec, now).unwrap();
        index(&mut p_ref);
        HOST.with_borrow_mut(|h| h.calls.clear());
        look_with(&m, &mut p_ref, now, &[], |_, _| crate::own_models::SolidStatus::Refused);
        assert!(matches!(p_ref.entries[0].state, State::Asked { .. }));
        assert_eq!(p_ref.entries[0].solid_state, SolidState::Refused);
        assert!(HOST.with_borrow(|h| h.calls.contains(&n::CREATE_OBJECT)));
        assert!(format_status(&p_ref).contains("0 solid pending, 1 solid refused"));

        // Toggling solid=false while Asked clears stale SolidState::Refused.
        let non_solid = Spec::new(0x7777, [5.0, 0.0, 0.0], [0.0; 3], false, true, 150.0).unwrap();
        p_ref.set_server_prop("roadblocks", 2, non_solid, now).unwrap();
        assert_eq!(p_ref.entries[0].solid_state, SolidState::NotRequested);

        // Moving a Wait entry past FIND_WITHIN clears stale SolidState even when solid remains true.
        p_ref.entries[0].spec = solid_spec;
        p_ref.entries[0].state = State::Wait(now + RETRY_AFTER);
        p_ref.entries[0].solid_state = SolidState::Pending;
        let far_solid = Spec::new(0x7777, [50.0, 0.0, 0.0], [0.0; 3], true, true, 150.0).unwrap();
        p_ref.set_server_prop("roadblocks", 2, far_solid, now).unwrap();
        assert_eq!(p_ref.entries[0].state, State::Away);
        assert_eq!(p_ref.entries[0].solid_state, SolidState::NotRequested);

        // CREATE_OBJECT transient failure preserves SolidState::Ready instead of misreporting Pending.
        HOST.with_borrow_mut(|h| h.fail_natives.insert(n::CREATE_OBJECT));
        let mut p_create_fail = Placer::default();
        p_create_fail.set_server_prop("roadblocks", 3, solid_spec, now).unwrap();
        index(&mut p_create_fail);
        look_with(&m, &mut p_create_fail, now, &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert!(matches!(p_create_fail.entries[0].state, State::Loading(_)));
        assert_eq!(p_create_fail.entries[0].solid_state, SolidState::Ready);
    }

    #[test]
    fn pending_solid_consumes_ask_budget_and_rotates_loading_entries() {
        use native_harness::{MockHost, with_mock};
        let now = Instant::now();
        let m = with_mock(MockHost::default());

        let mut p = Placer::default();
        // 4 stuck Pending entries + 2 Ready entries, well separated (> 2 * FIND_WITHIN).
        for id in 1..=6u64 {
            let model = 0x8000 + id;
            let spec = Spec::new(model, [id as f64 * 10.0, 0.0, 0.0], [0.0; 3], true, true, 150.0).unwrap();
            p.set_server_prop("res", id, spec, now).unwrap();
            p.entries[(id - 1) as usize].state = State::Loading(now);
        }
        // Plus 4 Away entries that must NOT be pulled into Loading while ASK_A_LOOK is full.
        for id in 7..=10u64 {
            let spec = Spec::new(0x9000 + id, [id as f64 * 10.0, 0.0, 0.0], [0.0; 3], true, true, 150.0).unwrap();
            p.set_server_prop("res", id, spec, now).unwrap();
        }
        index(&mut p);

        let mut calls = 0usize;
        look_with(&m, &mut p, now, &[], |_, s| {
            calls += 1;
            if s.model <= 0x8004 {
                crate::own_models::SolidStatus::Pending
            } else {
                crate::own_models::SolidStatus::Ready
            }
        });
        assert_eq!(calls, ASK_A_LOOK, "Pending solid entries must consume ASK_A_LOOK budget");
        assert!(p.entries[6..10].iter().all(|e| e.state == State::Away), "Away entries must not pile into Loading");

        // Next look rotates via load_from so entries 5 & 6 (Ready) spawn without starving.
        look_with(&m, &mut p, now + LOOK_EVERY, &[], |_, s| {
            if s.model <= 0x8004 {
                crate::own_models::SolidStatus::Pending
            } else {
                crate::own_models::SolidStatus::Ready
            }
        });
        assert!(matches!(p.entries[4].state, State::Asked { .. }));
        assert!(matches!(p.entries[5].state, State::Asked { .. }));
    }

    #[test]
    fn defer_server_owners_is_per_owner_and_recreate_refreshes_shown() {
        use native_harness::{MockHost, with_mock};
        let now = Instant::now();
        let m = with_mock(MockHost::default());
        let mut p = Placer::default();
        let s_a = Spec::new(0xA111, [5.0, 0.0, 0.0], [0.0; 3], true, true, 150.0).unwrap();
        let s_b = Spec::new(0xB222, [15.0, 0.0, 0.0], [0.0; 3], true, true, 150.0).unwrap();
        p.set_server_prop("slow_res", 1, s_a, now).unwrap();
        p.set_server_prop("ready_res", 2, s_b, now).unwrap();
        index(&mut p);

        // Deferring "slow_res" leaves "ready_res" free to spawn immediately.
        let defer = vec!["slow_res".to_owned()];
        look_with(&m, &mut p, now, &defer, |_, _| crate::own_models::SolidStatus::Ready);
        assert_eq!(p.entries[0].state, State::Away);
        assert!(matches!(p.entries[1].state, State::Asked { .. }));
    }

    #[test]
    fn unload_retries_immediately_and_persists_unconfirmed_cleanup_across_same_pid_reload() {
        use native_harness::{EntityInfo, HOST, MockHost, with_mock};
        let now = Instant::now();
        let pid = 424242u32;
        let path = std::env::temp_dir().join(format!(
            "sixm-map-objects-unload-{}-{}.txt",
            std::process::id(),
            now.elapsed().as_nanos()
        ));
        let _ = std::fs::remove_file(&path);

        // Phase 1: transient 2x failures recover within UNLOAD_IMMEDIATE_TRIES (3) -> no ledger left behind.
        let g_ok = Guid { low: 0x30_0001, high: 93 };
        let model_ok = 0xCAFE_1001;
        let hide_ok = HideSpec::new(0xCAFE_1002, [1.5, -2.25, 3.75], 2.5).unwrap();
        let mut host = MockHost::default();
        host.delete_immediately = true;
        host.entities.insert(
            (g_ok.low, g_ok.high),
            EntityInfo { exists: true, model: model_ok, entity_type: 3, belongs: true, pos: [1.0, 2.0, 3.0] },
        );
        host.fail_counts.insert(n::DELETE_OBJECT, 2);
        host.fail_counts.insert(n::REMOVE_MODEL_HIDE, 2);
        host.fail_counts.insert(n::SET_MODEL_AS_NO_LONGER_NEEDED, 2);
        let m = with_mock(host);

        let ledger = unload_drain(
            &m,
            vec![PendingDelete::new(g_ok, model_ok, now)],
            vec![PendingUnhide::new(hide_ok, now)],
            vec![PendingUnload::new(0xCAFE_1003, now)],
            Vec::new(),
            Some(&path),
            pid,
            now,
        );
        assert!(ledger.is_empty(), "transient 2x failures must retire during unload");
        assert!(!path.exists(), "clean unload must not leave a ledger file on disk");

        // Phase 2: persistent failures + async Asked delete + late spawn persist across same-PID reload.
        let g_asked = Guid { low: 0x30_0002, high: 93 };
        let g_failed = Guid { low: 0x30_0003, high: 93 };
        let g_recycled = Guid { low: 0x30_0004, high: 93 };
        let model_p = 0xCAFE_2001;
        let hide_p = HideSpec::new(0xCAFE_2002, [10.5, 20.25, -4.0], 3.0).unwrap();
        let late_spec = Spec::new(0xCAFE_2004, [4.0, 5.0, 6.0], [0.0; 3], false, true, 150.0).unwrap();
        HOST.with_borrow_mut(|h| {
            h.delete_immediately = false;
            h.fail_counts.clear();
            h.fail_natives.insert(n::DELETE_OBJECT);
            h.fail_natives.insert(n::REMOVE_MODEL_HIDE);
            h.fail_natives.insert(n::SET_MODEL_AS_NO_LONGER_NEEDED);
            for g in [g_asked, g_failed, g_recycled] {
                h.entities.insert(
                    (g.low, g.high),
                    EntityInfo { exists: true, model: model_p, entity_type: 3, belongs: true, pos: [1.0, 2.0, 3.0] },
                );
            }
            h.calls.clear();
        });
        let mut pd_asked = PendingDelete::new(g_asked, model_p, now);
        pd_asked.last_ask = Some(now);
        pd_asked.ask_attempts = 1;
        pd_asked.next_try = now + world::DeleteLedger::AGAIN_AFTER;
        let pd_failed = PendingDelete::new(g_failed, model_p, now);
        let mut pd_recycled = PendingDelete::new(g_recycled, model_p, now);
        pd_recycled.last_ask = Some(now);
        pd_recycled.ask_attempts = 1;
        pd_recycled.next_try = now + world::DeleteLedger::AGAIN_AFTER;

        let saved = unload_drain(
            &m,
            vec![pd_asked, pd_failed, pd_recycled],
            vec![PendingUnhide::new(hide_p, now)],
            vec![PendingUnload::new(0xCAFE_2003, now)],
            vec![(late_spec, now)],
            Some(&path),
            pid,
            now,
        );
        assert_eq!(saved.deletes.len(), 3);
        assert_eq!(saved.deletes[0].4, world::DeleteLedger::AGAIN_AFTER.as_millis() as u64);
        assert_eq!(saved.deletes[1].4, 0, "failed unasked delete must retry immediately on reload");
        assert_eq!(saved.deletes[1].3, 1);
        assert_eq!(saved.unhides, vec![(hide_p, 1)]);
        assert_eq!(saved.unloads, vec![(0xCAFE_2003, 1)]);
        assert_eq!(saved.late.len(), 1);
        assert!(path.exists());

        // Reload in a different process discards the ledger file; rewrite and reload in the same process.
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(load_leftovers_from(&m, &path, pid + 1, now), 0, "different PID must discard ledger");
        assert!(!path.exists(), "loading a ledger must remove it from disk");
        let parsed = parse_cleanup_ledger(&text, pid);
        assert_eq!(parsed, saved);

        let mut reloaded = Placer::default();
        apply_leftovers(&mut reloaded, parsed, now);
        assert_eq!(reloaded.pending_deletes.len(), 3);
        assert_eq!(reloaded.pending_unhides.len(), 1);
        assert_eq!(reloaded.pending_unloads.len(), 1);
        assert_eq!(reloaded.late.len(), 1);

        // On reload tick 1: failed delete retries immediately, unhides/unloads retire, while
        // g_asked does NOT double-call DELETE_OBJECT before AGAIN_AFTER elapses.
        HOST.with_borrow_mut(|h| {
            h.delete_immediately = true;
            h.fail_natives.clear();
            h.entities.get_mut(&(g_recycled.low, g_recycled.high)).unwrap().model = 0xDEAD_BEEF;
            h.calls.clear();
        });
        flush_pending(&m, &mut reloaded, now);
        assert!(reloaded.pending_unhides.is_empty());
        assert!(reloaded.pending_unloads.is_empty());
        assert!(!HOST.with_borrow(|h| h.entities[&(g_failed.low, g_failed.high)].exists), "failed delete must retire on first reload tick");
        assert!(HOST.with_borrow(|h| h.entities[&(g_asked.low, g_asked.high)].exists), "in-flight delete must respect AGAIN_AFTER across fast reload");
        assert_eq!(HOST.with_borrow(|h| h.calls.iter().filter(|&&c| c == n::DELETE_OBJECT).count()), 1);

        // Next look_with probes existence/identity: g_recycled is retired safely untouched; g_asked waits until AGAIN_AFTER.
        look_with(&m, &mut reloaded, now + LOOK_EVERY, &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert!(HOST.with_borrow(|h| h.entities[&(g_recycled.low, g_recycled.high)].exists), "recycled GUID must stay untouched across reload");
        assert_eq!(reloaded.pending_deletes.len(), 1);
        assert_eq!(reloaded.pending_deletes[0].guid, g_asked);

        // Once AGAIN_AFTER elapses, g_asked retries DELETE_OBJECT and retires cleanly.
        look_with(&m, &mut reloaded, now + world::DeleteLedger::AGAIN_AFTER, &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert!(reloaded.pending_deletes.is_empty());
        assert!(!HOST.with_borrow(|h| h.entities[&(g_asked.low, g_asked.high)].exists));
    }

    #[test]
    fn cleanup_ledger_rejects_other_pid_malformed_lines_and_bounds_repeated_reloads() {
        use native_harness::{HOST, MockHost, with_mock};
        let pid = 7777u32;
        let good_hide = HideSpec::new(0x1111, [1.0, 2.0, 3.0], 2.0).unwrap();
        let bad_ledger = format!(
            "pid {pid}\n\
             del 0 0 1111 0 0 0\n\
             del 1 2 0 0 0 0\n\
             del 1 2 1111 99 0 0\n\
             del 1 2 1111 0 0\n\
             unhide 1111 {:x} {:x} {:x} {:x} 0\n\
             unhide 1111 {:x} {:x} {:x} {:x} 0\n\
             unhide 1111 {:x} {:x} {:x} {:x} 99\n\
             unload 0 0\n\
             unload 2222 1\n\
             late 3333 {:x} {:x} {:x} 0\n\
             garbage line\n",
            f32::NAN.to_bits(), 0.0f32.to_bits(), 0.0f32.to_bits(), 2.0f32.to_bits(),
            good_hide.pos[0].to_bits(), good_hide.pos[1].to_bits(), good_hide.pos[2].to_bits(), good_hide.radius.to_bits(),
            good_hide.pos[0].to_bits(), good_hide.pos[1].to_bits(), good_hide.pos[2].to_bits(), good_hide.radius.to_bits(),
            1.0f32.to_bits(), 2.0f32.to_bits(), 3.0f32.to_bits(),
        );
        let parsed = parse_cleanup_ledger(&bad_ledger, pid);
        assert!(parsed.deletes.is_empty());
        assert_eq!(parsed.unhides, vec![(good_hide, 0)]);
        assert_eq!(parsed.unloads, vec![(0x2222, 1)]);
        assert!(parsed.late.is_empty());

        // Repeated back-to-back unloads with persistent failure still exhaust CLEANUP_MAX_ATTEMPTS.
        let now = Instant::now();
        let mut host = MockHost::default();
        host.fail_natives.insert(n::REMOVE_MODEL_HIDE);
        let m = with_mock(host);
        let mut current = vec![PendingUnhide::new(good_hide, now)];
        for _ in 0..CLEANUP_MAX_ATTEMPTS {
            let next = unload_drain(&m, Vec::new(), current, Vec::new(), Vec::new(), None, pid, now);
            current = next
                .unhides
                .into_iter()
                .map(|(spec, attempts)| {
                    let mut uh = PendingUnhide::new(spec, now);
                    uh.attempts = attempts;
                    uh
                })
                .collect();
        }
        assert!(current.is_empty(), "repeated unloads must bound total retries across reloads");
        assert!(HOST.with_borrow(|h| h.logs.iter().any(|l| l.contains("could not restore stock model hide"))));
    }

    #[test]
    fn unload_single_pass_cooldown_throttled_and_final_ask_edge_cases() {
        use native_harness::{EntityInfo, HOST, MockHost, with_mock};
        let now = Instant::now();
        let pid = 8888u32;
        let model = 0xCAFE_3001;
        let hide_spec = HideSpec::new(0xCAFE_3002, [2.0, 3.0, 4.0], 2.0).unwrap();

        let g_prior_fail = Guid { low: 0x31_0001, high: 94 };
        let g_throttled = Guid { low: 0x31_0002, high: 94 };
        let g_final_ask = Guid { low: 0x31_0003, high: 94 };
        let g_partial = Guid { low: 0x31_0004, high: 94 };

        let mut host = MockHost::default();
        host.delete_immediately = false;
        host.fail_natives.insert(n::REMOVE_MODEL_HIDE);
        for g in [g_prior_fail, g_throttled, g_final_ask, g_partial] {
            host.entities.insert(
                (g.low, g.high),
                EntityInfo { exists: true, model, entity_type: 3, belongs: true, pos: [0.0; 3] },
            );
        }
        let m = with_mock(host);

        // 1) Single-pass take_all_for_cleanup + unload_drain increments an attempts=6 unhide only once (to 7).
        let mut placer = Placer::default();
        let mut uh_near_cap = PendingUnhide::new(hide_spec, now);
        uh_near_cap.attempts = CLEANUP_MAX_ATTEMPTS - 2;
        placer.pending_unhides.push(uh_near_cap);
        let (d, uh, ul, late) = take_all_for_cleanup(&mut placer, now);
        assert!(placer.entries.is_empty() && placer.pending_unhides.is_empty());
        let saved_uh = unload_drain(&m, d, uh, ul, late, None, pid, now);
        assert_eq!(saved_uh.unhides, vec![(hide_spec, CLEANUP_MAX_ATTEMPTS - 1)]);

        // 2) Previously asked (>= AGAIN_AFTER ago) delete whose retries all fail increments fail_attempts and writes wait_ms = 0.
        let t_later = now + world::DeleteLedger::AGAIN_AFTER + Duration::from_secs(1);
        let mut pd_prior = PendingDelete::new(g_prior_fail, model, now);
        pd_prior.last_ask = Some(now);
        pd_prior.cooldown_until = Some(now + world::DeleteLedger::AGAIN_AFTER);
        pd_prior.ask_attempts = 1;
        pd_prior.next_try = t_later + Duration::from_secs(2); // simulates prior Failed backoff
        HOST.with_borrow_mut(|h| {
            h.fail_natives.insert(n::DELETE_OBJECT);
        });
        let saved_prior = unload_drain(&m, vec![pd_prior], Vec::new(), Vec::new(), Vec::new(), None, pid, t_later);
        assert_eq!(saved_prior.deletes, vec![(g_prior_fail, model, 1, 1, 0)]);

        // 3) Throttled delete preserves full AGAIN_AFTER across reload; final (DELETE_MAX_ATTEMPTS-th) Asked delete
        // persists with wait_ms > 0 for teardown confirmation across reload.
        HOST.with_borrow_mut(|h| {
            h.fail_natives.remove(&n::DELETE_OBJECT);
            h.calls.clear();
        });
        assert_eq!(
            world::try_delete_object(&m, g_throttled, t_later),
            world::DeleteObjectOutcome::Asked
        );
        let pd_throttled = PendingDelete::new(g_throttled, model, t_later);
        let mut pd_final = PendingDelete::new(g_final_ask, model, t_later);
        pd_final.ask_attempts = DELETE_MAX_ATTEMPTS - 1;

        let saved_cd = unload_drain(
            &m,
            vec![pd_throttled, pd_final],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            pid,
            t_later,
        );
        let full_wait_ms = world::DeleteLedger::AGAIN_AFTER.as_millis() as u64;
        assert_eq!(
            saved_cd.deletes,
            vec![
                (g_throttled, model, 0, 0, full_wait_ms),
                (g_final_ask, model, DELETE_MAX_ATTEMPTS, 0, full_wait_ms),
            ]
        );
        let rendered = render_cleanup_ledger(pid, &saved_cd);
        let reparsed = parse_cleanup_ledger(&rendered, pid);
        assert_eq!(reparsed, saved_cd);
        // Final-ask delete with wait_ms == 0 is rejected (exhausted), while wait_ms > 0 is kept for confirmation.
        let mut reloaded_final = Placer::default();
        apply_leftovers(&mut reloaded_final, reparsed, t_later);
        assert_eq!(reloaded_final.pending_deletes.len(), 2);
        HOST.with_borrow_mut(|h| {
            h.entities.get_mut(&(g_final_ask.low, g_final_ask.high)).unwrap().exists = false;
            h.calls.clear();
        });
        look_with(&m, &mut reloaded_final, t_later + LOOK_EVERY, &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert!(
            !reloaded_final.pending_deletes.iter().any(|d| d.guid == g_final_ask),
            "final-ask delete must retire cleanly once engine finishes teardown after reload"
        );
        assert_eq!(
            HOST.with_borrow(|h| h.calls.iter().filter(|&&c| c == n::DELETE_OBJECT).count()),
            0,
            "confirmation probe must not re-issue DELETE_OBJECT"
        );

        // 4) Reloaded partial cooldown (2s) unloaded again at +3s is no longer in cooldown and retries immediately.
        let mut partial_placer = Placer::default();
        apply_leftovers(
            &mut partial_placer,
            CleanupLedger {
                deletes: vec![(g_partial, model, 1, 0, 2000)],
                ..CleanupLedger::default()
            },
            t_later,
        );
        let t_after_partial = t_later + Duration::from_secs(3);
        HOST.with_borrow_mut(|h| {
            h.delete_immediately = true;
            h.calls.clear();
        });
        let saved_partial = unload_drain(
            &m,
            partial_placer.pending_deletes,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            pid,
            t_after_partial,
        );
        assert!(saved_partial.deletes.is_empty(), "expired partial cooldown must retry and retire during unload");
        assert!(!HOST.with_borrow(|h| h.entities[&(g_partial.low, g_partial.high)].exists));
    }

    #[test]
    fn unload_defers_and_keeps_receipts_alive_on_missing_data_dir_or_failed_handoff() {
        use native_harness::{EntityInfo, HOST, MockHost, with_mock};
        let now = Instant::now();
        let pid = 9991u32;
        let model = 0xCAFE_4001;
        let hide_spec = HideSpec::new(0xCAFE_4002, [5.0, 6.0, 7.0], 2.0).unwrap();

        // 1) No data_dir (path = None): receipts stay alive and unload is deferred until cleanup settles.
        let g_no_dir = Guid { low: 0x32_0001, high: 95 };
        let mut host = MockHost::default();
        host.delete_immediately = false;
        host.fail_natives.insert(n::REMOVE_MODEL_HIDE);
        host.entities.insert(
            (g_no_dir.low, g_no_dir.high),
            EntityInfo { exists: true, model, entity_type: 3, belongs: true, pos: [0.0; 3] },
        );
        let m = with_mock(host);

        let mut p = Placer::default();
        p.pending_deletes.push(PendingDelete::new(g_no_dir, model, now));
        p.pending_unhides.push(PendingUnhide::new(hide_spec, now));
        assert!(!unload_placer(&m, &mut p, None, pid, now), "missing data_dir must defer unload");
        assert_eq!(p.pending_deletes.len(), 1);
        assert_eq!(p.pending_unhides.len(), 1);
        assert_eq!(p.pending_unhides[0].attempts, 1);
        assert!(p.unload_handoff.is_some());

        // Same-tick poll must stay deferred without double-counting attempts.
        assert!(!poll_unload_placer(&mut p, now));
        assert_eq!(p.pending_unhides[0].attempts, 1);

        // Once the engine deletes g_no_dir and REMOVE_MODEL_HIDE succeeds, poll settles and permits unload.
        HOST.with_borrow_mut(|h| {
            h.entities.get_mut(&(g_no_dir.low, g_no_dir.high)).unwrap().exists = false;
            h.fail_natives.clear();
        });
        assert!(poll_unload_placer(&mut p, now + CLEANUP_RETRY_AFTER));
        assert!(p.pending_deletes.is_empty());
        assert!(p.pending_unhides.is_empty());
        assert!(p.unload_handoff.is_none());

        // 2) Failed ledger write (path points to an existing directory): keeps receipts alive and defers unload,
        // then confirms handoff once the path becomes writable.
        let g_fail_io = Guid { low: 0x32_0002, high: 95 };
        let blocked_path = std::env::temp_dir().join(format!(
            "sixm-map-objects-blocked-{}-{}",
            std::process::id(),
            now.elapsed().as_nanos()
        ));
        let _ = std::fs::remove_file(&blocked_path);
        let _ = std::fs::remove_dir_all(&blocked_path);
        std::fs::create_dir_all(&blocked_path).unwrap();

        HOST.with_borrow_mut(|h| {
            h.delete_immediately = false;
            h.fail_natives.insert(n::REMOVE_MODEL_HIDE);
            h.entities.insert(
                (g_fail_io.low, g_fail_io.high),
                EntityInfo { exists: true, model, entity_type: 3, belongs: true, pos: [0.0; 3] },
            );
            h.logs.clear();
        });
        let mut p_io = Placer::default();
        p_io.pending_deletes.push(PendingDelete::new(g_fail_io, model, now));
        p_io.pending_unhides.push(PendingUnhide::new(hide_spec, now));
        assert!(
            !unload_placer(&m, &mut p_io, Some(blocked_path.clone()), pid, now),
            "failed ledger write must defer unload and retain receipts"
        );
        assert_eq!(p_io.pending_deletes.len(), 1);
        assert_eq!(p_io.pending_unhides.len(), 1);
        assert!(p_io.unload_handoff.is_some());
        assert!(HOST.with_borrow(|h| h.logs.iter().any(|l| l.contains("failed to persist reload cleanup ledger"))));

        // Still blocked on retry -> stays deferred.
        assert!(!poll_unload_placer(&mut p_io, now + CLEANUP_RETRY_AFTER));
        assert_eq!(p_io.pending_deletes.len(), 1);
        assert_eq!(p_io.pending_unhides.len(), 1);

        // Unblock path -> next retry confirms ledger handoff, clears in-memory receipts, and allows unload.
        std::fs::remove_dir_all(&blocked_path).unwrap();
        assert!(
            poll_unload_placer(&mut p_io, now + CLEANUP_RETRY_AFTER * 2),
            "confirmed ledger handoff must release deferred unload"
        );
        assert!(p_io.pending_deletes.is_empty());
        assert!(p_io.pending_unhides.is_empty());
        assert!(p_io.unload_handoff.is_none());
        let text = std::fs::read_to_string(&blocked_path).unwrap();
        let parsed = parse_cleanup_ledger(&text, pid);
        assert_eq!(parsed.deletes.len(), 1);
        assert_eq!(parsed.deletes[0].0, g_fail_io);
        assert_eq!(parsed.unhides.len(), 1);
        assert_eq!(parsed.unhides[0].0, hide_spec);
        let _ = std::fs::remove_file(&blocked_path);

        // 3) Permanently failing write + permanently failing native stays bounded and eventually allows unload.
        let blocked_dir2 = std::env::temp_dir().join(format!(
            "sixm-map-objects-blocked2-{}-{}",
            std::process::id(),
            now.elapsed().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&blocked_dir2);
        std::fs::create_dir_all(&blocked_dir2).unwrap();
        let mut p_bound = Placer::default();
        p_bound.pending_unhides.push(PendingUnhide::new(hide_spec, now));
        assert!(!unload_placer(&m, &mut p_bound, Some(blocked_dir2.clone()), pid, now));
        let mut t = now;
        let mut allowed = false;
        for _ in 0..CLEANUP_MAX_ATTEMPTS {
            t += CLEANUP_RETRY_AFTER;
            if poll_unload_placer(&mut p_bound, t) {
                allowed = true;
                break;
            }
        }
        let _ = std::fs::remove_dir_all(&blocked_dir2);
        assert!(allowed, "bounded cleanup exhaustion must eventually permit DLL unload");
        assert!(p_bound.unload_handoff.is_none());
    }
}
