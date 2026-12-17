//! The game's own phone (arrow up / d-pad up): what its home screen does,
//! and stock apps a resource takes over.
//!
//! The phone's home screen is the title's script UI. It reports to the
//! script on UI event channel `0xC44A10D7`: a tile got the focus (type
//! `0x984750E7`, +4 the slot, +8 the tile's app id; 0 for rows inside an
//! app), lost it (`0xDA4D50F6`), and actions (`0xB841988C`, +8 what):
//! `0xE15DE0A1` launch the focused app, `0x728E4B44` back, `0xDE4D21CB`
//! leave the home screen. The script reads the channel through the native
//! `EVENTS_UI_PEEK_MESSAGE` (title+0x44CCBA0), which calls the queue's
//! peek (title+0x44D1130, `u8 peek(u32 channel, record *out)`) with the
//! UI lock held. The record is 24 bytes: type +0, index +4, hash +8.
//!
//! sixm points that one call (title+0x44CCBC7) at a thunk of its own. The
//! peek runs as before; a record of the phone's channel is then read, and a
//! launch of an app a resource took is made into type 0, which the script
//! passes over (its default branch still pops its own entry): the stock app
//! does not open, and the resource is told, so it can show its own app (a
//! NUI page) in its place.
//!
//! Channel, record layout and the trick of clearing the type are from VISE
//! (letilav0/VISE, MIT, `docs/re-deep/phone-3d-apps-1.0.2.1.md` and
//! `core/src/game_ui.cpp`), found for the same image (game_scarlett_master
//! SHA-256 e95020b2…). VISE detours the peek itself; sixm only the native's
//! call, so other callers of the queue are left alone.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// The queue's peek, and its first bytes (compared before anything).
const PEEK: usize = 0x44D_1130;
const PEEK_ENTRY: [u8; 11] = [0x56, 0x57, 0x48, 0x83, 0xEC, 0x28, 0x48, 0x85, 0xD2, 0x74, 0x1D];
/// `EVENTS_UI_PEEK_MESSAGE`'s handler, its call of the peek, and that call.
const NATIVE: usize = 0x44C_CBA0;
const CALL_SITE: usize = 0x44C_CBC7;
const CALL_BYTES: [u8; 5] = [0xE8, 0x64, 0x45, 0x00, 0x00];

pub const CHANNEL: u32 = 0xC44A_10D7;
pub const FOCUS: u32 = 0x9847_50E7;
pub const FOCUS_LOST: u32 = 0xDA4D_50F6;
pub const ACTION: u32 = 0xB841_988C;
pub const LAUNCH: u32 = 0xE15D_E0A1;
pub const BACK: u32 = 0x728E_4B44;
pub const EXIT: u32 = 0xDE4D_21CB;
/// The Settings app's tile (VISE, OberDriver).
pub const SETTINGS: u32 = 0xA4FE_B6F7;
/// The stock Gallery (its screen can be borrowed: `phone.screen_gallery`).
pub const GALLERY: u32 = 0x1A7E_17BC;

/// Stock apps taken at most, by all resources.
const MOST_TAKEN: usize = 16;

/// The 14 tiles of the home grid in free roam, in the grid's order
/// (build 194, 2026-12-17): WhatUp, Scooter Bros, RydeMe, Contacts, Camera,
/// BuckMe, Fitness, Gallery, Snapmatic, News, Weather, Vice City Real Estate,
/// WAiNK (it puts the phone in state 0, a call, as it opens), Settings.
pub const STOCK_APPS: [u32; 14] = [
    0xDE4C_1007,
    0xBB08_193C,
    0xC703_DB5F,
    0xDAAF_4950,
    0x2558_4DB6,
    0x0C72_7881,
    0x0094_5AD8,
    0x1A7E_17BC,
    0x590C_3B27,
    0x6EAF_6B7D,
    0x5E18_DE2B,
    0x6715_8214,
    0xC55F_9698,
    0xA4FE_B6F7,
];

pub fn known_stock(app: u32) -> bool {
    STOCK_APPS.contains(&app)
}
/// Events kept for resources that have not read them yet.
const KEPT: usize = 64;

static HOOKED: AtomicBool = AtomicBool::new(false);
static TRIED: AtomicBool = AtomicBool::new(false);
static THUNK: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
/// The home screen's focused tile (0: none known).
static FOCUSED: AtomicU32 = AtomicU32::new(0);
/// Whether a stock app is open (a launch went through, or a row inside an
/// app has the focus) rather than the home grid.
static IN_APP: AtomicBool = AtomicBool::new(false);
/// The apps taken (0: a free slot); read by the hook without a lock.
static TAKEN: [AtomicU32; MOST_TAKEN] = [const { AtomicU32::new(0) }; MOST_TAKEN];
/// The app opened last (0: the home screen).
static OPEN: AtomicU32 = AtomicU32::new(0);
static LIST: AtomicBool = AtomicBool::new(false);
/// Whether our rows are in the list page shown now.
static LIST_FILLED: AtomicBool = AtomicBool::new(false);

/// Whether our rows are in the list page shown now.
pub(crate) fn list_filled() -> bool {
    LIST_FILLED.load(Ordering::Acquire)
}

/// The app open on the phone now (0: none, or the home screen).
pub(crate) fn open_app() -> u32 {
    OPEN.load(Ordering::Acquire)
}
/// Apps whose choices resources capture (0: a free slot).
static CAPTURED: [AtomicU32; MOST_TAKEN] = [const { AtomicU32::new(0) }; MOST_TAKEN];
static SEQ: AtomicU64 = AtomicU64::new(0);
static LOGGING: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A home tile got the focus.
    Focus,
    /// A home tile lost it.
    Lost,
    /// A stock app opened.
    Launch,
    /// A launch of an app a resource took: the game opened nothing.
    Taken,
    Back,
    /// The home screen was left (the phone put away).
    Exit,
    /// A row inside an open app got the focus (index, the row's id or 0).
    Row,
    /// A row inside an open app was chosen (index, the row's id or 0).
    Select,
    /// Anything else on the channel (for research).
    Other,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Focus => "focus",
            Kind::Lost => "lost",
            Kind::Launch => "launch",
            Kind::Taken => "taken",
            Kind::Back => "back",
            Kind::Exit => "exit",
            Kind::Row => "row",
            Kind::Select => "select",
            Kind::Other => "other",
        }
    }
}

/// What decides a record: apps taken by resources, the home grid's tiles,
/// and apps whose choices resources capture.
pub struct Rules<'a> {
    pub taken: &'a dyn Fn(u32) -> bool,
    pub tile: &'a dyn Fn(u32) -> bool,
    pub captured: &'a dyn Fn(u32) -> bool,
    /// Apps whose row 1 opens their list (the Settings screen's Ringtone page).
    pub list: &'a dyn Fn(u32) -> bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub seq: u64,
    pub kind: Kind,
    /// The app (its tile id) the event is about, 0 if none.
    pub app: u32,
    /// The record as read: type, index, hash.
    pub raw: [u32; 3],
    /// Whether it happened on the app's list page.
    pub list: bool,
}

/// What the phone's state is between records: the focused home tile and
/// whether an app is open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    pub focused: u32,
    pub in_app: bool,
    /// The app opened last (0 on the home screen).
    pub open: u32,
    /// On the open app's list page.
    pub list: bool,
}

/// One record of the phone's channel: the event it is, the app it is about,
/// whether to clear its type (the script then does nothing with it), and
/// the state after it.
pub fn classify(seen: Seen, raw: [u32; 3], rules: &Rules) -> (Kind, u32, bool, Seen) {
    let [ty, _index, hash] = raw;
    let mut next = seen;
    let (kind, app, clear) = match (ty, hash) {
        // A focus on a tile of the home grid; anything else is a row of an
        // open app (its id, or 0).
        (FOCUS, h) if h != 0 && (rules.tile)(h) => {
            next.focused = h;
            next.in_app = false;
            next.open = 0;
            next.list = false;
            (Kind::Focus, h, false)
        }
        (FOCUS, _) => {
            next.in_app = true;
            (Kind::Row, seen.open, false)
        }
        (FOCUS_LOST, h) => (Kind::Lost, h, false),
        (ACTION, LAUNCH) if !seen.in_app && seen.focused != 0 => {
            if (rules.taken)(seen.focused) {
                (Kind::Taken, seen.focused, true)
            } else {
                next.in_app = true;
                next.open = seen.focused;
                next.list = false;
                (Kind::Launch, seen.focused, false)
            }
        }
        (ACTION, BACK) => {
            next.list = false;
            (Kind::Back, seen.open, false)
        }
        (ACTION, EXIT) => {
            next = Seen::default();
            (Kind::Exit, 0, false)
        }
        // Row 1 of an app with a list opens it: the game shows the page.
        (ACTION, _) if seen.in_app && seen.open != 0 && !seen.list && raw[1] == 1 && (rules.list)(seen.open) => {
            next.list = true;
            (Kind::Select, seen.open, false)
        }
        (ACTION, _) if seen.in_app && seen.open != 0 => {
            (Kind::Select, seen.open, (rules.captured)(seen.open))
        }
        _ => (Kind::Other, hash, false),
    };
    (kind, app, clear, next)
}

struct Shared {
    events: VecDeque<Event>,
    /// Each resource's last event read.
    read: HashMap<String, u64>,
    /// Who took which app.
    takers: Vec<(String, u32)>,
    /// Who captures the choices of which app.
    captures: Vec<(String, u32)>,
    /// Every app id seen focused, in order (for research).
    apps: Vec<u32>,
    /// The last event logged.
    logged: u64,
}

static SHARED: Mutex<Option<Shared>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Shared) -> R) -> R {
    let mut g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(|| Shared {
        events: VecDeque::new(),
        read: HashMap::new(),
        takers: Vec::new(),
        captures: Vec::new(),
        apps: Vec::new(),
        logged: 0,
    }))
}

fn is_taken(app: u32) -> bool {
    app != 0 && TAKEN.iter().any(|t| t.load(Ordering::Acquire) == app)
}

/// The record the peek copied out, on the game's thread with the UI lock
/// held: no natives, no waiting on a lock.
///
/// # Safety
/// `event` is the record the peek just filled: 24 bytes.
unsafe fn seen(event: *mut u8) {
    crate::game_home::deep_peek();
    let raw = unsafe {
        [
            (event as *const u32).read_unaligned(),
            (event.add(4) as *const u32).read_unaligned(),
            (event.add(8) as *const u32).read_unaligned(),
        ]
    };
    let before = Seen {
        focused: FOCUSED.load(Ordering::Acquire),
        in_app: IN_APP.load(Ordering::Acquire),
        open: OPEN.load(Ordering::Acquire),
        list: LIST.load(Ordering::Acquire),
    };
    // A focus on a tile that opens a stock screen names our app.
    let raw = crate::game_home::translate(raw);
    crate::game_home::phone_event(raw);
    let rules = Rules {
        taken: &is_taken,
        tile: &crate::game_home::is_tile,
        captured: &is_captured,
        list: &crate::game_home::has_list,
    };
    let (kind, app, clear, after) = classify(before, raw, &rules);
    if let Some(index) = crate::game_home::gallery_event(kind, before.open, after.open, raw[1]) {
        // SAFETY: the record's index, ours to change before the script reads it.
        unsafe { (event.add(4) as *mut u32).write_unaligned(index) };
    }
    if clear {
        // SAFETY: the record's type, ours to change before the script reads it.
        unsafe { (event as *mut u32).write_unaligned(0) };
    }
    FOCUSED.store(after.focused, Ordering::Release);
    IN_APP.store(after.in_app, Ordering::Release);
    OPEN.store(after.open, Ordering::Release);
    LIST.store(after.list, Ordering::Release);
    // The page is built when its first row gets the focus: our rows then.
    if after.list && kind == Kind::Row && !LIST_FILLED.swap(true, Ordering::AcqRel) {
        crate::game_home::list_page(after.open, true);
    }
    if before.list && !after.list && LIST_FILLED.swap(false, Ordering::AcqRel) {
        crate::game_home::list_page(before.open, false);
    }
    if after.open != before.open {
        if crate::game_home::borrows(before.open) {
            crate::game_home::screen(before.open, false);
        }
        if crate::game_home::borrows(after.open) {
            crate::game_home::screen(after.open, true);
        }
    }
    let seq = SEQ.fetch_add(1, Ordering::AcqRel) + 1;
    // Never wait here: a busy list loses the event, not the frame.
    if let Ok(mut g) = SHARED.try_lock()
        && let Some(s) = g.as_mut()
    {
        if kind == Kind::Focus && !s.apps.contains(&app) && s.apps.len() < 64 {
            s.apps.push(app);
        }
        if s.events.len() == KEPT {
            s.events.pop_front();
        }
        s.events.push_back(Event { seq, kind, app, raw, list: before.list && matches!(kind, Kind::Row | Kind::Select | Kind::Back) });
    }
}

/// The peek as the native calls it: `rax` is handed back whole.
extern "system" fn peek(channel: u32, event: *mut u8) -> u64 {
    // SAFETY: set before the call was pointed here.
    let original: extern "system" fn(u32, *mut u8) -> u64 =
        unsafe { std::mem::transmute(ORIGINAL.load(Ordering::Acquire)) };
    let got = original(channel, event);
    if got & 0xFF != 0 && !event.is_null() && channel == CHANNEL && HOOKED.load(Ordering::Acquire) {
        // SAFETY: the record the peek reported filled.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { seen(event) }));
    }
    got
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn VirtualAlloc(at: *const std::ffi::c_void, len: usize, kind: u32, protect: u32) -> *mut u8;
    fn FlushInstructionCache(process: isize, at: *const u8, len: usize) -> i32;
}

/// A page within a rel32 call of `near`: probed downwards, then upwards.
fn page_near(near: usize) -> Option<usize> {
    const STEP: usize = 0x1_0000;
    let start = near & !(STEP - 1);
    for i in 1..0x7000usize {
        for at in [start.checked_sub(i * STEP), start.checked_add(i * STEP)].into_iter().flatten() {
            // SAFETY: asks for a fresh page at `at`; null when that is taken.
            let p = unsafe { VirtualAlloc(at as *const _, 4096, 0x3000, 0x40) } as usize;
            if p != 0 {
                return Some(p);
            }
        }
    }
    None
}

fn rel32(from_end: usize, to: usize) -> Option<[u8; 4]> {
    i32::try_from(to as i64 - from_end as i64).ok().map(i32::to_le_bytes)
}

/// Points the native's call of the peek at our thunk, on this build only.
fn hook() -> Result<(), String> {
    let base = crate::pool::title().ok_or("not the build of the game this is for")?;
    let site = base + CALL_SITE;
    let mut now = [0u8; 5];
    let mut entry = [0u8; 11];
    if !crate::pool::copy(site, &mut now) || !crate::pool::copy(base + PEEK, &mut entry) {
        return Err("the code is not readable".into());
    }
    if entry != PEEK_ENTRY {
        return Err("the queue's peek is not as expected".into());
    }
    if now != CALL_BYTES {
        return Err(format!("the native's call is not as expected (another hook?): {now:02X?}"));
    }
    let thunk = match THUNK.load(Ordering::Acquire) {
        0 => {
            let p = page_near(site).ok_or("no page near the title")?;
            let mut code = [0xFFu8, 0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            code[6..].copy_from_slice(&(peek as *const () as usize).to_le_bytes());
            // SAFETY: our own new page.
            unsafe {
                std::ptr::copy_nonoverlapping(code.as_ptr(), p as *mut u8, code.len());
                FlushInstructionCache(-1, p as *const u8, code.len());
            }
            THUNK.store(p, Ordering::Release);
            p
        }
        p => p,
    };
    let rel = rel32(site + 5, thunk).ok_or("the page is out of a call's reach")?;
    ORIGINAL.store(base + PEEK, Ordering::Release);
    HOOKED.store(true, Ordering::Release);
    let mut call = [0xE8u8, 0, 0, 0, 0];
    call[1..].copy_from_slice(&rel);
    crate::pool::patch(site, &call);
    let mut after = [0u8; 5];
    if !crate::pool::copy(site, &mut after) || after != call {
        HOOKED.store(false, Ordering::Release);
        return Err("the call could not be changed".into());
    }
    Ok(())
}

/// Puts the native's call back (before the mod unloads).
pub fn unhook() {
    if !HOOKED.swap(false, Ordering::AcqRel) {
        return;
    }
    if let Some(base) = crate::pool::title() {
        crate::pool::patch(base + CALL_SITE, &CALL_BYTES);
        // Calls already in the thunk finish in the code of ours.
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// Once the title's scripts run: the hook, and the log of events if asked.
pub fn tick(m: &larp_mod_api::Mod) {
    if !TRIED.swap(true, Ordering::AcqRel) {
        match hook() {
            Ok(()) => m.log(&format!(
                "game phone: home screen events read (title+{CALL_SITE:X} in EVENTS_UI_PEEK_MESSAGE title+{NATIVE:X})"
            )),
            Err(e) => m.log(&format!("game phone: no hook: {e}")),
        }
    }
    if let Some(line) = crate::game_home::gallery_note() {
        m.log(&line);
    }
    if LOGGING.load(Ordering::Acquire) {
        let new: Vec<Event> = with(|s| {
            let from = s.logged;
            let new: Vec<Event> = s.events.iter().filter(|e| e.seq > from).copied().collect();
            if let Some(last) = new.last() {
                s.logged = last.seq;
            }
            new
        });
        for e in new {
            m.log(&format!(
                "game phone: {} app {:08x} (type {:08x} index {} hash {:08x})",
                e.kind.name(), e.app, e.raw[0], e.raw[1], e.raw[2]
            ));
        }
    }
}

pub fn available() -> bool {
    HOOKED.load(Ordering::Acquire)
}

/// `app` as a resource gives it: 8 hex digits (with or without 0x).
pub fn parse_app(text: &str) -> Option<u32> {
    let t = text.trim();
    let t = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    (t.len() <= 8 && !t.is_empty()).then(|| u32::from_str_radix(t, 16).ok()).flatten().filter(|&a| a != 0)
}

fn sync_taken(s: &Shared) {
    let mut apps: Vec<u32> = s.takers.iter().map(|t| t.1).collect();
    apps.sort_unstable();
    apps.dedup();
    for (i, slot) in TAKEN.iter().enumerate() {
        slot.store(apps.get(i).copied().unwrap_or(0), Ordering::Release);
    }
    let mut caps: Vec<u32> = s.captures.iter().map(|t| t.1).collect();
    caps.sort_unstable();
    caps.dedup();
    for (i, slot) in CAPTURED.iter().enumerate() {
        slot.store(caps.get(i).copied().unwrap_or(0), Ordering::Release);
    }
}

fn is_captured(app: u32) -> bool {
    app != 0 && CAPTURED.iter().any(|t| t.load(Ordering::Acquire) == app)
}

/// `owner` captures the choices made in `app` (on) or lets them go: while
/// it is open, a chosen row does nothing in the game and comes to the
/// resources as `select` (index and the row's id). Back and exit still work.
pub fn capture(owner: &str, app: u32, on: bool) -> Result<bool, String> {
    with(|s| {
        let had = s.captures.iter().any(|t| t.0 == owner && t.1 == app);
        if on && !had {
            if s.captures.len() >= MOST_TAKEN {
                return Err(format!("at most {MOST_TAKEN} captures"));
            }
            s.captures.push((owner.to_owned(), app));
        } else if !on {
            s.captures.retain(|t| !(t.0 == owner && t.1 == app));
        }
        sync_taken(s);
        Ok(on != had)
    })
}

/// `owner` takes `app` (on) or gives it back: launches of it open nothing in
/// the game and come to the resources as `taken`.
pub fn take(owner: &str, app: u32, on: bool) -> Result<bool, String> {
    with(|s| {
        let had = s.takers.iter().any(|t| t.0 == owner && t.1 == app);
        if on && !had {
            let distinct = {
                let mut a: Vec<u32> = s.takers.iter().map(|t| t.1).collect();
                a.push(app);
                a.sort_unstable();
                a.dedup();
                a.len()
            };
            if distinct > MOST_TAKEN {
                return Err(format!("at most {MOST_TAKEN} apps can be taken"));
            }
            s.takers.push((owner.to_owned(), app));
        } else if !on {
            s.takers.retain(|t| !(t.0 == owner && t.1 == app));
        }
        sync_taken(s);
        Ok(on != had)
    })
}

/// The events since `owner` last asked (the first call: only new ones).
pub fn events_for(owner: &str) -> Vec<Event> {
    with(|s| {
        let newest = s.events.back().map_or(SEQ.load(Ordering::Acquire), |e| e.seq);
        let from = *s.read.entry(owner.to_owned()).or_insert(newest);
        let out: Vec<Event> = s.events.iter().filter(|e| e.seq > from).take(32).copied().collect();
        if let Some(last) = out.last() {
            s.read.insert(owner.to_owned(), last.seq);
        }
        out
    })
}

/// A resource stopped: what it took goes back.
pub fn release(owner: &str) {
    with(|s| {
        s.takers.retain(|t| t.0 != owner);
        s.captures.retain(|t| t.0 != owner);
        s.read.remove(owner);
        sync_taken(s);
    });
}

/// `mod sixm gamephone [status|log on|off|take <app>|give <app>|events]`.
pub fn command(m: &larp_mod_api::Mod, args: &[&str]) -> Result<String, String> {
    match args {
        ["held", rest @ ..] => crate::phone_held::command(m, rest),
        ["home" | "grid" | "add" | "borrow" | "texts" | "rows" | "picture" | "icon" | "pictures" | "remove" | "hide" | "show" | "inventory" | "objects" | "deep" | "asked" | "swap" | "appended" | "mix" | "dump" | "dumpat" | "listat" | "poke" | "fieldlog", ..] => crate::game_home::command(args),
        [] | ["status"] => Ok(with(|s| {
            format!(
                "game phone: hook {} | focused {:08x} in app {} | taken [{}] | apps seen [{}] | logging {}",
                if available() { "in" } else { "not in" },
                FOCUSED.load(Ordering::Acquire),
                IN_APP.load(Ordering::Acquire),
                s.takers.iter().map(|t| format!("{:08x} by {}", t.1, t.0)).collect::<Vec<_>>().join(", "),
                s.apps.iter().map(|a| format!("{a:08x}")).collect::<Vec<_>>().join(" "),
                LOGGING.load(Ordering::Acquire),
            )
        })),
        ["log", on @ ("on" | "off")] => {
            LOGGING.store(*on == "on", Ordering::Release);
            with(|s| s.logged = SEQ.load(Ordering::Acquire));
            Ok(format!("game phone: events to the log {on}"))
        }
        ["events"] => Ok(with(|s| {
            s.events
                .iter()
                .rev()
                .take(16)
                .map(|e| format!("#{} {} app {:08x} raw {:08x}/{}/{:08x}", e.seq, e.kind.name(), e.app, e.raw[0], e.raw[1], e.raw[2]))
                .collect::<Vec<_>>()
                .join("\n")
        })),
        [what @ ("take" | "give"), app] => {
            let app = parse_app(app).ok_or("app: 8 hex digits")?;
            take("console", app, *what == "take")?;
            Ok(format!("game phone: {app:08x} {}", if *what == "take" { "taken by the console" } else { "given back" }))
        }
        [what @ ("capture" | "release"), app] => {
            let app = parse_app(app).ok_or("app: 8 hex digits")?;
            capture("console", app, *what == "capture")?;
            Ok(format!("game phone: choices in {app:08x} {}", if *what == "capture" { "captured by the console" } else { "go to the game again" }))
        }
        _ => Err("gamephone [status|log on|off|events|take <app>|give <app>|capture <app>|release <app>]".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: fn(u32) -> bool = |_| false;
    const TILES: fn(u32) -> bool = |a| known_stock(a);

    fn rules<'a>(taken: &'a dyn Fn(u32) -> bool, captured: &'a dyn Fn(u32) -> bool) -> Rules<'a> {
        Rules { taken, tile: &TILES, captured, list: &NONE }
    }

    #[test]
    fn every_tile_of_the_grid_is_a_stock_app() {
        // The ids the home grid filled on build 194, in its order.
        let grid = "de4c1007 bb08193c c703db5f daaf4950 25584db6 0c727881 00945ad8 \
                    1a7e17bc 590c3b27 6eaf6b7d 5e18de2b 67158214 c55f9698 a4feb6f7";
        for app in grid.split_whitespace() {
            assert!(known_stock(u32::from_str_radix(app, 16).unwrap()), "{app}");
        }
        assert!(!known_stock(0));
        // A launch of an app that was not named before is a launch of it.
        let r = rules(&NONE, &NONE);
        let (_, _, _, s) = classify(Seen::default(), [FOCUS, 1, 0xBB08_193C], &r);
        let (k, app, _, _) = classify(s, [ACTION, 0, LAUNCH], &r);
        assert_eq!((k, app), (Kind::Launch, 0xBB08_193C));
    }

    #[test]
    fn focus_then_launch_opens_the_focused_app() {
        let r = rules(&NONE, &NONE);
        let (k, app, clear, s) = classify(Seen::default(), [FOCUS, 3, SETTINGS], &r);
        assert_eq!((k, app, clear), (Kind::Focus, SETTINGS, false));
        let (k, app, clear, s) = classify(s, [ACTION, 0, LAUNCH], &r);
        assert_eq!((k, app, clear), (Kind::Launch, SETTINGS, false));
        assert!(s.in_app);
        assert_eq!(s.open, SETTINGS);
        // An accept inside the app is a choice in it, not a launch.
        let all = |_: u32| true;
        let (k, app, clear, _) = classify(s, [ACTION, 0, LAUNCH], &rules(&all, &NONE));
        assert_eq!((k, app, clear), (Kind::Select, SETTINGS, false));
    }

    #[test]
    fn a_taken_app_is_cleared_and_stays_on_the_home_grid() {
        let s = Seen { focused: SETTINGS, ..Seen::default() };
        let settings = |a: u32| a == SETTINGS;
        let (k, app, clear, s) = classify(s, [ACTION, 0, LAUNCH], &rules(&settings, &NONE));
        assert_eq!((k, app, clear), (Kind::Taken, SETTINGS, true));
        assert!(!s.in_app);
        assert_eq!(s.open, 0);
    }

    #[test]
    fn rows_inside_an_app_and_the_way_back() {
        let r = rules(&NONE, &NONE);
        let s = Seen { focused: SETTINGS, in_app: true, open: SETTINGS, list: false };
        // A row without an id, then a row with one (Ringtone: 3, 2, …).
        let (k, app, _, s) = classify(s, [FOCUS, 1, 0], &r);
        assert_eq!((k, app), (Kind::Row, SETTINGS));
        let (k, _, _, s) = classify(s, [FOCUS, 3, 3], &r);
        assert_eq!(k, Kind::Row);
        assert!(s.in_app);
        assert_eq!(s.focused, SETTINGS);
        // Back on the grid: a focus on a tile.
        let (k, _, _, s) = classify(s, [FOCUS, 0, 0x5E18_DE2B], &r);
        assert_eq!(k, Kind::Focus);
        assert!(!s.in_app);
        assert_eq!(s.open, 0);
        let (k, _, _, s) = classify(s, [ACTION, 0, EXIT], &r);
        assert_eq!((k, s), (Kind::Exit, Seen::default()));
    }

    #[test]
    fn row_one_of_a_list_app_opens_its_page_and_back_leaves_it() {
        let settings = |a: u32| a == SETTINGS;
        let r = Rules { taken: &NONE, tile: &TILES, captured: &settings, list: &settings };
        let s = Seen { focused: SETTINGS, in_app: true, open: SETTINGS, list: false };
        // Row 0 is captured as before; row 1 reaches the game and opens the page.
        let (k, _, clear, s0) = classify(s, [ACTION, 0, 0x1234], &r);
        assert_eq!((k, clear, s0.list), (Kind::Select, true, false));
        let (k, _, clear, s) = classify(s, [ACTION, 1, 0x1234], &r);
        assert_eq!((k, clear, s.list), (Kind::Select, false, true));
        // On the page every choice is captured, also row 1.
        let (k, _, _, s) = classify(s, [FOCUS, 0, 0], &r);
        assert_eq!((k, s.list), (Kind::Row, true));
        let (k, _, clear, s) = classify(s, [ACTION, 1, 0x1234], &r);
        assert_eq!((k, clear, s.list), (Kind::Select, true, true));
        // Back leaves the page, the app stays open.
        let (k, _, clear, s) = classify(s, [ACTION, 1, BACK], &r);
        assert_eq!((k, clear, s.list, s.open), (Kind::Back, false, false, SETTINGS));
    }

    #[test]
    fn choices_are_cleared_only_in_captured_apps() {
        let s = Seen { focused: SETTINGS, in_app: true, open: SETTINGS, list: false };
        let (k, app, clear, _) = classify(s, [ACTION, 1, 0x9493_ef99], &rules(&NONE, &NONE));
        assert_eq!((k, app, clear), (Kind::Select, SETTINGS, false));
        let settings = |a: u32| a == SETTINGS;
        let (k, _, clear, _) = classify(s, [ACTION, 1, 0x9493_ef99], &rules(&NONE, &settings));
        assert_eq!((k, clear), (Kind::Select, true));
        // Back and exit always reach the game.
        let (k, _, clear, _) = classify(s, [ACTION, 0, BACK], &rules(&NONE, &settings));
        assert_eq!((k, clear), (Kind::Back, false));
        let (k, _, clear, _) = classify(s, [ACTION, 0, EXIT], &rules(&NONE, &settings));
        assert_eq!((k, clear), (Kind::Exit, false));
    }

    #[test]
    fn no_launch_without_a_focused_tile() {
        let all = |_: u32| true;
        let (k, _, clear, _) = classify(Seen::default(), [ACTION, 0, LAUNCH], &rules(&all, &all));
        assert_eq!((k, clear), (Kind::Other, false));
    }

    #[test]
    fn apps_are_hex() {
        assert_eq!(parse_app("a4feb6f7"), Some(SETTINGS));
        assert_eq!(parse_app("0xA4FEB6F7"), Some(SETTINGS));
        assert_eq!(parse_app("0"), None);
        assert_eq!(parse_app("123456789"), None);
        assert_eq!(parse_app("xyz"), None);
    }

    #[test]
    fn takes_are_per_resource_and_end_with_it() {
        assert_eq!(take("a", 0x11, true), Ok(true));
        assert_eq!(take("b", 0x11, true), Ok(true));
        assert!(is_taken(0x11));
        release("a");
        assert!(is_taken(0x11));
        assert_eq!(take("b", 0x11, false), Ok(true));
        assert!(!is_taken(0x11));
    }

    #[test]
    fn a_call_reaches_a_page_within_2_gb() {
        assert!(rel32(0x1_4000_0000, 0x1_3000_0000).is_some());
        assert!(rel32(0x1_4000_0000, 0x5_0000_0000).is_none());
    }
}
