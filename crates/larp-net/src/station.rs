//! The server's own radio station on the network: which cars play it, and who
//! hears it.
//!
//! A car plays the station while its car radio datagrams name
//! [`SERVER_STATION_HASH`] (the driver tuned it in; the radio sync carries
//! that to everyone near). The server sends the station's audio, one Opus
//! stream, to every game that took [`crate::world::STATION_AUDIO`] and sits in
//! such a car or stands within [`STATION_RANGE`] of one, in the same zone. The
//! game places it on the car and fades it out with distance. No player's game
//! ever fetches the station itself: the server does
//! (`apps/sixm-server/src/station`).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::proto::{EntityRef, SERVER_STATION_HASH, VehicleRadio};

/// How far from a car playing the station its audio is sent (m): the game
/// fades it out by 25 m, and a car moves on between two radio heartbeats.
pub const STATION_RANGE: f32 = 32.0;
/// A car whose last radio datagram named the station longer ago than this no
/// longer plays it: four car radio heartbeats (2.5 s each while on).
pub const STATION_CAR_STALE: Duration = Duration::from_secs(10);
/// How long the server keeps who hears the station before working it out
/// again: 12 or 13 frames of audio.
pub const AUDIENCE_EVERY: Duration = Duration::from_millis(250);
/// A player's own car (not a shared one) plays the station only while their
/// state says they drive it, and said so this lately.
const DRIVING_FRESH: Duration = Duration::from_secs(3);
/// The event that tells a game the station's name, or that there is none (null).
pub const STATION_EVENT: &str = "sixm:station";

/// The station as the server's hub keeps it.
#[derive(Default)]
pub(crate) struct Station {
    /// Its name while one is on the air.
    pub(crate) name: Option<String>,
    /// The cars whose radio last named it, and when.
    cars: HashMap<EntityRef, Instant>,
}

impl Station {
    /// What a relayed car radio datagram says of `car`: it plays the station,
    /// or (any other station, or off) it doesn't.
    pub(crate) fn note(&mut self, car: EntityRef, radio: &VehicleRadio, now: Instant) {
        if radio.enabled() && radio.station_hash == SERVER_STATION_HASH {
            // Bounded by the players and shared cars there are.
            self.cars.insert(car, now);
        } else {
            self.cars.remove(&car);
        }
    }

    /// The cars that play the station now; those not heard of lately go.
    pub(crate) fn cars(&mut self, now: Instant) -> Vec<EntityRef> {
        self.cars.retain(|_, at| now.saturating_duration_since(*at) < STATION_CAR_STALE);
        let mut cars: Vec<EntityRef> = self.cars.keys().copied().collect();
        cars.sort();
        cars
    }
}

/// A car that plays the station, where it is now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Playing {
    pub(crate) zone: u32,
    pub(crate) pos: [f32; 3],
    /// The shared car's object id; `None` for a player's own car.
    pub(crate) object: Option<u32>,
}

/// A player who might hear the station.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Ear {
    pub(crate) id: u32,
    pub(crate) zone: u32,
    pub(crate) pos: Option<[f32; 3]>,
    /// The shared car they sit in, if any.
    pub(crate) riding: Option<u32>,
    /// Whether their game takes the station ([`crate::world::STATION_AUDIO`])
    /// and was welcomed.
    pub(crate) takes: bool,
}

/// Where a player's own car is while it plays the station: where they are, if
/// their state says they drive (seat -1) and said so lately. `car` is the
/// peer's last car: model, driving, seat, when.
pub(crate) fn own_car_at(pos: Option<[f32; 3]>, car: Option<(u64, bool, i8, Instant)>, now: Instant) -> Option<[f32; 3]> {
    let (_, driving, seat, at) = car?;
    if !(driving && seat == -1 && now.saturating_duration_since(at) < DRIVING_FRESH) {
        return None;
    }
    pos
}

/// Who hears the station: each player whose game takes it and who sits in a
/// shared car that plays it, or stands within [`STATION_RANGE`] of one in
/// their zone. In id order, each once.
pub(crate) fn audience(cars: &[Playing], ears: &[Ear]) -> Vec<u32> {
    let mut out: Vec<u32> = ears
        .iter()
        .filter(|e| e.takes)
        .filter(|e| {
            cars.iter().any(|c| {
                c.zone == e.zone
                    && ((c.object.is_some() && e.riding == c.object)
                        || e.pos.is_some_and(|p| near(p, c.pos)))
            })
        })
        .map(|e| e.id)
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

fn near(a: [f32; 3], b: [f32; 3]) -> bool {
    let d2: f32 = (0..3).map(|i| (a[i] - b[i]) * (a[i] - b[i])).sum();
    d2.is_finite() && d2 <= STATION_RANGE * STATION_RANGE
}

/// What a game was last told of the station: `None` before it was told
/// anything. Returns what to tell it now, if anything: the name, or null.
pub(crate) fn tell(told: &mut Option<Option<String>>, name: &Option<String>) -> Option<serde_json::Value> {
    if told.as_ref() == Some(name) || (told.is_none() && name.is_none()) {
        return None;
    }
    *told = Some(name.clone());
    Some(name.clone().map_or(serde_json::Value::Null, serde_json::Value::String))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{RADIO_ENABLED, RADIO_HAS_TRACK};

    fn tuned(hash: u32) -> VehicleRadio {
        VehicleRadio { flags: RADIO_ENABLED, station_hash: hash, ..Default::default() }
    }

    #[test]
    fn a_car_plays_the_station_while_its_radio_names_it() {
        let t0 = Instant::now();
        let mut s = Station::default();
        let (car, own) = (EntityRef::Object(7), EntityRef::Player(3));
        s.note(car, &tuned(SERVER_STATION_HASH), t0);
        s.note(own, &tuned(SERVER_STATION_HASH), t0);
        assert_eq!(s.cars(t0), vec![own, car]);
        // Another station, or the radio off: it no longer plays it.
        s.note(car, &tuned(0x1234_5678), t0);
        assert_eq!(s.cars(t0), vec![own]);
        s.note(own, &VehicleRadio { flags: 0, station_hash: SERVER_STATION_HASH, ..Default::default() }, t0);
        assert!(s.cars(t0).is_empty());
        // A track on it changes nothing.
        let mut with_track = tuned(SERVER_STATION_HASH);
        with_track.flags |= RADIO_HAS_TRACK;
        s.note(car, &with_track, t0);
        assert_eq!(s.cars(t0), vec![car]);
        // Not heard of for a while: gone.
        assert_eq!(s.cars(t0 + STATION_CAR_STALE - Duration::from_millis(1)), vec![car]);
        assert!(s.cars(t0 + STATION_CAR_STALE).is_empty());
    }

    fn ear(id: u32, pos: [f32; 3]) -> Ear {
        Ear { id, zone: 0, pos: Some(pos), riding: None, takes: true }
    }

    #[test]
    fn those_in_and_near_a_playing_car_hear_it() {
        let car = Playing { zone: 0, pos: [100.0, 0.0, 0.0], object: Some(9) };
        let ears = [
            ear(1, [100.0, 0.0, 0.0]),                  // the driver
            ear(2, [100.0 + STATION_RANGE, 0.0, 0.0]),  // at the edge
            ear(3, [100.0 + STATION_RANGE + 0.5, 0.0, 0.0]), // just past it
            Ear { riding: Some(9), pos: Some([900.0, 0.0, 0.0]), ..ear(4, [0.0; 3]) }, // a passenger whose place lags
            Ear { takes: false, ..ear(5, [100.0, 0.0, 0.0]) }, // radio off, or an old game
            Ear { zone: 1, ..ear(6, [100.0, 0.0, 0.0]) },      // another copy of the world
            Ear { pos: None, ..ear(7, [0.0; 3]) },             // nowhere yet
            ear(8, [100.0, 0.0, STATION_RANGE * 2.0]),          // far above
        ];
        assert_eq!(audience(&[car], &ears), vec![1, 2, 4]);
        // Nobody hears a station no car plays.
        assert!(audience(&[], &ears).is_empty());
        // A player's own car has no object: riding nothing matches it, only distance.
        let own = Playing { object: None, ..car };
        assert_eq!(audience(&[own], &[Ear { riding: None, ..ears[3] }]), Vec::<u32>::new());
        // Two cars near one player: they are sent it once.
        let other = Playing { pos: [101.0, 0.0, 0.0], ..car };
        assert_eq!(audience(&[car, other], &ears[..1]), vec![1]);
        // A broken place hears nothing.
        assert!(audience(&[car], &[ear(9, [f32::NAN, 0.0, 0.0])]).is_empty());
    }

    #[test]
    fn an_own_car_plays_only_while_its_driver_drives_it() {
        let now = Instant::now();
        let at = Some([1.0, 2.0, 3.0]);
        assert_eq!(own_car_at(at, Some((5, true, -1, now)), now), at);
        assert_eq!(own_car_at(at, Some((5, false, 0, now)), now), None, "a passenger");
        assert_eq!(own_car_at(at, Some((5, true, 0, now)), now), None, "not the driver's seat");
        assert_eq!(own_car_at(at, None, now), None, "on foot");
        assert_eq!(own_car_at(None, Some((5, true, -1, now)), now), None, "nowhere");
        assert_eq!(own_car_at(at, Some((5, true, -1, now)), now + DRIVING_FRESH), None, "not said lately");
    }

    #[test]
    fn a_game_is_told_the_name_once_and_when_it_changes() {
        let mut told = None;
        assert_eq!(tell(&mut told, &None), None, "no station: nothing to say to a new game");
        let name = Some("Night Drive".to_owned());
        assert_eq!(tell(&mut told, &name), Some(serde_json::json!("Night Drive")));
        assert_eq!(tell(&mut told, &name), None);
        assert_eq!(tell(&mut told, &None), Some(serde_json::Value::Null), "taken off the air");
        assert_eq!(tell(&mut told, &None), None);
        assert_eq!(tell(&mut told, &Some("Other".into())), Some(serde_json::json!("Other")));
    }
}
