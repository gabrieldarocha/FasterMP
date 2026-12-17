//! Pause/map application state. Observe the title's UI registry, never game input.
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

const MAP: u32 = 0x8646_b488; // joaat("map")
const PAUSE: u32 = 0x01c4_6ad2; // joaat("pause_menu")
const MAX_APPS: usize = 256;
const STEP: Duration = Duration::from_millis(25);
const BRIDGE: Duration = Duration::from_millis(250);

#[derive(Debug, Default, Clone, Copy, Eq, PartialEq)]
enum App {
    #[default]
    Unknown,
    Missing,
    Phase(u8),
}
type Apps = [App; 2];

fn entry(rows: &[u8], key: u32) -> Option<u64> {
    if rows.len() % 16 != 0 { return None; }
    let (mut lo, mut hi) = (0usize, rows.len() / 16);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let row = &rows[mid * 16..][..16];
        let hash = u32::from_le_bytes(row[..4].try_into().ok()?);
        match hash.cmp(&key) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => return Some(u64::from_le_bytes(row[8..].try_into().ok()?)),
        }
    }
    None
}

#[derive(Default)]
struct Monitor {
    last_poll: Option<Instant>,
    last_visible: Option<Instant>,
    apps: Apps,
    hidden: bool,
    edges: u64,
}
impl Monitor {
    fn observe(&mut self, now: Instant, apps: Apps) {
        self.apps = apps;
        self.last_poll = Some(now);
        if apps.contains(&App::Phase(2)) { self.last_visible = Some(now); }
        // Keep the overlays down across a short inter-page gap. Never interpret an
        // unverified phase as visible; loss of evidence cannot hide chat forever.
        let hidden = self.last_visible.is_some_and(|t| now.saturating_duration_since(t) < BRIDGE);
        if hidden && !self.hidden { self.edges = self.edges.saturating_add(1); }
        self.hidden = hidden;
    }
}

static MONITOR: LazyLock<Mutex<Monitor>> = LazyLock::new(|| Mutex::new(Monitor::default()));
/// Whether the pause menu or the map is up.
pub(crate) fn open() -> bool {
    let mut m = MONITOR.lock().unwrap_or_else(|p| p.into_inner());
    let now = Instant::now();
    if m.last_poll.is_none_or(|t| now.saturating_duration_since(t) >= STEP) {
        m.observe(now, sample().unwrap_or_default());
    }
    m.hidden
}
/// Unlike chat visibility, control ownership requires positive evidence
/// on this tick. Do not assume a missing registry or transitional page is safe.
#[cfg(windows)]
pub(crate) fn driving_clear() -> bool {
    let Some(apps) = sample() else { return false; };
    let Ok(mut m) = MONITOR.try_lock() else { return false; };
    m.observe(Instant::now(), apps);
    !m.hidden && apps.iter().all(|a| matches!(a, App::Phase(0 | 1)))
}
pub(crate) fn report() -> String {
    let m = MONITOR.lock().unwrap_or_else(|p| p.into_inner());
    format!("map or pause menu open {} (map {:?}, pause {:?}, opened {} times)", m.hidden, m.apps[0], m.apps[1], m.edges)
}

#[cfg(not(windows))]
fn sample() -> Option<Apps> { None }

#[cfg(windows)]
fn sample() -> Option<Apps> {
    use std::sync::OnceLock;
    unsafe extern "system" {
        fn ReadProcessMemory(process: isize, at: *const u8, out: *mut u8, size: usize, got: *mut usize) -> i32;
    }
    fn copy(at: usize, out: &mut [u8]) -> Option<()> {
        if out.is_empty() { return Some(()); }
        if at < 0x10000 || at.checked_add(out.len()).is_none() { return None; }
        let mut got = 0;
        // SAFETY: copy from our own process into this slice. Stale/unmapped addresses fail.
        let ok = unsafe { ReadProcessMemory(-1, at as *const u8, out.as_mut_ptr(), out.len(), &mut got) };
        (ok != 0 && got == out.len()).then_some(())
    }
    fn bytes<const N: usize>(at: usize) -> Option<[u8; N]> {
        let mut b = [0; N];
        copy(at, &mut b)?;
        Some(b)
    }
    fn ptr(at: usize) -> Option<usize> { usize::try_from(u64::from_le_bytes(bytes(at)?)).ok() }
    const GET: usize = 0x4df8430;
    static BASE: OnceLock<Option<usize>> = OnceLock::new();
    let base = (*BASE.get_or_init(|| {
        let b = crate::pool::title()?;
        // Registry singleton, table layout and both actual call-site keys, default accessor and phase.
        let guards: &[(usize, &[u8])] = &[
            (0x4ec8b50, &[0x48,0x8b,5,0x81,0x20,0xad,4,0xc3]),
            (0x4ec8a8e, &[0x0f,0xb7,0x50,0x28,0x48,0x8b,0x48,0x20,0x41,0xb8,0x88,0xb4,0x46,0x86]),
            (0x49fdb82, &[0x0f,0xb7,0x50,0x28,0x48,0x8b,0x48,0x20,0x41,0xb8,0xd2,0x6a,0xc4,1]),
            (GET, &[0x48,0x8d,0x41,0x18,0xc3]),
            (0x555be07, &[0x48,0x83,0xc1,0x18,0x0f,0xb6,0x49,0x22]),
            (0x5229600, &[0x80,0xf9,2,0x0f,0x94,0xc0,0xc3]),
        ];
        guards.iter().all(|&(at, expected)| {
            let mut buf = [0; 16];
            let dst = &mut buf[..expected.len()];
            copy(b + at, dst).is_some() && dst == expected
        }).then_some(b)
    }))?;
    let root = ptr(base + 0x999abd8)?;
    if root < 0x10000 { return None; }
    let header_addr = root.checked_add(0x20)?;
    let header: [u8; 10] = bytes(header_addr)?;
    let table = usize::try_from(u64::from_le_bytes(header[..8].try_into().ok()?)).ok()?;
    let count = usize::from(u16::from_le_bytes(header[8..].try_into().ok()?));
    if count > MAX_APPS { return None; }
    let mut rows = [0u8; 16 * MAX_APPS];
    let rows = &mut rows[..count * 16];
    copy(table, rows)?;
    let apps = [MAP, PAUSE].map(|key| {
        let Some(obj) = entry(rows, key).and_then(|v| usize::try_from(v).ok()).filter(|&v| v != 0) else { return App::Missing };
        let phase = || {
            let vt = ptr(obj)?;
            if ptr(vt.checked_add(0x28)?)? != base + GET { return None; }
            Some(bytes::<1>(obj.checked_add(0x18 + 0x22)?)?[0])
        };
        phase().map_or(App::Unknown, App::Phase)
    });
    // A page switch can exchange the backing table; do not apply its stale state.
    (bytes::<10>(header_addr)? == header && ptr(base + 0x999abd8)? == root).then_some(apps)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sorted_entry_lookup_is_bounded_and_exact() {
        let mut rows = vec![];
        for (k, p) in [(1u32, 123u64), (PAUSE, 345), (MAP, 678)] {
            rows.extend(k.to_le_bytes()); rows.extend([0;4]); rows.extend(p.to_le_bytes());
        }
        assert_eq!(entry(&rows, MAP), Some(678));
        assert_eq!(entry(&rows, PAUSE), Some(345));
        assert_eq!(entry(&rows, MAP - 1), None);
        assert_eq!(entry(&rows, u32::MAX), None);
        assert_eq!(entry(&rows[1..], MAP), None);
        assert_eq!(entry(&[], 0), None);
    }
    #[test]
    fn either_page_hides_and_unsupported_state_recovers() {
        let t = Instant::now();
        let mut m = Monitor::default();
        m.observe(t, [App::Phase(1), App::Unknown]); assert!(!m.hidden);
        m.observe(t, [App::Phase(2), App::Missing]); assert!(m.hidden);
        m.observe(t + STEP, [App::Missing, App::Missing]); assert!(m.hidden);
        m.observe(t + 2*STEP, [App::Missing, App::Phase(2)]); assert!(m.hidden);
        m.observe(t + 2*STEP + BRIDGE, [App::Unknown; 2]); assert!(!m.hidden);
        assert_eq!(m.edges, 1);
    }
}

#[cfg(test)]
mod chat_tests {
    // Exercise the actual resource, not a second implementation of its key handling.
    fn chat(browser: bool) -> mlua::Lua {
        let lua = mlua::Lua::new();
        lua.globals().set("browser", browser).unwrap();
        lua.load(r#"
            t=0; key=""; buf=""; over=false; cap=false; text=false; focused=false
            sent={}; hooks={}; callbacks={}
            function now() t+=0.3; return t end
            function on(k,f) hooks[k]=f end
            function register_command() end
            net={on=function()end,emit=function(k,v)table.insert(sent,v)end}
            function execute(v)table.insert(sent,v)end
            function IsTitleOverlayOpen() return over end
            function IsNuiReady() return browser end
            function IsNuiFocused() return focused end
            function SetNuiFocus(k) focused=k;return true end
            function SetNuiFocusKeepInput() end
            function SendNUIMessage(v) view=v; return true end
            function RegisterNUICallback(k,f) callbacks[k]=f end
            input={pressed=function(k)return k==key end,capture=function(v)cap=v end,
                   text=function(v)text=v end,typed=function()local v=buf;buf="";return v end}
            ui={show=function() shown=true end,hide=function() shown=false end}
            function tick(k) key=k or "";hooks.tick();key="" end
        "#).exec().unwrap();
        lua.load(include_str!("../../../apps/sixm-server/resources/chat/client.luau")).exec().unwrap();
        lua
    }
    #[test]
    fn native_pause_preserves_edit_without_focus_or_submission() {
        let lua=chat(false);
        lua.load(r#"
            tick("t"); assert(cap and text)
            buf="draft 42"; tick()
            over=true; tick("enter"); assert(not cap and not text and not shown and #sent==0)
            tick("t"); assert(not cap and #sent==0)
            over=false; tick(); assert(not cap and #sent==0)
            tick("t"); assert(cap and text)
            tick("enter"); assert(not cap and #sent==1 and sent[1]=="draft 42")
        "#).exec().unwrap();
    }
    #[test]
    fn web_draft_identity_survives_pause_but_queued_callbacks_do_not() {
        let lua=chat(true);
        lua.load(r#"
            tick("t"); local first=view; assert(first.open and focused)
            over=true; tick(); over=false; tick()
            assert(not view.open and not focused and #sent==0)
            tick("t"); assert(view.edit==first.edit and view.session~=first.session)
            local cb=callbacks["server-chat"]
            cb({action="send",text="/clear",session=first.session},function(r) assert(not r.ok) end)
            assert(focused and #sent==0)
            cb({action="send",text="draft 42",session=view.session},function(r) assert(r.ok) end)
            tick(); tick("t"); assert(view.edit~=first.edit and #sent==1 and sent[1]=="draft 42")
        "#).exec().unwrap();
    }
    /// The chat with Spawn on the key `spawn` and the controller `pad`
    /// (Accept on A), and the game's tests of what reaches past a box: a
    /// function key, or a controller shortcut held with LB or RB.
    fn chat_with_spawn_on_pad(spawn: &str, pad: &str) -> mlua::Lua {
        let lua = chat(false);
        lua.globals().set("spawn_key", spawn).unwrap();
        lua.globals().set("spawn_pad", pad).unwrap();
        lua.load(
            r#"
            local binds={chat="t",spawn=spawn_key}
            local pads={spawn=spawn_pad,accept="a"}
            button=""
            input.action_pad_pressed=function(id) return pads[id]~=nil and pads[id]==button end
            input.action_pressed=function(id)
                return (binds[id]~=nil and binds[id]==key) or input.action_pad_pressed(id)
            end
            input.action_types_nothing=function(id,pad)
                if pad then return (pads[id] or ""):match("^[lr]b%+")~=nil end
                return (binds[id] or ""):match("^f%d+$")~=nil
            end
            function press(b) button=b; hooks.tick(); button="" end
        "#,
        )
        .exec()
        .unwrap();
        lua
    }
    fn chat_with_spawn_on(spawn: &str) -> mlua::Lua {
        chat_with_spawn_on_pad(spawn, "lb+left")
    }
    #[test]
    fn a_controller_button_spawn_shares_with_accept_stays_the_boxs() {
        // Spawn and Accept both on A: A confirms the message.
        let lua = chat_with_spawn_on_pad("f3", "a");
        lua.load(
            r#"
            tick("t"); buf="draft"; tick()
            press("a"); assert(#sent==1 and sent[1]=="draft", "A opened the menu")
        "#,
        )
        .exec()
        .unwrap();
        // On LB + Left (it reaches the menu): the box steps aside, and F3
        // still does too.
        let lua = chat_with_spawn_on("f3");
        lua.load(
            r#"
            tick("t"); buf="draft"; tick()
            press("lb+left"); assert(not cap and not text and #sent==0)
            tick("t"); tick("f3"); assert(not cap and #sent==0)
        "#,
        )
        .exec()
        .unwrap();
    }
    #[test]
    fn a_spawn_key_that_types_stays_in_the_draft() {
        // Spawn bound to J: J is typed into the box, which stays open.
        let lua = chat_with_spawn_on("j");
        lua.load(
            r#"
            tick("t"); assert(cap and text)
            buf="dra"; tick()
            buf="j"; tick("j"); assert(cap and text, "the box stepped aside for J")
            tick("enter"); assert(#sent==1 and sent[1]=="draj")
        "#,
        )
        .exec()
        .unwrap();
    }
    #[test]
    fn f3_steps_the_box_aside_and_the_draft_comes_back() {
        let lua = chat_with_spawn_on("f3");
        lua.load(
            r#"
            tick("t"); buf="draft"; tick()
            tick("f3"); assert(not cap and not text and #sent==0)
            tick("t"); assert(cap and text)
            tick("enter"); assert(#sent==1 and sent[1]=="draft")
        "#,
        )
        .exec()
        .unwrap();
    }
    #[test]
    fn browser_submit_racing_pause_is_rejected_before_tick() {
        let lua=chat(true);
        lua.load(r#"
            tick("t"); assert(focused)
            over=true
            callbacks["server-chat"]({action="send",text="/clear"},function(r) assert(not r.ok) end)
            assert(not focused and #sent==0);tick()
            over=false;tick();assert(not focused and #sent==0)
        "#).exec().unwrap();
    }
    #[test]
    fn browser_callbacks_release_focus_before_replying() {
        let lua=chat(true);
        lua.load(r#"
            for _, action in {"close", "send", "spawn"} do
                tick("t"); assert(focused)
                local seen_focused
                callbacks["server-chat"](
                    {action=action,text="hi",session=view.session},
                    function(r) assert(r.ok); seen_focused = focused end
                )
                assert(seen_focused == false, action .. " replied while NUI focus was still active")
                tick()
            end
        "#).exec().unwrap();
    }
    #[test]
    fn web_chat_delivers_after_idle_and_post_close_echo_without_200ms_stall() {
        let lua=chat(true);
        lua.load(r#"
            net_handlers = {}
            sends = 0
            clock = 10.0
            function now() return clock end
            net.on = function(k, f) net_handlers[k] = f end
            local orig_send = SendNUIMessage
            function SendNUIMessage(v) sends += 1; return orig_send(v) end
        "#).exec().unwrap();
        // Reload resource with deterministic clock and net.on hook.
        lua.load(include_str!("../../../apps/sixm-server/resources/chat/client.luau")).exec().unwrap();
        lua.load(r#"
            -- Initial draw on idle at t=10.0
            tick(); assert(sends == 1)
            -- Idle poll at t=10.25 must not advance the 200 ms throttle.
            clock = 10.25; tick(); assert(sends == 1)
            -- A message arriving 16 ms later renders immediately.
            clock = 10.266
            net_handlers["chat:add"]({ text = "hello" })
            tick(); assert(sends == 2 and #view.lines == 1)
            -- Open, send+close, then receive the server echo 32 ms later:
            -- closing frame renders immediately AND the echo is not stalled 200 ms.
            clock = 11.0; tick("t"); assert(view.open and focused)
            local before_close = sends
            callbacks["server-chat"]({action="send",text="ping",session=view.session}, function(r) assert(r.ok) end)
            clock = 11.016; tick(); assert(not view.open and sends == before_close + 1)
            clock = 11.048
            net_handlers["chat:add"]({ text = "Me: ping" })
            tick(); assert(sends == before_close + 2 and #view.lines == 2)
        "#).exec().unwrap();
    }
}
