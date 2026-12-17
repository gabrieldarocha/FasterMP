//! First-party server directory. It loads hidden, then takes focus only on open.
use serde_json::Value;
use std::{
    collections::VecDeque,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

pub const OWNER: &str = "sixm-system-browser";
#[path = "directory/assets.rs"]
mod menu_assets;
const PAGE: &str = menu_assets::PAGE;
const WARM_IDLE: Duration = Duration::from_secs(25);
/// How long a closed page stays shown, fading out (`sixm-directory-closing`),
/// before it is hidden. The game has the input back at once.
const FADE: Duration = Duration::from_millis(170);
#[derive(Default)]
struct Screen {
    mounted: bool,
    activated: bool,
    keep_warm: bool,
    parked: Option<Instant>,
    /// Closed, still shown while it fades out: hidden from then.
    fading: Option<Instant>,
    /// Made visible and not hidden since: a close hides it whatever came between.
    shown: bool,
    last: Option<Value>,
    /// The Fluxer picture the page has: sent apart from the model, which
    /// it would push past a message's 32 KiB.
    picture: Option<Option<String>>,
    calls: VecDeque<(String, u64, Value)>,
}
static STATE: LazyLock<Mutex<Screen>> = LazyLock::new(|| Mutex::new(Screen::default()));
fn state() -> std::sync::MutexGuard<'static, Screen> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

pub enum Visible {
    Waiting,
    Active,
    Released,
    Failed(String),
}

fn mount(s: &mut Screen) -> Result<(), String> {
    if s.mounted {
        return Ok(());
    }
    let mut assets = menu_assets::bundle();
    dev::overlay(&mut assets);
    // The reserved system browser is mounted hidden at the IPC boundary.
    crate::nui::mount(OWNER, PAGE, assets)?;
    s.mounted = true;
    Ok(())
}

pub fn prewarm() -> Result<(), String> {
    let mut s = state();
    s.keep_warm = true;
    if !s.mounted {
        mount(&mut s)?;
        s.parked = Some(Instant::now());
    }
    Ok(())
}

pub fn ready() -> bool {
    let s = state();
    s.activated && crate::nui::page_ready(OWNER)
}

/// What one message to the page may hold, under the helper's 32 KiB with room.
const MESSAGE_ROOM: usize = 30 * 1024;

fn size(v: &Value) -> usize {
    serde_json::to_vec(v).map_or(usize::MAX, |b| b.len())
}

fn send_model(payload: &Value) -> Result<(), String> {
    for message in model_messages(payload) {
        crate::nui::send(OWNER, message)?;
    }
    Ok(())
}

/// The model as messages that each fit: whole when it does, else the rest of
/// it first (`sixm-directory-start`), then the servers in parts by their size.
fn model_messages(payload: &Value) -> Vec<Value> {
    if size(payload) <= MESSAGE_ROOM {
        return vec![payload.clone()];
    }
    let rows = payload["servers"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut meta = payload.clone();
    meta["servers"] = serde_json::json!([]);
    meta["type"] = "sixm-directory-start".into();
    let mut out = vec![meta];
    // What a part holds besides its rows, with room to spare.
    const PART: usize = 64;
    let mut batch: Vec<Value> = Vec::new();
    let mut used = PART;
    for row in rows {
        let more = size(row) + 1;
        if !batch.is_empty() && used + more > MESSAGE_ROOM {
            out.push(serde_json::json!({"type":"sixm-directory-part","servers":std::mem::take(&mut batch),"done":false}));
            used = PART;
        }
        used += more;
        batch.push(row.clone());
    }
    out.push(serde_json::json!({"type":"sixm-directory-part","servers":batch,"done":true}));
    out
}

pub fn present(payload: Value) -> Visible {
    let mut s = state();
    // Opened again while it faded out: it starts over as a parked page would,
    // on the server list, with nothing of Settings or the Guide kept.
    if s.fading.take().is_some()
        && crate::nui::send(OWNER, serde_json::json!({"type":"sixm-directory-park"})).is_err()
    {
        retire(&mut s);
    }
    if s.parked.take().is_some() && !crate::nui::has_page(OWNER) {
        retire(&mut s);
    }
    if let Err(error) = mount(&mut s) {
        return Visible::Failed(error);
    }
    if !crate::nui::has_page(OWNER) {
        return Visible::Failed(
            crate::nui::last_error().unwrap_or_else(|| "Browser helper is unavailable.".into()),
        );
    }
    if s.activated && !crate::nui::owns_focus(OWNER) {
        return Visible::Released;
    }
    if !crate::nui::page_ready(OWNER) {
        return Visible::Waiting;
    }
    if s.last.as_ref() != Some(&payload) {
        if let Err(error) = send_model(&payload) {
            return Visible::Failed(error);
        }
        s.last = Some(payload);
    }
    if !s.activated {
        if let Err(error) =
            crate::nui::visibility(OWNER, true).and_then(|_| crate::nui::focus(OWNER, true, true))
        {
            return Visible::Failed(error);
        }
        s.activated = true;
        s.shown = true;
    }
    Visible::Active
}

fn retire(s: &mut Screen) {
    if s.mounted {
        crate::nui::unmount(OWNER);
    }
    s.mounted = false;
    s.activated = false;
    s.shown = false;
    s.parked = None;
    s.fading = None;
    s.last = None;
    s.picture = None;
    s.calls.clear();
}

/// The signed-in Fluxer account's picture (a `data:` URL), or none: sent to
/// the open page only when it changed.
pub fn picture(shown: Option<String>) {
    let mut s = state();
    if !s.activated || s.picture.as_ref() == Some(&shown) || !crate::nui::page_ready(OWNER) {
        return;
    }
    if crate::nui::send(
        OWNER,
        serde_json::json!({"type":"sixm-picture","picture":shown}),
    )
    .is_ok()
    {
        s.picture = Some(shown);
    }
}
pub fn hide() {
    retire(&mut state());
}

pub fn close() {
    let mut s = state();
    if !s.mounted {
        return;
    }
    if !s.activated {
        // Shown, then opened again and not yet back (Waiting): still on screen.
        if std::mem::take(&mut s.shown) && crate::nui::visibility(OWNER, false).is_err() {
            retire(&mut s);
            return;
        }
        if s.keep_warm {
            s.parked = Some(Instant::now());
        } else {
            retire(&mut s);
        }
        return;
    }
    // The input goes back to the game now; the page fades, and is hidden
    // and parked once the fade is over (`finish_fade`).
    if crate::nui::page_ready(OWNER)
        && crate::nui::owns_focus(OWNER)
        && crate::nui::focus(OWNER, false, false).is_ok()
        && crate::nui::send(OWNER, serde_json::json!({"type":"sixm-directory-closing"})).is_ok()
    {
        s.activated = false;
        s.fading = Some(Instant::now());
        s.parked = Some(Instant::now());
        s.last = None;
        s.picture = None;
        s.calls.clear();
    } else {
        retire(&mut s);
    }
}
fn retire_parked(keep_warm: bool, age: Duration, has_page: bool) -> bool {
    !has_page || (!keep_warm && age >= WARM_IDLE)
}

/// Returns true only for a live, warmed page that is still hidden.
/// Hides and parks a page whose fade is over; one that can't be is retired.
fn finish_fade(s: &mut Screen) {
    if s.fading.is_none_or(|at| at.elapsed() < FADE) {
        return;
    }
    s.fading = None;
    let hidden = crate::nui::visibility(OWNER, false).is_ok()
        && crate::nui::send(OWNER, serde_json::json!({"type":"sixm-directory-park"})).is_ok();
    s.shown = false;
    if !hidden {
        retire(s);
    }
}

/// Each tick, whatever else the menu does: ends a fade that is over.
pub fn fade_tick() {
    finish_fade(&mut state());
}

pub fn idle() -> bool {
    let mut s = state();
    if let Some(at) = s.parked {
        if retire_parked(s.keep_warm, at.elapsed(), crate::nui::has_page(OWNER)) {
            retire(&mut s);
        } else {
            return crate::nui::page_ready(OWNER);
        }
    }
    false
}
pub fn enqueue(route: String, token: u64, payload: Value) {
    let mut s = state();
    if s.activated && s.calls.len() < 12 {
        s.calls.push_back((route, token, payload));
    } else {
        crate::nui::reply(
            OWNER,
            token,
            Err("The server browser is closed or busy.".into()),
        );
    }
}
pub fn calls() -> VecDeque<(String, u64, Value)> {
    std::mem::take(&mut state().calls)
}

/// For working on the page without a build: `directory-dev.txt` in the mod's
/// data folder holds the absolute path of a folder to read the page from.
/// Only the page's own file names are read there; a missing one stays built
/// in. A change to any of them loads the page again, open or not.
mod dev {
    use std::{
        path::{Path, PathBuf},
        sync::Mutex,
        time::{Duration, Instant, SystemTime},
    };
    pub const FILE: &str = "directory-dev.txt";
    const EVERY: Duration = Duration::from_millis(500);
    struct Watch {
        folder: Option<PathBuf>,
        seen: Vec<Option<(SystemTime, u64)>>,
        at: Option<Instant>,
    }
    static WATCH: Mutex<Watch> = Mutex::new(Watch {
        folder: None,
        seen: Vec::new(),
        at: None,
    });

    /// The most `FILE` or a page file may hold: one larger is not read.
    const FILE_MOST: u64 = 4 * 1024;
    const PAGE_FILE_MOST: u64 = 4 * 1024 * 1024;

    fn folder_in(data: &Path) -> Option<PathBuf> {
        let file = data.join(FILE);
        if std::fs::metadata(&file).ok()?.len() > FILE_MOST {
            return None;
        }
        let folder = PathBuf::from(std::fs::read_to_string(file).ok()?.trim());
        (on_this_pc(&folder) && folder.is_dir()).then_some(folder)
    }

    /// A full path on one of this PC's drives: not a share on the network
    /// (`\\host\share`), a device, or a path that only means something
    /// from where the game happens to run.
    pub(super) fn on_this_pc(folder: &Path) -> bool {
        #[cfg(windows)]
        {
            use std::path::{Component, Prefix};
            folder.is_absolute()
                && matches!(
                    folder.components().next(),
                    Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
                )
        }
        #[cfg(not(windows))]
        folder.is_absolute()
    }
    fn stamps(folder: &Path) -> Vec<Option<(SystemTime, u64)>> {
        super::menu_assets::FILES
            .iter()
            .map(|(name, _, _)| {
                let meta = std::fs::metadata(folder.join(name)).ok()?;
                Some((meta.modified().ok()?, meta.len()))
            })
            .collect()
    }
    /// True when the page should load again: the folder or a file in it changed.
    pub fn changed(data: &Path) -> bool {
        let mut w = WATCH.lock().unwrap_or_else(|e| e.into_inner());
        if w.at.is_some_and(|at| at.elapsed() < EVERY) {
            return false;
        }
        w.at = Some(Instant::now());
        let folder = folder_in(data);
        let seen = folder.as_deref().map(stamps).unwrap_or_default();
        if folder == w.folder && seen == w.seen {
            return false;
        }
        w.folder = folder;
        w.seen = seen;
        true
    }
    #[cfg(test)]
    pub fn reset_clock() {
        WATCH.lock().unwrap_or_else(|e| e.into_inner()).at = None;
    }
    pub fn live() -> bool {
        WATCH
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .folder
            .is_some()
    }
    /// The built-in files, with those found in the folder in their place.
    pub fn overlay(assets: &mut std::collections::BTreeMap<String, Vec<u8>>) {
        let Some(folder) = WATCH
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .folder
            .clone()
        else {
            return;
        };
        for (name, bytes) in assets.iter_mut() {
            let path = folder.join(name);
            if std::fs::metadata(&path).is_ok_and(|meta| meta.len() <= PAGE_FILE_MOST)
                && let Ok(found) = std::fs::read(path)
            {
                *bytes = found;
            }
        }
    }
}

/// Every tick: with a page folder named (see [`dev`]), a changed file loads
/// the page again. Without one this only looks for the file twice a second.
#[cfg(test)]
fn dev_reset_clock() {
    dev::reset_clock();
}

pub fn watch(data: &std::path::Path) -> Option<&'static str> {
    if dev::changed(data) {
        let note = if dev::live() {
            "menu: F8 page loaded from the folder in directory-dev.txt"
        } else {
            "menu: F8 page back to the built-in files"
        };
        let mut s = state();
        if s.mounted {
            let warm = s.keep_warm;
            retire(&mut s);
            // A preloaded page is loaded again at once; an open one by the menu.
            if warm && mount(&mut s).is_ok() {
                s.parked = Some(Instant::now());
            }
        }
        return Some(note);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn the_page_folder_is_on_this_pc_only() {
        let ok = |p: &str| dev::on_this_pc(std::path::Path::new(p));
        assert!(ok(r"C:\dev\directory"));
        assert!(ok(r"\\?\C:\dev\directory"));
        assert!(!ok(r"\\host\share\directory"), "a network share");
        assert!(!ok(r"\\?\UNC\host\share\directory"));
        assert!(!ok(r"\\.\pipe\directory"), "a device");
        assert!(!ok(r"directory"), "relative");
        assert!(!ok(r"\directory"), "no drive");
    }

    #[test]
    fn a_big_model_goes_in_parts_that_each_fit() {
        let small =
            serde_json::json!({"type":"sixm-directory","servers":[{"name":"a"}],"history":[]});
        assert_eq!(model_messages(&small), vec![small.clone()]);
        let row = |i: usize| serde_json::json!({"id":format!("{i:024}"),"name":"😎\"".repeat(30),"description":"x".repeat(500),"favourite":true,"ping":20});
        let big = serde_json::json!({"type":"sixm-directory","servers":(0..48).map(row).collect::<Vec<_>>(),"history":vec!["h".repeat(200); 20]});
        assert!(
            size(&big) > 32 * 1024,
            "48 servers and the rest no longer fit in one"
        );
        let parts = model_messages(&big);
        assert_eq!(parts[0]["type"], "sixm-directory-start");
        assert!(parts.iter().all(|p| size(p) <= 32 * 1024));
        let sent: usize = parts[1..]
            .iter()
            .map(|p| p["servers"].as_array().unwrap().len())
            .sum();
        assert_eq!(sent, 48);
        assert!(parts[1..].iter().rev().skip(1).all(|p| p["done"] == false));
        assert_eq!(parts.last().unwrap()["done"], true);
    }
    #[test]
    fn a_named_folder_replaces_only_the_page_files_it_has_and_a_change_is_seen() {
        let data = tempfile::tempdir().unwrap();
        let page = tempfile::tempdir().unwrap();
        let wait = || dev_reset_clock();
        assert!(!dev::changed(data.path()), "nothing named, nothing changes");
        std::fs::write(page.path().join("night.css"), "body{}").unwrap();
        std::fs::write(page.path().join("other.js"), "not ours").unwrap();
        std::fs::write(
            data.path().join(dev::FILE),
            format!("{}\n", page.path().display()),
        )
        .unwrap();
        wait();
        assert!(dev::changed(data.path()), "the folder is picked up");
        let mut files = menu_assets::bundle();
        dev::overlay(&mut files);
        assert_eq!(files["night.css"], b"body{}");
        assert_eq!(
            files["index.html"],
            menu_assets::file("index.html").unwrap().0
        );
        assert!(
            !files.contains_key("other.js"),
            "only the page's own names are read"
        );
        wait();
        assert!(!dev::changed(data.path()));
        std::fs::write(page.path().join("night.css"), "body{color:red}").unwrap();
        wait();
        assert!(dev::changed(data.path()), "an edit is seen");
        std::fs::remove_file(data.path().join(dev::FILE)).unwrap();
        wait();
        assert!(
            dev::changed(data.path()),
            "and so is going back to the built-in page"
        );
        let mut files = menu_assets::bundle();
        dev::overlay(&mut files);
        assert_eq!(
            files["night.css"],
            menu_assets::file("night.css").unwrap().0
        );
    }
    #[test]
    fn healthy_preload_survives_quiet_play_but_dead_page_never_lingers() {
        let elapsed = Duration::from_secs(90);
        assert!(!retire_parked(true, elapsed, true));
        assert!(retire_parked(true, elapsed, false));
        assert!(retire_parked(false, elapsed, true));
        assert!(!retire_parked(false, Duration::from_secs(10), true));
    }
}
