//! Resource ownership is not steering ownership. Only opted-in script cars
//! participate; no change to the wire format or to the admission of seats.
use super::*;

type Session = (u32, usize);

pub(super) struct Grant {
    instance: Arc<()>,
    holder: Session,
}

struct Rider {
    session: Session,
    zone: u32,
    parent: u32,
    model: u64,
    seat: i8,
    at: Instant,
}

impl Rider {
    fn from_peer(p: &Peer) -> Option<Self> {
        // car and seat_parent are replaced together on every admitted state.
        // car requires IN_VEHICLE; seat_parent requires an admitted exact link.
        let (model, driver, seat, at) = p.car?;
        if !p.announced || seat < -1 || (seat == -1 && !driver) || p.conn.close_reason().is_some() {
            return None;
        }
        Some(Self { session: (p.info.id, p.conn.stable_id()), zone: p.zone,
            parent: p.seat_parent?, model, seat, at })
    }
}

impl Grant {
    fn belongs_to(&self, instance: &Arc<()>) -> bool { Arc::ptr_eq(instance, &self.instance) }

    // Only a departing holder gives up removal rights. A departing simulator
    // alone returns simulation to the holder, without a nearest-player election.
    fn leave(&mut self, leaving: Session, simulator: u32, zone: u32, id: u32,
             model: u64, riders: &[Rider], now: Instant) -> Change {
        if self.holder != leaving {
            return if simulator == leaving.0 { Change::Return(self.holder.0) } else { Change::Keep };
        }
        let next = riders.iter().filter(|r| r.session.0 != leaving.0 && r.zone == zone &&
            r.parent == id && r.model == model && now.duration_since(r.at) <= Duration::from_secs(2))
            .min_by_key(|r| (r.seat, r.session.0));
        let Some(r) = next else { return Change::Remove };
        self.holder = r.session;
        Change::Transfer(r.session.0)
    }
}

#[derive(Debug, PartialEq)]
enum Change { Keep, Return(u32), Transfer(u32), Remove }

impl Hub {
    pub(super) fn release_cars(&mut self, leaving: Session, zone: u32) {
        if self.grants.is_empty() { return; }
        let now = Instant::now();
        let riders: Vec<_> = self.peers.values().filter_map(Rider::from_peer).collect();
        let ids: Vec<_> = self.grants.keys().copied().collect();
        for id in ids {
            let o = &self.objects[&id];
            if o.auto_place && o.owner == leaving.0 {
                self.erase_car(id, zone, leaving.0);
                continue;
            }
            let change = self.grants.get_mut(&id).unwrap()
                .leave(leaving, o.owner, zone, id, o.model, &riders, now);
            match change {
                Change::Keep => {}
                Change::Remove => self.erase_car(id, zone, leaving.0),
                Change::Transfer(next) | Change::Return(next) => {
                    if o.owner != next {
                        let o = self.objects.get_mut(&id).unwrap();
                        o.assign_owner(next);
                        let object = o.clone();
                        bump(&mut self.object_window.transferred, object.kind);
                        self.tell_zone(zone, leaving.0, &ServerMsg::Object { object });
                    }
                    if matches!(change, Change::Transfer(_)) {
                        let _ = self.peers[&next].tx.send(ServerMsg::Notice {
                            text: format!("Car #{id} is yours now. /dv removes it."),
                        });
                    }
                }
            }
        }
    }

    fn erase_car(&mut self, object: u32, zone: u32, except: u32) {
        if let Some(o) = self.remove_object(object) {
            bump(&mut self.object_window.removed, o.kind);
            self.tell_zone(zone, except, &ServerMsg::Removed { object });
        }
    }

    fn held(&self, instance: &Arc<()>, who: Session) -> Vec<u32> {
        self.grants.iter().filter(|(_, g)| g.belongs_to(instance) && g.holder == who)
            .map(|(&id, _)| id).collect()
    }
}

/// How far from its holder a placed car may be made: as far as the world is
/// loaded around them, so a race's car comes on its grid spot while the
/// racer is still at the organizer, 100 m off (30 m before 2026-12-14).
pub const PLACE_REACH: f32 = 150.;

fn spawn_origin(at: [f32; 3], heading: f32, place: Option<([f32; 3], f32)>) -> Option<([f32; 3], f32, bool)> {
    let (pos, heading) = match place {
        Some((pos, heading)) => {
            let (dx, dy, dz) = (pos[0] - at[0], pos[1] - at[1], pos[2] - at[2]);
            if (dx * dx + dy * dy + dz * dz).sqrt() > PLACE_REACH || !heading.is_finite() { return None; }
            (pos, heading.rem_euclid(360.))
        }
        None => {
            let (sin, cos) = heading.to_radians().sin_cos();
            ([at[0] - sin * 5., at[1] + cos * 5., at[2]], heading)
        }
    };
    if !heading.is_finite() || !pos.iter().all(|x| x.is_finite()) { return None; }
    Some((pos, heading, place.is_none()))
}

#[test]
fn a_race_grid_point_is_exact_even_if_identical_to_the_default() {
    let start = [12., 7., 1.];
    let (seed, heading, automatic) = spawn_origin(start, 0., None).unwrap();
    assert_eq!((seed, heading, automatic), ([12., 12., 1.], 0., true));
    assert_eq!(spawn_origin(start, 0., Some((seed, heading))), Some((seed, heading, false)));
    // Beyond the reach (PLACE_REACH) of the start: refused.
    assert!(spawn_origin(start, 0., Some(([12., 7. + PLACE_REACH + 1., 1.], heading))).is_none());
}

impl Handle {
    /// Opt-in only. Keep the same lock through pose lookup, allocation,
    /// registration and publication. Never clear old cars on a failed spawn.
    pub fn spawn_held_car(&self, instance: &Arc<()>, id: u32, model: u64) -> Option<u32> {
        self.spawn_held_car_at(instance, id, model, None, 0)
    }

    /// As [`Self::spawn_held_car`], at `place` (a position and heading in
    /// degrees) instead of 5 m ahead: within [`PLACE_REACH`] of the holder,
    /// whose game makes the car. `version` is one of the model's presets (a
    /// police or taxi version), 0 for the plain car: it is stored as the car's
    /// first looks, which every game gets with the car and the holder's game
    /// replaces with the full ones.
    pub fn spawn_held_car_at(&self, instance: &Arc<()>, id: u32, model: u64, place: Option<([f32; 3], f32)>, version: u32) -> Option<u32> {
        let mut h = hub(&self.hub);
        let p = h.peers.get(&id)?;
        if model == 0 || !p.announced || p.conn.close_reason().is_some() { return None; }
        let (holder, zone) = ((id, p.conn.stable_id()), p.zone);
        let (at, heading) = (p.pos?, p.heading);
        let (pos, heading, auto_place) = spawn_origin(at, heading, place)?;
        let old = h.held(instance, holder);
        let (said, msg) = h.spawn_object(id, ObjectKind::Vehicle, model, pos, heading, auto_place);
        let Some(ServerMsg::Object { mut object }) = msg else { return None };
        let oid = object.id;
        object.looks = crate::VehicleLooks { version: 1, model, preset: version, spawn_preset: (version != 0).then_some(version), ..Default::default() }.checked();
        if let Some(stored) = h.objects.get_mut(&oid) { stored.looks = object.looks.clone(); }
        h.grants.insert(oid, Grant { instance: instance.clone(), holder });
        h.tell_zone(zone, 0, &ServerMsg::Object { object });
        for car in old {
            // Even an old link may be a passenger on a shaky connection.
            if !h.peers.values().any(|p| p.seat_parent == Some(car)) {
                h.erase_car(car, zone, 0);
            }
        }
        drop(h);
        (self.log)(said);
        Some(oid)
    }

    pub fn remove_held_car(&self, instance: &Arc<()>, id: u32) -> bool {
        let mut h = hub(&self.hub);
        let Some(p) = h.peers.get(&id) else { return false };
        let zone = p.zone;
        let held = h.held(instance, (id, p.conn.stable_id()));
        let Some(car) = p.seat_parent.filter(|c| held.contains(c)).or_else(|| held.last().copied())
            else { return false };
        h.erase_car(car, zone, 0);
        true
    }

    pub fn stop_cars(&self, instance: &Arc<()>) {
        let mut h = hub(&self.hub);
        let cars: Vec<_> = h.grants.iter().filter(|(_, g)| g.belongs_to(instance))
            .map(|(&id, _)| (id, h.zone_of(h.objects[&id].owner))).collect();
        for (car, zone) in cars { h.erase_car(car, zone, 0); }
    }
}

#[test]
fn a_chosen_version_is_the_cars_first_looks_for_everyone() {
    use crate::{client::Client, identity::Identity, proto::PlayerState};
    let rt = tokio::runtime::Runtime::new().unwrap();
    let options = ServerOptions { bind: "127.0.0.1:0".parse().unwrap(), max_players: 8, ..Default::default() };
    let server = rt.block_on(start(options, |_| {})).unwrap();
    let join = |name| Client::connect(&server.addr.to_string(), name, Identity::generate().unwrap()).unwrap();
    let wait = |what: &dyn Fn() -> bool| {
        let until = Instant::now() + Duration::from_secs(10);
        while !what() && Instant::now() < until { std::thread::sleep(Duration::from_millis(10)); }
        assert!(what());
    };
    let (holder, near) = (join("Holder"), join("Near"));
    wait(&|| holder.view().id.is_some() && near.view().players.len() == 1);
    let id = holder.view().id.unwrap();
    holder.send_state(PlayerState { seq: 1, pos: [1., 2., 3.], ..PlayerState::default() });
    let fleet = Arc::new(());
    let mut car = None;
    let until = Instant::now() + Duration::from_secs(10);
    while car.is_none() && Instant::now() < until {
        car = server.handle().spawn_held_car_at(&fleet, id, 0x3d45, None, 0xaa5c_6802);
        std::thread::sleep(Duration::from_millis(10));
    }
    let car = car.unwrap();
    let late = join("Late");
    for game in [&holder, &near, &late] {
        wait(&|| game.view().objects.get(&car).and_then(|o| o.looks.as_ref())
            .is_some_and(|l| (l.model, l.preset, l.parts.len()) == (0x3d45, 0xaa5c_6802, 0)));
    }
    // The plain car carries no looks, as before versions existed.
    let plain = server.handle().spawn_held_car(&fleet, id, 0x3d45).unwrap();
    wait(&|| near.view().objects.contains_key(&plain));
    assert!(near.view().objects[&plain].looks.is_none());
}

#[cfg(test)]
mod tests {
    use super::*;
    use Change::*;

    fn rider(id: u32, seat: i8, at: Instant) -> Rider {
        Rider { session: (id, 100), zone: 3, parent: 8, model: 7, seat, at }
    }

    fn grant() -> Grant { Grant { instance: Arc::new(()), holder: (1, 100) } }

    #[test]
    fn maker_exits_with_another_steering_then_two_more_exit_same_second() {
        let t = Instant::now();
        let mut car = grant();
        let riders = [rider(4, 0, t), rider(3, 0, t), rider(2, 2, t), rider(5, -1, t)];
        assert_eq!(car.leave((1, 100), 5, 3, 8, 7, &riders, t), Transfer(5));
        assert_eq!(car.leave((5, 100), 5, 3, 8, 7, &riders[..3], t), Transfer(3));
        assert_eq!(car.leave((3, 100), 3, 3, 8, 7, &[], t), Remove);
    }

    #[test]
    fn zone_exit_uses_old_zone_exact_passenger_not_nearer_bystander() {
        let t = Instant::now();
        let mut car = grant();
        let riders = [Rider { zone: 4, ..rider(2, -1, t) },
            Rider { parent: 9, ..rider(3, -1, t) }, Rider { model: 6, ..rider(4, -1, t) },
            rider(5, -1, t - Duration::from_millis(2001)), rider(6, 1, t - Duration::from_secs(2))];
        assert_eq!(car.leave((1, 100), 1, 3, 8, 7, &riders, t), Transfer(6));
        assert_eq!(car.leave((6, 100), 6, 3, 8, 7, &riders[..4], t), Remove);
    }

    #[test]
    fn steering_exit_and_same_id_reconnect_do_not_steal_rights() {
        let t = Instant::now();
        let mut car = grant();
        assert_eq!(car.leave((2, 100), 2, 3, 8, 7, &[], t), Return(1));
        assert_eq!(car.leave((1, 99), 2, 3, 8, 7, &[], t), Keep);
        assert_eq!(car.holder, (1, 100));
    }

    #[test]
    fn stop_matches_transferred_cars_but_not_a_reload() {
        let t = Instant::now();
        let mut car = grant();
        let old = car.instance.clone();
        assert_eq!(car.leave((1, 100), 1, 3, 8, 7, &[rider(2, 0, t)], t), Transfer(2));
        assert!(car.belongs_to(&old));
        assert!(!car.belongs_to(&grant().instance));
    }
}
