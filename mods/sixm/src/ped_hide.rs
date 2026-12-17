//! `ped.hide`: our own player out of sight on their own screen, for a script
//! that shows someone else in their place (a character screen). Hidden, they
//! are held still and nothing runs into them: a body nobody sees would walk
//! about, or be in the way of the one who stands there.
//!
//! Asked per resource, and given back when it stops or fails to start. The
//! game is told once, then once a second, as a respawn or a teleport undoes it.

use std::collections::BTreeSet;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use larp_mod_api::{Args, Guid, Mod, game, natives as n};

use crate::world;

const AGAIN: Duration = Duration::from_secs(1);

struct Hide {
    asked: BTreeSet<String>,
    /// Who is hidden, and when the game was last told.
    hidden: Option<(Guid, Instant)>,
}

static HIDE: Mutex<Hide> = Mutex::new(Hide { asked: BTreeSet::new(), hidden: None });

fn hide() -> MutexGuard<'static, Hide> {
    HIDE.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, PartialEq)]
enum Do {
    Nothing,
    Hide(Guid),
    Show(Guid),
}

impl Hide {
    /// What to tell the game now: `me` is our player where they may be hidden
    /// (on foot, alive, not being moved), else none.
    fn next(&mut self, me: Option<Guid>, now: Instant) -> Do {
        let wanted = me.filter(|_| !self.asked.is_empty());
        match (self.hidden, wanted) {
            (Some((g, _)), w) if w != Some(g) => {
                self.hidden = None;
                Do::Show(g)
            }
            (Some((_, told)), _) if now.saturating_duration_since(told) < AGAIN => Do::Nothing,
            (_, Some(g)) => {
                self.hidden = Some((g, now));
                Do::Hide(g)
            }
            (_, None) => Do::Nothing,
        }
    }
}

/// `ped.hide(on)` from `owner`'s script.
pub(crate) fn ask(owner: &str, on: bool) {
    let mut h = hide();
    if on { h.asked.insert(owner.to_owned()); } else { h.asked.remove(owner); }
}

/// `owner` stopped, or failed to start.
pub(crate) fn release(owner: &str) {
    ask(owner, false);
}

pub(crate) fn tick(m: &Mod) {
    {
        let h = hide();
        if h.asked.is_empty() && h.hidden.is_none() {
            return;
        }
    }
    // A teleport holds the player itself and lets go at its end.
    if crate::tp::pending() {
        return;
    }
    let me = game::player_ped(m)
        .filter(|&g| game::in_any_vehicle(m, g) == Some(false) && !world::is_dead(m, g));
    let what = hide().next(me, Instant::now());
    tell(m, what);
}

fn tell(m: &Mod, what: Do) {
    let (ped, on) = match what {
        Do::Nothing => return,
        Do::Hide(g) => (g, false),
        Do::Show(g) => (g, true),
    };
    // Gone, or our own body while we play another: that one stays hidden.
    if on && (world::existence(m, ped) == Some(false) || crate::skin::is_own(ped)) {
        return;
    }
    m.call(n::SET_ENTITY_VISIBLE, &Args::new().guid(ped).bool(on).bool(false));
    m.call(n::SET_ENTITY_COLLISION, &Args::new().guid(ped).bool(on).bool(on));
    m.call(n::FREEZE_ENTITY_POSITION, &Args::new().guid(ped).bool(!on));
}

/// Sixm unloading: nobody stays hidden.
pub(crate) fn unload(m: &Mod) {
    let was = {
        let mut h = hide();
        h.asked.clear();
        h.hidden.take()
    };
    if let Some((g, _)) = was {
        tell(m, Do::Show(g));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: Guid = Guid { low: 1, high: 1 };
    const OTHER: Guid = Guid { low: 2, high: 1 };

    fn asked(by: &[&str]) -> Hide {
        Hide { asked: by.iter().map(|s| s.to_string()).collect(), hidden: None }
    }

    #[test]
    fn hidden_while_anyone_asks_and_told_again_each_second() {
        let (mut h, t) = (asked(&["shop", "faces"]), Instant::now());
        assert_eq!(h.next(Some(ME), t), Do::Hide(ME));
        assert_eq!(h.next(Some(ME), t), Do::Nothing);
        assert_eq!(h.next(Some(ME), t + AGAIN), Do::Hide(ME));
        h.asked.remove("shop");
        assert_eq!(h.next(Some(ME), t + AGAIN), Do::Nothing);
        h.asked.remove("faces");
        assert_eq!(h.next(Some(ME), t + AGAIN), Do::Show(ME));
        assert_eq!(h.next(Some(ME), t + AGAIN), Do::Nothing);
    }

    #[test]
    fn shown_when_they_die_or_drive_and_another_body_is_hidden_in_turn() {
        let (mut h, t) = (asked(&["faces"]), Instant::now());
        assert_eq!(h.next(None, t), Do::Nothing);
        assert_eq!(h.next(Some(ME), t), Do::Hide(ME));
        assert_eq!(h.next(None, t), Do::Show(ME));
        assert_eq!(h.next(Some(ME), t), Do::Hide(ME));
        assert_eq!(h.next(Some(OTHER), t), Do::Show(ME));
        assert_eq!(h.next(Some(OTHER), t), Do::Hide(OTHER));
    }
}
