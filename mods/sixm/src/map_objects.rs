//! The objects of a server's map files (`maps` in resource.toml) and of server
//! resources (`prop.place` / `prop.remove` / `prop.clear`, received over
//! `sixm:props1`), placed in this game.
//!
//! A resource's map files come with its bundle, already checked by the server;
//! they are read again here and nothing in them is trusted. Server-placed props
//! share the same streaming placer and game limits. Each object is made when
//! the player comes within its `distance` and removed again beyond it (a little
//! farther, so that walking along the edge does not make and remove it over and
//! over). One the game takes away by itself is made again. The objects of a
//! resource go when it stops or restarts, and all of them when the player
//! leaves the server.
//!
//! The game makes an object a few frames after it is asked to and says nothing
//! about which one it made: the one found in its column (the game may lift a new
//! object by part of its own height), with that model, that belongs to us and is
//! no other entry's, is the one. Creation is asynchronous and the returned box is
//! not a handle we can keep: a site whose create is unresolved is never asked for
//! a second time, and a create still unmatched after [`LOST_AFTER`] is lost.
//!
//! Objects are only made while the title's script-entity table (one for every
//! object scripts make) keeps a reserve, nearest first; the rest wait.
//!
//! A hide entry takes the game's own parts of that model out of a sphere. The
//! game's hide acts only on the parts loaded when it is made (one made far away,
//! or before the place streams out and in again, takes nothing: tested
//! 2026-12-17), so while the player is within [`HIDE_RANGE`] of it it is made
//! again every [`HIDE_REFRESH`] (taken back and made in the same tick: nothing
//! shows in between), and beyond that it is taken back. It never takes objects
//! that scripts made (map files' objects included), so a map can swap a stock
//! part for its own at the same place.

use crate::world;
use larp_mod_api::natives as n;
use larp_mod_api::{Args, Guid, Mod, Vector3, game};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The most entries of one resource, as the server allows them, and of all resources.
const PER_RESOURCE: usize = sixm_script::content::MAX_MAP_ENTRIES;
const ALL: usize = 131_072;
/// The wire event carrying server-placed resource props (`prop.place` / `prop.remove` / `prop.clear`).
pub(crate) const SERVER_EVENT: &str = "sixm:props1";
/// The most server-placed props (`prop.place`) one resource, and all resources
/// together, may keep on the client.
pub(crate) const SERVER_PER_RESOURCE: usize = 512;
pub(crate) const SERVER_ALL: usize = 2048;
const MAX_SERVER_OWNER_BYTES: usize = 64;
const DEFAULT_DISTANCE: f64 = 150.0;
/// The most pending settle-property retries applied in one frame.
const MOVE_A_FRAME: usize = 32;
/// The most released models unloaded in one frame.
const UNLOAD_A_FRAME: usize = 32;
/// The most late-arrival specs probed in one look.
const LATE_A_LOOK: usize = 16;
/// Thresholds after which an unconfirmed delete logs once while staying alive for retry/handoff.
const DELETE_MAX_ATTEMPTS: u8 = 4;
const DELETE_FAIL_MAX_ATTEMPTS: u8 = 12;
const DELETE_FAIL_RETRY_MAX: Duration = Duration::from_secs(4);
const DELETE_MAX_AGE: Duration = Duration::from_secs(45);
/// Backoff and once-only log thresholds for failed cleanup natives (`DELETE_OBJECT`, `REMOVE_MODEL_HIDE`, model unload).
const CLEANUP_RETRY_AFTER: Duration = Duration::from_millis(500);
const CLEANUP_MAX_ATTEMPTS: u8 = 8;
const CLEANUP_MAX_AGE: Duration = Duration::from_secs(20);
/// Bounded retry cap for unlinking a stale cleanup ledger once all cleanup queues are already empty.
const UNLINK_MAX_ATTEMPTS: u8 = 4;
/// Immediate retry attempts during DLL unload before persisting survivors for reload.
const UNLOAD_IMMEDIATE_TRIES: usize = 3;
/// Same-process-instance ledger persisted on DLL unload when any cleanup remains unconfirmed.
const CLEANUP_LEDGER: &str = "map_objects_cleanup.txt";
/// Maximum cleanup ledger size read or written (384 KiB).
const CLEANUP_LEDGER_MAX_BYTES: usize = 384 * 1024;
/// Bounded exponential retry backoff for transiently refused `settle()` native calls.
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
/// How long the game may take to load a model before it is asked again (after
/// [`RETRY_AFTER`]). A dispatched create is never asked again: see [`LOST_AFTER`].
const LOAD_FOR: Duration = Duration::from_secs(10);
const RETRY_AFTER: Duration = Duration::from_secs(5);
/// How far from its place a new object is looked for (m): the game may put
/// a tall model's origin off the place it was asked for.
const FIND_WITHIN: f32 = 2.0;
/// When the shared script-entity tracker can't be read, our own outstanding and live
/// objects are bounded by this instead.
const FALLBACK_MAX: usize = 128;
/// Verified model bounds must be finite and their height sane.
const MAX_MATCH_HEIGHT: f32 = 512.0;
/// A create this recent is looked for between looks too ([`catch_early`]).
const EARLY_FOR: Duration = Duration::from_millis(800);
const EARLY_EVERY: Duration = Duration::from_millis(35);
const EARLY_A_FRAME: usize = 8;
/// A create unmatched this long is lost: its admission goes back and it is never asked again.
const LOST_AFTER: Duration = Duration::from_secs(30);
/// Only after a closest hit was rejected; rotate through two offsets per probe.
const OFFSET_PROBES: u8 = 2;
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

/// One hide entry of a map file: the game's parts of `model` in the sphere.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct HideSpec {
    pub model: u64,
    pub pos: [f32; 3],
    pub radius: f32,
}

impl HideSpec {
    pub(crate) fn new(model: u64, pos: [f64; 3], radius: f64) -> Result<Self, &'static str> {
        if model == 0 {
            return Err("hide: model is a non-zero 16-hex-digit hash");
        }
        if !pos.iter().all(|v| v.is_finite() && v.abs() <= REACH) {
            return Err("hide: x, y and z must be finite numbers within 100000");
        }
        if !radius.is_finite() || !(0.1..=25.0).contains(&radius) {
            return Err("hide: radius must be a number from 0.1 to 25");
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
    generation: u64,
    spec: HideSpec,
    /// When it was last made, while it is in the game.
    made: Option<Instant>,
}

/// One object of a map file or server `prop.place`.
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
            return Err("server prop: model is a non-zero 16-hex-digit hash");
        }
        if !pos.iter().all(|v| v.is_finite() && v.abs() <= REACH) {
            return Err("server prop: x, y and z must be finite numbers within 100000");
        }
        if !rotation.iter().all(|v| v.is_finite() && v.abs() <= 360.0) {
            return Err("server prop: rx, ry and rz must be finite degrees from -360 to 360");
        }
        if !distance.is_finite() || !(1.0..=1000.0).contains(&distance) {
            return Err("server prop: distance must be a number from 1 to 1000");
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

/// Parses a 64-bit model hash (`"0x"`/`"0X"` optional + 16 hex digits, nonzero).
fn parse_model_hash(raw: &str) -> Option<u64> {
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
    /// `CREATE_OBJECT` ran: its object is looked for in the model's column until found or
    /// [`LOST_AFTER`]. Never asked for a second time meanwhile.
    Asked(Pending),
    /// In the game, together with the last confirmed `frozen`/`solid` flags written to it
    /// (`None` until the corresponding native call succeeds).
    Shown {
        guid: Guid,
        frozen: Option<bool>,
        solid: Option<bool>,
    },
    /// No match after [`LOST_AFTER`]. Do not dispatch a duplicate for this entry.
    Lost,
    /// The game has no such model: never asked for.
    Refused,
}

/// A dispatched create: when, the model's height (the column it is matched in), and where
/// the bounded column probe goes on from.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Pending {
    since: Instant,
    height: f32,
    offset: u8,
}

impl Pending {
    fn new(since: Instant, height: f32) -> Self {
        Self { since, height, offset: 0 }
    }

    fn expired(self, now: Instant) -> bool {
        now.saturating_duration_since(self.since) >= LOST_AFTER
    }
}

/// What `models status` counts of the placer's creates (since the last disconnect).
#[derive(Default)]
struct Lifecycle {
    sent: u64,
    /// `CREATE_OBJECT` gave no reply: looked for like a sent one, never sent again.
    uncertain: u64,
    found: u64,
    height_found: u64,
    late_found: u64,
    disappeared: u64,
    lost: u64,
    late_expired: u64,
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

#[derive(Clone, Debug, PartialEq, Eq)]
enum Origin {
    /// Static entry from `.map.json`, retired by `(owner, generation)`.
    MapFile { generation: u64 },
    /// Authoritative server-placed prop (`prop.place`), keyed by server-assigned `id`.
    ServerProp { id: u64 },
}

struct Entry {
    owner: String,
    origin: Origin,
    spec: Spec,
    state: State,
    /// Per-component native writes still pending on a `Shown` object after partial `settle()`.
    dirty: DirtyProps,
    /// Earliest instant to retry transiently failed `settle()` writes on a `Shown` object.
    dirty_retry_at: Option<Instant>,
    /// Consecutive native-write retry count (for bounded exponential backoff).
    dirty_failures: u8,
    /// Confirmed collision-box installation state from `own_models` before `CREATE_OBJECT`.
    solid_state: SolidState,
}

impl Entry {
    fn new(owner: String, origin: Origin, spec: Spec) -> Self {
        Self { owner, origin, spec, state: State::Away, dirty: DirtyProps::default(), dirty_retry_at: None, dirty_failures: 0, solid_state: SolidState::NotRequested }
    }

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

    fn reset_away(&mut self) {
        self.state = State::Away;
        self.solid_state = SolidState::NotRequested;
        self.dirty.clear();
        self.dirty_retry_at = None;
        self.dirty_failures = 0;
    }

    fn record_dirty_failure(&mut self, m: &Mod, now: Instant) -> bool {
        self.dirty_failures = self.dirty_failures.saturating_add(1);
        if self.dirty_failures >= MOVE_MAX_ATTEMPTS {
            m.log(&format!(
                "map objects: [{}] could not apply pending update for {:016x} after {} attempt(s)",
                self.owner, self.spec.model, self.dirty_failures
            ));
            self.dirty_retry_at = None;
            false
        } else {
            self.dirty_retry_at = Some(now + move_retry_delay(self.dirty_failures));
            true
        }
    }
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
    /// Objects queued for deletion or awaiting confirmed teardown (retained until engine confirms).
    pending_deletes: Vec<PendingDelete>,
    /// Models released by removals/stops, retained until `SET_MODEL_AS_NO_LONGER_NEEDED` succeeds.
    pending_unloads: Vec<PendingUnload>,
    /// Active hides removed or replaced, retained until `REMOVE_MODEL_HIDE` succeeds or re-adopted.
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
    /// Where bounded `settle()` retries go on from (round-robin fairness).
    move_from: usize,
    /// Where bounded late-object sweeps go on from.
    late_from: usize,
    /// Entry indices by cell ([`CELL`]), and the farthest any entry is wanted from (m).
    grid: std::collections::HashMap<(i32, i32), Vec<u32>>,
    reach: f32,
    /// Entries in play: asked for, loading, shown or waiting. Every other one is away or refused.
    live: Vec<usize>,
    /// Indices into `entries` with `Origin::ServerProp`, so server prop lookups never scan map files.
    server_idx: Vec<usize>,
    /// Staged snapshot across a multi-chunk `snap` (`reset: true` .. `done: true`).
    /// Committed atomically on `done: true` (pruning replaced entries *before* inserting new ones).
    server_snap: Option<std::collections::BTreeMap<u64, (String, Spec)>>,
    /// Grid cells or max reach changed: rebuild `grid` on the next `look()` (never in `flush_pending`).
    grid_dirty: bool,
    /// `entries` shrank via `retain`: rebuild `live` before the next frame's retries or look.
    live_dirty: bool,
    /// `entries` shrank via `retain`: rebuild `server_idx` before the next server prop lookup.
    server_dirty: bool,
    /// At least one `Shown` entry has `dirty.any()` with retries remaining.
    pending_moves: bool,
    /// Active when DLL unload could not confirm cleanup retirement or async ledger handoff yet;
    /// keeps remaining receipts alive and defers final DLL unload via `can_unload()`.
    unload_handoff: Option<UnloadHandoff>,
    /// True once a non-empty reload cleanup ledger has been atomically committed during unload,
    /// so a repeated `unload()` call cannot unlink the committed ledger.
    ledger_handed_off: bool,
    /// Set when a reload cleanup ledger is being read/retried off the game frame; preserves
    /// the file on recoverable I/O errors and applies only generation-matched results.
    pending_ledger_load: Option<PendingLedgerLoad>,
    /// Single active background ledger worker (Read, Write, or Unlink).
    active_ledger_job: Option<LedgerJob>,
    /// Monotonic generation tag for background cleanup-ledger requests.
    ledger_gen: u64,
    /// Monotonic revision bumped whenever local unload survivors change (for Write commit ACK).
    survivors_rev: u64,
    /// Path confirmed absent/unlinked on disk so clean unloads skip redundant Unlink I/O.
    known_absent_path: Option<std::path::PathBuf>,
    /// Superseded background ledger jobs kept until finished & joined (never detached).
    retired_ledger_jobs: Vec<LedgerJob>,
    /// Where [`catch_early`] goes on from, and when it last ran.
    early_from: usize,
    early_at: Option<Instant>,
    lifecycle: Lifecycle,
    /// Shown at the last look, and wanted but held back for the table's reserve.
    shown: usize,
    waiting_rows: usize,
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

/// The grid, live list and server index made again from the entries.
fn index(p: &mut Placer) {
    p.grid.clear();
    p.reach = 0.0;
    p.live.clear();
    p.server_idx.clear();
    for (i, e) in p.entries.iter().enumerate() {
        p.grid.entry(cell_of(e.spec.pos)).or_default().push(i as u32);
        p.reach = p.reach.max(e.spec.distance + KEEP_BEYOND);
        if in_play(e.state) {
            p.live.push(i);
        }
        if e.is_server_prop() {
            p.server_idx.push(i);
        }
    }
    p.grid_dirty = false;
    p.live_dirty = false;
    p.server_dirty = false;
}

fn in_play(s: State) -> bool {
    !matches!(s, State::Away | State::Lost | State::Refused)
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
                .filter(|h| is_active_hide(h, &p.leaving))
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
        p.entries.extend(specs.into_iter().map(|spec| Entry::new(owner.to_owned(), Origin::MapFile { generation }, spec)));
        p.grid_dirty = true;
    });
}

/// Whether what `owner` brought with `generation` is on its way out.
fn leaves(leaving: &[(String, u64)], owner: &str, generation: u64) -> bool {
    leaving.iter().any(|(o, g)| o == owner && *g == generation)
}

/// Every generation of `owner`'s map-file entries and hides now: what a stop or
/// a restart retires, and nothing that comes after (leaves server props alone).
fn retire(p: &mut Placer, owner: &str) {
    let mut gens: Vec<u64> = p
        .entries
        .iter()
        .filter(|e| e.owner == owner)
        .filter_map(Entry::map_generation)
        .chain(
            p.hides
                .iter()
                .filter(|h| h.owner == owner)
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

/// The player leaves the server: every object goes and every hide is taken
/// back, now. Requests still open are given up: their models released, and an
/// object that turns up for one later is deleted (late spawns and unconfirmed
/// cleanups outlive this so subsequent ticks confirm or retry them).
pub fn clear(m: &Mod) {
    let now = Instant::now();
    let mut q = with(|p| {
        let mut q = take_all_for_cleanup(p, now);
        p.late = std::mem::take(&mut q.late);
        q
    });
    q.deletes.retain_mut(|pd| !step_delete(m, pd, now));
    q.unhides.retain_mut(|uh| !step_unhide(m, uh, now));
    q.unloads.retain_mut(|ul| !step_unload(m, ul, now));
    if !q.deletes.is_empty() || !q.unhides.is_empty() || !q.unloads.is_empty() {
        with(|p| {
            for pd in q.deletes {
                push_pending_delete(&mut p.pending_deletes, pd);
            }
            for uh in q.unhides {
                if !adopt_active_hide(&mut p.hides, &p.leaving, uh.spec, now) {
                    push_pending_unhide(&mut p.pending_unhides, uh);
                }
            }
            for ul in q.unloads {
                if !model_in_use(p, ul.model, None) {
                    push_pending_unload(&mut p.pending_unloads, ul);
                }
            }
            p.survivors_rev = p.survivors_rev.wrapping_add(1);
        });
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
    wanted.sort_unstable_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
    wanted.into_iter().take(room.min(budget)).map(|(i, _)| i).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TrackerCount {
    pub(crate) used: usize,
    pub(crate) size: usize,
    pub(crate) free_empty: bool,
}

fn tracker_count() -> Option<TrackerCount> {
    #[cfg(windows)]
    { crate::own_models::script_tracker::count() }
    #[cfg(not(windows))]
    { None }
}

/// Pending asks might not be present in the shared count yet. Double-counting
/// one that already appeared is conservative. We never credit a requested delete.
fn row_room(sample: Option<TrackerCount>, shown_or_leaving: usize, pending: usize) -> usize {
    let local = shown_or_leaving.saturating_add(pending);
    let headroom = match sample {
        Some(t) if t.free_empty => 0,
        Some(t) => t.size.saturating_sub(t.size.div_ceil(4).max(64))
            .saturating_sub(t.used).saturating_sub(pending),
        None => FALLBACK_MAX.saturating_sub(local),
    };
    headroom.min(SHOWN_MAX.saturating_sub(local))
}

/// The table's use and the placer's counts, for `models status`.
#[cfg(windows)]
pub(crate) fn headroom_status() -> String {
    let tracker = tracker_count().map_or_else(
        || format!("unavailable (fallback {FALLBACK_MAX})"),
        |t| format!("{}/{} (reserve {})", t.used, t.size, t.size.div_ceil(4).max(64)),
    );
    let census = crate::own_models::script_tracker::census_status();
    with(|p| {
        let l = &p.lifecycle;
        let asked = p.entries.iter().filter(|e| matches!(e.state, State::Asked(_))).count();
        format!("; script-entity tracker {tracker}; map objects shown={} waiting for rows={} leaving={} asked={asked} late={}{census}; map lifecycle sent={} uncertain={} found={} height_found={} late_found={} late_expired={} disappeared={} lost={}",
            p.shown, p.waiting_rows, p.pending_deletes.len(), p.late.len(), l.sent, l.uncertain,
            l.found, l.height_found, l.late_found, l.late_expired, l.disappeared, l.lost)
    })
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
    /// `CREATE_OBJECT` gave no reply: it may still have made the object, so the entry is
    /// `State::Asked` too and is looked for, never asked for again (lost after [`LOST_AFTER`]).
    Uncertain,
    /// Collision installation is transiently pending: stay in `State::Loading`.
    Pending,
    /// Timed out waiting for collision, or refused unverified keyed model: moved to `State::Wait`.
    TimedOut,
}

/// Grows the model's boxes ([`crate::own_models::fit_model`], through `prepare_solid`) and
/// readies its collision: what the entry's object is made with. Before [`model_height`] is read,
/// as on main: a grown model is taller than its stock part, and its new object comes out raised
/// by part of that height. `Err` when it can't be asked for now.
fn prepare_entry(
    m: &Mod,
    entry: &mut Entry,
    now: Instant,
    load_since: Instant,
    prepare_solid: &mut impl FnMut(&Mod, &Spec) -> crate::own_models::SolidStatus,
) -> Result<SolidState, AskOutcome> {
    let spec = entry.spec;
    let prep = prepare_solid(m, &spec);
    if prep == crate::own_models::SolidStatus::RefusedPlacement {
        entry.solid_state = SolidState::Refused;
        entry.state = State::Wait(now + RETRY_AFTER);
        return Err(AskOutcome::TimedOut);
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
                    return Err(AskOutcome::TimedOut);
                }
                return Err(AskOutcome::Pending);
            }
            crate::own_models::SolidStatus::Refused | crate::own_models::SolidStatus::RefusedPlacement => {
                SolidState::Refused
            }
        }
    } else {
        SolidState::NotRequested
    };
    Ok(solid_state)
}

/// `CREATE_OBJECT` for a prepared entry, matched afterwards in `height`'s column.
fn dispatch_entry(m: &Mod, entry: &mut Entry, now: Instant, height: f32, solid_state: SolidState) -> AskOutcome {
    // A create is never repeated: one without a reply may have made its object all the same,
    // and a second would leave the first holding a script-entity row for good.
    let dispatched = create_object(m, &entry.spec);
    entry.solid_state = solid_state;
    entry.state = State::Asked(Pending::new(now, height));
    if dispatched { AskOutcome::Asked } else { AskOutcome::Uncertain }
}

fn closest(m: &Mod, model: u64, pos: Vector3, radius: f32) -> Option<Guid> {
    let args = Args::new().vector(pos).float(radius).u64(model).bool(false).bool(false).bool(false);
    Some(m.call(n::GET_CLOSEST_OBJECT_OF_TYPE, &args)?.guid())
}

/// Where the game has `g`, if it says.
fn at(m: &Mod, g: Guid) -> Option<Vector3> {
    game::coords(m, g)
}

fn height_from_bounds(min_z: f32, max_z: f32) -> Option<f32> {
    let height = max_z - min_z;
    (height.is_finite() && height >= 0.0 && height <= MAX_MATCH_HEIGHT)
        .then_some(height.max(FIND_WITHIN))
}

/// The model's height from `GET_MODEL_DIMENSIONS`: the column its new object is matched in.
fn model_height(m: &Mod, model: u64) -> Option<f32> {
    // Same out-array layout as the existing held-prop dimension probe.
    let mut min = [f32::NAN; 8];
    let mut max = [f32::NAN; 8];
    let args = Args::new().u64(model).ptr(min.as_mut_ptr()).ptr(max.as_mut_ptr());
    m.call(n::GET_MODEL_DIMENSIONS, &args)?;
    height_from_bounds(min[2], max[2])
}

/// The engine may lift the starting origin by part of the model's height.
fn in_column(s: &Spec, at: Vector3, height: f32) -> bool {
    let dz = at.z - s.pos[2];
    (at.x - s.pos[0]).hypot(at.y - s.pos[1]) <= FIND_WITHIN
        && (-FIND_WITHIN..=height).contains(&dz)
}

fn column_query(s: &Spec, height: f32) -> (Vector3, f32) {
    let half = (height + FIND_WITHIN) * 0.5;
    (Vector3::new(s.pos[0], s.pos[1], s.pos[2] + half - FIND_WITHIN), half.hypot(FIND_WITHIN))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Site {
    Empty,
    /// Only a recently deleted object of ours stands in the column: retry next look.
    Deleting,
    Occupied,
}

/// One search's answer: a shown neighbour of ours doesn't block a new object, one being
/// deleted does for now, anything else in the column (`inside`) does.
fn classify_site_in(
    closest_guid: Option<Guid>,
    closest_pos: impl FnOnce(Guid) -> Option<Vector3>,
    inside: impl FnOnce(Vector3) -> bool,
    shown: &[Guid],
    doomed: &[Guid],
) -> Site {
    match closest_guid {
        Some(g) if g == Guid::NONE || shown.contains(&g) => Site::Empty,
        Some(g) if doomed.contains(&g) => {
            if closest_pos(g).is_some_and(|v| !inside(v)) {
                Site::Empty
            } else {
                Site::Deleting
            }
        }
        Some(g) => {
            if closest_pos(g).is_some_and(|v| !inside(v)) {
                Site::Empty
            } else {
                Site::Occupied
            }
        }
        None => Site::Occupied,
    }
}

#[cfg(test)]
fn classify_site(
    closest_guid: Option<Guid>,
    closest_pos: impl FnOnce(Guid) -> Option<Vector3>,
    target_pos: [f32; 3],
    shown: &[Guid],
    doomed: &[Guid],
) -> Site {
    classify_site_in(closest_guid, closest_pos, |v| dist(target_pos, v) <= FIND_WITHIN, shown, doomed)
}

/// Nothing of `s`'s model in its column (around its place and up to `height` above), other
/// than the map's own objects (`shown`) of other entries: only then is an object asked for
/// there, so what turns up afterwards is the one asked for and never another feature's prop.
/// If the closest object is one of ours currently being deleted (`doomed`), wait one look
/// rather than taking a 5 s backoff.
fn site_status(m: &Mod, s: &Spec, shown: &[Guid], doomed: &[Guid], height: f32) -> Site {
    let (center, radius) = column_query(s, height);
    [(v3(s.pos), FIND_WITHIN), (center, radius)]
        .into_iter()
        .map(|(c, r)| classify_site_in(closest(m, s.model, c, r), |g| at(m, g), |v| in_column(s, v, height), shown, doomed))
        .max()
        .unwrap_or(Site::Empty)
}

/// The object made for `s`, once the game has it: ours, an object of its model, loose, in its
/// column, and none of `taken` (which includes both `Shown` and doomed/deleting guids). With
/// whether it was found above the old sphere (by its height).
fn made(m: &Mod, s: &Spec, taken: &[Guid], pending: &mut Pending) -> Option<(Guid, bool)> {
    let height = pending.height;
    let accepts = |g| {
        if g == Guid::NONE || taken.contains(&g) { return None; }
        let pos = at(m, g)?;
        if !in_column(s, pos, height) { return None; }
        let a = Args::new().guid(g);
        (world::model_of(m, g)? == s.model
            && m.call(n::GET_ENTITY_TYPE, &a)?.int() == 3
            && m.call(n::DOES_ENTITY_BELONG_TO_THIS_SCRIPT, &Args::new().guid(g).bool(false))?.bool()
            && m.call(n::GET_ENTITY_ATTACHED_TO, &a)?.guid() == Guid::NONE)
            .then_some((g, dist(s.pos, pos) > FIND_WITHIN))
    };
    probe_column(s, pending, |at, radius| closest(m, s.model, at, radius), accepts)
}

/// A request given up on (`since`): looked for with its model's height when the game says it.
fn made_late(m: &Mod, s: &Spec, taken: &[Guid], since: Instant) -> Option<(Guid, bool)> {
    let mut pending = Pending::new(since, model_height(m, s.model).unwrap_or(FIND_WITHIN));
    made(m, s, taken, &mut pending)
}

/// Do not keep asking the same two centres after the nearest object was
/// rejected. Sample above/below the blocker and across the column on later
/// looks. The original model, ownership and cylinder checks still decide.
fn probe_column(
    s: &Spec, pending: &mut Pending,
    mut query: impl FnMut(Vector3, f32) -> Option<Guid>,
    mut accept: impl FnMut(Guid) -> Option<(Guid, bool)>,
) -> Option<(Guid, bool)> {
    let origin = v3(s.pos);
    if let Some(hit) = query(origin, FIND_WITHIN).and_then(&mut accept) {
        return Some(hit);
    }
    let (center, radius) = column_query(s, pending.height);
    let hit = query(center, radius)?;
    if hit == Guid::NONE {
        // This sphere encloses the whole accepted column.
        return None;
    }
    if let Some(found) = accept(hit) { return Some(found); }

    // Alternate low/high anchors and cardinal XY offsets. The probe radius
    // is unchanged; the shifted centre changes which candidate ranks first.
    // This is a bounded best effort, not a pool scan or proof of absence.
    const LEVELS: [f32; 5] = [1.0, 0.5, 0.75, 0.25, 0.0];
    const OFFSETS: [(f32, f32); 5] = [(0.0, 0.0), (1.5, 0.0), (0.0, 1.5), (-1.5, 0.0), (0.0, -1.5)];
    for _ in 0..OFFSET_PROBES {
        let i = usize::from(pending.offset);
        pending.offset = (pending.offset + 1) % ((LEVELS.len() * OFFSETS.len()) as u8);
        let fraction = LEVELS[i % LEVELS.len()];
        let (dx, dy) = OFFSETS[i / LEVELS.len()];
        let z = origin.z - FIND_WITHIN + (pending.height + FIND_WITHIN) * fraction;
        if let Some(found) = query(Vector3::new(origin.x + dx, origin.y + dy, z), radius)
            .filter(|&g| g != hit).and_then(&mut accept)
        {
            return Some(found);
        }
    }
    None
}

/// An object model, not a person's or a car's. `None`: the game didn't say.
fn object_model(m: &Mod, model: u64) -> Option<bool> {
    let one = Args::new().u64(model);
    Some(!m.call(n::IS_MODEL_A_PED, &one)?.bool() && !m.call(n::IS_MODEL_A_VEHICLE, &one)?.bool())
}

/// An already dispatched request nearby (asked, or given up on but maybe still coming) can
/// find the same entity: two unidentified creates whose same-model columns overlap never run
/// together. Loading alone does not block: nearest-first dispatch makes the first ask win.
fn crowded(p: &Placer, look: &[usize], me: usize, height: f32) -> bool {
    crowded_in(&p.entries, look, &p.late, me, height)
}

/// `look`: the entries to compare with; every open request is among them. A request given up
/// on is taken at the old sphere's height ([`FIND_WITHIN`]).
fn crowded_in(entries: &[Entry], look: &[usize], late: &[(Spec, Instant)], me: usize, height: f32) -> bool {
    let s = &entries[me].spec;
    let overlaps = |o: &Spec, other: f32| o.model == s.model
        && (o.pos[0] - s.pos[0]).hypot(o.pos[1] - s.pos[1]) <= 2.0 * FIND_WITHIN
        && o.pos[2] - FIND_WITHIN <= s.pos[2] + height
        && s.pos[2] - FIND_WITHIN <= o.pos[2] + other;
    look.iter().any(|&i| {
        let e = &entries[i];
        i != me && matches!(e.state, State::Asked(r) if overlaps(&e.spec, r.height))
    }) || late.iter().any(|(o, _)| overlaps(o, FIND_WITHIN))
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

/// The models map files and server props place, each once.
pub(crate) fn models() -> Vec<u64> {
    with(|p| {
        let mut out: Vec<u64> = p.entries.iter().map(|e| e.spec.model).collect();
        out.sort_unstable();
        out.dedup();
        out
    })
}

/// Drains queued removals/unhides/unloads and retries failed `settle()` writes
/// each frame, and looks at all entries every [`LOOK_EVERY`]: makes, finds,
/// keeps and removes.
/// Server-placed props whose owning resource is listed in `defer_server_owners`
/// (its resource bundle is still downloading) stay in `Away` until it arrives or times out.
pub fn tick(m: &Mod, now: Instant, defer_server_owners: &[String]) {
    with(|p| {
        flush_pending(m, p, now);
        if p.looked.is_some_and(|at| now.saturating_duration_since(at) < LOOK_EVERY) {
            catch_early(m, p, now);
            return;
        }
        if p.entries.is_empty()
            && p.hides.is_empty()
            && p.leaving.is_empty()
            && p.late.is_empty()
            && p.pending_deletes.is_empty()
            && p.pending_unhides.is_empty()
            && p.pending_unloads.is_empty()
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

/// What blocks a new object's site: shown objects of other entries (never theirs to find)
/// and our objects being deleted.
fn taken(p: &Placer, look: &[usize]) -> Vec<Guid> {
    look.iter()
        .filter_map(|&j| p.entries[j].state.guid())
        .chain(p.pending_deletes.iter().map(|d| d.guid))
        .collect()
}

/// The object found for entry `i` (asked for with `r`): put in place and shown.
fn take_found(m: &Mod, p: &mut Placer, look: &[usize], i: usize, g: Guid, used_height: bool, now: Instant) {
    let spec = p.entries[i].spec;
    let (frozen, solid, dirty) = settle(m, g, &spec);
    let e = &mut p.entries[i];
    e.state = State::Shown { guid: g, frozen, solid };
    e.dirty = dirty;
    if dirty.any() {
        e.dirty_failures = 1;
        e.dirty_retry_at = Some(now + move_retry_delay(1));
        p.pending_moves = true;
    } else {
        e.dirty_retry_at = None;
        e.dirty_failures = 0;
    }
    p.lifecycle.found = p.lifecycle.found.saturating_add(1);
    if used_height { p.lifecycle.height_found = p.lifecycle.height_found.saturating_add(1); }
    maybe_unload_model(m, p, look, spec.model, i, now);
}

/// Recent requests only: settle before the next 200 ms placement pass. The
/// normal look owns all new requests, retirements and grid rebuilds.
fn catch_early(m: &Mod, p: &mut Placer, now: Instant) {
    if p.grid_dirty || p.live_dirty || p.live.is_empty()
        || p.early_at.is_some_and(|at| now.saturating_duration_since(at) < EARLY_EVERY) { return; }
    let is_recent = |r: Pending| now.saturating_duration_since(r.since) < EARLY_FOR;
    if !p.live.iter().any(|&i| matches!(p.entries[i].state, State::Asked(r) if is_recent(r))) { return; }
    p.early_at = Some(now);
    let live = p.live.clone();
    let len = live.len();
    let mut occupied = taken(p, &live);
    let mut checked = 0;
    for k in 0..len {
        let at = (p.early_from + k) % len;
        let i = live[at];
        let e = &p.entries[i];
        let State::Asked(mut r) = e.state else { continue };
        if !is_recent(r) || e.map_leaving(&p.leaving) { continue; }
        checked += 1;
        let spec = e.spec;
        if let Some((g, used_height)) = made(m, &spec, &occupied, &mut r) {
            take_found(m, p, &live, i, g, used_height, now);
            occupied.push(g);
        } else {
            p.entries[i].state = State::Asked(r);
        }
        if checked == EARLY_A_FRAME {
            p.early_from = (at + 1) % len;
            break;
        }
    }
}

/// What became of a loaded entry's turn to be asked for.
enum LoadedStep {
    /// `CREATE_OBJECT` ran.
    Asked,
    /// Not yet (collision, site, a neighbour's create, the native): stays loading.
    Busy,
    /// Given up for a while: waits [`RETRY_AFTER`].
    Wait,
}

/// A loading entry whose model is in: its column's height, then its neighbours and its site,
/// then the ask.
fn ask_loaded(
    m: &Mod,
    p: &mut Placer,
    look: &[usize],
    i: usize,
    now: Instant,
    since: Instant,
    prepare_solid: &mut impl FnMut(&Mod, &Spec) -> crate::own_models::SolidStatus,
) -> LoadedStep {
    let spec = p.entries[i].spec;
    let late = now.saturating_duration_since(since) > LOAD_FOR;
    // Main's order (#800): prepare_model, then model_height, then crowding and the site, then
    // the admission check right before the create.
    let solid_state = match prepare_entry(m, &mut p.entries[i], now, since, prepare_solid) {
        Ok(s) => s,
        Err(AskOutcome::Pending) => return LoadedStep::Busy,
        Err(_) => return LoadedStep::Wait,
    };
    let Some(height) = model_height(m, spec.model) else {
        // Do not publish an object without a meaningful match envelope.
        if late {
            m.log(&format!("map objects: [{}] {:016x} has no dimensions in {} s", p.entries[i].owner, spec.model, LOAD_FOR.as_secs()));
            p.entries[i].state = State::Wait(now + RETRY_AFTER);
            return LoadedStep::Wait;
        }
        return LoadedStep::Busy;
    };
    if crowded(p, look, i, height) {
        // Its turn comes at a later look.
        return LoadedStep::Busy;
    }
    let shown: Vec<Guid> = look.iter().filter_map(|&j| p.entries[j].state.guid()).collect();
    let doomed: Vec<Guid> = p.pending_deletes.iter().map(|d| d.guid).collect();
    match site_status(m, &spec, &shown, &doomed, height) {
        Site::Empty => {}
        Site::Deleting if !late => return LoadedStep::Busy,
        Site::Deleting | Site::Occupied => {
            p.entries[i].state = State::Wait(now + RETRY_AFTER);
            return LoadedStep::Wait;
        }
    }
    // Admission right before the create, as main's `ask(.., admit)`: shown and being deleted
    // hold rows; dispatched creates (asked, and given up on but maybe coming) may soon.
    let occupied = shown.len() + p.pending_deletes.len();
    let pending = look.iter().filter(|&&j| matches!(p.entries[j].state, State::Asked(_))).count() + p.late.len();
    if row_room(tracker_count(), occupied, pending) == 0 {
        return LoadedStep::Busy;
    }
    match dispatch_entry(m, &mut p.entries[i], now, height, solid_state) {
        AskOutcome::Uncertain => {
            p.lifecycle.uncertain = p.lifecycle.uncertain.saturating_add(1);
            LoadedStep::Asked
        }
        _ => {
            p.lifecycle.sent = p.lifecycle.sent.saturating_add(1);
            LoadedStep::Asked
        }
    }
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
            // probing every 200 ms.
            if p.pending_deletes[idx].last_ask.is_none() && now < p.pending_deletes[idx].next_try {
                continue;
            }
            if step_delete(m, &mut p.pending_deletes[idx], now) {
                drop_indices.push(idx);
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
                State::Asked(r) => {
                    late.push((e.spec, r.since));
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
        p.server_dirty = true;
        for model in models {
            queue_unload(&mut p.pending_unloads, model, now);
        }
        for (spec, since) in late {
            push_late(&mut p.late, spec, since);
        }
        p.leaving = leaving
            .into_iter()
            .filter(|l| {
                let l = std::slice::from_ref(l);
                p.entries.iter().any(|e| e.map_leaving(l))
                    || p.hides.iter().any(|h| leaves(l, &h.owner, h.generation))
            })
            .collect();
    }
    // Objects that turned up for requests given up on: bounded probe sweep per look.
    if !p.late.is_empty() {
        let before = p.late.len();
        p.late.retain(|(_, since)| now.saturating_duration_since(*since) < LATE_FOR);
        let expired = (before - p.late.len()) as u64;
        p.lifecycle.lost = p.lifecycle.lost.saturating_add(expired);
        p.lifecycle.late_expired = p.lifecycle.late_expired.saturating_add(expired);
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
                let (spec, since) = p.late[idx];
                if let Some((g, used_height)) = made_late(m, &spec, &taken, since) {
                    start_delete(m, &mut p.pending_deletes, g, spec.model, now);
                    taken.push(g);
                    remove.push(idx);
                    p.lifecycle.late_found = p.lifecycle.late_found.saturating_add(1);
                    if used_height { p.lifecycle.height_found = p.lifecycle.height_found.saturating_add(1); }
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
    let Some(me) = me else {
        if p.live_dirty {
            rebuild_live(p);
        }
        p.shown = p.live.iter().filter(|&&i| matches!(p.entries[i].state, State::Shown { .. })).count();
        p.waiting_rows = 0;
        return;
    };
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
            e.reset_away();
        } else if checked < CHECK_A_LOOK {
            checked += 1;
            if world::existence(m, guid) == Some(false) {
                e.reset_away();
                p.lifecycle.disappeared = p.lifecycle.disappeared.saturating_add(1);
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
            State::Asked(mut r) => {
                let taken = taken(p, &look);
                if let Some((g, used_height)) = made(m, &spec, &taken, &mut r) {
                    if !in_reach(dist(spec.pos, me), spec.distance, true) {
                        // Out of reach before it was found: still the original object, deleted.
                        start_delete(m, &mut p.pending_deletes, g, spec.model, now);
                        p.entries[i].reset_away();
                        p.lifecycle.late_found = p.lifecycle.late_found.saturating_add(1);
                        if used_height { p.lifecycle.height_found = p.lifecycle.height_found.saturating_add(1); }
                        maybe_unload_model(m, p, &look, spec.model, i, now);
                    } else {
                        take_found(m, p, &look, i, g, used_height, now);
                    }
                } else if r.expired(now) {
                    // Never asked for a second time: a second create would leave the first
                    // holding a script-entity row for good if it turns up. It goes to the late
                    // list instead: looked for (with its model's height now) and deleted if it
                    // turns up, which gives its row back; counted lost when that runs out.
                    m.log(&format!("map objects: [{}] {:016x} at {:?} not found {} s after asking; lost", p.entries[i].owner, spec.model, spec.pos, LOST_AFTER.as_secs()));
                    p.entries[i].state = State::Lost;
                    push_late(&mut p.late, spec, now);
                    maybe_unload_model(m, p, &look, spec.model, i, now);
                } else {
                    p.entries[i].state = State::Asked(r);
                    busy += 1;
                }
            }
            State::Loading(since) => {
                if !in_reach(dist(spec.pos, me), spec.distance, false) {
                    // Gone out of reach while it loaded.
                    p.entries[i].state = State::Away;
                    p.entries[i].solid_state = SolidState::NotRequested;
                    maybe_unload_model(m, p, &look, spec.model, i, now);
                } else if !faded_in || asks >= ASK_A_LOOK || crowded(p, &look, i, FIND_WITHIN) {
                    // Its turn comes at a later look.
                    busy += 1;
                } else if world::load_model(m, spec.model) {
                    last_load_pos = Some(pos);
                    asks += 1;
                    match ask_loaded(m, p, &look, i, now, since, &mut prepare_solid) {
                        LoadedStep::Asked | LoadedStep::Busy => busy += 1,
                        LoadedStep::Wait => maybe_unload_model(m, p, &look, spec.model, i, now),
                    }
                } else if now.duration_since(since) > LOAD_FOR {
                    m.log(&format!("map objects: [{}] {:016x} not loaded in {} s", p.entries[i].owner, spec.model, LOAD_FOR.as_secs()));
                    p.entries[i].state = State::Wait(now + RETRY_AFTER);
                    maybe_unload_model(m, p, &look, spec.model, i, now);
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
            // A model key still being made: placed once it is, not refused.
            .filter(|&(i, _)| {
                #[cfg(windows)]
                {
                    let e = &p.entries[i];
                    !crate::own_models::placement_key_pending(&e.owner, e.spec.model)
                }
                #[cfg(not(windows))]
                { let _ = i; true }
            })
            .collect();
        // Shown and being deleted hold rows; dispatched or loading creates may soon.
        let room = if wanted.is_empty() {
            0
        } else {
            row_room(tracker_count(), shown_now + p.pending_deletes.len(), busy + p.late.len())
        };
        p.shown = shown_now;
        p.waiting_rows = wanted.len().saturating_sub(room);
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
            // Never beside an open request of the same model, never where something of it
            // stands (checked again in its column once its model is in).
            if crowded(p, &look, i, FIND_WITHIN) {
                continue;
            }
            p.entries[i].state = State::Loading(now);
            if world::load_model(m, spec.model)
                && matches!(ask_loaded(m, p, &look, i, now, now, &mut prepare_solid), LoadedStep::Wait)
            {
                maybe_unload_model(m, p, &look, spec.model, i, now);
            }
        }
    }
    // In play from now on: only entries this look went through can have come into play.
    p.live = look.into_iter().filter(|&i| in_play(p.entries[i].state)).collect();
}

fn format_status(p: &Placer) -> String {
    // entries, shown, loading, asked, waiting, refused, hides, solid_pending, solid_refused, lost
    let mut by: std::collections::BTreeMap<&str, [usize; 10]> = Default::default();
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
            State::Asked(_) => 3,
            State::Wait(_) => 4,
            State::Refused => 5,
            State::Lost => 9,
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
                "map objects: [{o}] {} entries, {} in the game, {} loading, {} asked for, {} waiting, {} refused{solid_note}, {} lost; {} hides in the game",
                c[0], c[1], c[2], c[3], c[4], c[5], c[9], c[6]
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What `mod sixm maps` shows: entries and objects in the game, by resource.
pub fn status() -> String {
    with(|p| format_status(p))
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
    logged_stuck: bool,
}

impl PendingDelete {
    fn new(guid: Guid, model: u64, now: Instant) -> Self {
        Self { guid, model, queued_at: now, last_ask: None, cooldown_until: None, next_try: now, ask_attempts: 0, fail_attempts: 0, logged_stuck: false }
    }
    fn total_attempts(&self) -> u8 { self.ask_attempts.saturating_add(self.fail_attempts) }
}

fn delete_cooldown_rem(pd: &PendingDelete, now: Instant) -> Duration {
    match (pd.cooldown_until, pd.last_ask) {
        (Some(until), _) => until.saturating_duration_since(now),
        (None, Some(t)) => world::DeleteLedger::AGAIN_AFTER.saturating_sub(now.saturating_duration_since(t)),
        (None, None) => Duration::ZERO,
    }
}

fn cleanup_retry_delay(attempts: u8) -> Duration {
    CLEANUP_RETRY_AFTER.saturating_mul(1u32 << u32::from(attempts.saturating_sub(1).min(3))).min(DELETE_FAIL_RETRY_MAX)
}

#[derive(Clone, Copy, Debug)]
struct PendingUnhide { spec: HideSpec, queued_at: Instant, next_try: Instant, attempts: u8, logged_stuck: bool }

impl PendingUnhide {
    fn new(spec: HideSpec, now: Instant) -> Self { Self { spec, queued_at: now, next_try: now, attempts: 0, logged_stuck: false } }
    fn failed_once(spec: HideSpec, now: Instant) -> Self { Self { spec, queued_at: now, next_try: now + CLEANUP_RETRY_AFTER, attempts: 1, logged_stuck: false } }
}

#[derive(Clone, Copy, Debug)]
struct PendingUnload { model: u64, queued_at: Instant, next_try: Instant, attempts: u8, logged_stuck: bool }

impl PendingUnload {
    fn new(model: u64, now: Instant) -> Self { Self { model, queued_at: now, next_try: now, attempts: 0, logged_stuck: false } }
    fn failed_once(model: u64, now: Instant) -> Self { Self { model, queued_at: now, next_try: now + CLEANUP_RETRY_AFTER, attempts: 1, logged_stuck: false } }
}

fn maybe_unload_model(m: &Mod, p: &mut Placer, look: &[usize], model: u64, skip: usize, now: Instant) {
    if !model_in_use_in(&p.entries, look, model, Some(skip)) && !unload_model(m, model) {
        push_pending_unload(&mut p.pending_unloads, PendingUnload::failed_once(model, now));
    }
}

/// Process-instance identity (PID + OS process creation stamp) so a ledger from an
/// earlier process cannot match after PID reuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProcessInstance {
    pid: u32,
    created: u64,
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_proc_stat_starttime(stat: &str) -> Option<u64> {
    let after_comm = stat.rsplit_once(')')?.1;
    after_comm
        .split_whitespace()
        .nth(19)?
        .parse::<u64>()
        .ok()
        .filter(|&t| t != 0)
}

#[cfg(windows)]
fn current_process_created() -> Option<u64> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let mut created = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let mut exit = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let mut kernel = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let mut user = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let ok = unsafe {
        GetProcessTimes(GetCurrentProcess(), &mut created, &mut exit, &mut kernel, &mut user)
    };
    if ok == 0 {
        return None;
    }
    let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    (ticks != 0).then_some(ticks)
}

#[cfg(target_os = "linux")]
fn current_process_created() -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    parse_linux_proc_stat_starttime(&stat)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn current_process_created() -> Option<u64> {
    None
}

fn current_process_instance() -> Option<ProcessInstance> {
    let pid = std::process::id();
    if pid == 0 {
        return None;
    }
    let created = current_process_created()?;
    (created != 0).then_some(ProcessInstance { pid, created })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LedgerJobKind {
    Read,
    Write,
    Unlink,
}

enum LedgerOp {
    Read {
        path: std::path::PathBuf,
        proc_id: ProcessInstance,
        unlink_on_load: bool,
    },
    Write {
        path: std::path::PathBuf,
        proc_id: ProcessInstance,
        ledger: CleanupLedger,
        revision: u64,
    },
    Unlink {
        path: std::path::PathBuf,
    },
}

enum BgLedgerOutcome {
    /// File read & parsed for `proc_id`; `unlinked` is false if deferred or canceled before unlink.
    Loaded { ledger: CleanupLedger, unlinked: bool },
    NotFound,
    /// Oversized or invalid UTF-8; unlinked on the background worker.
    Corrupt(&'static str),
    /// Atomic write + `sync_all` + replace committed on disk for `revision`.
    Written { revision: u64 },
    /// Ledger file removed (or already absent).
    Unlinked,
    /// Recoverable filesystem I/O error; file / receipts preserved for retry.
    Io(String),
    /// Canceled before reading/unlinking; file remains untouched on disk.
    Canceled,
}

struct BgLedgerReply {
    generation: u64,
    kind: LedgerJobKind,
    path: std::path::PathBuf,
    outcome: BgLedgerOutcome,
}

struct LedgerJob {
    generation: u64,
    kind: LedgerJobKind,
    path: std::path::PathBuf,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    rx: std::sync::mpsc::Receiver<BgLedgerReply>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LedgerJob {
    fn cancel(&self) {
        if self.kind == LedgerJobKind::Read {
            self.cancel.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    /// Non-blocking poll: returns `Some(reply)` only after the worker thread has finished
    /// and been joined, so the game frame never waits and the DLL never unloads while
    /// a background thread is still executing.
    fn poll_finished(&mut self) -> Option<BgLedgerReply> {
        if self.thread.as_ref().is_some_and(|t| !t.is_finished()) {
            return None;
        }
        Some(self.join_reply())
    }

    /// Blocking join used only when unloading under a legacy loader without
    /// `larp_host_deferred_unload_v1`.
    fn wait_finished(&mut self) -> BgLedgerReply {
        self.join_reply()
    }

    fn join_reply(&mut self) -> BgLedgerReply {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        match self.rx.try_recv() {
            Ok(reply) => reply,
            Err(_) => BgLedgerReply {
                generation: self.generation,
                kind: self.kind,
                path: self.path.clone(),
                outcome: BgLedgerOutcome::Io("ledger background request ended without result".into()),
            },
        }
    }
}

struct PendingLedgerLoad {
    generation: u64,
    path: std::path::PathBuf,
    proc_id: ProcessInstance,
    next_try: Instant,
    attempts: u8,
    logged_io_err: bool,
}

struct UnloadHandoff {
    m: Mod,
    path: Option<std::path::PathBuf>,
    proc_id: Option<ProcessInstance>,
    pending_load: Option<PendingLedgerLoad>,
    /// Prior ledger loaded with deferred unlink; replaced by `Write` on the same path or
    /// unlinked asynchronously on the worker once cleanup settles.
    deferred_unlink: Option<std::path::PathBuf>,
    next_write_try: Instant,
    write_attempts: u8,
    unlink_attempts: u8,
    logged_write_err: bool,
    logged_unlink_err: bool,
    logged_pending_read_defer: bool,
    write_gen: Option<u64>,
    unlink_gen: Option<u64>,
}

impl UnloadHandoff {
    fn new(
        m: Mod,
        path: Option<std::path::PathBuf>,
        proc_id: Option<ProcessInstance>,
        pending_load: Option<PendingLedgerLoad>,
        now: Instant,
    ) -> Self {
        Self {
            m,
            path,
            proc_id,
            pending_load,
            deferred_unlink: None,
            next_write_try: now,
            write_attempts: 0,
            unlink_attempts: 0,
            logged_write_err: false,
            logged_unlink_err: false,
            logged_pending_read_defer: false,
            write_gen: None,
            unlink_gen: None,
        }
    }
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
    if !pending.iter().any(|d| d.guid == item.guid) {
        pending.push(item);
    }
}

fn queue_delete(pending: &mut Vec<PendingDelete>, guid: Guid, model: u64, now: Instant) {
    push_pending_delete(pending, PendingDelete::new(guid, model, now));
}

fn push_pending_unhide(pending: &mut Vec<PendingUnhide>, item: PendingUnhide) {
    if !pending.iter().any(|h| h.spec == item.spec) {
        pending.push(item);
    }
}

#[cfg(test)]
fn queue_unhide(pending: &mut Vec<PendingUnhide>, spec: HideSpec, now: Instant) {
    push_pending_unhide(pending, PendingUnhide::new(spec, now));
}

fn push_pending_unload(pending: &mut Vec<PendingUnload>, item: PendingUnload) {
    if !pending.iter().any(|u| u.model == item.model) {
        pending.push(item);
    }
}

fn queue_unload(pending: &mut Vec<PendingUnload>, model: u64, now: Instant) {
    push_pending_unload(pending, PendingUnload::new(model, now));
}

/// Whether `h` is an active (non-leaving) hide.
fn is_active_hide(h: &Hide, leaving: &[(String, u64)]) -> bool {
    !leaves(leaving, &h.owner, h.generation)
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
            e.spec.model == model && matches!(e.state, State::Loading(_) | State::Asked(_))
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
                && matches!(e.state, State::Loading(_) | State::Asked(_))
        })
    }
}

fn retire_entry_state(p: &mut Placer, state: State, spec: Spec, now: Instant) {
    match state {
        State::Shown { guid, .. } => queue_delete(&mut p.pending_deletes, guid, spec.model, now),
        State::Asked(r) => {
            push_late(&mut p.late, spec, r.since.min(now));
            queue_unload(&mut p.pending_unloads, spec.model, now);
        }
        State::Loading(_) => queue_unload(&mut p.pending_unloads, spec.model, now),
        State::Away | State::Wait(_) | State::Lost | State::Refused => {}
    }
    p.survivors_rev = p.survivors_rev.wrapping_add(1);
}

impl Placer {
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

    /// Removes `entries[idx]` via `swap_remove`, keeping `server_idx` and `live`
    /// consistent without rescanning `entries`. The caller must already have
    /// removed `idx` from `server_idx`.
    fn remove_entry_at(&mut self, idx: usize, now: Instant) {
        let removed = self.entries.swap_remove(idx);
        let last = self.entries.len();
        if idx != last {
            if self.entries[idx].is_server_prop() && !self.server_dirty {
                if let Some(slot) = self.server_idx.iter_mut().find(|slot| **slot == last) {
                    *slot = idx;
                }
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
            let old_spec = self.entries[idx].spec;
            if old_spec == spec {
                return Ok(());
            }
            let old_state = self.entries[idx].state;
            self.entries[idx].spec = spec;
            self.entries[idx].reset_away();
            retire_entry_state(self, old_state, old_spec, now);
            self.grid_dirty = true;
            self.live_dirty = true;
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
        self.entries.push(Entry::new(owner.to_owned(), Origin::ServerProp { id }, spec));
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
        self.server_dirty = true;
        true
    }
}

/// Whether this build has the natives needed to place objects.
pub fn supported(m: &Mod) -> bool {
    m.native_exists(n::CREATE_OBJECT)
        && m.native_exists(n::GET_CLOSEST_OBJECT_OF_TYPE)
        && m.native_exists(n::DELETE_OBJECT)
}

/// Whether any map-file or server-placed prop or hide is held.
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
    let model = parse_model_hash(o.get("m")?.as_str()?)?;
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
/// leaving `.map.json` entries untouched. Unconfirmed deletes and failed unloads
/// are retained until the engine confirms cleanup.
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
                State::Asked(r) => {
                    late.push((e.spec, r.since.min(now)));
                    models.push(e.spec.model);
                }
                State::Loading(_) => models.push(e.spec.model),
                State::Away | State::Wait(_) | State::Lost | State::Refused => {}
            }
            false
        });
        if any {
            p.grid_dirty = true;
            p.live_dirty = true;
            p.server_dirty = true;
            for (spec, since) in late {
                push_late(&mut p.late, spec, since);
            }
            p.survivors_rev = p.survivors_rev.wrapping_add(1);
        }
        models.sort_unstable();
        models.dedup();
        models.retain(|&model| !model_in_use(p, model, None));
        (guids, models)
    });
    let mut keep_deletes = Vec::new();
    for (g, model) in shown {
        let mut pd = PendingDelete::new(g, model, now);
        if !step_delete(m, &mut pd, now) {
            keep_deletes.push(pd);
        }
    }
    let mut keep_unloads = Vec::new();
    for model in models {
        let mut ul = PendingUnload::new(model, now);
        if !step_unload(m, &mut ul, now) {
            keep_unloads.push(ul);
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
            p.survivors_rev = p.survivors_rev.wrapping_add(1);
        });
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn recreate_server_props_in(p: &mut Placer, owners: &[String], now: Instant) {
    let mut to_retire = Vec::new();
    for e in &mut p.entries {
        if !e.is_server_prop() || !owners.iter().any(|o| o == &e.owner) || e.state == State::Away {
            continue;
        }
        let old_state = e.state;
        e.reset_away();
        to_retire.push((old_state, e.spec));
    }
    if !to_retire.is_empty() {
        for (state, spec) in to_retire {
            retire_entry_state(p, state, spec, now);
        }
        p.live_dirty = true;
    }
}

/// Retires any live or previously refused server-placed props owned by `owners` back to
/// `State::Away` so they respawn with freshly activated server custom models and grown boxes.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn recreate_server_props_for(owners: &[String]) {
    if owners.is_empty() {
        return;
    }
    let now = Instant::now();
    with(|p| recreate_server_props_in(p, owners, now));
}

fn has_unsettled_work(p: &Placer) -> bool {
    !p.pending_deletes.is_empty()
        || !p.pending_unhides.is_empty()
        || !p.pending_unloads.is_empty()
        || !p.late.is_empty()
        || p.unload_handoff.is_some()
        || p.pending_ledger_load.is_some()
        || p.active_ledger_job.is_some()
        || !p.retired_ledger_jobs.is_empty()
        || p.entries
            .iter()
            .any(|e| matches!(e.state, State::Shown { .. } | State::Asked(_) | State::Loading(_)))
        || p.hides.iter().any(|h| h.made.is_some())
}

fn push_late(late: &mut Vec<(Spec, Instant)>, spec: Spec, since: Instant) {
    if let Some((_, prev)) = late
        .iter_mut()
        .find(|(s, _)| s.model == spec.model && s.pos == spec.pos)
    {
        *prev = (*prev).max(since);
    } else {
        late.push((spec, since));
    }
}

/// Extracts every active and already-pending cleanup item without pre-capping,
/// resetting entries/hides/queues while preserving any active unload handoff state.
/// Used by both [`clear`] and [`unload`].
fn take_all_for_cleanup(p: &mut Placer, now: Instant) -> UnloadSurvivors {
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
        if matches!(e.state, State::Asked(_) | State::Loading(_))
            && !unloads.iter().any(|u| u.model == e.spec.model)
        {
            unloads.push(PendingUnload::new(e.spec.model, now));
        }
    }
    let mut late = std::mem::take(&mut p.late);
    for e in &p.entries {
        if let State::Asked(r) = e.state {
            push_late(&mut late, e.spec, r.since.min(now));
        }
    }
    let unload_handoff = p.unload_handoff.take();
    let ledger_handed_off = p.ledger_handed_off;
    let pending_ledger_load = p.pending_ledger_load.take();
    let active_ledger_job = p.active_ledger_job.take();
    let ledger_gen = p.ledger_gen;
    let survivors_rev = p.survivors_rev.wrapping_add(1);
    let known_absent_path = p.known_absent_path.take();
    let retired_ledger_jobs = std::mem::take(&mut p.retired_ledger_jobs);
    *p = Placer::default();
    p.unload_handoff = unload_handoff;
    p.ledger_handed_off = ledger_handed_off;
    p.pending_ledger_load = pending_ledger_load;
    p.active_ledger_job = active_ledger_job;
    p.ledger_gen = ledger_gen;
    p.survivors_rev = survivors_rev;
    p.known_absent_path = known_absent_path;
    p.retired_ledger_jobs = retired_ledger_jobs;
    UnloadSurvivors {
        deletes,
        unhides,
        unloads,
        late,
    }
}

#[derive(Default, Debug, PartialEq)]
struct CleanupLedger {
    deletes: Vec<(Guid, u64, u8, u8, u64)>,
    unhides: Vec<(HideSpec, u8)>,
    unloads: Vec<(u64, u8)>,
    late: Vec<(Spec, u64)>,
}

fn cleanup_counts_text(d: usize, u: usize, m: usize, l: usize) -> String {
    format!("{d} delete(s), {u} unhide(s), {m} model unload(s), {l} late sweep(s)")
}

impl CleanupLedger {
    fn is_empty(&self) -> bool {
        self.deletes.is_empty() && self.unhides.is_empty() && self.unloads.is_empty() && self.late.is_empty()
    }
    fn counts_text(&self) -> String {
        cleanup_counts_text(self.deletes.len(), self.unhides.len(), self.unloads.len(), self.late.len())
    }
}

fn render_cleanup_ledger(proc_id: ProcessInstance, ledger: &CleanupLedger) -> String {
    let mut out = format!("proc {} {:x}\n", proc_id.pid, proc_id.created);
    for &(g, model, ask, fail, wait_ms) in &ledger.deletes {
        out.push_str(&format!("del {:x} {:x} {:x} {} {} {}\n", g.low, g.high, model, ask, fail, wait_ms));
    }
    for &(s, att) in &ledger.unhides {
        out.push_str(&format!("unhide {:x} {:x} {:x} {:x} {:x} {}\n", s.model, s.pos[0].to_bits(), s.pos[1].to_bits(), s.pos[2].to_bits(), s.radius.to_bits(), att));
    }
    for &(model, att) in &ledger.unloads {
        out.push_str(&format!("unload {:x} {}\n", model, att));
    }
    for &(s, rem_ms) in &ledger.late {
        out.push_str(&format!("late {:x} {:x} {:x} {:x} {}\n", s.model, s.pos[0].to_bits(), s.pos[1].to_bits(), s.pos[2].to_bits(), rem_ms));
    }
    out
}

fn parse_cleanup_ledger(text: &str, proc_id: ProcessInstance) -> CleanupLedger {
    let mut out = CleanupLedger::default();
    if proc_id.pid == 0 || proc_id.created == 0 {
        return out;
    }
    let mut lines = text.lines();
    let Some(header) = lines.next() else { return out; };
    let mut hw = header.split_whitespace();
    if hw.next() != Some("proc")
        || hw.next().and_then(|s| s.parse::<u32>().ok()) != Some(proc_id.pid)
        || hw.next().and_then(|s| u64::from_str_radix(s, 16).ok()) != Some(proc_id.created)
        || hw.next().is_some()
    {
        return out;
    }
    let hex_u64 = |s: Option<&str>| u64::from_str_radix(s?, 16).ok();
    let hex_f32 = |s: Option<&str>| u32::from_str_radix(s?, 16).ok().map(f32::from_bits);
    let dec_u8 = |s: Option<&str>| s?.parse::<u8>().ok();
    let max_wait_ms = world::DeleteLedger::AGAIN_AFTER.as_millis() as u64;
    let max_late_ms = LATE_FOR.as_millis() as u64;
    let (mut seen_deletes, mut seen_unhides, mut seen_unloads) = (std::collections::HashSet::new(), std::collections::HashSet::new(), std::collections::HashSet::new());
    let mut seen_late: std::collections::HashMap<(u64, [u32; 3]), usize> = Default::default();
    for line in lines {
        let mut w = line.split_whitespace();
        match w.next() {
            Some("del") => {
                let (Some(low), Some(high), Some(model), Some(ask), Some(fail), Some(wait_ms)) =
                    (hex_u64(w.next()), hex_u64(w.next()), hex_u64(w.next()), dec_u8(w.next()), dec_u8(w.next()), w.next().and_then(|s| s.parse::<u64>().ok()))
                else { continue; };
                if w.next().is_some() { continue; }
                let guid = Guid { low, high };
                if guid != Guid::NONE && model != 0 && seen_deletes.insert((low, high)) {
                    out.deletes.push((guid, model, ask, fail, wait_ms.min(max_wait_ms)));
                }
            }
            Some("unhide") => {
                let (Some(model), Some(x), Some(y), Some(z), Some(r), Some(attempts)) =
                    (hex_u64(w.next()), hex_f32(w.next()), hex_f32(w.next()), hex_f32(w.next()), hex_f32(w.next()), dec_u8(w.next()))
                else { continue; };
                if w.next().is_some() { continue; }
                if let Ok(spec) = HideSpec::new(model, [f64::from(x), f64::from(y), f64::from(z)], f64::from(r))
                    && seen_unhides.insert((spec.model, spec.pos.map(f32::to_bits), spec.radius.to_bits()))
                {
                    out.unhides.push((spec, attempts));
                }
            }
            Some("unload") => {
                let (Some(model), Some(attempts)) = (hex_u64(w.next()), dec_u8(w.next())) else { continue; };
                if w.next().is_some() { continue; }
                if model != 0 && seen_unloads.insert(model) {
                    out.unloads.push((model, attempts));
                }
            }
            Some("late") => {
                let (Some(model), Some(x), Some(y), Some(z), Some(rem_ms)) =
                    (hex_u64(w.next()), hex_f32(w.next()), hex_f32(w.next()), hex_f32(w.next()), w.next().and_then(|s| s.parse::<u64>().ok()))
                else { continue; };
                if w.next().is_some() { continue; }
                let rem_ms = rem_ms.min(max_late_ms);
                if rem_ms > 0
                    && let Ok(spec) = Spec::new(model, [f64::from(x), f64::from(y), f64::from(z)], [0.0; 3], false, true, DEFAULT_DISTANCE)
                {
                    let key = (spec.model, spec.pos.map(f32::to_bits));
                    if let Some(&idx) = seen_late.get(&key) {
                        out.late[idx].1 = out.late[idx].1.max(rem_ms);
                    } else {
                        seen_late.insert(key, out.late.len());
                        out.late.push((spec, rem_ms));
                    }
                }
            }
            _ => {}
        }
    }
    out
}

#[derive(Default)]
struct UnloadSurvivors {
    deletes: Vec<PendingDelete>,
    unhides: Vec<PendingUnhide>,
    unloads: Vec<PendingUnload>,
    late: Vec<(Spec, Instant)>,
}

impl UnloadSurvivors {
    fn is_empty(&self) -> bool {
        self.deletes.is_empty() && self.unhides.is_empty() && self.unloads.is_empty() && self.late.is_empty()
    }
    fn counts_text(&self) -> String {
        cleanup_counts_text(self.deletes.len(), self.unhides.len(), self.unloads.len(), self.late.len())
    }
}

fn merge_ledger_into_queues(ledger: CleanupLedger, queues: &mut UnloadSurvivors, now: Instant) {
    for (guid, model, ask_attempts, fail_attempts, wait_ms) in ledger.deletes {
        let mut pd = PendingDelete::new(guid, model, now);
        pd.ask_attempts = ask_attempts;
        pd.fail_attempts = fail_attempts;
        pd.logged_stuck =
            ask_attempts >= DELETE_MAX_ATTEMPTS || fail_attempts >= DELETE_FAIL_MAX_ATTEMPTS;
        if wait_ms > 0 {
            // Preserve DELETE_OBJECT cooldown across a fast DLL reload so we probe
            // for retirement on the next look without issuing a duplicate delete.
            let wait = Duration::from_millis(wait_ms);
            let elapsed = world::DeleteLedger::AGAIN_AFTER.saturating_sub(wait);
            pd.last_ask = Some(now.checked_sub(elapsed).unwrap_or(now));
            pd.cooldown_until = Some(now + wait);
            pd.next_try = now + wait;
        }
        push_pending_delete(&mut queues.deletes, pd);
    }
    for (spec, attempts) in ledger.unhides {
        let mut uh = PendingUnhide::new(spec, now);
        uh.attempts = attempts;
        uh.logged_stuck = attempts >= CLEANUP_MAX_ATTEMPTS;
        push_pending_unhide(&mut queues.unhides, uh);
    }
    for (model, attempts) in ledger.unloads {
        let mut ul = PendingUnload::new(model, now);
        ul.attempts = attempts;
        ul.logged_stuck = attempts >= CLEANUP_MAX_ATTEMPTS;
        push_pending_unload(&mut queues.unloads, ul);
    }
    for (spec, rem_ms) in ledger.late {
        let elapsed = LATE_FOR.saturating_sub(Duration::from_millis(rem_ms));
        let since = now.checked_sub(elapsed).unwrap_or(now);
        push_late(&mut queues.late, spec, since);
    }
}

fn apply_leftovers(p: &mut Placer, ledger: CleanupLedger, now: Instant) {
    p.ledger_handed_off = false;
    let mut hydrated = UnloadSurvivors::default();
    merge_ledger_into_queues(ledger, &mut hydrated, now);
    for pd in hydrated.deletes {
        push_pending_delete(&mut p.pending_deletes, pd);
    }
    for uh in hydrated.unhides {
        if !adopt_active_hide(&mut p.hides, &p.leaving, uh.spec, now) {
            push_pending_unhide(&mut p.pending_unhides, uh);
        }
    }
    for ul in hydrated.unloads {
        if !model_in_use(p, ul.model, None) {
            push_pending_unload(&mut p.pending_unloads, ul);
        }
    }
    for (spec, since) in hydrated.late {
        push_late(&mut p.late, spec, since);
    }
    p.survivors_rev = p.survivors_rev.wrapping_add(1);
}

fn build_cleanup_ledger(survivors: &UnloadSurvivors, now: Instant) -> CleanupLedger {
    let mut ledger = CleanupLedger::default();
    let max_wait_ms = world::DeleteLedger::AGAIN_AFTER.as_millis() as u64;
    for pd in &survivors.deletes {
        let wait_ms = delete_cooldown_rem(pd, now)
            .as_millis()
            .min(u128::from(max_wait_ms)) as u64;
        ledger
            .deletes
            .push((pd.guid, pd.model, pd.ask_attempts, pd.fail_attempts, wait_ms));
    }
    for uh in &survivors.unhides {
        ledger.unhides.push((uh.spec, uh.attempts));
    }
    for ul in &survivors.unloads {
        ledger.unloads.push((ul.model, ul.attempts));
    }
    for &(spec, since) in &survivors.late {
        let rem = LATE_FOR
            .saturating_sub(now.saturating_duration_since(since))
            .as_millis() as u64;
        if rem > 0 {
            if let Some((_, prev)) = ledger
                .late
                .iter_mut()
                .find(|(s, _)| s.model == spec.model && s.pos == spec.pos)
            {
                *prev = (*prev).max(rem);
            } else {
                ledger.late.push((spec, rem));
            }
        }
    }
    ledger
}

#[cfg(windows)]
fn atomic_replace_file(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    let to_wide = |p: &std::path::Path| -> std::io::Result<Vec<u16>> {
        let mut w: Vec<u16> = p.as_os_str().encode_wide().collect();
        if w.contains(&0) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path contains interior NUL",
            ));
        }
        w.push(0);
        Ok(w)
    };
    let src_w = to_wide(src)?;
    let dst_w = to_wide(dst)?;
    let ok = unsafe {
        MoveFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn atomic_replace_file(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    std::fs::rename(src, dst)
}

fn write_cleanup_ledger(path: &std::path::Path, proc_id: ProcessInstance, ledger: &CleanupLedger) -> std::io::Result<()> {
    use std::io::Write;
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if proc_id.pid == 0 || proc_id.created == 0 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing process-instance identity"));
    }
    let data = render_cleanup_ledger(proc_id, ledger);
    if data.len() > CLEANUP_LEDGER_MAX_BYTES {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "cleanup ledger exceeds size limit"));
    }
    let name = path.file_name().and_then(|n| n.to_str()).filter(|n| !n.is_empty())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid ledger path"))?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| std::path::Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut created = None;
    for _ in 0..16 {
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = parent.join(format!(".{name}.{}.{:x}.{seq}.tmp", proc_id.pid, proc_id.created));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(file) => { created = Some((tmp, file)); break; }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    let (tmp, mut file) = created.ok_or_else(|| std::io::Error::new(std::io::ErrorKind::AlreadyExists, "could not allocate unique temp file"))?;
    let write_res = (|| -> std::io::Result<()> { file.write_all(data.as_bytes())?; file.sync_all() })();
    drop(file);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = atomic_replace_file(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

#[derive(Debug)]
enum LedgerReadError {
    NotFound,
    /// Exceeds `CLEANUP_LEDGER_MAX_BYTES` or invalid UTF-8: safe to discard.
    Corrupt(&'static str),
    /// Potentially transient filesystem I/O error (e.g. sharing violation, temporary lock,
    /// permission error). Preserve the ledger file on disk and retry rather than dropping receipts.
    Io(std::io::Error),
}

fn read_cleanup_ledger_bounded(path: &std::path::Path) -> Result<String, LedgerReadError> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(LedgerReadError::NotFound),
        Err(e) => return Err(LedgerReadError::Io(e)),
    };
    let mut buf = Vec::new();
    if let Err(e) = file
        .take((CLEANUP_LEDGER_MAX_BYTES + 1) as u64)
        .read_to_end(&mut buf)
    {
        return Err(LedgerReadError::Io(e));
    }
    if buf.len() > CLEANUP_LEDGER_MAX_BYTES {
        return Err(LedgerReadError::Corrupt("cleanup ledger exceeds size limit"));
    }
    String::from_utf8(buf).map_err(|_| LedgerReadError::Corrupt("cleanup ledger is not UTF-8"))
}

fn next_ledger_gen(p: &mut Placer) -> u64 {
    p.ledger_gen = p.ledger_gen.wrapping_add(1).max(1);
    p.ledger_gen
}

fn reap_retired_jobs(p: &mut Placer) {
    p.retired_ledger_jobs.retain_mut(|j| j.poll_finished().is_none());
}

fn take_pending_queues(p: &mut Placer) -> UnloadSurvivors {
    UnloadSurvivors {
        deletes: std::mem::take(&mut p.pending_deletes),
        unhides: std::mem::take(&mut p.pending_unhides),
        unloads: std::mem::take(&mut p.pending_unloads),
        late: std::mem::take(&mut p.late),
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
        push_late(&mut p.late, spec, since);
    }
    p.unload_handoff = Some(handoff);
}

fn sweep_late_for_unload(
    m: &Mod,
    deletes: &mut Vec<PendingDelete>,
    late: &mut Vec<(Spec, Instant)>,
    now: Instant,
) {
    let mut taken: Vec<Guid> = deletes.iter().map(|d| d.guid).collect();
    let mut kept: Vec<(Spec, Instant)> = Vec::new();
    for (spec, since) in std::mem::take(late) {
        if LATE_FOR
            .saturating_sub(now.saturating_duration_since(since))
            .as_millis()
            == 0
        {
            continue;
        }
        if let Some((g, _)) = made_late(m, &spec, &taken, since) {
            push_pending_delete(deletes, PendingDelete::new(g, spec.model, now));
            taken.push(g);
            continue;
        }
        push_late(&mut kept, spec, since);
    }
    *late = kept;
}

fn run_ledger_op_bg(
    op: LedgerOp,
    stop: &std::sync::atomic::AtomicBool,
) -> (LedgerJobKind, std::path::PathBuf, BgLedgerOutcome) {
    match op {
        LedgerOp::Read { path, proc_id, unlink_on_load } => {
            let outcome = if stop.load(std::sync::atomic::Ordering::Acquire) {
                BgLedgerOutcome::Canceled
            } else {
                match read_cleanup_ledger_bounded(&path) {
                    Ok(text) => {
                        let ledger = parse_cleanup_ledger(&text, proc_id);
                        if !unlink_on_load || stop.load(std::sync::atomic::Ordering::Acquire) {
                            BgLedgerOutcome::Loaded { ledger, unlinked: false }
                        } else {
                            let unlinked = match std::fs::remove_file(&path) {
                                Ok(()) => true,
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
                                Err(_) => false,
                            };
                            BgLedgerOutcome::Loaded { ledger, unlinked }
                        }
                    }
                    Err(LedgerReadError::NotFound) => BgLedgerOutcome::NotFound,
                    Err(LedgerReadError::Corrupt(why)) => {
                        if stop.load(std::sync::atomic::Ordering::Acquire) {
                            BgLedgerOutcome::Canceled
                        } else {
                            let _ = std::fs::remove_file(&path);
                            BgLedgerOutcome::Corrupt(why)
                        }
                    }
                    Err(LedgerReadError::Io(e)) => BgLedgerOutcome::Io(e.to_string()),
                }
            };
            (LedgerJobKind::Read, path, outcome)
        }
        LedgerOp::Write { path, proc_id, ledger, revision } => {
            let outcome = match write_cleanup_ledger(&path, proc_id, &ledger) {
                Ok(()) => BgLedgerOutcome::Written { revision },
                Err(e) => BgLedgerOutcome::Io(e.to_string()),
            };
            (LedgerJobKind::Write, path, outcome)
        }
        LedgerOp::Unlink { path } => {
            let outcome = match std::fs::remove_file(&path) {
                Ok(()) => BgLedgerOutcome::Unlinked,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => BgLedgerOutcome::Unlinked,
                Err(e) => BgLedgerOutcome::Io(e.to_string()),
            };
            (LedgerJobKind::Unlink, path, outcome)
        }
    }
}

fn spawn_ledger_job(generation: u64, op: LedgerOp) -> Result<LedgerJob, std::io::Error> {
    let (kind, path_copy) = match &op {
        LedgerOp::Read { path, .. } => (LedgerJobKind::Read, path.clone()),
        LedgerOp::Write { path, .. } => (LedgerJobKind::Write, path.clone()),
        LedgerOp::Unlink { path } => (LedgerJobKind::Unlink, path.clone()),
    };
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = std::sync::Arc::clone(&cancel);
    let (tx, rx) = std::sync::mpsc::sync_channel::<BgLedgerReply>(1);
    let thread = std::thread::Builder::new()
        .name("map-objects-ledger".into())
        .spawn(move || {
            let (kind, path, outcome) = run_ledger_op_bg(op, &stop);
            let _ = tx.send(BgLedgerReply { generation, kind, path, outcome });
        })?;
    Ok(LedgerJob {
        generation,
        kind,
        path: path_copy,
        cancel,
        rx,
        thread: Some(thread),
    })
}

/// Applies one finished background worker result during unload / `can_unload()`.
/// Retains receipts until `Write` acknowledges commit for the current `survivors_rev`.
/// Returns `true` if a `Read` reply just failed with recoverable `Io`.
fn apply_unload_reply(
    p: &mut Placer,
    handoff: &mut UnloadHandoff,
    queues: &mut UnloadSurvivors,
    reply: BgLedgerReply,
    now: Instant,
) -> bool {
    let m = &handoff.m;
    match reply.kind {
        LedgerJobKind::Write => {
            if handoff.write_gen != Some(reply.generation) {
                return false;
            }
            handoff.write_gen = None;
            match reply.outcome {
                BgLedgerOutcome::Written { revision } => {
                    p.known_absent_path = None;
                    if revision == p.survivors_rev
                        && handoff.pending_load.is_none()
                        && p.entries.is_empty()
                        && p.hides.is_empty()
                    {
                        m.log(&format!("map objects: unload kept {} for reload cleanup", queues.counts_text()));
                        *queues = UnloadSurvivors::default();
                        p.ledger_handed_off = true;
                        if handoff.deferred_unlink.as_deref() == Some(reply.path.as_path()) {
                            handoff.deferred_unlink = None;
                        }
                    } else {
                        handoff.next_write_try = now;
                    }
                }
                BgLedgerOutcome::Io(err) => {
                    handoff.write_attempts = handoff.write_attempts.saturating_add(1);
                    if !handoff.logged_write_err {
                        handoff.logged_write_err = true;
                        m.log(&format!("map objects: failed to persist reload cleanup ledger ({}): {err}; keeping receipts alive until handoff succeeds or cleanup settles", queues.counts_text()));
                    }
                    handoff.next_write_try = now + cleanup_retry_delay(handoff.write_attempts);
                }
                _ => {
                    handoff.next_write_try = now + CLEANUP_RETRY_AFTER;
                }
            }
            false
        }
        LedgerJobKind::Unlink => {
            if handoff.unlink_gen != Some(reply.generation) {
                return false;
            }
            handoff.unlink_gen = None;
            match reply.outcome {
                BgLedgerOutcome::Unlinked => {
                    p.known_absent_path = Some(reply.path.clone());
                    if handoff.deferred_unlink.as_deref() == Some(reply.path.as_path()) {
                        handoff.deferred_unlink = None;
                    }
                    handoff.unlink_attempts = 0;
                }
                BgLedgerOutcome::Io(err) => {
                    handoff.unlink_attempts = handoff.unlink_attempts.saturating_add(1);
                    if !handoff.logged_unlink_err {
                        handoff.logged_unlink_err = true;
                        m.log(&format!(
                            "map objects: failed to remove stale reload cleanup ledger: {err}"
                        ));
                    }
                    if handoff.unlink_attempts >= UNLINK_MAX_ATTEMPTS {
                        handoff.deferred_unlink = None;
                        p.known_absent_path = Some(reply.path);
                    } else {
                        handoff.next_write_try = now + cleanup_retry_delay(handoff.unlink_attempts);
                    }
                }
                _ => {
                    handoff.unlink_attempts = handoff.unlink_attempts.saturating_add(1);
                    handoff.next_write_try = now + CLEANUP_RETRY_AFTER;
                }
            }
            false
        }
        LedgerJobKind::Read => {
            let Some(mut pl) = handoff.pending_load.take() else {
                return false;
            };
            if reply.generation != pl.generation {
                handoff.pending_load = Some(pl);
                return false;
            }
            match reply.outcome {
                BgLedgerOutcome::Loaded { ledger, unlinked } => {
                    if !ledger.is_empty() {
                        m.log(&format!("map objects: merged {} from background reload ledger before unload", ledger.counts_text()));
                        merge_ledger_into_queues(ledger, queues, now);
                        p.survivors_rev = p.survivors_rev.wrapping_add(1);
                    }
                    if unlinked {
                        p.known_absent_path = Some(reply.path);
                    } else {
                        p.known_absent_path = None;
                        handoff.deferred_unlink = Some(reply.path);
                    }
                    handoff.next_write_try = now;
                    false
                }
                BgLedgerOutcome::NotFound => {
                    p.known_absent_path = Some(reply.path);
                    handoff.next_write_try = now;
                    false
                }
                BgLedgerOutcome::Corrupt(why) => {
                    m.log(&format!("map objects: ignoring corrupt cleanup ledger: {why}"));
                    p.known_absent_path = Some(reply.path);
                    handoff.next_write_try = now;
                    false
                }
                BgLedgerOutcome::Io(err) => {
                    p.known_absent_path = None;
                    if !pl.logged_io_err {
                        pl.logged_io_err = true;
                        m.log(&format!(
                            "map objects: temporarily could not read cleanup ledger ({err}); preserving file and retrying"
                        ));
                    }
                    pl.attempts = pl.attempts.saturating_add(1);
                    pl.next_try = now + cleanup_retry_delay(pl.attempts);
                    handoff.pending_load = Some(pl);
                    true
                }
                BgLedgerOutcome::Canceled | _ => {
                    p.known_absent_path = None;
                    pl.next_try = now;
                    handoff.pending_load = Some(pl);
                    false
                }
            }
        }
    }
}

fn drain_unload_natives(m: &Mod, mut queues: UnloadSurvivors, now: Instant) -> UnloadSurvivors {
    sweep_late_for_unload(m, &mut queues.deletes, &mut queues.late, now);

    let mut survivors = UnloadSurvivors {
        deletes: Vec::new(),
        unhides: Vec::new(),
        unloads: Vec::new(),
        late: queues.late,
    };
    for mut pd in queues.deletes {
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
            pd.next_try = pd.next_try.max(now + cleanup_retry_delay(pd.fail_attempts));
        } else {
            let rem = delete_cooldown_rem(&pd, now);
            if !rem.is_zero() {
                pd.next_try = pd.next_try.max(now + rem);
            }
        }
        log_delete_stuck(m, &mut pd, now);
        survivors.deletes.push(pd);
    }

    for mut uh in queues.unhides {
        if (0..UNLOAD_IMMEDIATE_TRIES).any(|_| unhide(m, &uh.spec)) {
            continue;
        }
        uh.attempts = uh.attempts.saturating_add(1);
        uh.next_try = now + cleanup_retry_delay(uh.attempts);
        log_unhide_stuck(m, &mut uh, now);
        survivors.unhides.push(uh);
    }

    for mut ul in queues.unloads {
        if (0..UNLOAD_IMMEDIATE_TRIES).any(|_| unload_model(m, ul.model)) {
            continue;
        }
        ul.attempts = ul.attempts.saturating_add(1);
        ul.next_try = now + cleanup_retry_delay(ul.attempts);
        log_unload_stuck(m, &mut ul, now);
        survivors.unloads.push(ul);
    }
    survivors
}

fn step_unload_natives(m: &Mod, mut queues: UnloadSurvivors, now: Instant) -> UnloadSurvivors {
    sweep_late_for_unload(m, &mut queues.deletes, &mut queues.late, now);
    queues.deletes.retain_mut(|pd| {
        if pd.last_ask.is_none() && now < pd.next_try {
            return true;
        }
        !step_delete(m, pd, now)
    });
    queues.unhides.retain_mut(|uh| now < uh.next_try || !step_unhide(m, uh, now));
    queues.unloads.retain_mut(|ul| now < ul.next_try || !step_unload(m, ul, now));
    queues
}

fn take_handoff_for_unload(
    m: &Mod,
    p: &mut Placer,
    path: Option<std::path::PathBuf>,
    proc_id: Option<ProcessInstance>,
    now: Instant,
) -> UnloadHandoff {
    let mut handoff = match p.unload_handoff.take() {
        Some(mut prev) => {
            prev.m = m.clone();
            if path.is_some() {
                prev.path = path;
            }
            if proc_id.is_some() {
                prev.proc_id = proc_id;
            }
            prev
        }
        None => UnloadHandoff::new(m.clone(), path, proc_id, None, now),
    };
    if let Some(newer) = p.pending_ledger_load.take()
        && let Some(older) = handoff.pending_load.replace(newer)
        && let Some(job) = p.active_ledger_job.take()
    {
        if job.kind == LedgerJobKind::Read && job.generation == older.generation {
            job.cancel();
            p.retired_ledger_jobs.push(job);
        } else {
            p.active_ledger_job = Some(job);
        }
    }
    handoff
}

struct UnloadWork {
    handoff: UnloadHandoff,
    queues: UnloadSurvivors,
    just_failed_read_io: bool,
}

fn begin_unload_drain(
    m: &Mod,
    p: &mut Placer,
    path: Option<std::path::PathBuf>,
    proc_id: Option<ProcessInstance>,
    now: Instant,
) -> Option<UnloadWork> {
    reap_retired_jobs(p);
    if p.unload_handoff.is_some() && p.entries.is_empty() && p.hides.is_empty() {
        return None;
    }
    if p.ledger_handed_off && !has_unsettled_work(p) {
        return None;
    }
    let mut queues = take_all_for_cleanup(p, now);
    let mut handoff = take_handoff_for_unload(m, p, path, proc_id, now);
    let mut just_failed_read_io = false;
    if let Some(mut job) = p.active_ledger_job.take() {
        if let Some(reply) = job.poll_finished() {
            just_failed_read_io = apply_unload_reply(p, &mut handoff, &mut queues, reply, now);
        } else {
            p.active_ledger_job = Some(job);
        }
    }
    Some(UnloadWork {
        handoff,
        queues,
        just_failed_read_io,
    })
}

fn finish_unload_drain(
    p: &mut Placer,
    mut handoff: UnloadHandoff,
    drained: UnloadSurvivors,
    just_failed_read_io: bool,
    now: Instant,
) -> bool {
    p.survivors_rev = p.survivors_rev.wrapping_add(1);
    if !drained.is_empty()
        && p.active_ledger_job.is_none()
        && p.retired_ledger_jobs.is_empty()
        && let Some(pl) = handoff.pending_load.as_mut()
    {
        if !handoff.logged_pending_read_defer {
            handoff.logged_pending_read_defer = true;
            handoff.m.log(&format!("map objects: previous reload cleanup ledger is still unreadable; deferring unload to preserve unread receipts alongside {}", drained.counts_text()));
        }
        if !just_failed_read_io {
            pl.next_try = now;
        }
    }
    finish_poll_unload(p, handoff, drained, now)
}

enum PollBegin {
    Done(bool),
    RunNatives {
        handoff: UnloadHandoff,
        queues: UnloadSurvivors,
    },
}

fn begin_poll_unload(p: &mut Placer, now: Instant) -> PollBegin {
    reap_retired_jobs(p);
    let Some(mut handoff) = p.unload_handoff.take() else {
        return PollBegin::Done(!has_unsettled_work(p));
    };
    let mut queues = take_pending_queues(p);
    if let Some(mut job) = p.active_ledger_job.take() {
        if let Some(reply) = job.poll_finished() {
            let _ = apply_unload_reply(p, &mut handoff, &mut queues, reply, now);
        } else {
            let pause_natives = matches!(job.kind, LedgerJobKind::Write | LedgerJobKind::Unlink);
            p.active_ledger_job = Some(job);
            if pause_natives {
                restore_unload_survivors(p, queues, handoff, now);
                return PollBegin::Done(false);
            }
        }
    }
    if queues.is_empty() {
        return PollBegin::Done(finish_poll_unload(p, handoff, queues, now));
    }
    PollBegin::RunNatives { handoff, queues }
}

fn finish_poll_unload(
    p: &mut Placer,
    mut handoff: UnloadHandoff,
    mut queues: UnloadSurvivors,
    now: Instant,
) -> bool {
    reap_retired_jobs(p);
    queues.late.retain(|(_, since)| {
        LATE_FOR
            .saturating_sub(now.saturating_duration_since(*since))
            .as_millis()
            > 0
    });
    if p.active_ledger_job.is_some() || !p.retired_ledger_jobs.is_empty() {
        restore_unload_survivors(p, queues, handoff, now);
        return false;
    }
    if queues.is_empty() {
        if handoff.pending_load.is_some() {
            handoff.pending_load = None;
            handoff.deferred_unlink = None;
            p.ledger_handed_off = true;
            return !has_unsettled_work(p);
        }
        let unlink_path = if let Some(dp) = handoff.deferred_unlink.clone() {
            (p.known_absent_path.as_deref() != Some(dp.as_path())).then_some(dp)
        } else if !p.ledger_handed_off && handoff.proc_id.is_some() {
            handoff
                .path
                .as_ref()
                .filter(|path| p.known_absent_path.as_deref() != Some(path.as_path()))
                .cloned()
        } else {
            None
        };
        let Some(path) = unlink_path else {
            return !has_unsettled_work(p);
        };
        if handoff.unlink_attempts > 0 && now < handoff.next_write_try {
            p.unload_handoff = Some(handoff);
            return false;
        }
        let job_gen = next_ledger_gen(p);
        match spawn_ledger_job(job_gen, LedgerOp::Unlink { path: path.clone() }) {
            Ok(job) => {
                p.active_ledger_job = Some(job);
                handoff.unlink_gen = Some(job_gen);
                p.unload_handoff = Some(handoff);
                return false;
            }
            Err(e) => {
                handoff.unlink_attempts = handoff.unlink_attempts.saturating_add(1);
                if !handoff.logged_unlink_err {
                    handoff.logged_unlink_err = true;
                    handoff.m.log(&format!(
                        "map objects: could not start background cleanup ledger unlink ({e})"
                    ));
                }
                if handoff.unlink_attempts >= UNLINK_MAX_ATTEMPTS {
                    p.known_absent_path = Some(path);
                    return !has_unsettled_work(p);
                }
                handoff.next_write_try = now + cleanup_retry_delay(handoff.unlink_attempts);
                p.unload_handoff = Some(handoff);
                return false;
            }
        }
    }
    if let Some(pl) = handoff.pending_load.as_mut() {
        if now >= pl.next_try {
            let defer_unlink = handoff.path.as_deref() == Some(pl.path.as_path())
                && handoff.proc_id.is_some()
                && !p.ledger_handed_off;
            match spawn_ledger_job(
                pl.generation,
                LedgerOp::Read {
                    path: pl.path.clone(),
                    proc_id: pl.proc_id,
                    unlink_on_load: !defer_unlink,
                },
            ) {
                Ok(job) => p.active_ledger_job = Some(job),
                Err(e) => {
                    pl.attempts = pl.attempts.saturating_add(1);
                    if !pl.logged_io_err {
                        pl.logged_io_err = true;
                        handoff.m.log(&format!(
                            "map objects: could not start background cleanup ledger read ({e}); preserving file and retrying"
                        ));
                    }
                    pl.next_try = now + cleanup_retry_delay(pl.attempts);
                }
            }
        }
        restore_unload_survivors(p, queues, handoff, now);
        return false;
    }
    let (Some(path), Some(proc_id)) = (handoff.path.clone(), handoff.proc_id) else {
        if !handoff.logged_write_err {
            handoff.logged_write_err = true;
            let why = if handoff.path.is_none() { "no data directory" } else { "no verified process identity" };
            handoff.m.log(&format!("map objects: {why} to persist {}; keeping receipts alive until cleanup settles", queues.counts_text()));
        }
        restore_unload_survivors(p, queues, handoff, now);
        return false;
    };
    if now >= handoff.next_write_try {
        let ledger = build_cleanup_ledger(&queues, now);
        let job_gen = next_ledger_gen(p);
        let revision = p.survivors_rev;
        match spawn_ledger_job(
            job_gen,
            LedgerOp::Write {
                path,
                proc_id,
                ledger,
                revision,
            },
        ) {
            Ok(job) => {
                p.known_absent_path = None;
                p.active_ledger_job = Some(job);
                handoff.write_gen = Some(job_gen);
            }
            Err(e) => {
                handoff.write_attempts = handoff.write_attempts.saturating_add(1);
                if !handoff.logged_write_err {
                    handoff.logged_write_err = true;
                    handoff.m.log(&format!(
                        "map objects: failed to start background cleanup ledger write ({e}); keeping receipts alive until handoff succeeds or cleanup settles"
                    ));
                }
                handoff.next_write_try = now + cleanup_retry_delay(handoff.write_attempts);
            }
        }
    }
    restore_unload_survivors(p, queues, handoff, now);
    false
}

#[cfg(test)]
fn unload_drain(
    m: &Mod,
    queues: UnloadSurvivors,
    path: Option<&std::path::Path>,
    proc_id: Option<ProcessInstance>,
    now: Instant,
) -> CleanupLedger {
    let drained = drain_unload_natives(m, queues, now);
    let ledger = build_cleanup_ledger(&drained, now);
    if let Some(path) = path {
        let mut p = Placer::default();
        let handoff = UnloadHandoff::new(m.clone(), Some(path.to_path_buf()), proc_id, None, now);
        if !finish_unload_drain(&mut p, handoff, drained, false, now) {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !poll_unload_placer(&mut p, now) {
                assert!(Instant::now() < deadline, "unload_drain background worker timed out");
                std::thread::yield_now();
            }
        }
    }
    ledger
}

#[cfg(test)]
fn unload_placer(
    m: &Mod,
    p: &mut Placer,
    path: Option<std::path::PathBuf>,
    proc_id: Option<ProcessInstance>,
    now: Instant,
) -> bool {
    let Some(work) = begin_unload_drain(m, p, path, proc_id, now) else {
        return !has_unsettled_work(p);
    };
    let drained = drain_unload_natives(m, work.queues, now);
    finish_unload_drain(p, work.handoff, drained, work.just_failed_read_io, now)
}

#[cfg(test)]
fn poll_unload_placer(p: &mut Placer, now: Instant) -> bool {
    match begin_poll_unload(p, now) {
        PollBegin::Done(ready) => ready,
        PollBegin::RunNatives { handoff, queues } => {
            let queues = step_unload_natives(&handoff.m, queues, now);
            p.survivors_rev = p.survivors_rev.wrapping_add(1);
            finish_poll_unload(p, handoff, queues, now)
        }
    }
}

fn finish_legacy_unload_workers() {
    for _ in 0..4 {
        let waited = with(|p| {
            let mut any = false;
            for mut j in std::mem::take(&mut p.retired_ledger_jobs) {
                let _ = j.wait_finished();
                any = true;
            }
            if let Some(j) = p.active_ledger_job.as_mut() {
                if let Some(thread) = j.thread.take() {
                    let _ = thread.join();
                }
                any = true;
            }
            any
        });
        if !waited || can_unload() {
            break;
        }
    }
    with(|p| {
        if let Some(mut j) = p.active_ledger_job.take() {
            j.cancel();
            let _ = j.wait_finished();
        }
        for mut j in std::mem::take(&mut p.retired_ledger_jobs) {
            j.cancel();
            let _ = j.wait_finished();
        }
    });
}

pub fn unload(m: &Mod) {
    let now = Instant::now();
    let dir = m.data_dir();
    let path = (!dir.as_os_str().is_empty()).then(|| dir.join(CLEANUP_LEDGER));
    let work = with(|p| {
        let proc_id = current_process_instance().or_else(|| {
            p.pending_ledger_load
                .as_ref()
                .or_else(|| p.unload_handoff.as_ref().and_then(|h| h.pending_load.as_ref()))
                .map(|pl| pl.proc_id)
        });
        begin_unload_drain(m, p, path, proc_id, now)
    });
    let done = match work {
        None => with(|p| !has_unsettled_work(p)),
        Some(work) => {
            let drained = drain_unload_natives(m, work.queues, now);
            with(|p| finish_unload_drain(p, work.handoff, drained, work.just_failed_read_io, now))
        }
    };
    if !done && !crate::deferred_unload_supported() {
        finish_legacy_unload_workers();
    }
}

pub(crate) fn can_unload() -> bool {
    let now = Instant::now();
    match with(|p| begin_poll_unload(p, now)) {
        PollBegin::Done(ready) => ready,
        PollBegin::RunNatives { handoff, queues } => {
            let queues = step_unload_natives(&handoff.m, queues, now);
            with(|p| {
                p.survivors_rev = p.survivors_rev.wrapping_add(1);
                finish_poll_unload(p, handoff, queues, now)
            })
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LedgerLoadOutcome {
    Done(usize),
    NotFound,
    Corrupt,
    RetryLater,
    Stale,
}

fn schedule_ledger_load(
    p: &mut Placer,
    path: std::path::PathBuf,
    proc_id: ProcessInstance,
    now: Instant,
) -> u64 {
    let _ = p.pending_ledger_load.take();
    if let Some(job) = p.active_ledger_job.take() {
        job.cancel();
        p.retired_ledger_jobs.push(job);
    }
    let generation = next_ledger_gen(p);
    p.pending_ledger_load = Some(PendingLedgerLoad {
        generation,
        path,
        proc_id,
        next_try: now,
        attempts: 0,
        logged_io_err: false,
    });
    generation
}

fn apply_bg_ledger_reply(
    m: &Mod,
    p: &mut Placer,
    reply: BgLedgerReply,
    now: Instant,
) -> LedgerLoadOutcome {
    if reply.kind != LedgerJobKind::Read {
        return LedgerLoadOutcome::Stale;
    }
    let Some(pending) = p.pending_ledger_load.as_mut() else {
        return LedgerLoadOutcome::Stale;
    };
    if reply.generation != pending.generation {
        return LedgerLoadOutcome::Stale;
    }
    match reply.outcome {
        BgLedgerOutcome::Loaded { ledger, unlinked } => {
            if !unlinked {
                p.known_absent_path = None;
                pending.attempts = pending.attempts.saturating_add(1);
                if !pending.logged_io_err {
                    pending.logged_io_err = true;
                    m.log("map objects: temporarily could not unlink cleanup ledger after reading; preserving file and retrying");
                }
                pending.next_try = now + cleanup_retry_delay(pending.attempts);
                return LedgerLoadOutcome::RetryLater;
            }
            p.known_absent_path = Some(reply.path);
            p.pending_ledger_load = None;
            let total = ledger.deletes.len() + ledger.unhides.len() + ledger.unloads.len() + ledger.late.len();
            if total > 0 {
                m.log(&format!("map objects: continuing {} from previous load", ledger.counts_text()));
                apply_leftovers(p, ledger, now);
            }
            LedgerLoadOutcome::Done(total)
        }
        BgLedgerOutcome::NotFound => {
            p.known_absent_path = Some(reply.path);
            p.pending_ledger_load = None;
            LedgerLoadOutcome::NotFound
        }
        BgLedgerOutcome::Corrupt(why) => {
            m.log(&format!("map objects: ignoring corrupt cleanup ledger: {why}"));
            p.known_absent_path = Some(reply.path);
            p.pending_ledger_load = None;
            LedgerLoadOutcome::Corrupt
        }
        BgLedgerOutcome::Io(err) => {
            p.known_absent_path = None;
            pending.attempts = pending.attempts.saturating_add(1);
            if !pending.logged_io_err {
                pending.logged_io_err = true;
                m.log(&format!(
                    "map objects: temporarily could not read cleanup ledger ({err}); preserving file and retrying"
                ));
            }
            pending.next_try = now + cleanup_retry_delay(pending.attempts);
            LedgerLoadOutcome::RetryLater
        }
        BgLedgerOutcome::Canceled => {
            p.known_absent_path = None;
            pending.next_try = now + cleanup_retry_delay(pending.attempts.max(1));
            LedgerLoadOutcome::RetryLater
        }
        BgLedgerOutcome::Written { .. } | BgLedgerOutcome::Unlinked => LedgerLoadOutcome::Stale,
    }
}

/// Non-blocking game-frame step for the reload cleanup ledger: reaps completed background
/// requests, applies generation-matched results, and launches at most one background read
/// when retry backoff has elapsed. Never blocks or touches the filesystem on the game frame.
fn step_ledger_load(m: &Mod, p: &mut Placer, now: Instant) -> Option<LedgerLoadOutcome> {
    reap_retired_jobs(p);
    if p.unload_handoff.is_some() {
        return None;
    }
    let mut outcome = None;
    if let Some(mut job) = p.active_ledger_job.take() {
        match job.poll_finished() {
            Some(reply) => {
                outcome = Some(apply_bg_ledger_reply(m, p, reply, now));
            }
            None => {
                p.active_ledger_job = Some(job);
                return None;
            }
        }
    }
    let Some(pending) = p.pending_ledger_load.as_mut() else {
        return outcome;
    };
    if p.active_ledger_job.is_some() || !p.retired_ledger_jobs.is_empty() || now < pending.next_try {
        return outcome;
    }
    match spawn_ledger_job(
        pending.generation,
        LedgerOp::Read {
            path: pending.path.clone(),
            proc_id: pending.proc_id,
            unlink_on_load: true,
        },
    ) {
        Ok(job) => p.active_ledger_job = Some(job),
        Err(e) => {
            pending.attempts = pending.attempts.saturating_add(1);
            if !pending.logged_io_err {
                pending.logged_io_err = true;
                m.log(&format!(
                    "map objects: could not start background cleanup ledger read ({e}); preserving file and retrying"
                ));
            }
            pending.next_try = now + cleanup_retry_delay(pending.attempts);
            outcome = Some(LedgerLoadOutcome::RetryLater);
        }
    }
    outcome
}

/// At DLL load: schedules one background request to resume any unconfirmed map-object
/// cleanup persisted by a previous load in this exact game process instance (discarding
/// ledgers from earlier processes or reused PIDs, while preserving and retrying on
/// recoverable I/O errors without blocking the game frame).
pub fn load_leftovers(m: &Mod) {
    let dir = m.data_dir();
    if dir.as_os_str().is_empty() {
        return;
    }
    let Some(proc_id) = current_process_instance() else {
        m.log("map objects: could not verify process identity; skipping reload cleanup ledger");
        return;
    };
    let now = Instant::now();
    with(|p| {
        schedule_ledger_load(p, dir.join(CLEANUP_LEDGER), proc_id, now);
        let _ = step_ledger_load(m, p, now);
    });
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

fn log_delete_stuck(m: &Mod, pd: &mut PendingDelete, now: Instant) {
    if !pd.logged_stuck
        && (pd.ask_attempts >= DELETE_MAX_ATTEMPTS
            || pd.fail_attempts >= DELETE_FAIL_MAX_ATTEMPTS
            || now.saturating_duration_since(pd.queued_at) >= DELETE_MAX_AGE)
    {
        pd.logged_stuck = true;
        m.log(&format!(
            "map objects: deletion of {:016x} still unconfirmed after {} attempt(s); keeping receipt alive",
            pd.model,
            pd.total_attempts()
        ));
    }
}

fn log_unhide_stuck(m: &Mod, uh: &mut PendingUnhide, now: Instant) {
    if !uh.logged_stuck
        && (uh.attempts >= CLEANUP_MAX_ATTEMPTS
            || now.saturating_duration_since(uh.queued_at) >= CLEANUP_MAX_AGE)
    {
        uh.logged_stuck = true;
        m.log(&format!(
            "map objects: stock model hide {:016x} still unconfirmed after {} attempt(s); keeping receipt alive",
            uh.spec.model, uh.attempts
        ));
    }
}

fn log_unload_stuck(m: &Mod, ul: &mut PendingUnload, now: Instant) {
    if !ul.logged_stuck
        && (ul.attempts >= CLEANUP_MAX_ATTEMPTS
            || now.saturating_duration_since(ul.queued_at) >= CLEANUP_MAX_AGE)
    {
        ul.logged_stuck = true;
        m.log(&format!(
            "map objects: model unload {:016x} still unconfirmed after {} attempt(s); keeping receipt alive",
            ul.model, ul.attempts
        ));
    }
}

/// Returns `true` only once the engine confirms the entity is gone (or its GUID
/// was recycled for a different entity). Otherwise preserves the receipt with backoff.
fn step_delete(m: &Mod, pd: &mut PendingDelete, now: Instant) -> bool {
    match world::existence(m, pd.guid) {
        Some(false) => return true,
        None => {
            if now >= pd.next_try {
                pd.next_try = now + CLEANUP_RETRY_AFTER;
            }
            log_delete_stuck(m, pd, now);
            return false;
        }
        Some(true) => {}
    }
    match same_owned_object(m, pd.guid, pd.model) {
        Some(false) => return true,
        None => {
            if now >= pd.next_try {
                pd.next_try = now + CLEANUP_RETRY_AFTER;
            }
            log_delete_stuck(m, pd, now);
            return false;
        }
        Some(true) => {}
    }
    if now < pd.next_try {
        return false;
    }
    match world::try_delete_object(m, pd.guid, now) {
        world::DeleteObjectOutcome::Asked => {
            pd.last_ask = Some(now);
            pd.cooldown_until = Some(now + world::DeleteLedger::AGAIN_AFTER);
            pd.ask_attempts = pd.ask_attempts.saturating_add(1);
            pd.next_try = now + world::DeleteLedger::AGAIN_AFTER;
            if world::existence(m, pd.guid) == Some(false) {
                return true;
            }
            log_delete_stuck(m, pd, now);
            false
        }
        world::DeleteObjectOutcome::Throttled => {
            pd.last_ask = Some(now);
            if pd.cooldown_until.is_none_or(|until| now >= until) {
                pd.cooldown_until = Some(now + world::DeleteLedger::AGAIN_AFTER);
            }
            pd.next_try = pd.next_try.max(now + CLEANUP_RETRY_AFTER);
            log_delete_stuck(m, pd, now);
            false
        }
        world::DeleteObjectOutcome::Failed => {
            pd.fail_attempts = pd.fail_attempts.saturating_add(1);
            pd.next_try = now + cleanup_retry_delay(pd.fail_attempts);
            log_delete_stuck(m, pd, now);
            false
        }
    }
}

fn step_unhide(m: &Mod, uh: &mut PendingUnhide, now: Instant) -> bool {
    if unhide(m, &uh.spec) {
        return true;
    }
    uh.attempts = uh.attempts.saturating_add(1);
    uh.next_try = now + cleanup_retry_delay(uh.attempts);
    log_unhide_stuck(m, uh, now);
    false
}

fn step_unload(m: &Mod, ul: &mut PendingUnload, now: Instant) -> bool {
    if unload_model(m, ul.model) {
        return true;
    }
    ul.attempts = ul.attempts.saturating_add(1);
    ul.next_try = now + cleanup_retry_delay(ul.attempts);
    log_unload_stuck(m, ul, now);
    false
}

fn start_delete(m: &Mod, pending: &mut Vec<PendingDelete>, g: Guid, model: u64, now: Instant) {
    if let Some(existing) = pending.iter_mut().find(|d| d.guid == g) {
        if step_delete(m, existing, now) {
            pending.retain(|d| d.guid != g);
        }
        return;
    }
    let mut pd = PendingDelete::new(g, model, now);
    if !step_delete(m, &mut pd, now) {
        push_pending_delete(pending, pd);
    }
}

/// Drains queued removals (retaining unconfirmed cleanup until the engine confirms),
/// retries any deferred reload-ledger read, and retries transiently failed `settle()`
/// native writes with exponential backoff.
fn flush_pending(m: &Mod, p: &mut Placer, now: Instant) {
    let _ = step_ledger_load(m, p, now);
    if !p.pending_deletes.is_empty() {
        let mut budget = ASK_A_LOOK * 8;
        p.pending_deletes.retain_mut(|pd| {
            if budget == 0 || pd.last_ask.is_some() || now < pd.next_try {
                return true;
            }
            budget -= 1;
            !step_delete(m, pd, now)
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
            if step_unload(m, &mut p.pending_unloads[i], now) {
                drop_indices.push(i);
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
            !step_unhide(m, uh, now)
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
            e.reset_away();
            continue;
        }
        match world::existence(m, guid) {
            Some(false) => {
                e.reset_away();
                continue;
            }
            None => {
                any_left |= e.record_dirty_failure(m, now);
                continue;
            }
            Some(true) => {}
        }
        match same_owned_object(m, guid, e.spec.model) {
            Some(false) => {
                e.reset_away();
                continue;
            }
            None => {
                any_left |= e.record_dirty_failure(m, now);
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
            any_left |= e.record_dirty_failure(m, now);
        } else {
            e.dirty_retry_at = None;
            e.dirty_failures = 0;
        }
    }
    p.move_from = (start + advanced) % live_len;
    p.pending_moves = any_left;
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
    fn tracker_reserve_and_in_flight_creates_gate_nearest_first() {
        let sample = |used, size, free_empty| Some(TrackerCount { used, size, free_empty });
        let wanted = vec![(0, 40.0), (3, 10.0), (2, 10.0)];
        let room = row_room(sample(297, 400, false), 90, 1);
        assert_eq!(pick(wanted.clone(), room, 4), vec![2, 3]);
        assert!(pick(wanted, row_room(sample(299, 400, false), 90, 1), 4).is_empty());
        assert_eq!(row_room(sample(301, 400, false), 90, 0), 0);
        assert_eq!(row_room(sample(191, 256, false), 0, 0), 1);
        assert_eq!(row_room(sample(63, 128, false), 0, 0), 1);
        assert_eq!(row_room(sample(0, 63, false), 0, 0), 0);
        assert_eq!(row_room(sample(0, 400, true), 0, 0), 0);
    }

    #[test]
    fn missing_tracker_counts_live_leaving_and_in_flight_against_fixed_budget() {
        assert_eq!(row_room(None, 0, 0), FALLBACK_MAX);
        assert_eq!(row_room(None, 126, 1), 1);
        assert_eq!(row_room(None, 126, 2), 0);
        assert_eq!(row_room(None, 125, 2), 1);
    }

    #[test]
    fn a_tall_model_matches_its_lifted_origin_without_widening_xy() {
        let s = Spec { model: 1, pos: [10.0, 20.0, 40.0], rotation: [0.0;3], solid: true, frozen: true, distance: 150.0 };
        let height = height_from_bounds(-2.2, 2.8).unwrap();
        let lifted = Vector3::new(10.0, 20., 42.2);
        assert!(dist(s.pos, lifted) > FIND_WITHIN, "would be rejected by the old sphere");
        assert!(in_column(&s, lifted, height));
        let (center, radius) = column_query(&s, height);
        assert!(dist([center.x, center.y, center.z], lifted) <= radius, "the native search can reach it");
        assert!(!in_column(&s, Vector3::new(12.1, 20., 42.2), height));
        assert!(!in_column(&s, Vector3::new(10., 20., 45.1), height));
        assert_eq!(height_from_bounds(f32::NAN, 5.), None);
        assert_eq!(height_from_bounds(5., 2.), None);
    }

    #[test]
    fn a_site_is_checked_in_the_column_not_just_the_sphere() {
        let s = Spec { model: 1, pos: [10.0, 20.0, 40.0], rotation: [0.0;3], solid: true, frozen: true, distance: 150.0 };
        let (g_doomed, g_foreign) = (Guid { low: 2, high: 0 }, Guid { low: 3, high: 0 });
        let lifted = Some(Vector3::new(10.0, 20.0, 44.0));
        let inside = |v| in_column(&s, v, 5.0);
        assert_eq!(classify_site_in(Some(g_foreign), |_| lifted, inside, &[], &[]), Site::Occupied);
        assert_eq!(classify_site_in(Some(g_doomed), |_| lifted, inside, &[], &[g_doomed]), Site::Deleting);
        assert_eq!(classify_site_in(Some(g_foreign), |_| lifted, |v| in_column(&s, v, 2.0), &[], &[]), Site::Empty);
        assert!(Site::Occupied > Site::Deleting && Site::Deleting > Site::Empty, "the worst answer wins");
    }

    #[test]
    fn rotating_probes_find_a_lifted_object_behind_a_shown_neighbour() {
        let spec = Spec { model: 4, pos: [0., 0., 40.], rotation: [0.;3], solid: true, frozen: true, distance: 150. };
        let mut pending = Pending { since: Instant::now(), height: 4.4, offset: 0 };
        let taken = Guid { low: 1, high: 0 };
        let raised = Guid { low: 2, high: 0 };
        let mut probes = Vec::new();
        let objects = [(taken, Vector3::new(0.5, 0., 41.0)), (raised, Vector3::new(0., 0., 42.2))];
        let pick = |at: Vector3, radius: f32| {
            objects.iter().map(|&(g, v)| (g, dist([at.x, at.y, at.z], v)))
                .filter(|&(_, d)| d <= radius).min_by(|a,b| a.1.total_cmp(&b.1))
                .map_or(Guid::NONE, |(g, _)| g)
        };
        assert_eq!(pick(v3(spec.pos), FIND_WITHIN), taken);
        let (center, radius) = column_query(&spec, pending.height);
        assert_eq!(pick(center, radius), taken);
        let found = probe_column(&spec, &mut pending,
            |at,r| { probes.push(at); Some(pick(at,r)) },
            |g| (g == raised).then_some((g,true)));
        assert_eq!(found, Some((raised,true)));
        assert!(probes.len() <= 2 + usize::from(OFFSET_PROBES));
    }

    #[test]
    fn stacked_probes_advance_past_both_taken_layers() {
        let spec = Spec { model: 4, pos: [0., 0., 40.], rotation: [0.;3], solid: true, frozen: true, distance: 150. };
        let mut pending = Pending { since: Instant::now(), height: 12.0, offset: 0 };
        let objects: [(u64, f32); 4] = [(1, 41.0), (2, 45.0), (3, 50.0), (4, 49.0)];
        let query = |at: Vector3, radius: f32| {
            objects.iter().filter(|&&(_, z)| (z - at.z).abs() <= radius)
                .min_by(|a,b| (a.1 - at.z).abs().total_cmp(&(b.1 - at.z).abs()))
                .map(|&(low, _)| Guid { low, high: 0 }).or(Some(Guid::NONE))
        };
        let accept = |g: Guid| (g.low == 4).then_some((g, true));
        let mut found = None;
        let mut looks = 0;
        while found.is_none() && looks < 13 {
            found = probe_column(&spec, &mut pending, query, accept);
            looks += 1;
        }
        assert_eq!(found, Some((Guid { low: 4, high: 0 }, true)));
        assert!(looks > 1, "resume the bounded probe sequence across looks");
    }

    #[test]
    fn an_unmatched_create_is_never_repeated_and_ends_lost() {
        use native_harness::{HOST, MockHost, with_mock};
        let now = Instant::now();
        let m = with_mock(MockHost::default());
        let mut p = Placer::default();
        let spec = Spec::new(0x5151, [5.0, 0.0, 0.0], [0.0; 3], false, true, 150.0).unwrap();
        p.set_server_prop("res", 1, spec, now).unwrap();
        index(&mut p);
        look_with(&m, &mut p, now, &[], |_, _| crate::own_models::SolidStatus::Ready);
        let State::Asked(r) = p.entries[0].state else { panic!("{:?}", p.entries[0].state) };
        assert_eq!(r.height, 2.0, "matched in the model's own column");
        assert_eq!(p.lifecycle.sent, 1);
        // Nothing turns up: no second create while it is looked for, then lost for good.
        HOST.with_borrow_mut(|h| h.calls.clear());
        let mut t = now;
        while t < now + LOST_AFTER {
            t += Duration::from_secs(1);
            look_with(&m, &mut p, t, &[], |_, _| crate::own_models::SolidStatus::Ready);
        }
        assert_eq!(p.entries[0].state, State::Lost);
        assert_eq!(p.late.len(), 1, "still looked for, to be deleted if it turns up");
        look_with(&m, &mut p, t + RETRY_AFTER + LOOK_EVERY, &[], |_, _| crate::own_models::SolidStatus::Ready);
        look_with(&m, &mut p, t + LATE_FOR, &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert!(!HOST.with_borrow(|h| h.calls.contains(&n::CREATE_OBJECT)), "a create is never repeated");
        assert!(p.late.is_empty());
        assert_eq!((p.lifecycle.lost, p.lifecycle.late_expired), (1, 1));
        assert!(format_status(&p).contains("1 lost"));
    }

    #[test]
    fn a_create_that_turns_up_out_of_range_or_after_its_entry_went_is_deleted() {
        use native_harness::{EntityInfo, HOST, MockHost, with_mock};
        let now = Instant::now();
        let model = 0x5252;
        let m = with_mock(MockHost::default());
        let spec = Spec::new(model, [5.0, 0.0, 0.0], [0.0; 3], false, true, 50.0).unwrap();

        // Asked, then the player walks off: the object that turns up is the original one, and goes.
        let mut p = Placer::default();
        p.set_server_prop("res", 1, spec, now).unwrap();
        index(&mut p);
        look_with(&m, &mut p, now, &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert!(matches!(p.entries[0].state, State::Asked(_)));
        let g = Guid { low: 0x52_0001, high: 98 };
        HOST.with_borrow_mut(|h| {
            h.player_pos = [500.0, 0.0, 0.0];
            h.entities.insert((g.low, g.high), EntityInfo::owned(model, [5.0, 0.0, 1.5]));
            h.closest = Some((g.low, g.high));
        });
        look_with(&m, &mut p, now + Duration::from_secs(10), &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert_eq!(p.entries[0].state, State::Away);
        assert_eq!(p.pending_deletes.iter().map(|d| d.guid).collect::<Vec<_>>(), vec![g]);
        assert_eq!(p.lifecycle.late_found, 1);

        // Asked, then its prop is removed: kept as late from its create's time and deleted when
        // it turns up; past LOST_AFTER from the create it is given up and holds no admission.
        HOST.with_borrow_mut(|h| {
            h.player_pos = [0.0; 3];
            h.closest = None;
        });
        let mut p = Placer::default();
        p.set_server_prop("res", 2, spec, now).unwrap();
        p.set_server_prop("res", 3, Spec::new(model, [5.0, 40.0, 0.0], [0.0; 3], false, true, 50.0).unwrap(), now).unwrap();
        index(&mut p);
        look_with(&m, &mut p, now, &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert!(p.entries.iter().all(|e| matches!(e.state, State::Asked(_))));
        let t = now + Duration::from_secs(20);
        assert!(p.remove_server_prop(2, t));
        assert_eq!(p.late.len(), 1);
        assert_eq!(p.late[0].1, now, "late from when it was asked for, not when it went");
        let g2 = Guid { low: 0x52_0002, high: 98 };
        HOST.with_borrow_mut(|h| {
            h.entities.insert((g2.low, g2.high), EntityInfo::owned(model, [5.0, 0.0, 0.0]));
            h.closest = Some((g2.low, g2.high));
        });
        look_with(&m, &mut p, t + LOOK_EVERY, &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert!(p.late.is_empty());
        assert!(p.pending_deletes.iter().any(|d| d.guid == g2), "deleted through the delete queue");

        // The other create isn't found in LOST_AFTER: lost, and still looked for. When its object
        // turns up late it is deleted (its row given back) and it holds no admission any more.
        HOST.with_borrow_mut(|h| h.closest = None);
        look_with(&m, &mut p, now + LOST_AFTER, &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert_eq!(p.entries[0].state, State::Lost);
        assert_eq!(p.late.len(), 1);
        let g3 = Guid { low: 0x52_0003, high: 98 };
        HOST.with_borrow_mut(|h| {
            h.entities.insert((g3.low, g3.high), EntityInfo::owned(model, [5.0, 40.0, 1.0]));
            h.closest = Some((g3.low, g3.high));
        });
        look_with(&m, &mut p, now + LOST_AFTER + LOOK_EVERY, &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert!(p.late.is_empty());
        assert!(p.pending_deletes.iter().any(|d| d.guid == g3), "the lost create's object is deleted");
        assert_eq!(p.lifecycle.late_found, 2);
        assert_eq!(p.lifecycle.lost, 0, "found late, not lost");
        assert_eq!(row_room(None, 0, p.late.len()), FALLBACK_MAX, "no admission held");
        assert_eq!(p.entries[0].state, State::Lost, "and never made again");
    }

    #[test]
    fn a_grown_model_is_measured_after_its_boxes_grow_and_its_raised_spawn_matched() {
        use native_harness::{EntityInfo, HOST, MockHost, with_mock};
        let now = Instant::now();
        let model = 0x5353;
        let mut host = MockHost::default();
        // The stock part is 2 m tall until fit_model (prepare) grows it to 10 m.
        host.dimensions_z = Some((0.0, 2.0));
        let m = with_mock(host);
        let mut p = Placer::default();
        let spec = Spec::new(model, [5.0, 0.0, 0.0], [0.0; 3], false, true, 150.0).unwrap();
        p.set_server_prop("res", 1, spec, now).unwrap();
        index(&mut p);
        look_with(&m, &mut p, now, &[], |_, _| {
            HOST.with_borrow_mut(|h| h.dimensions_z = Some((0.0, 10.0)));
            crate::own_models::SolidStatus::Ready
        });
        let State::Asked(r) = p.entries[0].state else { panic!("{:?}", p.entries[0].state) };
        assert_eq!(r.height, 10.0, "the grown height, read after prepare");
        // The game lifts the new object 6 m: beyond the old 2 m sphere, inside the column.
        let g = Guid { low: 0x53_0001, high: 98 };
        HOST.with_borrow_mut(|h| {
            h.entities.insert((g.low, g.high), EntityInfo::owned(model, [5.5, 0.0, 6.0]));
            h.closest = Some((g.low, g.high));
        });
        look_with(&m, &mut p, now + LOOK_EVERY, &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert!(matches!(p.entries[0].state, State::Shown { guid, .. } if guid == g));
        assert_eq!((p.lifecycle.found, p.lifecycle.height_found), (1, 1));
        // Too far sideways or above the model's height: never taken.
        let mut r = Pending::new(now, 10.0);
        for at in [[7.6, 0.0, 6.0], [5.0, 0.0, 10.5], [5.0, 0.0, -2.5]] {
            HOST.with_borrow_mut(|h| h.entities.get_mut(&(g.low, g.high)).unwrap().pos = at);
            assert_eq!(made(&m, &spec, &[], &mut r), None, "{at:?}");
        }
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
        // Two loading side by side: whichever is nearest can dispatch first.
        let e = vec![entry(0.0, 7, State::Loading(now)), entry(1.0, 7, State::Loading(now))];
        assert!(!crowded_in(&e, &(0..e.len()).collect::<Vec<_>>(), &[], 0, 2.0));
        assert!(!crowded_in(&e, &(0..e.len()).collect::<Vec<_>>(), &[], 1, 2.0));
        // An asked one holds back every neighbour; another model or a far one doesn't.
        let e = vec![entry(0.0, 7, State::Away), entry(1.0, 7, State::Asked(Pending::new(now, 2.0))), entry(1.0, 8, State::Away), entry(9.0, 7, State::Away)];
        assert!(crowded_in(&e, &(0..e.len()).collect::<Vec<_>>(), &[], 0, 2.0));
        assert!(!crowded_in(&e, &(0..e.len()).collect::<Vec<_>>(), &[], 2, 2.0));
        assert!(!crowded_in(&e, &(0..e.len()).collect::<Vec<_>>(), &[], 3, 2.0));
        // A given-up request may still bring its object: it holds back too.
        let e = vec![entry(0.0, 7, State::Away)];
        assert!(crowded_in(&e, &(0..e.len()).collect::<Vec<_>>(), &[(spec(0.5, 7), now)], 0, 2.0));
        assert!(!crowded_in(&e, &(0..e.len()).collect::<Vec<_>>(), &[(spec(0.5, 8), now)], 0, 2.0));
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
    fn model_hash_accepts_sixteen_hex_with_or_without_prefix() {
        assert_eq!(parse_model_hash("0x29d36e3922988b3d"), Some(0x29d3_6e39_2298_8b3d));
        assert_eq!(parse_model_hash("0X29D36E3922988B3D"), Some(0x29d3_6e39_2298_8b3d));
        assert_eq!(parse_model_hash("29d36e3922988b3d"), Some(0x29d3_6e39_2298_8b3d));
        for bad in ["", "0x", "0x0000000000000000", "0000000000000000", "0x29d36e39", "29d36e3922988b3g", " 29d36e3922988b3d", "+29d36e3922988b3"] {
            assert_eq!(parse_model_hash(bad), None, "{bad:?}");
        }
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
        p.set_server_prop("hq", 1, s, now).unwrap();
        p.set_server_prop("hq", 2, s, now).unwrap();
        p.entries[0].state = State::Loading(now);
        p.entries[1].state = State::Asked(Pending::new(now, 2.0));
        index(&mut p);

        assert!(model_in_use(&p, 0x1111, Some(0)), "entry 1 is still Asked");
        assert!(model_in_use(&p, 0x1111, Some(1)), "entry 0 is still Loading");
        assert!(!model_in_use(&p, 0x2222, None));

        // Removing entry 0 queues model 0x1111 once, while entry 1 still keeps it in use.
        assert!(p.remove_server_prop(1, now));
        assert_eq!(p.pending_unloads.iter().map(|u| u.model).collect::<Vec<_>>(), vec![0x1111]);
        assert!(model_in_use(&p, 0x1111, None));

        // Removing entry 1 does not duplicate 0x1111 in pending_unloads, and now it is free to unload.
        assert!(p.remove_server_prop(2, now));
        assert_eq!(p.pending_unloads.iter().map(|u| u.model).collect::<Vec<_>>(), vec![0x1111]);
        assert!(!model_in_use(&p, 0x1111, None));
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
    fn server_props_stay_isolated_from_map_entries_across_swap_remove_and_snapshots() {
        let now = Instant::now();
        let mut p = Placer::default();
        let s1 = Spec::new(0x1111, [1.0, 2.0, 3.0], [0.0; 3], true, true, 150.0).unwrap();
        let s2 = Spec::new(0x2222, [4.0, 5.0, 6.0], [0.0, 0.0, 45.0], true, true, 150.0).unwrap();

        p.entries.push(Entry::new("hq".into(), Origin::MapFile { generation: 1 }, s1));
        p.set_server_prop("hq", 1, s1, now).unwrap();
        p.set_server_prop("hq", 2, s2, now).unwrap();
        let g_srv1 = Guid { low: 10, high: 0 };
        let g_srv2 = Guid { low: 20, high: 0 };
        p.entries[1].state = State::Shown { guid: g_srv1, frozen: Some(true), solid: Some(true) };
        p.entries[2].state = State::Shown { guid: g_srv2, frozen: Some(true), solid: Some(true) };
        index(&mut p);

        // Identical snapshot re-upsert is a no-op without flickering.
        p.set_server_prop("hq", 2, s2, now).unwrap();
        assert_eq!(p.entries[2].state, State::Shown { guid: g_srv2, frozen: Some(true), solid: Some(true) });
        assert!(p.pending_deletes.is_empty());

        // Map retire never touches server props.
        retire(&mut p, "hq");
        assert_eq!(p.entries.iter().filter(|e| e.is_server_prop()).count(), 2);

        // Single remove patches server_idx and live in place on swap_remove.
        assert!(p.remove_server_prop(1, now));
        assert!(!p.server_dirty);
        assert!(!p.live_dirty);
        assert_eq!(p.server_idx, vec![1]);
        assert_eq!(p.live, vec![1]);
        assert_eq!(p.entries[1].server_id(), Some(2));
        assert_eq!(p.pending_deletes.iter().map(|d| d.guid).collect::<Vec<_>>(), vec![g_srv1]);

        // Snapshot retain prunes missing server prop #2 without touching map file entry.
        let keep = std::collections::HashSet::new();
        assert!(p.retain_server_props(&keep, now));
        assert_eq!(p.pending_deletes.iter().map(|d| d.guid).collect::<Vec<_>>(), vec![g_srv1, g_srv2]);
        assert_eq!(p.entries.iter().filter(|e| e.is_server_prop()).count(), 0);
        assert_eq!(p.entries.iter().filter(|e| e.is_map_file()).count(), 1);
    }

    #[test]
    fn server_props_enforce_caps_and_validate_wire_items() {
        let now = Instant::now();
        let mut p = Placer::default();
        let s = Spec::new(0x1111, [1.0, 2.0, 3.0], [0.0; 3], true, true, 150.0).unwrap();
        for (idx, owner) in ["r0", "r1", "r2", "r3"].into_iter().enumerate() {
            let base = (idx as u64) * 1000;
            for i in 1..=(SERVER_PER_RESOURCE as u64) {
                p.set_server_prop(owner, base + i, s, now).unwrap();
            }
            assert!(p.set_server_prop(owner, base + 999, s, now).is_err());
        }
        // Global SERVER_ALL (2048) cap enforced across resources.
        assert!(p.set_server_prop("r4", 9000, s, now).is_err());
        assert!(p.remove_server_prop(1, now));
        assert!(p.set_server_prop("r4", 9000, s, now).is_ok());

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
        assert!(p.set_server_prop("r1", 9000, s, now).is_err());

        // Shared global ALL cap blocks server props when map files fill ALL.
        let mut full = Placer::default();
        full.entries.reserve(ALL);
        for _ in 0..ALL {
            full.entries.push(Entry::new("m".into(), Origin::MapFile { generation: 1 }, s));
        }
        assert!(full.set_server_prop("s", 1, s, now).is_err());
        full.entries.pop();
        assert!(full.set_server_prop("s", 1, s, now).is_ok());
    }

    #[test]
    fn staged_full_cap_snapshot_prunes_before_inserting_and_spec_change_retires_old() {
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

        // Non-solid spawn flipped to solid == true retires old guid so ask() installs collision.
        let mut p2 = Placer::default();
        let ghost = Spec::new(0x1111, [1.0, 2.0, 3.0], [0.0; 3], false, true, 150.0).unwrap();
        p2.set_server_prop("hq", 1, ghost, now).unwrap();
        let g = Guid { low: 77, high: 0 };
        p2.entries[0].state = State::Shown { guid: g, frozen: Some(true), solid: Some(false) };
        p2.entries[0].solid_state = SolidState::NotRequested;
        p2.set_server_prop("hq", 1, s, now).unwrap();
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

        impl EntityInfo {
            pub(super) fn owned(model: u64, pos: [f32; 3]) -> Self {
                Self { exists: true, model, entity_type: 3, belongs: true, pos }
            }
        }

        pub(super) struct MockHost {
            pub(super) player_pos: [f32; 3],
            pub(super) entities: HashMap<(u64, u64), EntityInfo>,
            pub(super) fail_natives: HashSet<u64>,
            pub(super) fail_counts: HashMap<u64, usize>,
            pub(super) delete_immediately: bool,
            /// What GET_CLOSEST_OBJECT_OF_TYPE answers (none when unset).
            pub(super) closest: Option<(u64, u64)>,
            /// GET_MODEL_DIMENSIONS' (min z, max z); 0..2 m when unset.
            pub(super) dimensions_z: Option<(f32, f32)>,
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
                    closest: None,
                    dimensions_z: None,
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
                        // As the host returns a vector: x and y packed in one slot, z in the next.
                        unsafe {
                            out.write(u64::from(pos[0].to_bits()) | (u64::from(pos[1].to_bits()) << 32));
                            out.add(1).write(u64::from(pos[2].to_bits()));
                        }
                    }
                    n::IS_SCREEN_FADED_IN | n::IS_MODEL_VALID | n::HAS_MODEL_LOADED => unsafe { out.write(1); },
                    n::GET_MODEL_DIMENSIONS => unsafe {
                        let (min, max) = (args[1] as *mut f32, args[2] as *mut f32);
                        let z = h.dimensions_z.unwrap_or((0.0, 2.0));
                        for (k, (lo, hi)) in [(-1.0f32, 1.0f32), (-1.0, 1.0), z].into_iter().enumerate() {
                            min.add(k).write(lo);
                            max.add(k).write(hi);
                        }
                    },
                    n::REQUEST_MODEL => {}
                    n::IS_MODEL_A_PED | n::IS_MODEL_A_VEHICLE => unsafe { out.write(0); },
                    n::GET_CLOSEST_OBJECT_OF_TYPE => {
                        if let Some((low, high)) = h.closest {
                            unsafe {
                                out.write(low);
                                out.add(1).write(high);
                            }
                        }
                    }
                    n::GET_ENTITY_ATTACHED_TO => {}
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
            size: std::mem::size_of::<Api>() as u32, version: VERSION, log: log_cb, on_tick: register,
            invoke, key_pressed: key, key_down: key, native_exists: native, tick_count: ticks,
            on_command: command, reply, show_panel: panel, hide_panel: hide, notify, capture_input: toggle,
            pad, pad_pressed: key, data_dir: data, on_unload: register, seconds, on_script_start: script,
            bare_content: toggle, want_text: toggle, typed,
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
        for g in [g1, g_recycled, g_stubborn] {
            host.entities.insert((g.low, g.high), EntityInfo::owned(model, [1.0, 2.0, 3.0]));
        }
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

        // Stubborn entity past DELETE_MAX_ATTEMPTS logs once and stays alive until the engine confirms deletion.
        HOST.with_borrow_mut(|h| h.logs.clear());
        queue_delete(&mut p.pending_deletes, g_stubborn, model, t3);
        let mut cursor = t3;
        flush_pending(&m, &mut p, cursor);
        for _ in 0..=DELETE_MAX_ATTEMPTS {
            cursor += world::DeleteLedger::AGAIN_AFTER;
            look_with(&m, &mut p, cursor, &[], |_, _| crate::own_models::SolidStatus::Ready);
        }
        assert_eq!(p.pending_deletes.len(), 1, "unconfirmed delete must never be dropped");
        assert!(p.pending_deletes[0].logged_stuck);
        assert_eq!(HOST.with_borrow(|h| h.logs.iter().filter(|l| l.contains("still unconfirmed")).count()), 1);
        HOST.with_borrow_mut(|h| h.entities.get_mut(&(g_stubborn.low, g_stubborn.high)).unwrap().exists = false);
        look_with(&m, &mut p, cursor + LOOK_EVERY, &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert!(p.pending_deletes.is_empty(), "retires once engine confirms deletion");
    }

    #[test]
    fn pending_unhides_and_unloads_retry_until_native_confirms_without_dropping() {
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

        // Persistent failure past CLEANUP_MAX_ATTEMPTS logs once and stays alive until native recovers.
        HOST.with_borrow_mut(|h| {
            h.fail_natives.insert(n::REMOVE_MODEL_HIDE);
            h.logs.clear();
        });
        let start = now + Duration::from_secs(2);
        queue_unhide(&mut p.pending_unhides, h, start);
        let mut t = start;
        for _ in 0..=CLEANUP_MAX_ATTEMPTS {
            flush_pending(&m, &mut p, t);
            t = p.pending_unhides[0].next_try;
        }
        assert_eq!(p.pending_unhides.len(), 1, "unconfirmed unhide must stay alive");
        assert!(p.pending_unhides[0].logged_stuck);
        assert_eq!(HOST.with_borrow(|h| h.logs.iter().filter(|l| l.contains("still unconfirmed")).count()), 1);
        HOST.with_borrow_mut(|h| h.fail_natives.remove(&n::REMOVE_MODEL_HIDE));
        flush_pending(&m, &mut p, t);
        assert!(p.pending_unhides.is_empty());
    }

    #[test]
    fn pending_unhides_preserve_ownership_across_map_restarts() {
        use native_harness::{HOST, MockHost, with_mock};
        let now = Instant::now();
        let m = with_mock(MockHost::default());
        let h = HideSpec::new(0x3333, [5.0, 0.0, 0.0], 2.0).unwrap();

        // Map restart (gen 1 leaving with made=Some, gen 2 active with made=None) hands off H without unhiding.
        let mut p = Placer::default();
        p.hides.push(Hide { owner: "map1".into(), generation: 1, spec: h, made: Some(now) });
        p.hides.push(Hide { owner: "map1".into(), generation: 2, spec: h, made: None });
        p.leaving.push(("map1".into(), 1));
        HOST.with_borrow_mut(|h| h.calls.clear());
        look_with(&m, &mut p, now + Duration::from_millis(50), &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert_eq!(p.hides.len(), 1);
        assert_eq!(p.hides[0].generation, 2);
        assert!(p.hides[0].made.is_some());
        assert!(p.pending_unhides.is_empty());
        assert!(!HOST.with_borrow(|h| h.calls.contains(&n::REMOVE_MODEL_HIDE)), "gen 2 must keep live hide without flicker");

        // Stale PendingUnhide(H) is adopted by an active hide without calling REMOVE_MODEL_HIDE.
        p.hides[0].made = None;
        queue_unhide(&mut p.pending_unhides, h, now);
        HOST.with_borrow_mut(|h| h.calls.clear());
        flush_pending(&m, &mut p, now);
        assert!(p.pending_unhides.is_empty());
        assert!(p.hides[0].made.is_some());
        assert!(!HOST.with_borrow(|h| h.calls.contains(&n::REMOVE_MODEL_HIDE)));
    }

    #[test]
    fn settle_failures_keep_only_failed_components_dirty_and_retry_safely() {
        use native_harness::{EntityInfo, HOST, MockHost, with_mock};
        let guid = Guid { low: 0x20_0001, high: 92 };
        let model = 0x5555;
        let now = Instant::now();

        let mut host = MockHost::default();
        host.entities.insert((guid.low, guid.high), EntityInfo::owned(model, [5.0, 0.0, 0.0]));
        // Mission, coords, frozen succeed; rotation + collision transiently fail.
        host.fail_natives.insert(n::SET_ENTITY_ROTATION);
        host.fail_natives.insert(n::SET_ENTITY_COLLISION);
        let m = with_mock(host);

        let mut p = Placer::default();
        let s1 = Spec::new(model, [5.0, 0.0, 0.0], [0.0, 0.0, 90.0], true, true, 150.0).unwrap();
        p.set_server_prop("hq", 1, s1, now).unwrap();
        let (frozen, solid, dirty) = settle(&m, guid, &s1);
        assert_eq!(frozen, Some(true));
        assert_eq!(solid, None);
        assert!(dirty.rotation && dirty.solid);
        assert!(!dirty.mission && !dirty.coords && !dirty.frozen);
        p.entries[0].state = State::Shown { guid, frozen, solid };
        p.entries[0].dirty = dirty;
        p.entries[0].dirty_failures = 1;
        p.entries[0].dirty_retry_at = Some(now + MOVE_RETRY_BASE);
        p.pending_moves = true;
        index(&mut p);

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
        assert_eq!(p.entries[0].state, State::Shown { guid, frozen: Some(true), solid: Some(true) });
        HOST.with_borrow(|h| {
            assert!(h.calls.contains(&n::SET_ENTITY_ROTATION));
            assert!(h.calls.contains(&n::SET_ENTITY_COLLISION));
            assert!(!h.calls.contains(&n::SET_ENTITY_COORDS_NO_OFFSET), "succeeded coords must not be re-sent");
            assert!(!h.calls.contains(&n::FREEZE_ENTITY_POSITION), "succeeded frozen must not be re-sent");
        });

        // Recycled GUID during retry transitions to Away without mutating the foreign entity.
        p.entries[0].dirty.coords = true;
        p.entries[0].dirty_retry_at = None;
        p.pending_moves = true;
        HOST.with_borrow_mut(|h| {
            h.entities.get_mut(&(guid.low, guid.high)).unwrap().model = 0xDEAD;
            h.calls.clear();
        });
        flush_pending(&m, &mut p, now + Duration::from_secs(1));
        assert_eq!(p.entries[0].state, State::Away);
        assert!(!p.entries[0].dirty.any());
        assert!(!HOST.with_borrow(|h| h.calls.contains(&n::SET_ENTITY_COORDS_NO_OFFSET)));

        // Permanently refused settle native stops retrying after MOVE_MAX_ATTEMPTS without falsifying state.
        let mut p_cap = Placer::default();
        p_cap.set_server_prop("hq", 2, s1, now).unwrap();
        p_cap.entries[0].state = State::Shown { guid, frozen: None, solid: Some(true) };
        p_cap.entries[0].dirty.frozen = true;
        p_cap.pending_moves = true;
        index(&mut p_cap);
        HOST.with_borrow_mut(|h| {
            h.entities.get_mut(&(guid.low, guid.high)).unwrap().model = model;
            h.fail_natives.clear();
            h.fail_natives.insert(n::FREEZE_ENTITY_POSITION);
        });
        let mut t = now;
        for _ in 0..MOVE_MAX_ATTEMPTS {
            flush_pending(&m, &mut p_cap, t);
            t += MOVE_RETRY_MAX;
        }
        assert!(!p_cap.pending_moves, "retries must be bounded after MOVE_MAX_ATTEMPTS");
        assert!(p_cap.entries[0].dirty.frozen, "unconfirmed component stays dirty");
        assert_eq!(p_cap.entries[0].state, State::Shown { guid, frozen: None, solid: Some(true) });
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
        assert!(matches!(p.entries[0].state, State::Asked(_)));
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
        assert!(matches!(p_ref.entries[0].state, State::Asked(_)));
        assert_eq!(p_ref.entries[0].solid_state, SolidState::Refused);
        assert!(HOST.with_borrow(|h| h.calls.contains(&n::CREATE_OBJECT)));
        assert!(format_status(&p_ref).contains("0 solid pending, 1 solid refused"));

        // Updating spec while Asked clears stale SolidState::Refused and resets to Away.
        let non_solid = Spec::new(0x7777, [5.0, 0.0, 0.0], [0.0; 3], false, true, 150.0).unwrap();
        p_ref.set_server_prop("roadblocks", 2, non_solid, now).unwrap();
        assert_eq!(p_ref.entries[0].state, State::Away);
        assert_eq!(p_ref.entries[0].solid_state, SolidState::NotRequested);

        // Updating a Wait entry clears stale SolidState even when solid remains true.
        p_ref.entries[0].spec = solid_spec;
        p_ref.entries[0].state = State::Wait(now + RETRY_AFTER);
        p_ref.entries[0].solid_state = SolidState::Pending;
        let far_solid = Spec::new(0x7777, [50.0, 0.0, 0.0], [0.0; 3], true, true, 150.0).unwrap();
        p_ref.set_server_prop("roadblocks", 2, far_solid, now).unwrap();
        assert_eq!(p_ref.entries[0].state, State::Away);
        assert_eq!(p_ref.entries[0].solid_state, SolidState::NotRequested);

        // CREATE_OBJECT without a reply may have made the object: it is looked for as asked
        // (SolidState::Ready kept) and never sent a second time.
        HOST.with_borrow_mut(|h| h.fail_natives.insert(n::CREATE_OBJECT));
        let mut p_create_fail = Placer::default();
        p_create_fail.set_server_prop("roadblocks", 3, solid_spec, now).unwrap();
        index(&mut p_create_fail);
        look_with(&m, &mut p_create_fail, now, &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert!(matches!(p_create_fail.entries[0].state, State::Asked(_)));
        assert_eq!(p_create_fail.entries[0].solid_state, SolidState::Ready);
        assert_eq!(p_create_fail.lifecycle.uncertain, 1);
        HOST.with_borrow_mut(|h| {
            h.fail_natives.remove(&n::CREATE_OBJECT);
            h.calls.clear();
        });
        look_with(&m, &mut p_create_fail, now + LOAD_FOR + LOOK_EVERY, &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert!(matches!(p_create_fail.entries[0].state, State::Asked(_)));
        assert!(!HOST.with_borrow(|h| h.calls.contains(&n::CREATE_OBJECT)), "never created twice");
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
        assert!(matches!(p.entries[4].state, State::Asked(_)));
        assert!(matches!(p.entries[5].state, State::Asked(_)));
    }

    #[test]
    fn defer_server_owners_is_per_owner_and_recreate_refreshes_shown() {
        use native_harness::{MockHost, with_mock};
        let now = Instant::now();
        let m = with_mock(MockHost::default());
        let mut p = Placer::default();
        let s_a = Spec::new(0xA111, [5.0, 0.0, 0.0], [0.0; 3], true, true, 150.0).unwrap();
        let s_b = Spec::new(0xB222, [15.0, 0.0, 0.0], [0.0; 3], true, true, 150.0).unwrap();
        let s_c = Spec::new(0xC333, [25.0, 0.0, 0.0], [0.0; 3], true, true, 150.0).unwrap();
        p.set_server_prop("slow_res", 1, s_a, now).unwrap();
        p.set_server_prop("ready_res", 2, s_b, now).unwrap();
        p.set_server_prop("slow_res", 3, s_c, now).unwrap();
        index(&mut p);

        // Deferring "slow_res" leaves "ready_res" free to spawn immediately.
        let defer = vec!["slow_res".to_owned()];
        look_with(&m, &mut p, now, &defer, |_, _| crate::own_models::SolidStatus::Ready);
        assert_eq!(p.entries[0].state, State::Away);
        assert!(matches!(p.entries[1].state, State::Asked(_)));

        // recreate_server_props_in revives BOTH Shown and Refused entries of the refreshed owner
        // without touching other owners' entries.
        let g_shown = Guid { low: 0x40_0001, high: 97 };
        p.entries[0].state = State::Shown { guid: g_shown, frozen: Some(true), solid: Some(true) };
        p.entries[0].solid_state = SolidState::Ready;
        p.entries[2].state = State::Refused;
        p.entries[2].solid_state = SolidState::Refused;
        recreate_server_props_in(&mut p, &["slow_res".to_owned()], now);
        assert_eq!((p.entries[0].state, p.entries[0].solid_state), (State::Away, SolidState::NotRequested));
        assert_eq!((p.entries[2].state, p.entries[2].solid_state), (State::Away, SolidState::NotRequested));
        assert!(matches!(p.entries[1].state, State::Asked(_)));
        assert_eq!(p.pending_deletes.iter().map(|d| d.guid).collect::<Vec<_>>(), vec![g_shown]);
    }

    struct OwnedTempDir(std::path::PathBuf);
    impl OwnedTempDir {
        fn new(prefix: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let (base, pid) = (std::env::temp_dir(), std::process::id());
            let ns = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
            for _ in 0..64 {
                let path = base.join(format!("{prefix}-{pid}-{ns}-{}", SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
                match std::fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("create_dir {}: {e}", path.display()),
                }
            }
            panic!("unique temp dir {prefix}");
        }
        fn path(&self) -> &std::path::Path { &self.0 }
    }
    impl Drop for OwnedTempDir {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    fn run_bg_ledger_step_for_test(m: &Mod, p: &mut Placer, now: Instant) -> LedgerLoadOutcome {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(outcome) = step_ledger_load(m, p, now) {
                return outcome;
            }
            assert!(Instant::now() < deadline, "background ledger read timed out");
            std::thread::yield_now();
        }
    }

    fn load_ledger_bg_for_test(
        m: &Mod,
        p: &mut Placer,
        path: &std::path::Path,
        proc_id: ProcessInstance,
        now: Instant,
    ) -> LedgerLoadOutcome {
        schedule_ledger_load(p, path.to_path_buf(), proc_id, now);
        run_bg_ledger_step_for_test(m, p, now)
    }

    #[test]
    fn unload_retries_immediately_and_persists_unconfirmed_cleanup_across_same_process_reload() {
        use native_harness::{EntityInfo, HOST, MockHost, with_mock};
        let now = Instant::now();
        let proc_id = ProcessInstance { pid: 424242, created: 0x01db_1234_5678_9abc };
        let dir = OwnedTempDir::new("sixm-map-objects-unload");
        let path = dir.path().join(CLEANUP_LEDGER);

        // Phase 1: transient 2x failures recover within UNLOAD_IMMEDIATE_TRIES (3) -> no ledger left behind.
        let g_ok = Guid { low: 0x30_0001, high: 93 };
        let model_ok = 0xCAFE_1001;
        let hide_ok = HideSpec::new(0xCAFE_1002, [1.5, -2.25, 3.75], 2.5).unwrap();
        let mut host = MockHost::default();
        host.delete_immediately = true;
        host.entities.insert((g_ok.low, g_ok.high), EntityInfo::owned(model_ok, [1.0, 2.0, 3.0]));
        host.fail_counts.insert(n::DELETE_OBJECT, 2);
        host.fail_counts.insert(n::REMOVE_MODEL_HIDE, 2);
        host.fail_counts.insert(n::SET_MODEL_AS_NO_LONGER_NEEDED, 2);
        let m = with_mock(host);

        let ledger = unload_drain(
            &m,
            UnloadSurvivors {
                deletes: vec![PendingDelete::new(g_ok, model_ok, now)],
                unhides: vec![PendingUnhide::new(hide_ok, now)],
                unloads: vec![PendingUnload::new(0xCAFE_1003, now)],
                late: Vec::new(),
            },
            Some(&path),
            Some(proc_id),
            now,
        );
        assert!(ledger.is_empty());
        assert!(!path.exists());

        // Phase 2: persistent failures + async Asked delete + late spawn persist across reload.
        let g_asked = Guid { low: 0x30_0002, high: 93 };
        let g_failed = Guid { low: 0x30_0003, high: 93 };
        let g_recycled = Guid { low: 0x30_0004, high: 93 };
        let model_p = 0xCAFE_2001;
        let hide_p = HideSpec::new(0xCAFE_2002, [10.5, 20.25, -4.0], 3.0).unwrap();
        let late_spec = Spec::new(0xCAFE_2004, [4.0, 5.0, 6.0], [0.0; 3], false, true, 150.0).unwrap();
        HOST.with_borrow_mut(|h| {
            h.delete_immediately = false;
            h.fail_counts.clear();
            h.fail_natives.extend([n::DELETE_OBJECT, n::REMOVE_MODEL_HIDE, n::SET_MODEL_AS_NO_LONGER_NEEDED]);
            for g in [g_asked, g_failed, g_recycled] {
                h.entities.insert((g.low, g.high), EntityInfo::owned(model_p, [1.0, 2.0, 3.0]));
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
            UnloadSurvivors {
                deletes: vec![pd_asked, pd_failed, pd_recycled],
                unhides: vec![PendingUnhide::new(hide_p, now)],
                unloads: vec![PendingUnload::new(0xCAFE_2003, now)],
                late: vec![(late_spec, now)],
            },
            Some(&path),
            Some(proc_id),
            now,
        );
        assert_eq!(saved.deletes.len(), 3);
        assert_eq!(saved.deletes[0].4, world::DeleteLedger::AGAIN_AFTER.as_millis() as u64);
        assert_eq!((saved.deletes[1].4, saved.deletes[1].3), (0, 1));
        assert_eq!(saved.unhides, vec![(hide_p, 1)]);
        assert_eq!(saved.unloads, vec![(0xCAFE_2003, 1)]);
        assert_eq!(saved.late.len(), 1);
        assert!(path.exists());

        let text = read_cleanup_ledger_bounded(&path).unwrap();
        let reused_pid = ProcessInstance { pid: proc_id.pid, created: proc_id.created + 1 };
        let mut reused_placer = Placer::default();
        assert_eq!(load_ledger_bg_for_test(&m, &mut reused_placer, &path, reused_pid, now), LedgerLoadOutcome::Done(0));
        assert!(!path.exists());
        let parsed = parse_cleanup_ledger(&text, proc_id);
        assert_eq!(parsed, saved);

        let mut reloaded = Placer::default();
        apply_leftovers(&mut reloaded, parsed, now);
        assert_eq!((reloaded.pending_deletes.len(), reloaded.pending_unhides.len(), reloaded.pending_unloads.len(), reloaded.late.len()), (3, 1, 1, 1));

        HOST.with_borrow_mut(|h| {
            h.delete_immediately = true;
            h.fail_natives.clear();
            h.entities.get_mut(&(g_recycled.low, g_recycled.high)).unwrap().model = 0xDEAD_BEEF;
            h.calls.clear();
        });
        flush_pending(&m, &mut reloaded, now);
        assert!(reloaded.pending_unhides.is_empty() && reloaded.pending_unloads.is_empty());
        assert!(!HOST.with_borrow(|h| h.entities[&(g_failed.low, g_failed.high)].exists));
        assert!(HOST.with_borrow(|h| h.entities[&(g_asked.low, g_asked.high)].exists));
        assert_eq!(HOST.with_borrow(|h| h.calls.iter().filter(|&&c| c == n::DELETE_OBJECT).count()), 1);

        look_with(&m, &mut reloaded, now + LOOK_EVERY, &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert!(HOST.with_borrow(|h| h.entities[&(g_recycled.low, g_recycled.high)].exists));
        assert_eq!(reloaded.pending_deletes.len(), 1);
        assert_eq!(reloaded.pending_deletes[0].guid, g_asked);

        look_with(&m, &mut reloaded, now + world::DeleteLedger::AGAIN_AFTER, &[], |_, _| crate::own_models::SolidStatus::Ready);
        assert!(reloaded.pending_deletes.is_empty());
        assert!(!HOST.with_borrow(|h| h.entities[&(g_asked.low, g_asked.high)].exists));
    }

    #[test]
    fn cleanup_ledger_enforces_process_identity_atomic_replace_and_bounded_read() {
        use native_harness::{MockHost, with_mock};
        let now = Instant::now();
        let m = with_mock(MockHost::default());

        // Real OS process-instance identity is non-zero and stable across calls.
        let real = current_process_instance().expect("OS process-instance identity must be available");
        assert_eq!(real.pid, std::process::id());
        assert_ne!(real.created, 0);
        assert_eq!(current_process_instance(), Some(real));

        // Linux /proc/self/stat parser handles spaces and nested parens in comm.
        let stat = "1234 (game (v2) main) R 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 987654321 0 0";
        assert_eq!(parse_linux_proc_stat_starttime(stat), Some(987_654_321));
        assert_eq!(parse_linux_proc_stat_starttime("1234 (bad) R 1 2"), None);

        // Parser rejects legacy `pid` header, PID reuse, trailing junk, NaN, zero GUID/model,
        // while preserving valid receipts even with high attempt counts.
        let proc_id = ProcessInstance { pid: 7777, created: 0xABCD_EF01_2345_6789 };
        let good_hide = HideSpec::new(0x1111, [1.0, 2.0, 3.0], 2.0).unwrap();
        let legacy_header = format!("pid {}\nunload 2222 1\n", proc_id.pid);
        assert!(parse_cleanup_ledger(&legacy_header, proc_id).is_empty());

        let ledger_text = format!(
            "proc {} {:x}\n\
             del 0 0 1111 0 0 0\n\
             del 1 2 0 0 0 0\n\
             del 1 2 1111 99 0 0\n\
             del 1 2 1111 0 0 0 extra\n\
             del 1 2 1111 0 0\n\
             unhide 1111 {:x} {:x} {:x} {:x} 0\n\
             unhide 1111 {:x} {:x} {:x} {:x} 0\n\
             unhide 1111 {:x} {:x} {:x} {:x} 99\n\
             unload 0 0\n\
             unload 2222 42\n\
             unload 3333 1 extra\n\
             late 3333 {:x} {:x} {:x} 0\n\
             garbage line\n",
            proc_id.pid,
            proc_id.created,
            f32::NAN.to_bits(), 0.0f32.to_bits(), 0.0f32.to_bits(), 2.0f32.to_bits(),
            good_hide.pos[0].to_bits(), good_hide.pos[1].to_bits(), good_hide.pos[2].to_bits(), good_hide.radius.to_bits(),
            good_hide.pos[0].to_bits(), good_hide.pos[1].to_bits(), good_hide.pos[2].to_bits(), good_hide.radius.to_bits(),
            1.0f32.to_bits(), 2.0f32.to_bits(), 3.0f32.to_bits(),
        );
        let parsed = parse_cleanup_ledger(&ledger_text, proc_id);
        assert_eq!(parsed.deletes, vec![(Guid { low: 1, high: 2 }, 0x1111, 99, 0, 0)]);
        assert_eq!(parsed.unhides, vec![(good_hide, 0)]);
        assert_eq!(parsed.unloads, vec![(0x2222, 42)]);
        assert!(parsed.late.is_empty());
        assert!(
            parse_cleanup_ledger(&ledger_text, ProcessInstance { pid: proc_id.pid, created: proc_id.created ^ 1 }).is_empty(),
            "same PID with different creation stamp must be rejected"
        );

        // Atomic replacement overwrites an existing ledger without leaving temp files behind.
        let dir = OwnedTempDir::new("sixm-map-objects-atomic");
        let file = dir.path().join(CLEANUP_LEDGER);
        let first = CleanupLedger { unloads: vec![(0xAAAA, 1)], ..CleanupLedger::default() };
        let second = CleanupLedger { unloads: vec![(0xBBBB, 9)], ..CleanupLedger::default() };
        write_cleanup_ledger(&file, proc_id, &first).unwrap();
        write_cleanup_ledger(&file, proc_id, &second).unwrap();
        let read_back = read_cleanup_ledger_bounded(&file).unwrap();
        assert_eq!(parse_cleanup_ledger(&read_back, proc_id), second);
        let dir_entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name())
            .collect();
        assert_eq!(dir_entries.len(), 1, "no temp files may remain after atomic replace: {dir_entries:?}");

        // Bounded read rejects and removes oversized and invalid-UTF-8 ledgers as Corrupt.
        let mut p_corrupt = Placer::default();
        let big = dir.path().join("oversized.txt");
        std::fs::write(&big, vec![b'a'; CLEANUP_LEDGER_MAX_BYTES + 1024]).unwrap();
        assert!(matches!(read_cleanup_ledger_bounded(&big), Err(LedgerReadError::Corrupt(_))));
        assert_eq!(
            load_ledger_bg_for_test(&m, &mut p_corrupt, &big, proc_id, now),
            LedgerLoadOutcome::Corrupt
        );
        assert!(!big.exists(), "oversized ledger must be discarded cleanly");
        assert!(p_corrupt.pending_ledger_load.is_none());

        let bad_utf8 = dir.path().join("bad_utf8.txt");
        std::fs::write(&bad_utf8, [0xFFu8, 0xFE, 0xFD]).unwrap();
        assert!(matches!(read_cleanup_ledger_bounded(&bad_utf8), Err(LedgerReadError::Corrupt(_))));
        assert_eq!(
            load_ledger_bg_for_test(&m, &mut p_corrupt, &bad_utf8, proc_id, now),
            LedgerLoadOutcome::Corrupt
        );
        assert!(!bad_utf8.exists());
        assert!(p_corrupt.pending_ledger_load.is_none());

        // Writer also enforces CLEANUP_LEDGER_MAX_BYTES without clobbering existing ledger.
        let huge = CleanupLedger {
            unloads: (1..=35_000u64).map(|k| (0x1000_0000_0000_0000 + k, 1)).collect(),
            ..CleanupLedger::default()
        };
        assert!(write_cleanup_ledger(&file, proc_id, &huge).is_err());
        assert_eq!(parse_cleanup_ledger(&read_cleanup_ledger_bounded(&file).unwrap(), proc_id), second);
    }

    #[test]
    fn unload_single_pass_cooldown_throttled_and_stuck_receipt_roundtrip() {
        use native_harness::{EntityInfo, HOST, MockHost, with_mock};
        let now = Instant::now();
        let proc_id = ProcessInstance { pid: 8888, created: 0x1122_3344_5566_7788 };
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
            host.entities.insert((g.low, g.high), EntityInfo::owned(model, [0.0; 3]));
        }
        let m = with_mock(host);

        // 1) Single-pass take_all_for_cleanup + unload_drain preserves stuck unhide even at/past CLEANUP_MAX_ATTEMPTS.
        let mut placer = Placer::default();
        let mut uh_near_cap = PendingUnhide::new(hide_spec, now);
        uh_near_cap.attempts = CLEANUP_MAX_ATTEMPTS;
        placer.pending_unhides.push(uh_near_cap);
        let taken = take_all_for_cleanup(&mut placer, now);
        assert!(placer.entries.is_empty() && placer.pending_unhides.is_empty());
        let saved_uh = unload_drain(&m, taken, None, Some(proc_id), now);
        assert_eq!(saved_uh.unhides, vec![(hide_spec, CLEANUP_MAX_ATTEMPTS + 1)]);

        // 2) Previously asked (>= AGAIN_AFTER ago) delete whose retries all fail increments fail_attempts and writes wait_ms = 0.
        let t_later = now + world::DeleteLedger::AGAIN_AFTER + Duration::from_secs(1);
        let mut pd_prior = PendingDelete::new(g_prior_fail, model, now);
        pd_prior.last_ask = Some(now);
        pd_prior.cooldown_until = Some(now + world::DeleteLedger::AGAIN_AFTER);
        pd_prior.ask_attempts = 1;
        pd_prior.next_try = t_later + Duration::from_secs(2);
        HOST.with_borrow_mut(|h| {
            h.fail_natives.insert(n::DELETE_OBJECT);
        });
        let saved_prior = unload_drain(
            &m,
            UnloadSurvivors { deletes: vec![pd_prior], ..UnloadSurvivors::default() },
            None,
            Some(proc_id),
            t_later,
        );
        assert_eq!(saved_prior.deletes, vec![(g_prior_fail, model, 1, 1, 0)]);

        // 3) Throttled delete preserves full AGAIN_AFTER across reload; ask past DELETE_MAX_ATTEMPTS also persists.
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
        pd_final.ask_attempts = DELETE_MAX_ATTEMPTS;

        let saved_cd = unload_drain(
            &m,
            UnloadSurvivors { deletes: vec![pd_throttled, pd_final], ..UnloadSurvivors::default() },
            None,
            Some(proc_id),
            t_later,
        );
        let full_wait_ms = world::DeleteLedger::AGAIN_AFTER.as_millis() as u64;
        assert_eq!(
            saved_cd.deletes,
            vec![
                (g_throttled, model, 0, 0, full_wait_ms),
                (g_final_ask, model, DELETE_MAX_ATTEMPTS + 1, 0, full_wait_ms),
            ]
        );
        let rendered = render_cleanup_ledger(proc_id, &saved_cd);
        let reparsed = parse_cleanup_ledger(&rendered, proc_id);
        assert_eq!(reparsed, saved_cd);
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
            "stuck delete must retire cleanly once engine finishes teardown after reload"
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
            UnloadSurvivors { deletes: partial_placer.pending_deletes, ..UnloadSurvivors::default() },
            None,
            Some(proc_id),
            t_after_partial,
        );
        assert!(saved_partial.deletes.is_empty(), "expired partial cooldown must retry and retire during unload");
        assert!(!HOST.with_borrow(|h| h.entities[&(g_partial.low, g_partial.high)].exists));
    }

    fn poll_unload_until_ready(p: &mut Placer, at: Instant) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !poll_unload_placer(p, at) {
            assert!(Instant::now() < deadline, "deferred unload worker timed out");
            std::thread::yield_now();
        }
    }

    fn wait_unload_worker_idle(p: &mut Placer, at: Instant) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while p.active_ledger_job.is_some() {
            assert!(!poll_unload_placer(p, at));
            assert!(Instant::now() < deadline, "unload worker stayed busy");
            std::thread::yield_now();
        }
    }

    #[test]
    fn unload_defers_and_preserves_receipts_until_confirmed_cleanup_or_handoff() {
        use native_harness::{EntityInfo, HOST, MockHost, with_mock};
        let now = Instant::now();
        let proc_id = ProcessInstance { pid: 9991, created: 0x01db_abcd_0000_0001 };
        let model = 0xCAFE_4001;
        let hide_spec = HideSpec::new(0xCAFE_4002, [5.0, 6.0, 7.0], 2.0).unwrap();

        // 1) No data_dir (path = None): receipts stay alive and unload is deferred until cleanup settles.
        let g_no_dir = Guid { low: 0x32_0001, high: 95 };
        let mut host = MockHost::default();
        host.delete_immediately = false;
        host.fail_natives.insert(n::REMOVE_MODEL_HIDE);
        host.entities.insert((g_no_dir.low, g_no_dir.high), EntityInfo::owned(model, [0.0; 3]));
        let m = with_mock(host);

        let mut p = Placer::default();
        p.pending_deletes.push(PendingDelete::new(g_no_dir, model, now));
        p.pending_unhides.push(PendingUnhide::new(hide_spec, now));
        assert!(!unload_placer(&m, &mut p, None, Some(proc_id), now));
        assert_eq!((p.pending_deletes.len(), p.pending_unhides.len(), p.pending_unhides[0].attempts), (1, 1, 1));
        assert!(p.unload_handoff.is_some());
        assert!(!poll_unload_placer(&mut p, now));
        assert_eq!(p.pending_unhides[0].attempts, 1);

        HOST.with_borrow_mut(|h| {
            h.entities.get_mut(&(g_no_dir.low, g_no_dir.high)).unwrap().exists = false;
            h.fail_natives.clear();
        });
        assert!(poll_unload_placer(&mut p, now + CLEANUP_RETRY_AFTER));
        assert!(p.pending_deletes.is_empty() && p.pending_unhides.is_empty() && p.unload_handoff.is_none());

        HOST.with_borrow_mut(|h| h.fail_natives.insert(n::REMOVE_MODEL_HIDE));
        let tmp = OwnedTempDir::new("sixm-map-objects-unload-defer");
        let unverified_path = tmp.path().join("noproc.txt");
        let mut p_noproc = Placer::default();
        p_noproc.pending_unhides.push(PendingUnhide::new(hide_spec, now));
        assert!(!unload_placer(&m, &mut p_noproc, Some(unverified_path.clone()), None, now));
        assert!(!unverified_path.exists() && p_noproc.pending_unhides.len() == 1);
        HOST.with_borrow_mut(|h| h.fail_natives.clear());
        assert!(poll_unload_placer(&mut p_noproc, now + CLEANUP_RETRY_AFTER) && p_noproc.unload_handoff.is_none());

        // 2) Failed background write retains receipts, retries natives & writes, and commits only on ACK.
        let g_stuck = Guid { low: 0x32_0002, high: 95 };
        let blocked_path = tmp.path().join("blocked");
        std::fs::create_dir(&blocked_path).unwrap();
        HOST.with_borrow_mut(|h| {
            h.delete_immediately = false;
            h.fail_natives.extend([n::DELETE_OBJECT, n::REMOVE_MODEL_HIDE, n::SET_MODEL_AS_NO_LONGER_NEEDED]);
            h.entities.insert((g_stuck.low, g_stuck.high), EntityInfo::owned(model, [0.0; 3]));
            h.logs.clear();
        });
        let mut p_stuck = Placer::default();
        p_stuck.pending_deletes.push(PendingDelete::new(g_stuck, model, now));
        p_stuck.pending_unhides.push(PendingUnhide::new(hide_spec, now));
        p_stuck.pending_unloads.push(PendingUnload::new(0xCAFE_4003, now));
        assert!(!unload_placer(&m, &mut p_stuck, Some(blocked_path.clone()), Some(proc_id), now));
        assert!(!unload_placer(&m, &mut p_stuck, Some(blocked_path.clone()), Some(proc_id), now));
        wait_unload_worker_idle(&mut p_stuck, now);
        let fail_logs = || HOST.with_borrow(|h| h.logs.iter().filter(|l| l.contains("failed to persist reload cleanup ledger")).count());
        assert_eq!((fail_logs(), p_stuck.pending_unhides[0].attempts), (1, 1));

        let mut t = now;
        for _ in 0..(DELETE_FAIL_MAX_ATTEMPTS as usize + 5) {
            t += DELETE_FAIL_RETRY_MAX + Duration::from_secs(1);
            assert!(!poll_unload_placer(&mut p_stuck, t));
            wait_unload_worker_idle(&mut p_stuck, t);
        }
        assert_eq!((p_stuck.pending_deletes.len(), p_stuck.pending_unhides.len(), p_stuck.pending_unloads.len()), (1, 1, 1));
        assert!(p_stuck.unload_handoff.is_some());
        assert_eq!(HOST.with_borrow(|h| h.logs.iter().filter(|l| l.contains("still unconfirmed")).count()), 3);

        std::fs::remove_dir(&blocked_path).unwrap();
        t += DELETE_FAIL_RETRY_MAX + Duration::from_secs(1);
        poll_unload_until_ready(&mut p_stuck, t);
        assert!(p_stuck.pending_deletes.is_empty() && p_stuck.pending_unhides.is_empty() && p_stuck.pending_unloads.is_empty());
        assert!(p_stuck.unload_handoff.is_none() && p_stuck.ledger_handed_off);

        assert!(unload_placer(&m, &mut p_stuck, Some(blocked_path.clone()), Some(proc_id), t) && blocked_path.exists());
        let mut p_empty = Placer::default();
        assert!(unload_placer(&m, &mut p_empty, Some(blocked_path.clone()), None, t) && blocked_path.exists());

        let parsed = parse_cleanup_ledger(&read_cleanup_ledger_bounded(&blocked_path).unwrap(), proc_id);
        assert_eq!((parsed.deletes.len(), parsed.unhides.len(), parsed.unloads.len()), (1, 1, 1));

        let mut reloaded = Placer::default();
        apply_leftovers(&mut reloaded, parsed, t);
        assert_eq!((reloaded.pending_deletes.len(), reloaded.pending_unhides.len(), reloaded.pending_unloads.len()), (1, 1, 1));
        assert!(!poll_unload_placer(&mut reloaded, t));
        HOST.with_borrow_mut(|h| {
            h.delete_immediately = true;
            h.fail_natives.clear();
        });
        flush_pending(&m, &mut reloaded, t);
        assert!(reloaded.pending_deletes.is_empty() && reloaded.pending_unhides.is_empty() && reloaded.pending_unloads.is_empty());
        assert!(poll_unload_placer(&mut reloaded, t));

        // 3) In-flight background Write retains receipts until ACK, pauses native mutation while writing,
        // rejects stale Written revisions if new entries arrive mid-write, and Unlink runs in worker too.
        HOST.with_borrow_mut(|h| h.fail_natives.insert(n::SET_MODEL_AS_NO_LONGER_NEEDED));
        let w_path = tmp.path().join("async_write.txt");
        let gate_w = std::sync::Arc::new(std::sync::Barrier::new(2));
        let (tx_w, rx_w) = std::sync::mpsc::sync_channel::<BgLedgerReply>(1);
        let mut p_w = Placer::default();
        p_w.pending_unloads.push(PendingUnload::new(0xCAFE_6001, t));
        let rev_old = 7u64;
        p_w.survivors_rev = rev_old;
        let gen_w = next_ledger_gen(&mut p_w);
        let mut handoff_w = UnloadHandoff::new(m.clone(), Some(w_path.clone()), Some(proc_id), None, t);
        handoff_w.write_gen = Some(gen_w);
        p_w.unload_handoff = Some(handoff_w);
        let (gate_w_bg, w_path_bg) = (std::sync::Arc::clone(&gate_w), w_path.clone());
        p_w.active_ledger_job = Some(LedgerJob {
            generation: gen_w,
            kind: LedgerJobKind::Write,
            path: w_path.clone(),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            rx: rx_w,
            thread: Some(std::thread::spawn(move || {
                gate_w_bg.wait();
                let _ = tx_w.send(BgLedgerReply {
                    generation: gen_w,
                    kind: LedgerJobKind::Write,
                    path: w_path_bg,
                    outcome: BgLedgerOutcome::Written { revision: rev_old },
                });
            })),
        });
        HOST.with_borrow_mut(|h| h.calls.clear());
        assert!(!poll_unload_placer(&mut p_w, t + DELETE_FAIL_RETRY_MAX));
        assert_eq!(p_w.pending_unloads.len(), 1, "receipts must stay retained while Write is in flight");
        assert!(HOST.with_borrow(|h| h.calls.is_empty()), "natives pause while Write is in flight");

        // Adding a new entry mid-write bumps survivors_rev so the stale Written ACK triggers a fresh Write.
        let mut e_mid = Entry::new("res".into(), Origin::ServerProp { id: 9 }, Spec::new(0xCAFE_6002, [0.0; 3], [0.0; 3], false, true, 150.0).unwrap());
        e_mid.state = State::Loading(t);
        p_w.entries.push(e_mid);
        assert!(!unload_placer(&m, &mut p_w, Some(w_path.clone()), Some(proc_id), t));
        assert_eq!(p_w.pending_unloads.len(), 2);
        gate_w.wait();
        poll_unload_until_ready(&mut p_w, t + DELETE_FAIL_RETRY_MAX);
        assert!(p_w.ledger_handed_off && p_w.pending_unloads.is_empty());
        let saved_w = parse_cleanup_ledger(&read_cleanup_ledger_bounded(&w_path).unwrap(), proc_id);
        assert!(saved_w.unloads.iter().any(|&(id, _)| id == 0xCAFE_6001));
        assert!(saved_w.unloads.iter().any(|&(id, _)| id == 0xCAFE_6002));

        // Empty settle unlinks stale ledger in worker, then caches known_absent_path to skip redundant I/O.
        HOST.with_borrow_mut(|h| h.fail_natives.clear());
        let mut p_u = Placer::default();
        assert!(!unload_placer(&m, &mut p_u, Some(w_path.clone()), Some(proc_id), t));
        assert_eq!(p_u.active_ledger_job.as_ref().map(|j| j.kind), Some(LedgerJobKind::Unlink));
        poll_unload_until_ready(&mut p_u, t);
        assert!(!w_path.exists() && p_u.known_absent_path.as_deref() == Some(w_path.as_path()));
        assert!(unload_placer(&m, &mut p_u, Some(w_path), Some(proc_id), t) && p_u.active_ledger_job.is_none());
    }

    #[test]
    fn recoverable_ledger_read_io_error_preserves_and_retries_across_ticks_and_unload() {
        use native_harness::{EntityInfo, HOST, MockHost, with_mock};
        let now = Instant::now();
        let proc_id = ProcessInstance { pid: 9992, created: 0x01db_cafe_0000_0002 };
        let model = 0xCAFE_5001;
        let hide_prev = HideSpec::new(0xCAFE_5002, [8.0, 9.0, 10.0], 2.5).unwrap();
        let g_prev = Guid { low: 0x33_0001, high: 96 };

        let mut host = MockHost::default();
        host.delete_immediately = true;
        host.entities.insert((g_prev.low, g_prev.high), EntityInfo::owned(model, [1.0; 3]));
        let m = with_mock(host);

        let dir = OwnedTempDir::new("sixm-map-objects-io-retry");
        let ledger_path = dir.path().join(CLEANUP_LEDGER);

        // 1) Cross-platform Io error (directory at ledger path) preserves file, retries off-frame, and rejects stale gens.
        std::fs::create_dir(&ledger_path).unwrap();
        assert!(matches!(read_cleanup_ledger_bounded(&ledger_path), Err(LedgerReadError::Io(_))));
        let mut p = Placer::default();
        assert_eq!(load_ledger_bg_for_test(&m, &mut p, &ledger_path, proc_id, now), LedgerLoadOutcome::RetryLater);
        assert!(ledger_path.exists() && p.pending_ledger_load.is_some() && !poll_unload_placer(&mut p, now));
        assert_eq!(HOST.with_borrow(|h| h.logs.iter().filter(|l| l.contains("preserving file and retrying")).count()), 1);

        let active_gen = p.pending_ledger_load.as_ref().unwrap().generation;
        assert_eq!(
            apply_bg_ledger_reply(&m, &mut p, BgLedgerReply {
                generation: active_gen + 99,
                kind: LedgerJobKind::Read,
                path: ledger_path.clone(),
                outcome: BgLedgerOutcome::Loaded { ledger: CleanupLedger { unloads: vec![(0xBAD0, 1)], ..CleanupLedger::default() }, unlinked: true },
            }, now),
            LedgerLoadOutcome::Stale
        );
        assert!(p.pending_unloads.is_empty() && p.pending_ledger_load.is_some());

        flush_pending(&m, &mut p, now + Duration::from_millis(100));
        assert_eq!(p.pending_ledger_load.as_ref().unwrap().attempts, 1);
        assert!(p.active_ledger_job.is_none());
        let _ = take_all_for_cleanup(&mut p, now);
        assert_eq!(p.pending_ledger_load.as_ref().unwrap().generation, active_gen);

        std::fs::remove_dir(&ledger_path).unwrap();
        write_cleanup_ledger(&ledger_path, proc_id, &CleanupLedger {
            deletes: vec![(g_prev, model, 0, 1, 0)],
            unhides: vec![(hide_prev, 1)],
            unloads: vec![(0xCAFE_5003, 1)],
            late: Vec::new(),
        }).unwrap();
        assert_eq!(run_bg_ledger_step_for_test(&m, &mut p, now + CLEANUP_RETRY_AFTER), LedgerLoadOutcome::Done(3));
        flush_pending(&m, &mut p, now + CLEANUP_RETRY_AFTER);
        assert!(p.pending_ledger_load.is_none() && !ledger_path.exists());
        assert!(p.pending_deletes.is_empty() && p.pending_unhides.is_empty() && p.pending_unloads.is_empty());
        assert!(!HOST.with_borrow(|h| h.entities[&(g_prev.low, g_prev.high)].exists));

        // 1b) In-flight & retired background workers never block the frame, prevent a 2nd concurrent worker,
        // and defer unload without racing disk until joined (merging any Loaded receipts).
        let (gate, cancel_bg) = (std::sync::Arc::new(std::sync::Barrier::new(2)), std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let (tx_bg, rx_bg) = std::sync::mpsc::sync_channel::<BgLedgerReply>(1);
        let mut p_bg = Placer::default();
        let in_flight_path = dir.path().join("in_flight.txt");
        let g_bg = schedule_ledger_load(&mut p_bg, in_flight_path.clone(), proc_id, now);
        let (gate_bg, bg_path_copy) = (std::sync::Arc::clone(&gate), in_flight_path.clone());
        let t_bg = std::thread::spawn(move || {
            gate_bg.wait();
            let _ = tx_bg.send(BgLedgerReply {
                generation: g_bg,
                kind: LedgerJobKind::Read,
                path: bg_path_copy,
                outcome: BgLedgerOutcome::Loaded { ledger: CleanupLedger { unloads: vec![(0xCAFE_5055, 1)], ..CleanupLedger::default() }, unlinked: true },
            });
        });
        p_bg.active_ledger_job = Some(LedgerJob {
            generation: g_bg, kind: LedgerJobKind::Read, path: in_flight_path.clone(),
            cancel: std::sync::Arc::clone(&cancel_bg), rx: rx_bg, thread: Some(t_bg),
        });
        assert_eq!(step_ledger_load(&m, &mut p_bg, now), None);
        assert!(p_bg.active_ledger_job.is_some());
        HOST.with_borrow_mut(|h| h.fail_natives.insert(n::SET_MODEL_AS_NO_LONGER_NEEDED));
        assert!(!unload_placer(&m, &mut p_bg, Some(in_flight_path.clone()), Some(proc_id), now));
        assert!(!cancel_bg.load(std::sync::atomic::Ordering::Acquire) && !poll_unload_placer(&mut p_bg, now));
        gate.wait();
        poll_unload_until_ready(&mut p_bg, now);
        assert!(parse_cleanup_ledger(&read_cleanup_ledger_bounded(&in_flight_path).unwrap(), proc_id).unloads.iter().any(|&(id, _)| id == 0xCAFE_5055));

        // Superseded retired job blocks spawning a 2nd worker AND defers unload until joined.
        let gate2 = std::sync::Arc::new(std::sync::Barrier::new(2));
        let (tx2, rx2) = std::sync::mpsc::sync_channel::<BgLedgerReply>(1);
        let mut p_ret = Placer::default();
        let ret_path = dir.path().join("retired.txt");
        let g1 = schedule_ledger_load(&mut p_ret, ret_path.clone(), proc_id, now);
        let (gate2_bg, ret_path_copy) = (std::sync::Arc::clone(&gate2), ret_path.clone());
        p_ret.active_ledger_job = Some(LedgerJob {
            generation: g1,
            kind: LedgerJobKind::Read,
            path: ret_path.clone(),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            rx: rx2,
            thread: Some(std::thread::spawn(move || {
                gate2_bg.wait();
                let _ = tx2.send(BgLedgerReply { generation: g1, kind: LedgerJobKind::Read, path: ret_path_copy, outcome: BgLedgerOutcome::NotFound });
            })),
        });
        let g2 = schedule_ledger_load(&mut p_ret, ret_path.clone(), proc_id, now);
        assert_ne!(g1, g2);
        assert_eq!(step_ledger_load(&m, &mut p_ret, now), None);
        assert!(p_ret.active_ledger_job.is_none() && p_ret.retired_ledger_jobs.len() == 1);
        assert!(!unload_placer(&m, &mut p_ret, Some(ret_path), Some(proc_id), now));
        gate2.wait();
        poll_unload_until_ready(&mut p_ret, now);
        assert!(p_ret.retired_ledger_jobs.is_empty());
        HOST.with_borrow_mut(|h| h.fail_natives.clear());

        // 2) Cross-platform unload while prior ledger is unreadable: empty, merge+re-unload, local-settle, settle-all.
        let path_empty = dir.path().join("unload_empty_io.txt");
        std::fs::create_dir(&path_empty).unwrap();
        let mut p_empty = Placer::default();
        assert_eq!(load_ledger_bg_for_test(&m, &mut p_empty, &path_empty, proc_id, now), LedgerLoadOutcome::RetryLater);
        assert!(unload_placer(&m, &mut p_empty, Some(path_empty.clone()), Some(proc_id), now));
        assert!(p_empty.ledger_handed_off && path_empty.exists());
        assert!(unload_placer(&m, &mut p_empty, Some(path_empty.clone()), Some(proc_id), now) && path_empty.exists());

        HOST.with_borrow_mut(|h| h.fail_natives.insert(n::SET_MODEL_AS_NO_LONGER_NEEDED));
        let path_merge = dir.path().join("unload_merge_io.txt");
        std::fs::create_dir(&path_merge).unwrap();
        let mut p_merge = Placer::default();
        assert_eq!(load_ledger_bg_for_test(&m, &mut p_merge, &path_merge, proc_id, now), LedgerLoadOutcome::RetryLater);
        p_merge.pending_unloads.push(PendingUnload::new(0xCAFE_5099, now));
        assert!(!unload_placer(&m, &mut p_merge, Some(path_merge.clone()), Some(proc_id), now));
        assert!(p_merge.unload_handoff.as_ref().unwrap().pending_load.is_some() && p_merge.pending_unloads.len() == 1);

        let mut e_merge = Entry::new("res".to_owned(), Origin::ServerProp { id: 1 }, Spec::new(0xCAFE_5098, [0.0; 3], [0.0; 3], false, true, 150.0).unwrap());
        e_merge.state = State::Loading(now);
        p_merge.entries.push(e_merge);
        assert!(!unload_placer(&m, &mut p_merge, Some(path_merge.clone()), Some(proc_id), now));
        assert!(p_merge.unload_handoff.as_ref().unwrap().pending_load.is_some());
        wait_unload_worker_idle(&mut p_merge, now);

        std::fs::remove_dir(&path_merge).unwrap();
        write_cleanup_ledger(&path_merge, proc_id, &CleanupLedger { unloads: vec![(0xCAFE_5088, 2)], ..CleanupLedger::default() }).unwrap();
        let retry_at = p_merge.unload_handoff.as_ref().unwrap().pending_load.as_ref().unwrap().next_try;
        poll_unload_until_ready(&mut p_merge, retry_at);
        assert!(p_merge.ledger_handed_off);
        let merged = parse_cleanup_ledger(&read_cleanup_ledger_bounded(&path_merge).unwrap(), proc_id);
        for id in [0xCAFE_5088, 0xCAFE_5099, 0xCAFE_5098] {
            assert!(merged.unloads.iter().any(|&(m_id, _)| m_id == id), "missing {id:x} in {merged:?}");
        }

        let path_still_locked = dir.path().join("unload_settle_local_io.txt");
        std::fs::create_dir(&path_still_locked).unwrap();
        let mut p_settle_local = Placer::default();
        assert_eq!(load_ledger_bg_for_test(&m, &mut p_settle_local, &path_still_locked, proc_id, now), LedgerLoadOutcome::RetryLater);
        p_settle_local.pending_unloads.push(PendingUnload::new(0xCAFE_5097, now));
        assert!(!unload_placer(&m, &mut p_settle_local, Some(path_still_locked.clone()), Some(proc_id), now));
        wait_unload_worker_idle(&mut p_settle_local, now);
        HOST.with_borrow_mut(|h| h.fail_natives.clear());
        let local_retry = p_settle_local.pending_unloads[0].next_try;
        assert!(poll_unload_placer(&mut p_settle_local, local_retry) && p_settle_local.ledger_handed_off && path_still_locked.exists());

        for pass_proc_id in [Some(proc_id), None] {
            HOST.with_borrow_mut(|h| h.fail_natives.insert(n::SET_MODEL_AS_NO_LONGER_NEEDED));
            let path_all = dir.path().join(if pass_proc_id.is_some() { "all_some.txt" } else { "all_none.txt" });
            std::fs::create_dir(&path_all).unwrap();
            let mut p_all = Placer::default();
            assert_eq!(load_ledger_bg_for_test(&m, &mut p_all, &path_all, proc_id, now), LedgerLoadOutcome::RetryLater);
            p_all.pending_unloads.push(PendingUnload::new(0xCAFE_5096, now));
            assert!(!unload_placer(&m, &mut p_all, Some(path_all.clone()), pass_proc_id, now));
            wait_unload_worker_idle(&mut p_all, now);
            std::fs::remove_dir(&path_all).unwrap();
            write_cleanup_ledger(&path_all, proc_id, &CleanupLedger { unloads: vec![(0xCAFE_5095, 1)], ..CleanupLedger::default() }).unwrap();
            let retry_at = p_all.unload_handoff.as_ref().unwrap().pending_load.as_ref().unwrap().next_try;
            assert!(!poll_unload_placer(&mut p_all, retry_at));
            let deadline = Instant::now() + Duration::from_secs(3);
            while p_all.active_ledger_job.as_ref().and_then(|j| j.thread.as_ref()).is_some_and(|t| !t.is_finished()) {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            HOST.with_borrow_mut(|h| h.fail_natives.clear());
            poll_unload_until_ready(&mut p_all, retry_at + DELETE_FAIL_RETRY_MAX);
            assert!(!path_all.exists());
        }
        HOST.with_borrow_mut(|h| h.fail_natives.insert(n::SET_MODEL_AS_NO_LONGER_NEEDED));

        // 3) Windows exclusive sharing lock (ERROR_SHARING_VIOLATION on a readable ledger):
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let locked_path = dir.path().join("locked_real.txt");
            write_cleanup_ledger(&locked_path, proc_id, &CleanupLedger { unloads: vec![(0xCAFE_5077, 1)], ..CleanupLedger::default() }).unwrap();
            let lock = std::fs::OpenOptions::new().read(true).write(true).share_mode(0).open(&locked_path).unwrap();
            let mut p_win = Placer::default();
            assert_eq!(load_ledger_bg_for_test(&m, &mut p_win, &locked_path, proc_id, now), LedgerLoadOutcome::RetryLater);
            assert!(locked_path.exists());
            p_win.pending_unloads.push(PendingUnload::new(0xCAFE_5066, now));
            assert!(!unload_placer(&m, &mut p_win, Some(locked_path.clone()), Some(proc_id), now));
            wait_unload_worker_idle(&mut p_win, now);
            let win_retry = p_win.unload_handoff.as_ref().unwrap().pending_load.as_ref().unwrap().next_try;
            drop(lock);
            poll_unload_until_ready(&mut p_win, win_retry);
            let merged_win = parse_cleanup_ledger(&read_cleanup_ledger_bounded(&locked_path).unwrap(), proc_id);
            assert!(merged_win.unloads.iter().any(|&(id, _)| id == 0xCAFE_5077) && merged_win.unloads.iter().any(|&(id, _)| id == 0xCAFE_5066));

            HOST.with_borrow_mut(|h| h.fail_natives.clear());
            let lock2 = std::fs::OpenOptions::new().read(true).write(true).share_mode(0).open(&locked_path).unwrap();
            let mut p_tick = Placer::default();
            assert_eq!(load_ledger_bg_for_test(&m, &mut p_tick, &locked_path, proc_id, now), LedgerLoadOutcome::RetryLater);
            drop(lock2);
            assert_eq!(run_bg_ledger_step_for_test(&m, &mut p_tick, now + CLEANUP_RETRY_AFTER), LedgerLoadOutcome::Done(2));
            flush_pending(&m, &mut p_tick, now + CLEANUP_RETRY_AFTER);
            assert!(p_tick.pending_ledger_load.is_none() && !locked_path.exists() && p_tick.pending_unloads.is_empty());
        }
    }
}
