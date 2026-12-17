//! Story mode or free roam. In story mode sixm leaves the game's world to the
//! story: no server clock, weather or ambient, no respawn of its own, and no
//! other game's people in place of ours. [`crate::modeswitch`] changes the
//! mode while the game runs.
//!
//! Free roam is the work of one of two:
//! - the free-roam mod (`larp_freemode.dll`), where the host loads it. It
//!   reads the mode when it loads, so a change writes its file again;
//! - sixm itself, with the same code (`roam.rs`), where there is none. The
//!   host for larp ports (`sixm_host.dll`) loads nothing but `sixm.dll`: up to
//!   build 178 a switch there waited for a mod that never came.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use larp_mod_api::Mod;

use crate::roam;

/// The free-roam mod as built with this one (`mods/larp-freemode`); empty in
/// a build without it.
static FREEMODE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/larp_freemode.dll"));
const FREEMODE_FILE: &str = "larp_freemode.dll";

/// freemode's data folder, beside ours.
fn folder(m: &Mod) -> Option<PathBuf> {
    Some(m.data_dir().parent()?.join("larp_freemode"))
}

const UNREAD: u8 = 0;
const FREE: u8 = 1;
const STORY: u8 = 2;
/// Nobody keeps a mode in this game: the story runs, or a free-roam mod from
/// before 2026-12-07, which knows no modes.
const UNKNOWN: u8 = 3;
static ACTIVE: AtomicU8 = AtomicU8::new(UNREAD);
static SHOPS_SUPPRESSED: AtomicBool = AtomicBool::new(false);

/// Stop a shop that was already open. Future starts are refused by the same
/// filter as missions until the connection ends. The title starts shops itself.
pub(crate) fn suppress_shops(m: &Mod, suppress: bool) {
    if SHOPS_SUPPRESSED.swap(suppress, Ordering::AcqRel) == suppress {
        return;
    }
    if suppress {
        let threads = roam::end_world_shops(m);
        m.log(&format!("empty world: stock shop starts blocked, {} active threads asked to exit", threads.len()));
    }
}

/// The mode sixm keeps itself ([`FREE`] or [`STORY`]; 0: it doesn't).
static OWN: AtomicU8 = AtomicU8::new(0);
/// Held by a test while it relies on the mode the statics above hold, so
/// that two such tests never read each other's.
#[cfg(test)]
pub(crate) static MODE_TEST: Mutex<()> = Mutex::new(());

/// Use the same serialized mode as the switch tests without a real game or mode file.
#[cfg(test)]
pub(crate) fn test_free_roam(run: impl FnOnce()) {
    struct Restore(u8);
    impl Drop for Restore {
        fn drop(&mut self) { OWN.store(self.0, Ordering::Relaxed); }
    }
    let _lock = MODE_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = Restore(OWN.swap(FREE, Ordering::Relaxed));
    run();
}

/// The mode held at free roam, or the story, until this is dropped: what
/// `test_free_roam` does, for a test that asks in both.
#[cfg(test)]
pub(crate) struct TestMode {
    was: u8,
    _alone: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl TestMode {
    pub(crate) fn new(story: bool) -> TestMode {
        let _alone = MODE_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let was = OWN.swap(if story { STORY } else { FREE }, Ordering::Relaxed);
        TestMode { was, _alone }
    }
}

#[cfg(test)]
impl Drop for TestMode {
    fn drop(&mut self) {
        OWN.store(self.was, Ordering::Relaxed);
    }
}

/// Whether the free-roam mod was there when the switch under way began.
static OTHER: AtomicBool = AtomicBool::new(false);
/// Its note then.
static BEFORE: Mutex<Option<String>> = Mutex::new(None);

/// Whether the host loads no other mod than sixm.
static ALONE: AtomicBool = AtomicBool::new(false);

/// Looks whose mod API `api` (as it came, unwrapped) is: the host for larp
/// ports has `sixm.dll` alone.
pub fn host(api: &larp_mod_api::Api) {
    let alone = module_of(std::ptr::from_ref(api) as usize).is_some_and(|f| f.file_name().is_some_and(|n| n.eq_ignore_ascii_case("sixm_host.dll")));
    ALONE.store(alone, Ordering::Relaxed);
}

/// The file of the program part `at` lies in.
#[cfg(windows)]
fn module_of(at: usize) -> Option<PathBuf> {
    use windows_sys::Win32::System::LibraryLoader as ll;
    let mut module = std::ptr::null_mut();
    let mut name = [0u16; 1024];
    // SAFETY: only asks whose address it is, and takes no reference on it.
    let len = unsafe {
        if ll::GetModuleHandleExW(ll::GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | ll::GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, at as *const u16, &mut module) == 0 {
            return None;
        }
        ll::GetModuleFileNameW(module, name.as_mut_ptr(), name.len() as u32) as usize
    };
    Some(PathBuf::from(String::from_utf16_lossy(&name[..len])))
}
#[cfg(not(windows))]
fn module_of(_: usize) -> Option<PathBuf> {
    None
}

/// Our own note: `free|story <process> [up]`, the mode chosen last, the game
/// it was last in, and whether that game's world came up in it.
fn own_file(m: &Mod) -> PathBuf {
    m.data_dir().join("mode.txt")
}

fn own_noted(note: &str, process: u32) -> Option<(u8, bool)> {
    let mut words = note.split_whitespace();
    let mode = match words.next()? {
        "free" => FREE,
        "story" => STORY,
        _ => return None,
    };
    let here = words.next() == Some(&process.to_string());
    Some((mode, here && words.next() == Some("up")))
}

/// The mode the player chose in the settings (or with `story on|off`):
/// `story` or `free`. The game starts in it; with none, online. A switch
/// made to join a server of the other mode lasts until the game closes.
fn chosen_file(m: &Mod) -> PathBuf {
    m.data_dir().join("start-mode.txt")
}

/// Keeps `story` (or online) as the mode the game starts in from now on.
pub fn prefer(m: &Mod, story: bool) -> Result<(), String> {
    std::fs::create_dir_all(m.data_dir())
        .and_then(|()| std::fs::write(chosen_file(m), if story { "story" } else { "free" }))
        .map_err(|e| format!("the mode to start in was not saved: {e}"))
}

/// The mode to take up at load, and whether its world was up: this game's
/// own (sixm loaded again in it), else the one chosen to start in. With
/// none chosen yet (build 187 and before kept only the mode a game was
/// last in), that last game's mode, once, without its world; else online.
/// Nothing where an old free-roam mod may keep it (`legacy`) and nothing
/// was ever noted.
fn at_start(
    own: Option<&str>,
    chosen: Option<&str>,
    process: u32,
    legacy: bool,
) -> Option<(u8, bool)> {
    let this_game = own.and_then(|n| {
        let here = n.split_whitespace().nth(1) == Some(&process.to_string());
        here.then(|| own_noted(n, process)).flatten()
    });
    if this_game.is_some() {
        return this_game;
    }
    match chosen.map(str::trim) {
        Some("story") => Some((STORY, false)),
        Some("free") => Some((FREE, false)),
        _ => match own.and_then(|n| own_noted(n, process)) {
            Some((mode, _)) => Some((mode, false)),
            None if legacy && own.is_none() => None,
            None => Some((FREE, false)),
        },
    }
}

fn note_own(m: &Mod, mode: u8, up: bool) -> Result<(), String> {
    let word = if mode == STORY { "story" } else { "free" };
    std::fs::create_dir_all(m.data_dir())
        .and_then(|()| std::fs::write(own_file(m), format!("{word} {}{}", std::process::id(), if up { " up" } else { "" })))
        .map_err(|e| format!("the mode was not written down: {e}"))
}

/// At load: takes up the mode chosen to start in (online, unless story mode
/// was chosen), or this game's own, where no free-roam mod keeps it.
pub fn start(m: &Mod) {
    let asker = m.clone();
    m.on_script_start(move |hash| {
        if hash == roam::WORLD_SHOPS && SHOPS_SUPPRESSED.load(Ordering::Acquire) {
            return false;
        }
        OWN.load(Ordering::Relaxed) != FREE || roam::may_start(&asker, hash)
    });
    let legacy =
        !ALONE.load(Ordering::Relaxed) && mods().is_some_and(|f| f.join(FREEMODE_FILE).is_file());
    let own = std::fs::read_to_string(own_file(m)).ok();
    let chosen = std::fs::read_to_string(chosen_file(m)).ok();
    let Some((mode, up)) = at_start(
        own.as_deref(),
        chosen.as_deref(),
        std::process::id(),
        legacy,
    ) else {
        return;
    };
    // Nothing chosen yet: what was taken up is kept as the choice, so the
    // mode from before is taken over once, and a later switch made to join
    // a server is not.
    if chosen.is_none()
        && let Err(e) = prefer(m, mode == STORY)
    {
        m.log(&format!("mode: {e}"));
    }
    if note(m).is_some() {
        return;
    }
    if mode == FREE {
        roam::resume(up);
        m.bare_content(true);
    }
    OWN.store(mode, Ordering::Relaxed);
    m.log(&format!("mode: {}, kept by sixm itself", if mode == STORY { "story mode" } else { "free roam" }));
}

/// Every tick, whatever else waits for a world.
pub fn tick(m: &Mod) {
    static UP: AtomicBool = AtomicBool::new(false);
    static LOOKED: AtomicBool = AtomicBool::new(false);
    if OWN.load(Ordering::Relaxed) != FREE {
        UP.store(false, Ordering::Relaxed);
        return;
    }
    // All mods are loaded by the first tick. With the free-roam mod there
    // after all, it is that one's work.
    if !LOOKED.swap(true, Ordering::Relaxed) && note(m).is_some() {
        OWN.store(0, Ordering::Relaxed);
        m.bare_content(false);
        read_again();
        return;
    }
    roam::tick(m);
    let up = roam::up();
    if UP.swap(up, Ordering::Relaxed) != up && up
        && let Err(e) = note_own(m, FREE, true)
    {
        m.log(&format!("mode: {e}"));
    }
}

/// Keeps the mode ourselves from here on: for the world about to load, and
/// the games after this one.
fn take(m: &Mod, story: bool) -> Result<(), String> {
    let mode = if story { STORY } else { FREE };
    note_own(m, mode, false)?;
    if !story {
        roam::begin();
    }
    OWN.store(mode, Ordering::Relaxed);
    m.bare_content(!story);
    m.log("mode: no free-roam mod is loaded here; sixm keeps the mode itself");
    Ok(())
}

/// What freemode's note says this game is in: `<process> story|free`.
fn noted(note: &str, process: u32) -> Option<bool> {
    let (id, mode) = note.trim().split_once(' ')?;
    if id != process.to_string() {
        return None;
    }
    match mode {
        "story" => Some(true),
        "free" => Some(false),
        _ => None,
    }
}

/// The mode the free-roam mod is in, if it is loaded in this game.
fn note(m: &Mod) -> Option<bool> {
    noted(&std::fs::read_to_string(folder(m)?.join("active.txt")).ok()?, std::process::id())
}

fn mode(m: &Mod) -> u8 {
    let own = OWN.load(Ordering::Relaxed);
    if own != 0 {
        return own;
    }
    match ACTIVE.load(Ordering::Relaxed) {
        UNREAD => {
            let now = match note(m) {
                Some(true) => STORY,
                Some(false) => FREE,
                None => UNKNOWN,
            };
            // Not kept by tests: each has a folder of its own, and one that
            // reads the mode meanwhile would leave its answer to another.
            if cfg!(not(test)) {
                ACTIVE.store(now, Ordering::Relaxed);
            }
            now
        }
        now => now,
    }
}

/// Whether this game is in story mode (no, if it isn't known).
pub fn active(m: &Mod) -> bool {
    mode(m) == STORY
}

/// Only affirmative free roam permits overriding the title's pause.
pub fn free(m: &Mod) -> bool {
    mode(m) == FREE
}

/// Whether this game has to switch to be in story mode (`wants`) or free
/// roam. A mode that isn't known is put right by a switch.
pub fn must_switch(m: &Mod, wants: bool) -> bool {
    must(mode(m), wants)
}

fn must(mode: u8, wants: bool) -> bool {
    match mode {
        STORY => !wants,
        UNKNOWN => true,
        _ => wants,
    }
}

/// Whether an earlier sixm in this game saw its free-roam world come up.
pub fn was_up(m: &Mod) -> bool {
    std::fs::read_to_string(own_file(m))
        .is_ok_and(|n| own_noted(&n, std::process::id()).is_some_and(|(_, up)| up))
}

/// Whether this game is in free roam, by what is written down now: asked
/// before the first tick too, where no answer may be kept.
pub fn online_now(m: &Mod) -> bool {
    match OWN.load(Ordering::Relaxed) {
        0 => note(m) == Some(false),
        own => own == FREE,
    }
}

/// The mode changed: look again.
pub fn read_again() {
    ACTIVE.store(UNREAD, Ordering::Relaxed);
}

fn mods() -> Option<PathBuf> {
    std::env::var_os("LARP_MODS").map(PathBuf::from).filter(|p| p.is_dir())
}

/// Writes the mode down and sees that it is kept: by the free-roam mod, whose
/// file is written into the mods folder so that larp loads it (again), or by
/// us. An older file is kept once beside our own.
pub fn choose(m: &Mod, story: bool) -> Result<(), String> {
    let other = note(m);
    OTHER.store(other.is_some(), Ordering::Relaxed);
    let file = mods().map(|f| f.join(FREEMODE_FILE));
    // A file nobody spoke for: the old mod that knows no modes, or one its
    // host never loads. The first time, writing it tells; then we know.
    let old = other.is_none() && !ALONE.load(Ordering::Relaxed) && file.as_ref().is_some_and(|f| f.is_file()) && !own_file(m).exists();
    let Some(file) = file.filter(|_| !FREEMODE.is_empty() && (other.is_some() || old)) else {
        return take(m, story);
    };
    let folder = folder(m).ok_or("no data folder")?;
    let said = |e: std::io::Error| e.to_string();
    std::fs::create_dir_all(&folder).map_err(said)?;
    let (wanted, active) = (folder.join("story.txt"), folder.join("active.txt"));
    if story {
        std::fs::write(&wanted, "story mode is on; delete this file to play online\n").map_err(said)?;
    } else if wanted.exists() {
        std::fs::remove_file(&wanted).map_err(said)?;
    }
    *BEFORE.lock().unwrap_or_else(|e| e.into_inner()) = other.and_then(|_| std::fs::read_to_string(&active).ok());
    if active.exists() {
        std::fs::remove_file(&active).map_err(said)?;
    }
    if let Ok(had) = std::fs::read(&file)
        && had != FREEMODE
    {
        let kept = m.data_dir().join("larp_freemode.dll.before-sixm");
        if !kept.exists() {
            let _ = std::fs::write(kept, had);
        }
    }
    // Beside it first, so a half-written file is never loaded.
    let new = file.with_extension("dll.new");
    std::fs::write(&new, FREEMODE).map_err(said)?;
    std::fs::rename(&new, &file).map_err(said)
}

/// Whether the mode chosen is kept now.
pub fn chosen(m: &Mod, story: bool) -> bool {
    match OWN.load(Ordering::Relaxed) {
        0 => note(m) == Some(story),
        own => (own == STORY) == story,
    }
}

/// The free-roam mod did not load again: true if we keep the mode instead.
/// One that was there at the start and can't be loaded again still runs, so
/// that one needs the restart.
pub fn take_over(m: &Mod, story: bool) -> Result<(), String> {
    if !OTHER.load(Ordering::Relaxed) {
        return take(m, story);
    }
    if let (Some(was), Some(folder)) = (BEFORE.lock().unwrap_or_else(|e| e.into_inner()).take(), folder(m)) {
        let _ = std::fs::write(folder.join("active.txt"), was);
    }
    Err("the free-roam mod was not loaded again".into())
}

/// `story [on|off]`.
pub fn command(m: &Mod, arg: Option<&str>) -> Result<String, String> {
    match arg {
        Some(to @ ("on" | "off")) => {
            prefer(m, to == "on")?;
            if must_switch(m, to == "on") {
                crate::modeswitch::begin(m, to == "on", None)
            } else {
                Ok(format!(
                    "already {}; the game starts so from now on",
                    if to == "on" {
                        "in story mode"
                    } else {
                        "online"
                    }
                ))
            }
        }
        None => Ok(format!("this game is {} (story on|off switches; your last save loads)", match mode(m) { STORY => "in story mode", UNKNOWN => "in a mode that isn't known", _ => "online" }) + &if OWN.load(Ordering::Relaxed) == FREE { format!("; sixm keeps it: {}", roam::said()) } else { String::new() }),
        Some(_) => Err("story [on|off]".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_mode_is_put_right_by_either_choice() {
        assert!(must(UNKNOWN, true) && must(UNKNOWN, false));
        assert!(must(STORY, false) && !must(STORY, true));
        assert!(must(FREE, true) && !must(FREE, false));
    }

    #[cfg(windows)]
    #[test]
    fn an_address_tells_its_module() {
        static HERE: u8 = 0;
        let us = std::env::current_exe().unwrap();
        assert_eq!(module_of(std::ptr::from_ref(&HERE) as usize).unwrap().file_name(), us.file_name());
        assert_eq!(module_of(16), None);
    }

    #[test]
    fn the_game_starts_online_unless_story_mode_was_chosen() {
        // Nothing noted yet: online.
        assert_eq!(at_start(None, None, 7, false), Some((FREE, false)));
        // Story mode chosen in the settings: story, in every game after.
        assert_eq!(
            at_start(Some("free 3 up"), Some("story"), 7, false),
            Some((STORY, false))
        );
        // A switch to story mode made to join a server: not kept after the
        // game closes.
        assert_eq!(
            at_start(Some("story 3"), Some("free"), 7, false),
            Some((FREE, false))
        );
        // Nothing chosen yet (build 187 and before): the last game's mode,
        // once, but never that game's world.
        assert_eq!(
            at_start(Some("story 3"), None, 7, false),
            Some((STORY, false))
        );
        assert_eq!(
            at_start(Some("free 3 up"), None, 7, false),
            Some((FREE, false))
        );
        // sixm loaded again in the same game: that game's mode, world and all.
        assert_eq!(
            at_start(Some("story 7"), Some("free"), 7, false),
            Some((STORY, false))
        );
        assert_eq!(
            at_start(Some("free 7 up"), Some("story"), 7, false),
            Some((FREE, true))
        );
        // An old free-roam mod, and nothing ever noted: its mode, not ours.
        assert_eq!(at_start(None, None, 7, true), None);
        assert_eq!(at_start(None, Some("story"), 7, true), Some((STORY, false)));
    }

    #[test]
    fn our_note_keeps_the_mode_but_not_another_games_world() {
        assert_eq!(own_noted("free 42 up", 42), Some((FREE, true)));
        assert_eq!(own_noted("free 41 up", 42), Some((FREE, false)));
        assert_eq!(own_noted("free 42", 42), Some((FREE, false)));
        assert_eq!(own_noted("story 42", 42), Some((STORY, false)));
        assert_eq!(own_noted("", 42), None);
    }

    #[test]
    fn the_note_counts_only_for_this_game() {
        assert_eq!(noted("42 story", 42), Some(true));
        assert_eq!(noted("42 free\n", 42), Some(false));
        assert_eq!(noted("41 story", 42), None);
        assert_eq!(noted("", 42), None);
        assert_eq!(noted("42 fre", 42), None);
        assert_eq!(noted("42 free extra", 42), None);
    }
}

#[cfg(test)]
#[path = "story_switch_tests.rs"]
mod switch_tests;
