//! Resolve only against the visibility-filtered roster the server supplied.
use std::time::Duration;

pub(crate) const STORY_HINT: &str = "Story Mode: to meet Online players, join an Online server and confirm the switch.";

pub(super) fn resolve(input: &str, v: &larp_net::View) -> Result<(u32, String), String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("Usage: /tp #ID or /tp name".into());
    }
    // Also accept the displayed prose form "player #5"; leave genuine
    // multiword names alone unless the second part is explicitly an ID.
    let prefixed = input
        .split_once(char::is_whitespace)
        .and_then(|(label, rest)| {
            (label.eq_ignore_ascii_case("player") && rest.trim_start().starts_with('#'))
                .then(|| rest.trim_start())
        });
    let query = prefixed.unwrap_or(input);
    if query.starts_with('#') || query.bytes().all(|b| b.is_ascii_digit()) {
        let digits = query.strip_prefix('#').unwrap_or(query);
        let id = digits
            .parse::<u32>()
            .ok()
            .filter(|_| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .ok_or_else(|| "Invalid player ID. Use /tp #5, for example.".to_owned())?;
        if Some(id) == v.id {
            return Err(format!("#{id} is your own ID."));
        }
        if v.players.contains_key(&id) {
            return Ok((id, String::new()));
        }
        let Some((old, _)) = v.departed.iter().find(|(p, _)| p.id == id) else {
            return Err(format!("Nobody here has the number #{id}. Open the player list to see who's here."));
        };
        let mut same = v.players.values().filter(|p| !old.key.is_empty() && p.key == old.key);
        if let Some(now) = same.next() {
            if same.next().is_some() {
                return Err("More than one player uses that key. Pick a current number from the player list.".into());
            }
            return Ok((now.id, format!("#{id} is now #{}. ", now.id)));
        }
        return Err(format!("#{id} is no longer visible. Check their mode and zone."));
    }
    let query = query.to_lowercase();
    let mut matches = v.players.values().filter(|p| p.name.to_lowercase().starts_with(&query));
    let first = matches
        .next()
        .ok_or_else(|| format!("Nobody here matches {input}. Open the player list to see who's here."))?;
    if matches.next().is_some() {
        return Err("More than one player matches. Use their number instead.".into());
    }
    Ok((first.id, String::new()))
}

/// How far beside a player (m) we arrive: on foot, by a car, or clear of an
/// aircraft. 2 m from a helicopter's pilot was inside its turning rotor,
/// which killed the arrival at once (2026-12-12).
pub(super) const ON_FOOT: f32 = 2.0;
pub(super) const BY_CAR: f32 = 4.0;
pub(super) const BY_AIRCRAFT: f32 = 14.0;

pub(super) fn destination(pos: [f32; 3], age: Duration, clearance: f32) -> Result<[f32; 3], String> {
    if age > Duration::from_secs(3) {
        return Err("Their position is stale. Wait for a fresh update or meet closer.".into());
    }
    let offset = [pos[0] + clearance, pos[1], pos[2] + 0.5];
    if !pos
        .iter()
        .chain(offset.iter())
        .all(|n| n.is_finite() && n.abs() < 100_000.0)
    {
        return Err("No usable destination yet; wait for their next position.".into());
    }
    Ok(offset)
}

// A driver's state reaches farther than the car's. Only the exact driver's
// seat can tell us that a car has left its registered spot.
fn car_position(view: &larp_net::View, car: &larp_net::NetObject, now: std::time::Instant) -> Option<[f32; 3]> {
    use larp_net::flags;
    if car.kind != larp_net::ObjectKind::Vehicle || car.model == 0 { return None; }
    let valid = |pos: [f32; 3]| pos.iter().all(|v| v.is_finite() && v.abs() < 100_000.);
    let fresh = |s: &larp_net::PlayerState, at| {
        s.vehicle == car.model && valid(s.pos) && now.saturating_duration_since(at) < Duration::from_secs(2)
            && view.object_handoff.get(&car.id).is_none_or(|t| at >= *t)
    };
    // Both samples can be fresh: the newer one says where the car is now.
    let object = view.object_states.get(&car.id).filter(|(s, at)| fresh(s, *at)).map(|(s, at)| (s.pos, *at));
    let driver = view.states.get(&car.owner).filter(|(s, at)| fresh(s, *at)
        && s.seat_parent == car.id && s.seat == -1 && s.flags & (flags::DRIVER | flags::DEAD) == flags::DRIVER)
        .map(|(s, at)| (s.pos, *at));
    if let Some(pos) = newest(object, driver) {
        return Some(pos);
    }
    (!car.auto_place && valid(car.pos)).then_some(car.pos)
}

fn newest(a: Option<([f32; 3], std::time::Instant)>, b: Option<([f32; 3], std::time::Instant)>) -> Option<[f32; 3]> {
    match (a, b) {
        (Some((p, t)), Some((q, u))) => Some(if u > t { q } else { p }),
        (x, y) => x.or(y).map(|(p, _)| p),
    }
}

#[cfg(test)]
mod newest_tests {
    #[test]
    fn the_newer_car_sample_wins_in_either_order() {
        let t = std::time::Instant::now();
        let later = t + std::time::Duration::from_millis(500);
        let (old, new) = ([0.; 3], [5., 0., 0.]);
        assert_eq!(super::newest(Some((old, t)), Some((new, later))), Some(new));
        assert_eq!(super::newest(Some((new, later)), Some((old, t))), Some(new));
        assert_eq!(super::newest(None, Some((new, later))), Some(new));
        assert_eq!(super::newest(Some((old, t)), None), Some(old));
        assert_eq!(super::newest(None, None), None);
    }
}

/// Landing inside a shared car's spawn radius keeps it from appearing until
/// we walk away. Try other nearby spots at the same height before travelling.
pub(super) fn beside(view: &larp_net::View, pos: [f32; 3], age: Duration, clearance: f32) -> Result<[f32; 3], String> {
    let usual = destination(pos, age, clearance)?;
    if clearance != ON_FOOT { return Ok(usual); }
    let now = std::time::Instant::now();
    // Match puppets::someone_at at ground level, before the 0.5 m drop.
    let cars: Vec<_> = view.objects.values().filter_map(|car| car_position(view, car, now))
        .filter(|[x, y, z]| (z - pos[2]).abs() < 3. && (x - pos[0]).hypot(y - pos[1]) <= BY_CAR + 3.)
        .collect();
    let clear = |[x, y, _]: [f32; 3]| {
        x.abs() < 100_000. && y.abs() < 100_000.
            && cars.iter().all(|car| (car[0] - x).powi(2) + (car[1] - y).powi(2) > 9.)
    };
    if clear(usual) { return Ok(usual); }
    for r in [ON_FOOT, BY_CAR] {
        let d = r * std::f32::consts::FRAC_1_SQRT_2;
        for [dx, dy] in [[-r, 0.], [0., r], [0., -r], [r, 0.], [-d, d], [-d, -d], [d, d], [d, -d]] {
            let spot = [pos[0] + dx, pos[1] + dy, usual[2]];
            if clear(spot) { return Ok(spot); }
        }
    }
    Ok(usual)
}

/// How far (m, each way) a group's centre may be from where we see the target:
/// the target may walk or drive off while the group is sent, and everybody
/// still lands around the centre. Further is no longer their group.
const CENTRE_DRIFT: f32 = 500.0;

/// The slot's place around `centre`, which the server gives everybody alike:
/// each game's own view of the target differs by a moment, and laying slots
/// out around those put two players in one spot. Ours only checks it.
pub(super) fn group_slot(centre: [f32; 3], seen: [f32; 3], age: Duration, slot: u8) -> Result<[f32; 3], String> {
    destination(seen, age, 0.0)?;
    if !centre.iter().zip(seen).all(|(a, b)| (*a - b).abs() <= CENTRE_DRIFT) {
        return Err("Group destination has moved.".into());
    }
    group_destination(centre, Duration::ZERO, slot)
}

/// How many players a group can place (`GROUP_LIMIT` in larp-net).
pub(crate) const GROUP_SLOTS: u8 = larp_net::group_slots::GROUP_SLOTS;

/// The slot's place around the locally seen target, the nearest ring first
/// ([`larp_net::group_slots::group_offset`]).
pub(super) fn group_destination(pos: [f32; 3], age: Duration, slot: u8) -> Result<[f32; 3], String> {
    let Some([dx, dy]) = larp_net::group_slots::group_offset(slot) else {
        return Err("Invalid group landing slot.".into());
    };
    let [x, y, z] = destination(pos, age, 0.0)?;
    let offset = [x + dx, y + dy, z];
    if !offset.iter().all(|n| n.is_finite() && n.abs() < 100_000.0) {
        return Err("No usable group landing slot.".into());
    }
    Ok(offset)
}

#[cfg(test)]
mod tests {
    use super::{destination, BY_AIRCRAFT, ON_FOOT, Duration};
    use larp_net::{PlayerInfo, View};

    fn resolve<'a>(q: &str, id: Option<u32>, peers: impl IntoIterator<Item=(u32, &'a str)>) -> Result<u32, String> {
        let mut v = View::default();
        v.id = id;
        for (id, name) in peers {
            v.players.insert(id, PlayerInfo { id, name: name.into(), key: String::new(), fluxer: None });
        }
        super::resolve(q, &v).map(|r| r.0)
    }

    #[test]
    fn only_a_unique_current_key_can_redirect_an_old_number() {
        let mut v = View::default();
        let peer = |id, key: &str| PlayerInfo { id, name: "Sam".into(), key: key.into(), fluxer: None };
        std::sync::Arc::make_mut(&mut v.departed).push_back((peer(163, "a"), std::time::Instant::now()));
        v.players.insert(170, peer(170, "b"));
        let msg = super::resolve("#163", &v).unwrap_err();
        assert!(msg.contains("#163") && !msg.contains("Sam"));
        assert!(!super::resolve("Unknown", &v).unwrap_err().contains(super::STORY_HINT));
        v.players.insert(171, peer(171, "a"));
        assert!(super::resolve("Sa", &v).is_err());
        assert_eq!(super::resolve("#163", &v), Ok((171, "#163 is now #171. ".into())));
        v.players.insert(172, peer(172, "a"));
        assert!(super::resolve("#163", &v).is_err());
        v.players.insert(163, peer(163, "c"));
        assert_eq!(super::resolve("#163", &v), Ok((163, String::new())));
    }

    const PEERS: [(u32, &str); 4] = [(5, "June"), (9, "Junior"), (11, "#7"), (12, "Player One")];
    #[test]
    fn current_visible_id_forms() {
        for q in ["#5", "5", " player   #5 "] {
            assert_eq!(resolve(q, Some(2), PEERS), Ok(5));
        }
    }
    #[test]
    fn missing_id_cannot_fall_back_to_name() {
        assert!(
            resolve("#7", Some(2), PEERS)
                .unwrap_err()
                .contains("Nobody here has the number #7")
        );
    }
    #[test]
    fn own_id_is_not_a_missing_peer() {
        assert!(resolve("#5", Some(5), PEERS).unwrap_err().contains("own"));
    }
    #[test]
    fn invalid_id_is_not_a_name() {
        for q in ["##5", "#", "#-5", "#+5", "#4294967296"] {
            assert!(resolve(q, None, PEERS).unwrap_err().contains("Invalid"));
        }
    }
    #[test]
    fn name_prefix_remains_scoped() {
        assert_eq!(resolve("player one", None, PEERS), Ok(12));
        assert_eq!(resolve("JUNe", None, PEERS), Ok(5));
        assert!(
            resolve("ju", None, PEERS)
                .unwrap_err()
                .contains("More than one")
        );
    }
    #[test]
    fn departed_id_must_not_resolve() {
        assert!(resolve("#5", Some(2), []).is_err());
    }
    #[test]
    fn stale_invalid_or_out_of_bounds_position_refused() {
        assert!(destination([0.; 3], Duration::from_secs(4), ON_FOOT).is_err());
        for z in [f32::NAN, f32::INFINITY, 100_001.0] {
            assert!(destination([0., 0., z], Duration::ZERO, ON_FOOT).is_err());
        }
        assert!(destination([99_999., 0., 0.], Duration::ZERO, ON_FOOT).is_err());
        assert_eq!(destination([0.; 3], Duration::ZERO, BY_AIRCRAFT).unwrap()[0], BY_AIRCRAFT);
        assert_eq!(
            destination([0.; 3], Duration::from_secs(3), ON_FOOT).unwrap(),
            [2., 0., 0.5]
        );
    }

    fn car(id: u32, pos: [f32; 3]) -> larp_net::NetObject {
        larp_net::NetObject {
            auto_place: false, id, owner: 9, kind: larp_net::ObjectKind::Vehicle, model: 42, pos,
            heading: 0., tag: 1, parked_source: None, street: None, paint_epoch: None, paint: None,
            owner_epoch: 0, looks: None,
        }
    }

    #[test]
    fn on_foot_landing_keeps_the_shared_car_clear() {
        let mut v = View::default();
        let land = |v: &View, clearance| super::beside(v, [0.; 3], Duration::ZERO, clearance).unwrap();
        let normal = [2., 0., 0.5];
        assert_eq!(land(&v, ON_FOOT), normal);
        v.objects.insert(1, car(1, [1.5, 0., 0.]));
        let [x, y, z] = land(&v, ON_FOOT);
        assert!((x - 1.5).hypot(y) > 3.);
        assert_eq!((x.hypot(y), z), (ON_FOOT, 0.5));
        // Avoid a second car on the opposite side, too.
        v.objects.insert(2, car(2, [-1.5, 0., 0.]));
        let [x, y, z] = land(&v, ON_FOOT);
        assert!((x - 1.5).hypot(y) > 3. && (x + 1.5).hypot(y) > 3.);
        assert!(x.hypot(y) <= super::BY_CAR && z == 0.5);
        for clearance in [super::BY_CAR, BY_AIRCRAFT] {
            assert_eq!(land(&v, clearance), [clearance, 0., 0.5]);
        }
        assert!(super::beside(&v, [0.; 3], Duration::from_secs(4), ON_FOOT).is_err());
        v.objects.insert(1, car(1, [1.5, 0., 4.]));
        assert_eq!(land(&v, ON_FOOT), normal);
    }

    #[test]
    fn on_foot_landing_uses_current_car_positions() {
        use larp_net::{PlayerState, flags};
        let mut v = View::default();
        let now = std::time::Instant::now();
        let stale = now - Duration::from_secs(3);
        let land = |v: &View| super::beside(v, [0.; 3], Duration::ZERO, ON_FOOT).unwrap();
        let normal = [2., 0., 0.5];
        let near = [1.5, 0., 0.];
        let far = [100., 0., 0.];
        let state = PlayerState { vehicle: 42, pos: far, ..Default::default() };
        v.objects.insert(1, car(1, near));
        v.object_states.insert(1, (state, now));
        assert_eq!(land(&v), normal);
        v.object_handoff.insert(1, now + Duration::from_millis(1));
        assert_ne!(land(&v), normal);
        v.object_handoff.clear();
        v.object_states.insert(1, (state, stale));
        assert_ne!(land(&v), normal);
        let driver = PlayerState { seat_parent: 1, seat: -1, flags: flags::IN_VEHICLE | flags::DRIVER, ..state };
        v.states.insert(9, (driver, now));
        assert_eq!(land(&v), normal);
        v.states.insert(9, (driver, stale));
        assert_ne!(land(&v), normal);
        v.states.insert(9, (PlayerState { seat_parent: 2, ..driver }, now));
        assert_ne!(land(&v), normal);
        v.objects.insert(1, larp_net::NetObject { auto_place: true, ..car(1, near) });
        assert_eq!(land(&v), normal);
        v.object_states.insert(1, (PlayerState { pos: near, ..state }, now));
        assert_ne!(land(&v), normal);
        v.objects.remove(&1);
        assert_eq!(land(&v), normal);
    }
}

#[test]
fn group_slots_are_apart_and_reject_unusable_targets() {
    use std::time::Duration;
    let at = |slot| group_destination([0.; 3], Duration::ZERO, slot).unwrap();
    for i in 0..GROUP_SLOTS {
        for j in i+1..GROUP_SLOTS {
            let [x,y,_] = at(i);
            let [a,b,_] = at(j);
            assert!((x-a).hypot(y-b) > 4.9);
        }
        let [x,y,_] = at(i);
        assert!(x.hypot(y) >= BY_AIRCRAFT && x.hypot(y) < 71.0);
    }
    assert!(group_destination([0.; 3], Duration::ZERO, GROUP_SLOTS).is_err());
    assert!(group_destination([0.; 3], Duration::from_secs(4), 0).is_err());
    assert!(group_destination([99_999., 0., 0.], Duration::ZERO, 0).is_err());
}

/// Builds up to 191 lay slots 0 to 63 out in these rings and refuse slot
/// 64 on; ours must put every one of those 64 in the same spot, so a group of
/// old and new games lands apart, and nothing of ours may come near them.
#[test]
fn old_and_new_games_land_in_the_same_spots_and_apart() {
    use std::time::Duration;
    fn old_layout(slot: u8) -> Option<[f32; 2]> {
        let rings: [(u8, f32); 4] = [(6, 16.0), (12, 29.0), (18, 42.0), (28, 55.0)];
        let mut at = slot;
        let (count, radius) = rings.into_iter().find(|(count, _)| {
            let here = at < *count;
            if !here { at -= count; }
            here
        })?;
        let angle = f32::from(at) * std::f32::consts::TAU / f32::from(count);
        let (dy, dx) = angle.sin_cos();
        Some([radius * dx, radius * dy])
    }
    let new = |slot| group_destination([0.; 3], Duration::ZERO, slot).unwrap();
    for slot in 0..64 {
        let [x, y] = old_layout(slot).unwrap();
        let [a, b, _] = new(slot);
        assert!((x - a).abs() < 1e-3 && (y - b).abs() < 1e-3, "slot {slot}");
    }
    assert!(old_layout(64).is_none(), "191 has no slot 64");
    // Every slot of ours past the old ones keeps clear of every old one.
    for slot in 64..GROUP_SLOTS {
        let [a, b, _] = new(slot);
        for old in 0..64 {
            let [x, y] = old_layout(old).unwrap();
            assert!((x - a).hypot(y - b) > 4.9, "slot {slot} near old {old}");
        }
    }
}

#[test]
fn everybody_in_a_group_uses_the_same_centre() {
    let fresh = Duration::ZERO;
    let slot = |x, age, n| group_slot([0.; 3], [x, 0., 0.], age, n);
    // Two games that see the target in different places.
    assert_eq!(slot(0., fresh, 0).unwrap(), [16., 0., 0.5]);
    assert_eq!(slot(3., fresh, 0).unwrap(), [16., 0., 0.5]);
    assert_eq!(slot(11., fresh, 0).unwrap(), [16., 0., 0.5], "the target walked off");
    assert!(slot(501., fresh, 0).is_err(), "the target isn't there any more");
    assert!(slot(f32::NAN, fresh, 0).is_err());
    assert!(slot(0., Duration::from_secs(4), 0).is_err(), "not seen lately");
}
