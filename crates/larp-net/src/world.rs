//! Optional features. Never infer support from a build number.
use serde::{Deserialize, Serialize};
pub const MAP: u32 = 1;
pub const SHOVE: u32 = 2;
pub const COMPACT_POSE: u32 = 8;
/// States without their default fields: [`crate::compact_state`].
pub const COMPACT_STATE: u32 = 16;
/// A game that brings a car it owns to the looks a server script sets on it
/// ([`crate::server::Handle::set_car_looks`]). The server sets none on a car whose owner's
/// connection did not agree to it.
pub const CAR_LOOKS: u32 = 64;
/// Wanted levels between occupants of an admitted shared vehicle.
pub const SHARED_WANTED: u32 = 32;
/// Voice without its 8 kHz fallback: a game that said it decodes Opus
/// (`sixm:voice:wideband`) gets [`crate::proto::compact_voice`] frames.
pub const COMPACT_VOICE: u32 = 256;
/// Both endpoints accept up to 256 fitted parts per vehicle look
/// ([`crate::proto::MAX_VEHICLE_LOOKS_PARTS`]); without it, 64.
pub const LARGE_LOOKS: u32 = 128;
/// Voice frames sent with the Radio key held ([`crate::proto::encode_voice_radio`]),
/// and the server's word that a player is on a radio channel (`sixm:voice:radio`).
pub const RADIO_VOICE: u32 = 512;
/// A game that can enforce a server's empty-world presentation.
pub const EMPTY_WORLD: u32 = 1024;
/// A game that takes the files a server offers ([`crate::streams`]). A server sends its catalogue
/// only to a connection that offered this bit, and the bit is offered only by a game that has
/// somewhere to keep them.
pub const STREAM_FILES: u32 = 2048;
/// A game that plays the server's own radio station: the server sends it the
/// station's audio ([`crate::proto::encode_station_audio`]) while it is in or
/// near a car tuned to it, and tells it the station's name (`sixm:station`). A
/// player who turned server radio off withholds it, and gets neither.
pub const STATION_AUDIO: u32 = 4096;
/// The state of the phone in a player's hand, in their states
/// ([`crate::proto::PlayerState::phone`], the `"PH01"` extension): a game
/// that sends it and shows it on the copies of others.
pub const PHONE_HELD: u32 = 8192;
/// Extended wanted/police AI controls, arrest interception, and ped-kill events.
pub const WANTED: u32 = 16384;
/// Synchronized law-enforcement units and server pursuit ownership.
pub const LAW_SYNC: u32 = 32768;
const ENABLED: u32 = SHOVE
    | COMPACT_POSE
    | COMPACT_STATE
    | SHARED_WANTED
    | CAR_LOOKS
    | LARGE_LOOKS
    | COMPACT_VOICE
    | RADIO_VOICE
    | EMPTY_WORLD
    | STREAM_FILES
    | STATION_AUDIO
    | PHONE_HELD
    | WANTED
    | LAW_SYNC; // MAP stays off
/// Every feature, MAP too. A new one goes here as well.
const FEATURES: [u32; 15] = [
    MAP,
    SHOVE,
    COMPACT_POSE,
    COMPACT_STATE,
    SHARED_WANTED,
    CAR_LOOKS,
    LARGE_LOOKS,
    COMPACT_VOICE,
    RADIO_VOICE,
    EMPTY_WORLD,
    STREAM_FILES,
    STATION_AUDIO,
    PHONE_HELD,
    WANTED,
    LAW_SYNC,
];
// Each feature is a bit of its own: none is two bits, two never share one, and none is left out.
const _: () = {
    let (mut i, mut all) = (0, 0);
    while i < FEATURES.len() {
        assert!(FEATURES[i].is_power_of_two(), "a feature is one bit");
        assert!(all & FEATURES[i] == 0, "two features share a bit");
        all |= FEATURES[i];
        i += 1;
    }
    assert!(all == MAP | ENABLED, "a feature missing from FEATURES");
};
fn negotiate(local: u32, peer: Option<u32>) -> Option<u32> {
    let bits = local & peer.unwrap_or(0) & (MAP | ENABLED);
    (bits != 0).then_some(bits)
}
pub fn offer() -> Option<u32> {
    negotiate(ENABLED, Some(ENABLED))
}
/// What a client offers: everything but the `withheld` bits, such as [`CAR_LOOKS`] for a game
/// that does not bring its cars to a script's looks, or [`STREAM_FILES`] for one that keeps no downloaded files.
pub fn offer_without(withheld: u32) -> Option<u32> {
    negotiate(ENABLED & !withheld, Some(ENABLED))
}
pub fn accepted(peer: Option<u32>) -> Option<u32> {
    negotiate(ENABLED, peer)
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Place {
    pub handle: String,
    pub generation: u64,
    pub revision: u64,
    pub pos: [f32; 3],
    pub radius: f32,
    pub inside: bool,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    pub epoch: u64,
    pub view: u64,
    pub seq: u64,
    // Single atomic replacement includes begin and end. Empty clears the view.
    pub records: Vec<Place>,
}
impl Page {
    pub fn valid(&self, bits: u32) -> bool {
        if bits & MAP == 0
            || self.epoch == 0
            || self.view == 0
            || self.seq == 0
            || self.records.len() > 64
        {
            return false;
        }
        let mut ids = std::collections::BTreeSet::new();
        self.records.iter().all(|p| {
            p.generation != 0
                && p.revision != 0
                && (0.5..=100.).contains(&p.radius)
                && p.pos.iter().all(|v| v.abs() <= 100000.)
                && !p.handle.is_empty()
                && p.handle.len() <= 160
                && p.handle
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-'))
                && ids.insert(&p.handle)
        }) && crate::proto::checked_body(
            &crate::proto::ServerMsg::ModPage { page: self.clone() },
            32768,
        )
        .is_ok()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn opt_in_only() {
        assert_eq!(negotiate(MAP, None), None);
        assert_eq!(negotiate(0, Some(MAP)), None);
        assert_eq!(negotiate(MAP, Some(2)), None);
        assert_eq!(negotiate(MAP, Some(u32::MAX)), Some(MAP));
        assert_eq!(
            offer(),
            Some(
                SHOVE
                    | COMPACT_POSE
                    | COMPACT_STATE
                    | SHARED_WANTED
                    | CAR_LOOKS
                    | LARGE_LOOKS
                    | COMPACT_VOICE
                    | RADIO_VOICE
                    | EMPTY_WORLD
                    | STREAM_FILES
                    | STATION_AUDIO
                    | PHONE_HELD
                    | WANTED
                    | LAW_SYNC
            )
        );
        let old = COMPACT_POSE | COMPACT_STATE;
        assert_eq!(accepted(Some(old)), Some(old));
        assert_eq!(negotiate(old, offer()), Some(old));
        assert_eq!(accepted(Some(SHARED_WANTED)), Some(SHARED_WANTED));
        assert_eq!(accepted(Some(WANTED)), Some(WANTED));
        assert_eq!(accepted(Some(LAW_SYNC)), Some(LAW_SYNC));
        assert_eq!(negotiate(WANTED, None), None);
        assert_eq!(negotiate(WANTED, Some(WANTED)), Some(WANTED));
        assert_eq!(negotiate(LAW_SYNC, None), None);
        assert_eq!(negotiate(LAW_SYNC, Some(LAW_SYNC)), Some(LAW_SYNC));
        assert_eq!(negotiate(WANTED, Some(LAW_SYNC)), None);
        assert_eq!(accepted(Some(COMPACT_STATE | SHOVE)), Some(COMPACT_STATE | SHOVE));
        assert_eq!(accepted(None), None);
        assert_eq!(accepted(Some(MAP)), None);
        assert_eq!(accepted(Some(SHOVE | MAP)), Some(SHOVE));
    }
    #[test]
    fn car_looks_needs_both_sides() {
        // What a build from before the bit offers, and what a server from before it answers with.
        let before = COMPACT_POSE | COMPACT_STATE;
        assert_eq!(
            accepted(Some(before)),
            Some(before),
            "an old client: no car looks"
        );
        assert_eq!(accepted(None), None);
        assert_eq!(accepted(offer()), offer());
        assert_eq!(accepted(offer()).unwrap() & CAR_LOOKS, CAR_LOOKS);
        assert_eq!(
            accepted(Some(CAR_LOOKS)),
            Some(CAR_LOOKS),
            "a bit of its own: it does not ride on another"
        );
        // A new client's offer to an old server: the old server keeps what it knows and its
        // answer has no car looks, so the new client sees it was not agreed.
        assert_eq!(offer().unwrap() & before, before);
        assert_eq!(offer_without(0), offer());
        assert_eq!(
            offer_without(CAR_LOOKS),
            Some(
                before
                    | SHARED_WANTED
                    | SHOVE
                    | LARGE_LOOKS
                    | COMPACT_VOICE
                    | RADIO_VOICE
                    | EMPTY_WORLD
                    | STREAM_FILES
                    | STATION_AUDIO
                    | PHONE_HELD
                    | WANTED
                    | LAW_SYNC
            )
        );
    }
    #[test]
    fn compact_voice_needs_both_sides() {
        // A client from before the bit, and the answer of a server from before it.
        let before = SHOVE | COMPACT_POSE | COMPACT_STATE | SHARED_WANTED | CAR_LOOKS | LARGE_LOOKS;
        assert_eq!(accepted(Some(before)), Some(before), "an old client: the voice it gets today");
        assert_eq!(negotiate(before, offer()).unwrap() & COMPACT_VOICE, 0, "an old server");
        assert_eq!(accepted(offer()).unwrap() & COMPACT_VOICE, COMPACT_VOICE);
        assert_eq!(accepted(Some(COMPACT_VOICE)), Some(COMPACT_VOICE), "a bit of its own");
        assert_eq!(offer_without(COMPACT_VOICE).unwrap() & COMPACT_VOICE, 0);
        assert_eq!(COMPACT_VOICE & (MAP | SHOVE | COMPACT_POSE | COMPACT_STATE | SHARED_WANTED | CAR_LOOKS | LARGE_LOOKS), 0);
    }
    #[test]
    fn radio_voice_needs_both_sides() {
        // What a build from before the bit offers, and what a server from before it answers with.
        let before = COMPACT_POSE | COMPACT_STATE;
        assert_eq!(
            accepted(Some(before)),
            Some(before),
            "an old client or an old server's answer: no radio voice"
        );
        assert_eq!(accepted(offer()), offer());
        assert_eq!(accepted(offer()).unwrap() & RADIO_VOICE, RADIO_VOICE);
        assert_eq!(
            accepted(Some(RADIO_VOICE)),
            Some(RADIO_VOICE),
            "a bit of its own: it does not ride on another"
        );
        assert_eq!(accepted(None), None);
    }
    #[test]
    fn phone_held_needs_both_sides() {
        // An old game offers no such bit; an old server answers without it.
        assert_eq!(accepted(Some(COMPACT_POSE | COMPACT_STATE)).unwrap() & PHONE_HELD, 0);
        assert_eq!(accepted(Some(offer_without(PHONE_HELD).unwrap())).unwrap() & PHONE_HELD, 0);
        assert_eq!(negotiate(offer_without(PHONE_HELD).unwrap(), offer()).unwrap() & PHONE_HELD, 0);
        assert_eq!(accepted(offer()).unwrap() & PHONE_HELD, PHONE_HELD);
        assert_eq!(accepted(Some(PHONE_HELD)), Some(PHONE_HELD), "a bit of its own: it does not ride on another");
    }
    #[test]
    fn stream_files_need_both_sides() {
        // A game with nowhere to keep files does not offer it, and a server never answers with it then.
        let without = offer_without(STREAM_FILES).unwrap();
        assert_eq!(without & STREAM_FILES, 0);
        assert_eq!(accepted(Some(without)).unwrap() & STREAM_FILES, 0);
        // An old game offers no such bit; an old server answers without it.
        assert_eq!(accepted(Some(COMPACT_POSE)).unwrap() & STREAM_FILES, 0);
        let with = offer_without(0).unwrap();
        assert_eq!(accepted(Some(with)).unwrap() & STREAM_FILES, STREAM_FILES);
        assert_eq!(accepted(Some(STREAM_FILES)), Some(STREAM_FILES), "a bit of its own: it does not ride on another");
        assert_eq!(STREAM_FILES.count_ones(), 1);
    }
    #[test]
    fn station_audio_needs_both_sides() {
        // A player who turned server radio off withholds it; the server then never answers with it.
        let without = offer_without(STATION_AUDIO).unwrap();
        assert_eq!(without & STATION_AUDIO, 0);
        assert_eq!(accepted(Some(without)).unwrap() & STATION_AUDIO, 0);
        // An old game offers no such bit; an old server answers without it.
        assert_eq!(accepted(Some(COMPACT_POSE)).unwrap() & STATION_AUDIO, 0);
        assert_eq!(negotiate(COMPACT_POSE | COMPACT_STATE, offer()).unwrap() & STATION_AUDIO, 0);
        assert_eq!(accepted(offer()).unwrap() & STATION_AUDIO, STATION_AUDIO);
        assert_eq!(accepted(Some(STATION_AUDIO)), Some(STATION_AUDIO), "a bit of its own: it does not ride on another");
    }
    #[test]
    fn wanted_and_law_sync_need_both_sides() {
        let b193 = SHOVE
            | COMPACT_POSE
            | COMPACT_STATE
            | SHARED_WANTED
            | CAR_LOOKS
            | LARGE_LOOKS
            | COMPACT_VOICE
            | RADIO_VOICE;
        let b194 = b193 | EMPTY_WORLD | STREAM_FILES | STATION_AUDIO | PHONE_HELD;
        assert_eq!(accepted(Some(b193)), Some(b193));
        assert_eq!(accepted(Some(b194)), Some(b194));
        assert_eq!(negotiate(b193, offer()).unwrap() & (WANTED | LAW_SYNC), 0);
        assert_eq!(negotiate(b194, offer()).unwrap() & (WANTED | LAW_SYNC), 0);
        assert_eq!(
            accepted(offer()).unwrap() & (WANTED | LAW_SYNC),
            WANTED | LAW_SYNC
        );
        assert_eq!(offer_without(WANTED).unwrap() & WANTED, 0);
        assert_eq!(offer_without(LAW_SYNC).unwrap() & LAW_SYNC, 0);
        assert_eq!((WANTED | LAW_SYNC) & (MAP | b194), 0);
    }
    #[test]
    fn snapshot_checks() {
        let mut p = Page {
            epoch: 2,
            view: 1,
            seq: 1,
            records: vec![Place {
                handle: "a".into(),
                generation: 1,
                revision: 1,
                pos: [0.; 3],
                radius: 2.,
                inside: false,
            }],
        };
        assert!(!p.valid(0));
        assert!(p.valid(MAP));
        p.records.push(p.records[0].clone());
        assert!(!p.valid(MAP));
        p.records.pop();
        p.records[0].pos[0] = f32::INFINITY;
        assert!(!p.valid(MAP));
    }
}

/// Connection-local mirror. Each message is a full replacement, so a later
/// valid sequence heals a gap without intent traffic or retained deltas.
#[derive(Clone, Default, Debug)]
pub struct Mirror {
    head: Option<(u64, u64, u64)>,
    page: Option<std::sync::Arc<Page>>,
}
impl Mirror {
    pub fn page(&self) -> Option<&Page> {
        self.page.as_deref()
    }
    pub(crate) fn accept(&mut self, bits: u32, next: Page) {
        if self.head.is_some_and(|(epoch, view, seq)| {
            epoch != next.epoch || next.view < view || next.seq <= seq
        }) {
            return;
        }
        if !next.valid(bits) {
            self.page = None;
            return;
        }
        self.head = Some((next.epoch, next.view, next.seq));
        self.page = Some(std::sync::Arc::new(next));
    }
}
#[test]
fn old_view_and_replay_cannot_replace_newer() {
    let mut m = Mirror::default();
    let page = |view, seq| Page {
        epoch: 1,
        view,
        seq,
        records: vec![],
    };
    m.accept(MAP, page(1, 1));
    m.accept(MAP, page(2, 3));
    m.accept(MAP, page(1, 4));
    m.accept(MAP, page(2, 2));
    assert_eq!(m.page().unwrap().seq, 3);
    m.accept(MAP, page(2, 4));
    assert_eq!(m.page().unwrap().seq, 4);
    m = Mirror::default();
    assert!(m.page().is_none());
}
