//! The phone in the player's hand, as the MOBILE natives report it. Read
//! only for the player: nothing here writes to the player's phone.
//! `gamephone held put|task|create|destroy <#id>` try the setters on a ped
//! made with `spawn`/`clone` (research, before they go on other players'
//! copies).
//!
//! Each tick the player's phone state is read once and kept, for scripts
//! (`phone.state()`, the `phone_state` event). `gamephone held` reads every
//! phone native once, and `gamephone held log on` logs them on each change:
//! the probe the state names below came from.
//!
//! The state, one live run on build 194 (on foot, offline, 2026-12-16): -1
//! no phone in hand, 9 out on the home screen or an app's screen, 13 the
//! camera, 5 putting it away after back, 0 then 4 (about 2 s later) a call
//! from Contacts until it ended. A second run (2026-12-17) also gave 14,
//! between the camera and away. Other numbers may come: they have no name.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use larp_mod_api::{Guid, Mod, game, script::mobile};

/// What the natives say about one ped's phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Held {
    pub state: Option<i32>,
    pub active: Option<bool>,
    pub mode: Option<i32>,
    pub model: Option<u64>,
    pub can_use: Option<bool>,
    pub can_camera: Option<bool>,
    pub lens: Option<i32>,
    pub filter: Option<i32>,
}

static LOGGING: AtomicBool = AtomicBool::new(false);
static LAST: Mutex<Option<Held>> = Mutex::new(None);

/// No state read yet (no player, or the native could not be called).
const UNKNOWN: i64 = i64::MIN;
/// The player's phone state as last read.
static NOW: AtomicI64 = AtomicI64::new(UNKNOWN);
/// The state scripts were last told of.
static TOLD: AtomicI64 = AtomicI64::new(UNKNOWN);

/// A state's name, for the numbers seen in the game.
pub fn name(state: i32) -> Option<&'static str> {
    match state {
        -1 => Some("away"),
        9 => Some("home"),
        13 => Some("camera"),
        5 | 14 => Some("closing"),
        0 => Some("calling"),
        4 => Some("call"),
        _ => None,
    }
}

/// The player's phone state as last read: None before the first read.
pub fn state() -> Option<i32> {
    match NOW.load(Ordering::Acquire) {
        UNKNOWN => None,
        v => Some(v as i32),
    }
}

/// What to tell scripts, from the state they were told and the state now:
/// the new state when it changed. The first state read is not a change.
fn change(told: i64, now: i64) -> (i64, Option<i32>) {
    if now == UNKNOWN || now == told {
        (told, None)
    } else if told == UNKNOWN {
        (now, None)
    } else {
        (now, Some(now as i32))
    }
}

/// The state, once each time it changed since the last call (for the
/// `phone_state` event).
pub fn take_change() -> Option<i32> {
    let (told, new) = change(TOLD.load(Ordering::Acquire), NOW.load(Ordering::Acquire));
    TOLD.store(told, Ordering::Release);
    new
}

/// The state as if read from the game (tests of the script functions).
#[cfg(test)]
pub fn set_read(state: Option<i32>) {
    NOW.store(state.map_or(UNKNOWN, i64::from), Ordering::Release);
}

/// Another ped's phone: only the natives that take any ped (the mode and
/// the camera's are read from the player's own phone parts).
fn read_ped(m: &Mod, ped: Guid) -> Held {
    Held {
        state: mobile::get_mobile_phone_state_for_ped(m, ped),
        active: mobile::is_ped_mobile_phone_active(m, ped),
        mode: None,
        model: mobile::get_mobile_phone_model_for_ped(m, ped),
        can_use: None,
        can_camera: None,
        lens: None,
        filter: None,
    }
}

fn read(m: &Mod) -> Option<Held> {
    let ped = game::player_ped(m)?;
    Some(Held {
        state: mobile::get_mobile_phone_state_for_ped(m, ped),
        active: mobile::is_ped_mobile_phone_active(m, ped),
        mode: mobile::get_player_mobile_phone_mode(m, ped),
        model: mobile::get_mobile_phone_model_for_ped(m, ped),
        can_use: mobile::can_ped_use_mobile_phone(m, ped),
        can_camera: mobile::can_ped_use_phone_camera(m, ped),
        lens: mobile::get_cell_cam_lens_index(m, ped),
        filter: mobile::get_cell_cam_filter_index(m, ped),
    })
}

fn show<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map_or_else(|| "?".into(), |v| v.to_string())
}

pub fn line(h: &Held) -> String {
    format!(
        "phone held: state {} active {} mode {} model {} can_use {} can_camera {} lens {} filter {}",
        show(h.state),
        show(h.active),
        show(h.mode),
        h.model.map_or_else(|| "?".into(), |v| format!("{v:016x}")),
        show(h.can_use),
        show(h.can_camera),
        show(h.lens),
        show(h.filter),
    )
}

/// Each tick: the state for scripts, and while logging a line in the log
/// when anything changed.
pub fn tick(m: &Mod) {
    if let Some(s) = game::player_ped(m).and_then(|p| mobile::get_mobile_phone_state_for_ped(m, p))
    {
        NOW.store(i64::from(s), Ordering::Release);
    }
    if !LOGGING.load(Ordering::Acquire) {
        return;
    }
    let Some(now) = read(m) else { return };
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if *last != Some(now) {
        *last = Some(now);
        m.log(&line(&now));
    }
}

/// The state sent to others: the phone while it is out, in a state the
/// network carries (larp-net reads no other).
pub fn wire(state: i32) -> Option<i8> {
    i8::try_from(state).ok().filter(|s| larp_net::proto::phone_state_known(*s))
}

/// What brings another player's copy to their phone state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyAct {
    /// Make a phone in their hand in this state (a ped's state is only
    /// taken once it has a phone: 2026-12-17, on a clone).
    Create(i8),
    /// Their phone, already out, to another state.
    Put(i8),
    /// Put it away (state -1 does not, on a clone).
    Destroy,
}

/// From the state put on the copy to the one its player is in. A copy
/// without a phone is not made one only to put it away (5, 14).
pub fn copy_act(put: Option<i8>, want: Option<i8>) -> Option<CopyAct> {
    match (put, want) {
        (None, Some(5 | 14)) => None,
        (None, Some(s)) => Some(CopyAct::Create(s)),
        (Some(p), Some(s)) if p != s => Some(CopyAct::Put(s)),
        (Some(_), None) => Some(CopyAct::Destroy),
        _ => None,
    }
}

/// While `gamephone held log on`: what was done to a copy's phone, and the
/// state the game reads on it after.
pub fn copy_log(m: &Mod, ped: Guid, what: &str, read: Option<i32>) {
    if LOGGING.load(Ordering::Acquire) {
        m.log(&format!("phone copy {ped}: {what}; reads {}", show(read)));
    }
}

/// The model of the player's own phone (each the same in free roam).
fn phone_model(m: &Mod) -> u64 {
    game::player_ped(m)
        .and_then(|p| mobile::get_mobile_phone_model_for_ped(m, p))
        .filter(|&v| v != 0)
        .unwrap_or(PHONE_MODEL)
}

/// The phone model read in the game on build 194.
const PHONE_MODEL: u64 = 0x27FF_07A6_69B1_98F4;

/// Does `act` on `ped`: whether the native was called.
pub fn act_on(m: &Mod, ped: Guid, act: CopyAct) -> bool {
    match act {
        CopyAct::Create(s) => {
            mobile::create_mobile_phone_for_ped(m, ped, 0, i32::from(s), 0.0, false, phone_model(m), false)
        }
        CopyAct::Put(s) => mobile::set_mobile_phone_state_for_ped(m, ped, i32::from(s)),
        CopyAct::Destroy => mobile::destroy_mobile_phone_for_ped(m, ped, false, false),
    }
    .is_some()
}

/// Research on another ped: `put <state>`, `task <state>`, `create <state>`,
/// `destroy`, or nothing to read its phone.
pub fn on_ped(m: &Mod, ped: Guid, args: &[&str]) -> Result<String, String> {
    let state = |w: Option<&&str>| -> Result<i32, String> {
        w.ok_or("give a state")?.parse().map_err(|_| "state: a number".to_string())
    };
    let done = match args {
        [] => None,
        ["put", s] => Some(mobile::set_mobile_phone_state_for_ped(m, ped, state(Some(s))?)),
        ["task", s] => Some(mobile::set_mobile_phone_task_state_for_ped(m, ped, state(Some(s))?, false, 0.0)),
        ["create", s] => {
            Some(mobile::create_mobile_phone_for_ped(m, ped, 0, state(Some(s))?, 0.0, false, phone_model(m), false))
        }
        ["destroy"] => Some(mobile::destroy_mobile_phone_for_ped(m, ped, false, false)),
        _ => return Err("gamephone held <#id> [put <state>|task <state>|create <state>|destroy]".into()),
    };
    if done == Some(None) {
        return Err("the native was not called".into());
    }
    let h = read_ped(m, ped);
    Ok(format!("{}{}", if done.is_some() { "done; " } else { "" }, line(&h)))
}

/// `gamephone held [log on|off]`.
pub fn command(m: &Mod, args: &[&str]) -> Result<String, String> {
    match args {
        [] => read(m).map(|h| line(&h)).ok_or_else(|| "no player".into()),
        ["log", on @ ("on" | "off")] => {
            LOGGING.store(*on == "on", Ordering::Release);
            *LAST.lock().unwrap_or_else(|e| e.into_inner()) = None;
            Ok(format!("phone held: changes to the log {on}"))
        }
        _ => Err("gamephone held [log on|off]".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_state_is_no_change_and_each_new_one_is_told_once() {
        assert_eq!(change(UNKNOWN, UNKNOWN), (UNKNOWN, None));
        assert_eq!(change(UNKNOWN, -1), (-1, None));
        assert_eq!(change(-1, -1), (-1, None));
        assert_eq!(change(-1, 9), (9, Some(9)));
        assert_eq!(change(9, 9), (9, None));
        assert_eq!(change(9, UNKNOWN), (9, None));
        assert_eq!(change(9, 13), (13, Some(13)));
    }

    #[test]
    fn a_copy_is_made_a_phone_then_put_then_has_it_destroyed() {
        assert_eq!(copy_act(None, None), None);
        assert_eq!(copy_act(None, Some(9)), Some(CopyAct::Create(9)));
        assert_eq!(copy_act(Some(9), Some(9)), None);
        assert_eq!(copy_act(Some(9), Some(13)), Some(CopyAct::Put(13)));
        assert_eq!(copy_act(Some(13), None), Some(CopyAct::Destroy));
        // Closing: put on a phone that is out, never made for it.
        assert_eq!(copy_act(None, Some(5)), None);
        assert_eq!(copy_act(None, Some(14)), None);
        assert_eq!(copy_act(Some(9), Some(5)), Some(CopyAct::Put(5)));
        // Sent: the states the network carries, never away.
        assert_eq!(wire(-1), None);
        assert_eq!(wire(9), Some(9));
        assert_eq!(wire(14), Some(14));
        assert_eq!(wire(7), None);
        assert_eq!(wire(300), None);
    }

    #[test]
    fn names_only_for_the_states_seen() {
        assert_eq!(name(-1), Some("away"));
        assert_eq!(name(9), Some("home"));
        assert_eq!(name(13), Some("camera"));
        assert_eq!(name(4), Some("call"));
        assert_eq!(name(14), Some("closing"));
        assert_eq!(name(7), None);
    }
}
