//! `screen.effect(name)` and `screen.filter(name, opts?)`: the game's own
//! screen effects (a blur, a tint, a flash) and its colour filters, played
//! for a client script.
//!
//! Each resource keeps its own effects (at most [`MOST_EFFECTS`]) and at most
//! one filter. The game shows one filter at a time, so the newest resource's
//! claim shows and the one under it comes back when it is let go. An effect
//! plays while any resource wants it and stops when none does.
//!
//! A request only records a claim. The runtime then compares what is wanted
//! with what it last told the game ([`Claims::plan`]) and calls the game for
//! the difference, so a script may ask every frame: nothing is called while
//! nothing changed. Claims go when the resource stops, fails to start or the
//! player leaves the server (see `resources.rs`).
//!
//! Only names seen working in the game are taken ([`EFFECTS`], [`FILTERS`]).

use std::collections::{BTreeMap, BTreeSet};

use larp_mod_api::{Mod, natives::graphics as native, script::graphics};

use crate::script_markers::joaat;

/// The most effects one resource may hold at once.
pub const MOST_EFFECTS: usize = 8;
/// The longest a filter's change may take, in milliseconds.
pub const MAX_MS: f64 = 10_000.0;

/// The game's effects seen changing the screen (each played for a few
/// seconds, then stopped). The game's data keeps only their hashes, so
/// scripts name them by hash. Others in the same file (the first two and the
/// last five) played without changing the screen and are not offered.
pub const EFFECTS: [u32; 12] = [
    0x9FCA3277, 0xBE516F85, 0x83B67A50, 0x712C553C, 0x1B9F0455, 0x6BE3A4F1, 0x0A3A61A0, 0x06705A0C,
    0x365A2BF1, 0x6F091D4E, 0x50B8E0AE, 0x8DAA5A90,
];

/// The game's colour filters seen working, by the game's own name. The first
/// three tint the screen; `timelapse_sleep` speeds the clouds up.
pub const FILTERS: [&str; 4] = [
    "POSTFX_DRUG_cokeGOOD",
    "MKU_drugtrip_intro",
    "Drug_Mandy_Spangled",
    "timelapse_sleep",
];

/// Why a request was not taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Not one of the names seen working.
    Unknown,
    /// The resource already holds [`MOST_EFFECTS`].
    TooMany,
}

impl Refused {
    pub fn why(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::TooMany => "too many",
        }
    }
}

/// An effect's hash, if it is one seen working. A script may pass a name
/// (the caller hashes it the way the game does) or the hash itself.
pub fn effect_hash(hash: u32) -> Result<u32, Refused> {
    if EFFECTS.contains(&hash) {
        Ok(hash)
    } else {
        Err(Refused::Unknown)
    }
}

/// A filter's hash from its name, if it is one seen working.
pub fn filter_hash(name: &str) -> Result<u32, Refused> {
    let hash = joaat(name);
    if FILTERS.iter().any(|f| joaat(f) == hash) {
        Ok(hash)
    } else {
        Err(Refused::Unknown)
    }
}

/// A filter as the game is asked for it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shown {
    pub hash: u32,
    /// 0 (none) to 1.
    pub strength: f32,
    /// Milliseconds to change to it.
    pub ms: u32,
}

#[derive(Clone, Copy, Debug)]
struct Held {
    shown: Shown,
    /// The start of the resource this was asked in (see `Shared::start_epoch`).
    epoch: u64,
}

/// What to ask the game for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Op {
    Play(u32),
    Stop(u32),
    Filter(Shown),
    ClearFilter,
}

/// Every resource's effects and filter, and what the game was last told.
#[derive(Default, Debug)]
pub struct Claims {
    effects: BTreeMap<String, Vec<(u32, u64)>>,
    /// Filters in the order they were taken, the shown one last.
    filters: Vec<(String, Held)>,
    playing: BTreeSet<u32>,
    filter: Option<Shown>,
}

impl Claims {
    /// `owner` wants the effect `hash` (one of [`EFFECTS`]) on the screen.
    /// Asking again for one it holds changes nothing.
    pub fn effect(&mut self, owner: &str, hash: u32, epoch: u64) -> Result<(), Refused> {
        effect_hash(hash)?;
        let mine = self.effects.entry(owner.to_owned()).or_default();
        if mine.iter().any(|(h, _)| *h == hash) {
            return Ok(());
        }
        if mine.len() >= MOST_EFFECTS {
            return Err(Refused::TooMany);
        }
        mine.push((hash, epoch));
        Ok(())
    }

    /// `owner` no longer wants `hash`, or any of its effects with none.
    pub fn effect_stop(&mut self, owner: &str, hash: Option<u32>) {
        match hash {
            Some(hash) => {
                if let Some(mine) = self.effects.get_mut(owner) {
                    mine.retain(|(h, _)| *h != hash);
                }
            }
            None => {
                self.effects.remove(owner);
            }
        }
        if self.effects.get(owner).is_some_and(Vec::is_empty) {
            self.effects.remove(owner);
        }
    }

    /// `owner` takes the filter `shown`. A new claim shows over the others;
    /// one `owner` already holds keeps its place and takes the new numbers.
    pub fn filter(&mut self, owner: &str, shown: Shown, epoch: u64) {
        match self.filters.iter_mut().find(|(o, _)| o == owner) {
            Some((_, held)) if held.shown == shown => {}
            Some((_, held)) => *held = Held { shown, epoch },
            None => self.filters.push((owner.to_owned(), Held { shown, epoch })),
        }
    }

    /// `owner` lets its filter go: the one under it, if any, shows.
    pub fn filter_release(&mut self, owner: &str) {
        self.filters.retain(|(o, _)| o != owner);
    }

    /// Everything `owner` holds goes.
    pub fn release(&mut self, owner: &str) {
        self.effects.remove(owner);
        self.filter_release(owner);
    }

    /// What `owner` took in the start `epoch` goes: a start handler that
    /// failed takes back what it did.
    pub fn roll_back(&mut self, owner: &str, epoch: u64) {
        if let Some(mine) = self.effects.get_mut(owner) {
            mine.retain(|(_, e)| *e != epoch);
        }
        if self.effects.get(owner).is_some_and(Vec::is_empty) {
            self.effects.remove(owner);
        }
        self.filters
            .retain(|(o, held)| o != owner || held.epoch != epoch);
    }

    /// Every claim goes (the player left the server, sixm unloads).
    pub fn clear(&mut self) {
        self.effects.clear();
        self.filters.clear();
    }

    /// Whether anything is held or still playing.
    #[cfg(test)]
    pub fn is_idle(&self) -> bool {
        self.effects.is_empty()
            && self.filters.is_empty()
            && self.playing.is_empty()
            && self.filter.is_none()
    }

    /// How many effects `owner` holds.
    #[cfg(test)]
    pub fn held_by(&self, owner: &str) -> usize {
        self.effects.get(owner).map_or(0, Vec::len)
    }

    /// The filter on the screen now, as wanted.
    pub fn wanted_filter(&self) -> Option<Shown> {
        self.filters.last().map(|(_, held)| held.shown)
    }

    /// The effects any resource wants.
    pub fn wanted_effects(&self) -> BTreeSet<u32> {
        self.effects.values().flatten().map(|(h, _)| *h).collect()
    }

    /// What to ask the game for so it shows what is wanted: stops first.
    /// Nothing once it does.
    pub fn plan(&self) -> Vec<Op> {
        let wanted = self.wanted_effects();
        let mut ops: Vec<Op> = self
            .playing
            .difference(&wanted)
            .map(|h| Op::Stop(*h))
            .collect();
        ops.extend(wanted.difference(&self.playing).map(|h| Op::Play(*h)));
        match (self.wanted_filter(), self.filter) {
            (Some(now), shown) if shown != Some(now) => ops.push(Op::Filter(now)),
            (None, Some(_)) => ops.push(Op::ClearFilter),
            _ => {}
        }
        ops
    }

    /// The game took `op`.
    pub fn done(&mut self, op: Op) {
        match op {
            Op::Play(h) => {
                self.playing.insert(h);
            }
            Op::Stop(h) => {
                self.playing.remove(&h);
            }
            Op::Filter(shown) => self.filter = Some(shown),
            Op::ClearFilter => self.filter = None,
        }
    }

    /// Asks the game for what changed since the last call. An ask the game
    /// could not take stays to be made on the next.
    pub fn apply(&mut self, m: &Mod) {
        for op in self.plan() {
            if run(m, op) {
                self.done(op);
            }
        }
    }
}

/// Whether this build's game has the calls an effect and a filter need.
pub fn supported(m: &Mod) -> bool {
    [
        native::_ANIMPOSTFX_PLAY_TAG,
        native::_ANIMPOSTFX_STOP_STACKHASH_POSTFX,
        native::SET_TRANSITION_TIMECYCLE_MODIFIER,
        native::SET_TIMECYCLE_MODIFIER_STRENGTH,
        native::CLEAR_TIMECYCLE_MODIFIER,
    ]
    .into_iter()
    .all(|n| m.native_exists(n))
}

fn run(m: &Mod, op: Op) -> bool {
    match op {
        Op::Play(h) => graphics::animpostfx_play_tag(m, h as i32).is_some(),
        Op::Stop(h) => graphics::animpostfx_stop_stackhash_postfx(m, h as i32).is_some(),
        Op::Filter(s) => {
            graphics::set_transition_timecycle_modifier(m, s.hash as i32, s.ms as f32 / 1000.0)
                .is_some()
                && graphics::set_timecycle_modifier_strength(m, s.strength).is_some()
        }
        Op::ClearFilter => graphics::clear_timecycle_modifier(m).is_some(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const E1: u32 = EFFECTS[0];
    const E2: u32 = EFFECTS[1];

    fn filter(name: &str, strength: f32) -> Shown {
        Shown {
            hash: filter_hash(name).unwrap(),
            strength,
            ms: 0,
        }
    }

    /// Applies what the plan asks to the claims, the way the game would take it.
    fn settle(c: &mut Claims) -> Vec<Op> {
        let ops = c.plan();
        for op in &ops {
            c.done(*op);
        }
        ops
    }

    #[test]
    fn only_names_seen_working_are_taken() {
        let mut c = Claims::default();
        assert_eq!(
            c.effect("a", 0xC3BA4E4A, 1),
            Err(Refused::Unknown),
            "played, changed nothing"
        );
        assert_eq!(c.effect("a", 0x1234, 1), Err(Refused::Unknown));
        assert_eq!(c.effect("a", E1, 1), Ok(()));
        assert_eq!(
            filter_hash("POSTFX_ScubaMask"),
            Err(Refused::Unknown),
            "seen not to work"
        );
        assert_eq!(filter_hash("nonsense"), Err(Refused::Unknown));
        // The game hashes names without regard to case.
        assert_eq!(
            filter_hash("postfx_drug_cokegood"),
            filter_hash("POSTFX_DRUG_cokeGOOD")
        );
        assert_eq!(EFFECTS.len(), 12);
    }

    #[test]
    fn an_effect_plays_while_any_resource_wants_it() {
        let mut c = Claims::default();
        c.effect("a", E1, 1).unwrap();
        c.effect("b", E1, 1).unwrap();
        c.effect("b", E2, 1).unwrap();
        assert_eq!(settle(&mut c), vec![Op::Play(E1), Op::Play(E2)]);
        c.effect_stop("a", Some(E1));
        assert!(c.plan().is_empty(), "b still wants it");
        c.effect_stop("b", Some(E1));
        assert_eq!(settle(&mut c), vec![Op::Stop(E1)]);
    }

    #[test]
    fn stop_all_stops_only_the_resources_own() {
        let mut c = Claims::default();
        c.effect("a", E1, 1).unwrap();
        c.effect("b", E2, 1).unwrap();
        settle(&mut c);
        c.effect_stop("a", None);
        assert_eq!(c.held_by("a"), 0);
        assert_eq!(c.held_by("b"), 1);
        assert_eq!(settle(&mut c), vec![Op::Stop(E1)]);
        c.effect_stop("a", None);
        assert!(c.plan().is_empty());
    }

    #[test]
    fn a_resource_holds_eight_effects() {
        let mut c = Claims::default();
        for h in &EFFECTS[..MOST_EFFECTS] {
            c.effect("a", *h, 1).unwrap();
        }
        assert_eq!(
            c.effect("a", EFFECTS[MOST_EFFECTS], 1),
            Err(Refused::TooMany)
        );
        assert_eq!(
            c.effect("a", EFFECTS[0], 1),
            Ok(()),
            "one it holds is not another"
        );
        assert_eq!(c.held_by("a"), MOST_EFFECTS);
        c.effect("b", EFFECTS[MOST_EFFECTS], 1).unwrap();
    }

    #[test]
    fn asking_every_frame_asks_the_game_once() {
        let mut c = Claims::default();
        let mut calls = 0;
        for _ in 0..5000 {
            c.effect("a", E1, 1).unwrap();
            c.filter("a", filter("MKU_drugtrip_intro", 0.5), 1);
            calls += settle(&mut c).len();
        }
        assert_eq!(calls, 2, "one play, one filter");
        assert_eq!(c.effects["a"].len(), 1);
        assert_eq!(c.filters.len(), 1);
    }

    #[test]
    fn the_newest_filter_shows_and_the_one_under_it_comes_back() {
        let (one, two) = (
            filter("MKU_drugtrip_intro", 0.5),
            filter("Drug_Mandy_Spangled", 1.0),
        );
        let mut c = Claims::default();
        c.filter("a", one, 1);
        assert_eq!(settle(&mut c), vec![Op::Filter(one)]);
        c.filter("b", two, 1);
        assert_eq!(settle(&mut c), vec![Op::Filter(two)]);
        c.filter_release("a");
        assert!(
            c.plan().is_empty(),
            "the one under it going changes nothing on screen"
        );
        c.filter("a", one, 1);
        c.filter_release("b");
        assert_eq!(settle(&mut c), vec![Op::Filter(one)], "a's comes back");
        c.filter_release("a");
        assert_eq!(settle(&mut c), vec![Op::ClearFilter]);
        c.filter_release("a");
        assert!(c.plan().is_empty());
    }

    #[test]
    fn a_resource_changing_its_filter_keeps_its_place() {
        let (one, two) = (
            filter("MKU_drugtrip_intro", 0.5),
            filter("Drug_Mandy_Spangled", 1.0),
        );
        let mut c = Claims::default();
        c.filter("a", one, 1);
        c.filter("b", two, 1);
        let again = Shown {
            strength: 0.2,
            ..one
        };
        c.filter("a", again, 1);
        assert_eq!(c.wanted_filter(), Some(two), "b is still on top");
        c.filter_release("b");
        assert_eq!(c.wanted_filter(), Some(again));
    }

    #[test]
    fn a_stopped_failed_or_disconnected_resource_leaves_nothing() {
        let mut c = Claims::default();
        c.effect("a", E1, 1).unwrap();
        c.effect("b", E2, 1).unwrap();
        c.filter("a", filter("MKU_drugtrip_intro", 1.0), 1);
        settle(&mut c);
        // Stopped, or failed to start: its claims go and the game is told.
        c.release("a");
        let ops = settle(&mut c);
        assert!(ops.contains(&Op::Stop(E1)) && ops.contains(&Op::ClearFilter));
        assert!(!ops.contains(&Op::Stop(E2)));
        // The player leaves: all of them.
        c.clear();
        assert_eq!(settle(&mut c), vec![Op::Stop(E2)]);
        assert!(c.is_idle());
    }

    #[test]
    fn a_start_handler_that_failed_takes_back_what_it_asked() {
        let mut c = Claims::default();
        c.effect("a", E1, 1).unwrap();
        c.effect("a", E2, 2).unwrap();
        c.filter("a", filter("MKU_drugtrip_intro", 1.0), 2);
        c.roll_back("a", 2);
        assert_eq!(
            c.wanted_effects(),
            BTreeSet::from([E1]),
            "the earlier start's effect stays"
        );
        assert_eq!(c.wanted_filter(), None);
        c.roll_back("a", 1);
        assert!(c.wanted_effects().is_empty());
    }

    #[test]
    fn a_call_the_game_did_not_take_is_asked_again() {
        let mut c = Claims::default();
        c.effect("a", E1, 1).unwrap();
        let ops = c.plan();
        assert_eq!(ops, vec![Op::Play(E1)]);
        assert_eq!(c.plan(), ops, "not marked done: the same ask comes back");
    }
}
