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
/// How long a recently deleted object's guid stays barred from re-adoption.
const DELETE_FOR: Duration = Duration::from_secs(10);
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
    /// In the game, together with the last `frozen`/`solid` flags written to it.
    Shown {
        guid: Guid,
        frozen: bool,
        solid: bool,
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
    /// A script updated `spec` (same model) while `Shown`: re-apply transform.
    transform_dirty: bool,
    /// Whether `ask()` installed collision boxes before `CREATE_OBJECT` (true when spawned `solid`).
    solid_ready: bool,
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

#[derive(Default)]
struct Placer {
    entries: Vec<Entry>,
    hides: Vec<Hide>,
    /// The (owner, generation) pairs whose map-file entries and hides go at the next looks.
    leaving: Vec<(String, u64)>,
    /// Requests given up on (timed out, or their entry retired): an object that turns up for one
    /// is deleted, until [`LATE_FOR`].
    late: Vec<(Spec, Instant)>,
    /// Objects removed or replaced by `prop.clear` / `prop.set` / server removals, deleted on the next ticks.
    delete_guids: Vec<Guid>,
    /// Objects already sent to `DELETE_OBJECT` whose asynchronous teardown may still be in flight.
    deleting: Vec<(Guid, Instant)>,
    /// Models released by `prop.clear` / `prop.set` / server removals / leaving sweeps, unloaded on the next ticks.
    unload_models: Vec<u64>,
    /// Active hides removed or replaced by `prop.unhide` / `prop.hide`, taken back on the next ticks.
    unhide_queue: Vec<HideSpec>,
    generations: u64,
    looked: Option<Instant>,
    /// Where the existence check goes on from.
    check_from: usize,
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
    /// At least one `Shown` entry has `transform_dirty == true`.
    pending_moves: bool,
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

fn queue_unload(unload_models: &mut Vec<u64>, model: u64) {
    if !unload_models.contains(&model) {
        unload_models.push(model);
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
        State::Shown { guid, .. } => p.delete_guids.push(guid),
        State::Asked { pos, .. } => {
            p.late.push((Spec { pos, ..spec }, now));
            queue_unload(&mut p.unload_models, spec.model);
        }
        State::Loading(_) => queue_unload(&mut p.unload_models, spec.model),
        State::Away | State::Wait(_) | State::Refused => {}
    }
}

impl Placer {
    fn update_entry_in_place(&mut self, idx: usize, spec: Spec, now: Instant) {
        let old_spec = self.entries[idx].spec;
        if old_spec == spec {
            return;
        }
        let needs_solid_recreate = !old_spec.solid
            && spec.solid
            && !self.entries[idx].solid_ready
            && matches!(self.entries[idx].state, State::Shown { .. } | State::Asked { .. });
        if old_spec.model != spec.model || needs_solid_recreate {
            let old_state = std::mem::replace(&mut self.entries[idx].state, State::Away);
            self.entries[idx].spec = spec;
            self.entries[idx].transform_dirty = false;
            self.entries[idx].solid_ready = false;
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
        let transform_changed = old_spec.pos != spec.pos
            || old_spec.rotation != spec.rotation
            || old_spec.solid != spec.solid
            || old_spec.frozen != spec.frozen;
        match self.entries[idx].state {
            State::Shown { .. } if transform_changed => {
                self.entries[idx].transform_dirty = true;
                self.pending_moves = true;
            }
            State::Wait(_) if dist(old_spec.pos, v3(spec.pos)) > FIND_WITHIN => {
                self.entries[idx].state = State::Away;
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
            transform_dirty: false,
            solid_ready: false,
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
            transform_dirty: false,
            solid_ready: false,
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
            self.unhide_queue.retain(|q| *q != spec);
            if self.hides[i].spec == spec {
                return Ok(());
            }
            if self.hides[i].made.is_some() {
                let old = self.hides[i].spec;
                self.unhide_queue.push(old);
            }
            self.hides[i].spec = spec;
            self.hides[i].made = None;
            return Ok(());
        }
        if owned >= SCRIPT_HIDES_PER_RESOURCE {
            return Err("prop.hide: at most 64 hides per resource");
        }
        if active_all >= HIDES_MAX {
            return Err("prop.hide: at most 1024 hides in all");
        }
        self.unhide_queue.retain(|q| *q != spec);
        self.hides.push(Hide {
            owner: owner.to_owned(),
            generation: 0,
            key: Some(id.own()),
            spec,
            made: None,
        });
        Ok(())
    }

    fn clear_script_hide(&mut self, owner: &str, id: IdRef<'_>) -> bool {
        let Some(i) = self
            .hides
            .iter()
            .position(|h| h.owner == owner && h.key.as_ref().is_some_and(|k| id.is(k)))
        else {
            return false;
        };
        let removed = self.hides.swap_remove(i);
        if removed.made.is_some() {
            self.unhide_queue.push(removed.spec);
        }
        true
    }

    fn clear_all_script_hides(&mut self, owner: &str) -> bool {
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
        self.unhide_queue.extend(unhide_old);
        removed
    }

    fn release_script(&mut self, owner: &str, now: Instant) {
        self.clear_all_script_props(owner, now);
        self.clear_all_script_hides(owner);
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
    with(|p| p.set_script_hide(owner, id, spec))
}

/// Clears one script-placed model hide of `owner`, or all of them when `id` is `None` (`prop.unhide`).
pub(crate) fn clear_script_hide(owner: &str, id: Option<IdRef<'_>>) -> bool {
    with(|p| match id {
        Some(id) => p.clear_script_hide(owner, id),
        None => p.clear_all_script_hides(owner),
    })
}

/// Releases all script-placed props and hides of `owner` (stop, restart, or failed start).
pub fn release_script(owner: &str) {
    with(|p| p.release_script(owner, Instant::now()));
}

/// Whether any map-file, client-script, or server-placed prop or hide is held.
pub fn has_any() -> bool {
    with(|p| !p.entries.is_empty() || !p.hides.is_empty())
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
/// leaving `.map.json` and client `prop.set` entries untouched.
pub fn clear_server_props(m: &Mod) {
    let now = Instant::now();
    let (shown, models): (Vec<Guid>, Vec<u64>) = with(|p| {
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
                State::Shown { guid, .. } => guids.push(guid),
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
            for &g in &guids {
                record_deleting(&mut p.deleting, g, now);
            }
        }
        models.sort_unstable();
        models.dedup();
        models.retain(|&model| !model_in_use(p, model, None));
        (guids, models)
    });
    for g in shown {
        world::delete_object(m, g);
    }
    for model in models {
        unload(m, model);
    }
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
            transform_dirty: false,
            solid_ready: false,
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

/// The player leaves the server: every object goes and every hide is taken
/// back, now. Requests still open are given up: their models released, and an
/// object that turns up for one later is deleted (the late and deleting lists outlive this).
pub fn clear(m: &Mod) {
    let now = Instant::now();
    let (shown, hidden, models): (Vec<Guid>, Vec<HideSpec>, Vec<u64>) = with(|p| {
        let mut g: Vec<Guid> = p.entries.iter().filter_map(|e| e.state.guid()).collect();
        g.extend(p.delete_guids.drain(..));
        let mut h: Vec<HideSpec> = p
            .hides
            .iter()
            .filter(|h| h.made.is_some())
            .map(|h| h.spec)
            .collect();
        h.extend(p.unhide_queue.drain(..));
        let open = p
            .entries
            .iter()
            .filter(|e| matches!(e.state, State::Asked { .. } | State::Loading(_)));
        let mut models: Vec<u64> = open.map(|e| e.spec.model).collect();
        models.extend(p.unload_models.drain(..));
        models.sort_unstable();
        models.dedup();
        let mut late = std::mem::take(&mut p.late);
        late.extend(p.entries.iter().filter_map(|e| {
            if let State::Asked { pos, .. } = e.state {
                Some((Spec { pos, ..e.spec }, now))
            } else {
                None
            }
        }));
        let mut deleting = std::mem::take(&mut p.deleting);
        for &guid in &g {
            record_deleting(&mut deleting, guid, now);
        }
        *p = Placer { late, deleting, ..Placer::default() };
        (g, h, models)
    });
    for g in shown {
        world::delete_object(m, g);
    }
    for h in hidden {
        unhide(m, &h);
    }
    for model in models {
        unload(m, model);
    }
}

fn record_deleting(deleting: &mut Vec<(Guid, Instant)>, g: Guid, now: Instant) {
    if !deleting.iter().any(|(d, _)| *d == g) {
        if deleting.len() >= SHOWN_MAX * 2 {
            deleting.remove(0);
        }
        deleting.push((g, now));
    }
}

fn delete_now(m: &Mod, deleting: &mut Vec<(Guid, Instant)>, g: Guid, now: Instant) {
    world::delete_object(m, g);
    record_deleting(deleting, g, now);
}

/// The game's call takes the hide's sphere as (place, radius) and a last flag
/// that is read as "apply now" when 0 (title+0x3C06B50, 0x3C35A10).
fn hide(m: &Mod, h: &HideSpec) {
    m.call(n::CREATE_MODEL_HIDE_EXCLUDING_SCRIPT_OBJECTS, &Args::new().vector(v3(h.pos)).float(h.radius).u64(h.model).int(0));
}

fn unhide(m: &Mod, h: &HideSpec) {
    m.call(n::REMOVE_MODEL_HIDE, &Args::new().vector(v3(h.pos)).float(h.radius).u64(h.model).int(0));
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
/// last is the id box's type.
fn ask(m: &Mod, s: &Spec) {
    // A grown shape's boxes first: an object keeps the box it was made with.
    let grown = crate::own_models::fit_model(m, s.model);
    // A stock model placed solid: collision from its own boxes (placed objects have none). A grown
    // one has its shape's already.
    if s.solid && !grown {
        crate::own_models::solid_stock(m, s.model);
    }
    let args = Args::new().u64(s.model).vector(v3(s.pos)).bool(false).bool(false).bool(false).bool(false).bool(false)
        .int(0).u64(0).u64(world::ID_BOX);
    m.call(n::CREATE_OBJECT, &args);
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

fn unload(m: &Mod, model: u64) {
    m.call(n::SET_MODEL_AS_NO_LONGER_NEEDED, &Args::new().u64(model));
}

/// Moves and rotates an existing object with exact native slot counts
/// (`SET_ENTITY_COORDS_NO_OFFSET`: 8 slots `v v i i i f`; `SET_ENTITY_ROTATION`: 6 slots).
fn apply_coords_rot(m: &Mod, g: Guid, s: &Spec) {
    m.call(
        n::SET_ENTITY_COORDS_NO_OFFSET,
        &Args::new()
            .guid(g)
            .vector(v3(s.pos))
            .bool(false)
            .bool(false)
            .int(0)
            .float(0.0),
    );
    world::set_rotation(m, g, v3(s.rotation));
}

fn apply_frozen(m: &Mod, g: Guid, frozen: bool) {
    m.call(n::FREEZE_ENTITY_POSITION, &Args::new().guid(g).bool(frozen));
}

/// `SET_ENTITY_COLLISION(Entity, bool, bool, bool)` (5 slots `v i i i`).
fn apply_solid(m: &Mod, g: Guid, solid: bool) {
    m.call(
        n::SET_ENTITY_COLLISION,
        &Args::new().guid(g).bool(solid).bool(false).bool(false),
    );
}

/// Puts a new object exactly where and how its entry says, and keeps the
/// game from tidying it away.
fn settle(m: &Mod, g: Guid, s: &Spec) {
    m.call(n::SET_ENTITY_AS_MISSION_ENTITY, &Args::new().guid(g).bool(true).bool(true));
    apply_coords_rot(m, g, s);
    apply_frozen(m, g, s.frozen);
    apply_solid(m, g, s.solid);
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

/// Drains script-queued removals and applies bounded in-place moves every frame
/// so dynamic gates and live editors feel immediate without stalling frames.
fn flush_pending(m: &Mod, p: &mut Placer, now: Instant) {
    if !p.delete_guids.is_empty() {
        let n = p.delete_guids.len().min(ASK_A_LOOK * 8);
        let batch: Vec<Guid> = p.delete_guids.drain(..n).collect();
        for g in batch {
            delete_now(m, &mut p.deleting, g, now);
        }
    }
    if !p.unload_models.is_empty() {
        let n = p.unload_models.len().min(UNLOAD_A_FRAME);
        let batch: Vec<u64> = p.unload_models.drain(..n).collect();
        for model in batch {
            if !model_in_use(p, model, None) {
                unload(m, model);
            }
        }
    }
    if !p.unhide_queue.is_empty() {
        let n = p.unhide_queue.len().min(HIDE_A_LOOK);
        for h in p.unhide_queue.drain(..n) {
            unhide(m, &h);
        }
    }
    if !p.pending_moves {
        return;
    }
    let Some(me) = game::player_ped(m).and_then(|ped| game::coords(m, ped)) else {
        return;
    };
    if p.live_dirty {
        rebuild_live(p);
    }
    let live_len = p.live.len();
    if live_len == 0 {
        p.pending_moves = false;
        p.move_from = 0;
        return;
    }
    let start = p.move_from % live_len;
    let mut moved = 0usize;
    let mut any_left = false;
    let mut advanced = 0usize;
    for k in 0..live_len {
        let pos = (start + k) % live_len;
        let i = p.live[pos];
        let e = &mut p.entries[i];
        if !e.transform_dirty {
            advanced = k + 1;
            continue;
        }
        let State::Shown { guid, frozen, solid } = e.state else {
            e.transform_dirty = false;
            advanced = k + 1;
            continue;
        };
        if moved >= MOVE_A_FRAME {
            any_left = true;
            break;
        }
        e.transform_dirty = false;
        moved += 1;
        advanced = k + 1;
        if !in_reach(dist(e.spec.pos, me), e.spec.distance, true) {
            delete_now(m, &mut p.deleting, guid, now);
            e.state = State::Away;
        } else if world::existence(m, guid) == Some(false) {
            e.state = State::Away;
        } else {
            apply_coords_rot(m, guid, &e.spec);
            if e.spec.frozen != frozen {
                apply_frozen(m, guid, e.spec.frozen);
            }
            if e.spec.solid != solid {
                apply_solid(m, guid, e.spec.solid);
            }
            e.state = State::Shown {
                guid,
                frozen: e.spec.frozen,
                solid: e.spec.solid,
            };
        }
    }
    p.move_from = (start + advanced) % live_len;
    p.pending_moves = any_left;
}

/// Applies queued script prop updates each frame, and looks at all entries
/// every [`LOOK_EVERY`]: makes, finds, keeps and removes.
/// When `defer_server_spawns` is true (initial resource bundles with own models
/// are still downloading), server-placed props stay in `Away` until bundles arrive.
pub fn tick(m: &Mod, now: Instant, defer_server_spawns: bool) {
    with(|p| {
        flush_pending(m, p, now);
        if p.looked.is_some_and(|at| now.duration_since(at) < LOOK_EVERY)
            || (p.entries.is_empty()
                && p.hides.is_empty()
                && p.leaving.is_empty()
                && p.late.is_empty()
                && p.deleting.is_empty())
        {
            return;
        }
        p.looked = Some(now);
        look(m, p, now, defer_server_spawns);
    });
}

fn look(m: &Mod, p: &mut Placer, now: Instant, defer_server_spawns: bool) {
    // Prune completed or expired deletes before checking sites or late spawns.
    if !p.deleting.is_empty() {
        p.deleting.retain(|(_, since)| now.duration_since(*since) < DELETE_FOR);
        let mut probed = 0usize;
        p.deleting.retain(|&(g, _)| {
            if probed >= CHECK_A_LOOK {
                return true;
            }
            probed += 1;
            world::existence(m, g) != Some(false)
        });
    }
    // Hides: the leaving ones taken back, then the rest kept near the player.
    let me = game::player_ped(m).and_then(|ped| game::coords(m, ped));
    let mut budget = HIDE_A_LOOK;
    let leaving = p.leaving.clone();
    p.hides.retain(|h| {
        if !(h.key.is_none() && leaves(&leaving, &h.owner, h.generation)) {
            return true;
        }
        if h.made.is_some() {
            if budget == 0 {
                return true;
            }
            budget -= 1;
            unhide(m, &h.spec);
        }
        false
    });
    let count = p.hides.len();
    let mut looked = 0;
    while looked < count && budget > 0 {
        let i = (p.hide_from + looked) % count;
        looked += 1;
        let h = &mut p.hides[i];
        let near = me.is_some_and(|me| dist(h.spec.pos, me) <= h.spec.radius + HIDE_RANGE);
        match hide_step(h.made, near, now) {
            HideStep::Nothing => continue,
            HideStep::Apply => hide(m, &h.spec),
            HideStep::Refresh => {
                unhide(m, &h.spec);
                hide(m, &h.spec);
            }
            HideStep::Withdraw => {
                unhide(m, &h.spec);
                h.made = None;
                budget -= 1;
                continue;
            }
        }
        h.made = Some(now);
        budget -= 1;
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
                    deleting.push(guid);
                }
                // An object may still turn up for it: it's deleted then.
                State::Asked { pos, .. } => {
                    late.push((Spec { pos, ..e.spec }, now));
                    queue_unload(&mut models, e.spec.model);
                }
                State::Loading(_) => queue_unload(&mut models, e.spec.model),
                _ => {}
            }
            false
        });
        for guid in deleting {
            delete_now(m, &mut p.deleting, guid, now);
        }
        p.grid_dirty = true;
        p.live_dirty = true;
        p.script_dirty = true;
        p.server_dirty = true;
        for model in models {
            queue_unload(&mut p.unload_models, model);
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
                .chain(p.delete_guids.iter().copied())
                .chain(p.deleting.iter().map(|(g, _)| *g))
                .collect();
            let start = p.late_from % len;
            let probes = len.min(LATE_A_LOOK);
            let mut remove = Vec::new();
            for k in 0..probes {
                let idx = (start + k) % len;
                let (spec, _) = p.late[idx];
                if let Some(g) = made(m, &spec, &taken) {
                    delete_now(m, &mut p.deleting, g, now);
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
            delete_now(m, &mut p.deleting, guid, now);
            e.state = State::Away;
            e.transform_dirty = false;
        } else if checked < CHECK_A_LOOK {
            checked += 1;
            if world::existence(m, guid) == Some(false) {
                e.state = State::Away;
                e.transform_dirty = false;
            }
        }
    }
    p.check_from = (p.check_from + CHECK_A_LOOK) % len.max(1);
    let faded_in = world::screen_faded_in(m);
    // Asked or loading: found, loaded, or given up for a while. Asks this look, all told: at
    // most ASK_A_LOOK.
    let mut busy = 0;
    let mut asks = 0;
    for &i in &look {
        let spec = p.entries[i].spec;
        match p.entries[i].state {
            State::Asked { at, pos } => {
                let asked_spec = Spec { pos, ..spec };
                let taken: Vec<Guid> = look
                    .iter()
                    .filter_map(|&j| p.entries[j].state.guid())
                    .chain(p.delete_guids.iter().copied())
                    .chain(p.deleting.iter().map(|(g, _)| *g))
                    .collect();
                if let Some(g) = made(m, &asked_spec, &taken) {
                    if !in_reach(dist(spec.pos, me), spec.distance, true) {
                        delete_now(m, &mut p.deleting, g, now);
                        p.entries[i].state = State::Away;
                        p.entries[i].transform_dirty = false;
                    } else {
                        settle(m, g, &spec);
                        p.entries[i].state = State::Shown {
                            guid: g,
                            frozen: spec.frozen,
                            solid: spec.solid,
                        };
                        p.entries[i].transform_dirty = false;
                    }
                    if !model_in_use_in(&p.entries, &look, spec.model, Some(i)) {
                        unload(m, spec.model);
                    }
                } else if now.duration_since(at) > MAKE_FOR {
                    m.log(&format!("map objects: [{}] {:016x} at {:?} not found {} s after asking", p.entries[i].owner, spec.model, pos, MAKE_FOR.as_secs()));
                    p.late.push((asked_spec, now));
                    p.entries[i].state = State::Wait(now + RETRY_AFTER);
                    if !model_in_use_in(&p.entries, &look, spec.model, Some(i)) {
                        unload(m, spec.model);
                    }
                } else {
                    busy += 1;
                }
            }
            State::Loading(since) => {
                if !in_reach(dist(spec.pos, me), spec.distance, false) {
                    // Gone out of reach while it loaded.
                    p.entries[i].state = State::Away;
                    if !model_in_use_in(&p.entries, &look, spec.model, Some(i)) {
                        unload(m, spec.model);
                    }
                } else if !faded_in || asks >= ASK_A_LOOK || crowded(p, &look, i) {
                    // Its turn comes at a later look.
                    busy += 1;
                } else if world::load_model(m, spec.model) {
                    let shown: Vec<Guid> =
                        look.iter().filter_map(|&j| p.entries[j].state.guid()).collect();
                    let doomed: Vec<Guid> = p
                        .delete_guids
                        .iter()
                        .copied()
                        .chain(p.deleting.iter().map(|(g, _)| *g))
                        .collect();
                    match site_status(m, &spec, &shown, &doomed) {
                        Site::Empty => {
                            ask(m, &spec);
                            asks += 1;
                            p.entries[i].solid_ready = spec.solid;
                            p.entries[i].state = State::Asked { at: now, pos: spec.pos };
                            busy += 1;
                        }
                        Site::Deleting if now.duration_since(since) <= LOAD_FOR => {
                            busy += 1;
                        }
                        Site::Deleting | Site::Occupied => {
                            p.entries[i].state = State::Wait(now + RETRY_AFTER);
                            if !model_in_use_in(&p.entries, &look, spec.model, Some(i)) {
                                unload(m, spec.model);
                            }
                        }
                    }
                } else if now.duration_since(since) > LOAD_FOR {
                    m.log(&format!("map objects: [{}] {:016x} not loaded in {} s", p.entries[i].owner, spec.model, LOAD_FOR.as_secs()));
                    p.entries[i].state = State::Wait(now + RETRY_AFTER);
                    if !model_in_use_in(&p.entries, &look, spec.model, Some(i)) {
                        unload(m, spec.model);
                    }
                } else {
                    busy += 1;
                }
            }
            State::Wait(until) if now >= until => p.entries[i].state = State::Away,
            _ => {}
        }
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
            .filter(|(_, e)| e.state == State::Away && !(defer_server_spawns && e.is_server_prop()))
            .map(|(i, e)| (i, dist(e.spec.pos, me)))
            .filter(|&(i, d)| in_reach(d, p.entries[i].spec.distance, false))
            .collect();
        let room = SHOWN_MAX.saturating_sub(shown_now + busy + p.delete_guids.len() + p.late.len());
        let doomed: Vec<Guid> = p
            .delete_guids
            .iter()
            .copied()
            .chain(p.deleting.iter().map(|(g, _)| *g))
            .collect();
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
                ask(m, &spec);
                p.entries[i].solid_ready = spec.solid;
                p.entries[i].state = State::Asked { at: now, pos: spec.pos };
            }
        }
    }
    // In play from now on: only entries this look went through can have come into play.
    p.live = look.into_iter().filter(|&i| in_play(p.entries[i].state)).collect();
}

/// What `mod sixm maps` shows: entries and objects in the game, by resource.
pub fn status() -> String {
    with(|p| {
        // entries, shown, loading, asked, waiting, refused
        let mut by: std::collections::BTreeMap<&str, [usize; 7]> = Default::default();
        for h in &p.hides {
            by.entry(h.owner.as_str()).or_default()[6] += usize::from(h.made.is_some());
        }
        for e in &p.entries {
            let c = by.entry(e.owner.as_str()).or_default();
            c[0] += 1;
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
                format!("map objects: [{o}] {} entries, {} in the game, {} loading, {} asked for, {} waiting, {} refused; {} hides in the game", c[0], c[1], c[2], c[3], c[4], c[5], c[6])
            })
            .collect::<Vec<_>>()
            .join("\n")
    })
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
        let entry = |owner: &str, generation| Entry { owner: owner.into(), origin: Origin::MapFile { generation }, spec, state: State::Away, transform_dirty: false, solid_ready: false };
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
        let entry = |x: f32, model: u64, state: State| Entry { owner: "r".into(), origin: Origin::MapFile { generation: 1 }, spec: spec(x, model), state, transform_dirty: false, solid_ready: false };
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
            p.entries.push(Entry { owner: "a".into(), origin: Origin::MapFile { generation: 1 }, spec: at(k as f32 * 50.0, 0.0), state: State::Away, transform_dirty: false, solid_ready: false });
        }
        // One shown far behind the player: still looked at, to be taken away.
        p.entries[2000].state = State::Shown { guid: Guid::default(), frozen: true, solid: true };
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
        p.entries[0].state = State::Shown { guid, frozen: true, solid: true };
        p.entries[0].solid_ready = true;

        // Identical values are a pure no-op: no transform_dirty, no dirty grid rebuild.
        p.set_script_prop("hq", IdRef::Text("gate"), s1, now).unwrap();
        assert!(!p.entries[0].transform_dirty);
        assert!(!p.pending_moves);
        assert!(!p.grid_dirty);
        assert!(!p.live_dirty);

        // Moving/rotating/toggling solid with the same model updates in place without retiring guid.
        let s2 = Spec::new(0x1111, [14.0, 20.0, 30.0], [0.0, 0.0, 90.0], false, true, 150.0).unwrap();
        p.set_script_prop("hq", IdRef::Text("gate"), s2, now).unwrap();
        assert_eq!(p.entries[0].state, State::Shown { guid, frozen: true, solid: true });
        assert_eq!(p.entries[0].spec, s2);
        assert!(p.entries[0].transform_dirty);
        assert!(p.pending_moves);
        assert!(p.delete_guids.is_empty());
        assert!(!p.grid_dirty, "same 128 m cell keeps grid valid");
        assert!(!p.live_dirty);

        // Moving across a 128 m cell boundary marks grid dirty for look(), never live_dirty.
        let s3 = Spec::new(0x1111, [200.0, 20.0, 30.0], [0.0, 0.0, 90.0], true, true, 150.0).unwrap();
        p.set_script_prop("hq", IdRef::Text("gate"), s3, now).unwrap();
        assert!(p.grid_dirty);
        assert!(!p.live_dirty, "cell crossing must not force per-frame live/grid rebuild");

        // Changing only streaming distance updates grid_dirty without spurious transform_dirty.
        p.entries[0].transform_dirty = false;
        p.pending_moves = false;
        p.grid_dirty = false;
        let s3b = Spec::new(0x1111, [200.0, 20.0, 30.0], [0.0, 0.0, 90.0], true, true, 250.0).unwrap();
        p.set_script_prop("hq", IdRef::Text("gate"), s3b, now).unwrap();
        assert!(p.grid_dirty);
        assert!(!p.entries[0].transform_dirty);
        assert!(!p.pending_moves);

        // Changing model retires the old Guid cleanly and resets entry to Away.
        let s4 = Spec::new(0x2222, [200.0, 20.0, 30.0], [0.0, 0.0, 0.0], true, true, 250.0).unwrap();
        p.set_script_prop("hq", IdRef::Text("gate"), s4, now).unwrap();
        assert_eq!(p.entries[0].state, State::Away);
        assert!(!p.entries[0].transform_dirty);
        assert_eq!(p.delete_guids, vec![guid]);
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
        assert_eq!(p.unload_models, vec![0x1111]);
    }

    #[test]
    fn script_props_and_hides_stay_isolated_from_map_files_and_respect_caps() {
        let now = Instant::now();
        let mut p = Placer::default();
        let map_spec = Spec::new(0xaaaa, [0.0; 3], [0.0; 3], true, true, 100.0).unwrap();
        let map_hide = HideSpec::new(0xbbbb, [0.0; 3], 2.0).unwrap();
        p.entries.push(Entry { owner: "hq".into(), origin: Origin::MapFile { generation: 1 }, spec: map_spec, state: State::Away, transform_dirty: false, solid_ready: false });
        p.hides.push(Hide { owner: "hq".into(), generation: 1, key: None, spec: map_hide, made: Some(now) });

        // Adding a script prop and script hide on the same resource.
        let s = Spec::new(0x1111, [5.0, 5.0, 5.0], [0.0; 3], true, true, 100.0).unwrap();
        let h = HideSpec::new(0x2222, [5.0, 5.0, 5.0], 1.5).unwrap();
        p.set_script_prop("hq", IdRef::Text("a"), s, now).unwrap();
        p.set_script_hide("hq", IdRef::Text("h"), h).unwrap();
        p.hides.last_mut().unwrap().made = Some(now);

        // Map-file retire never touches script entries or script hides.
        retire(&mut p, "hq");
        assert!(leaves(&p.leaving, "hq", 1));
        assert!(!leaves(&p.leaving, "hq", 0));

        // Changing an active script hide queues unhide of the old sphere; re-adding cancels it.
        let h2 = HideSpec::new(0x2222, [6.0, 5.0, 5.0], 2.0).unwrap();
        p.set_script_hide("hq", IdRef::Text("h"), h2).unwrap();
        assert_eq!(p.unhide_queue, vec![h]);
        assert!(p.hides.last().unwrap().made.is_none());
        p.set_script_hide("hq", IdRef::Text("h_again"), h).unwrap();
        assert!(p.unhide_queue.is_empty(), "re-adding a queued hide cancels its stale unhide");

        // Releasing script state clears only script props/hides, keeping map-file entries intact.
        p.release_script("hq", now);
        assert_eq!(p.entries.len(), 1);
        assert!(p.entries[0].is_map_file());
        assert_eq!(p.hides.len(), 1);
        assert!(p.hides[0].key.is_none());

        // Per-resource script hide cap (64) enforced, updating existing id allowed.
        for i in 0..SCRIPT_HIDES_PER_RESOURCE as i64 {
            p.set_script_hide("r1", IdRef::Number(i), h).unwrap();
        }
        assert!(p.set_script_hide("r1", IdRef::Number(999), h).is_err());
        assert!(p.set_script_hide("r1", IdRef::Number(0), h2).is_ok());
        assert!(p.clear_script_hide("r1", IdRef::Number(0)));
        assert!(p.set_script_hide("r1", IdRef::Number(999), h).is_ok());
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
        assert_eq!(p.unload_models, vec![0x1111]);
        assert!(model_in_use(&p, 0x1111, None));

        // Clearing entry 1 does not duplicate 0x1111 in unload_models, and now it is free to unload.
        assert!(p.clear_script_prop("hq", IdRef::Number(2), now));
        assert_eq!(p.unload_models, vec![0x1111]);
        assert!(!model_in_use(&p, 0x1111, None));
    }

    #[test]
    fn clear_script_prop_updates_script_idx_and_live_in_place_on_swap_remove() {
        let now = Instant::now();
        let mut p = Placer::default();
        let s = Spec::new(0x1111, [1.0, 2.0, 3.0], [0.0; 3], true, true, 100.0).unwrap();
        // Mix map entries and script props so swap_remove moves a live script entry into the hole.
        p.entries.push(Entry { owner: "map".into(), origin: Origin::MapFile { generation: 1 }, spec: s, state: State::Away, transform_dirty: false, solid_ready: false });
        p.set_script_prop("hq", IdRef::Text("first"), s, now).unwrap();
        p.set_script_prop("hq", IdRef::Text("second"), s, now).unwrap();
        let g1 = Guid { low: 1, high: 0 };
        let g2 = Guid { low: 2, high: 0 };
        p.entries[1].state = State::Shown { guid: g1, frozen: true, solid: true };
        p.entries[2].state = State::Shown { guid: g2, frozen: true, solid: true };
        index(&mut p);

        assert!(p.clear_script_prop("hq", IdRef::Text("first"), now));
        assert!(!p.script_dirty, "single clear must not trigger full rescan");
        assert!(!p.live_dirty, "single clear must keep live indices consistent in place");
        assert_eq!(p.script_idx, vec![1]);
        assert_eq!(p.live, vec![1]);
        assert_eq!(p.entries[1].client_key().map(|k| IdRef::Text("second").is(k)), Some(true));
        assert_eq!(p.delete_guids, vec![g1]);

        // Clearing the relocated entry succeeds via the updated script_idx.
        assert!(p.clear_script_prop("hq", IdRef::Text("second"), now));
        assert!(p.script_idx.is_empty());
        assert!(p.live.is_empty());
        assert_eq!(p.delete_guids, vec![g1, g2]);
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
        assert!(p.set_script_hide("s", IdRef::Text("h"), map_hide).is_err());
        p.hides.pop();
        assert!(p.set_script_hide("s", IdRef::Text("h"), map_hide).is_ok());

        // Fill ALL with map-file entries: script prop must be rejected without rescanning when leaving is empty.
        p.entries.reserve(ALL);
        for _ in 0..ALL {
            p.entries.push(Entry { owner: "m".into(), origin: Origin::MapFile { generation: 1 }, spec: map_spec, state: State::Away, transform_dirty: false, solid_ready: false });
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
            transform_dirty: false,
            solid_ready: false,
        });
        p.set_script_prop("hq", IdRef::Number(1), s1, now).unwrap();
        p.set_server_prop("hq", 1, s1, now).unwrap();
        p.set_server_prop("hq", 2, s2, now).unwrap();
        let g_srv1 = Guid { low: 10, high: 0 };
        let g_srv2 = Guid { low: 20, high: 0 };
        p.entries[2].state = State::Shown { guid: g_srv1, frozen: true, solid: true };
        p.entries[3].state = State::Shown { guid: g_srv2, frozen: true, solid: true };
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
        assert_eq!(p.delete_guids, vec![g_srv1]);
        assert_eq!(p.entries.iter().filter(|e| e.is_server_prop()).count(), 1);
        assert_eq!(
            p.entries.iter().find(|e| e.is_server_prop()).and_then(Entry::server_id),
            Some(2)
        );

        // Removing the last server prop retires its guid cleanly.
        assert!(p.remove_server_prop(2, now));
        assert_eq!(p.delete_guids, vec![g_srv1, g_srv2]);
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

        // Non-solid spawn (solid_ready == false) flipped to solid == true retires old guid so ask() installs collision.
        let mut p2 = Placer::default();
        let ghost = Spec::new(0x1111, [1.0, 2.0, 3.0], [0.0; 3], false, true, 150.0).unwrap();
        p2.set_script_prop("hq", IdRef::Text("wall"), ghost, now).unwrap();
        let g = Guid { low: 77, high: 0 };
        p2.entries[0].state = State::Shown { guid: g, frozen: true, solid: false };
        p2.entries[0].solid_ready = false;
        p2.set_script_prop("hq", IdRef::Text("wall"), s, now).unwrap();
        assert_eq!(p2.entries[0].state, State::Away);
        assert_eq!(p2.delete_guids, vec![g]);
    }
}
