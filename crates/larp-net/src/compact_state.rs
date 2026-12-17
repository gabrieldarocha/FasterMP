//! Server -> receiver only, for receivers that agreed to [`COMPACT_STATE`].
//! A player's or object's state without the fields that hold their default
//! (no weapon, no car, no aim...): a set of bits says which follow. Lossless:
//! [`unpack`] gives back the very bytes [`pack`] was given, so receivers read
//! the same state as before. Each packet stands alone.
//!
//! [`COMPACT_STATE`]: crate::world::COMPACT_STATE
use crate::proto::Datagram;

const STATE: u8 = 0x82;
const OBJECT: u8 = 0x83;
/// The legacy tags of [`Datagram::State`] and [`Datagram::Object`].
const LEGACY: [u8; 2] = [1, 3];
/// The legacy fixed part; what follows it (extensions) is copied as it is.
const FIXED: usize = 95;
/// Kept always: who, seq, time, place, heading. Then health and flags.
const HEAD: std::ops::Range<usize> = 1..29;
const HEALTH_FLAGS: std::ops::Range<usize> = 45..49;
/// The rest of the fixed part: where it starts, how long, its default byte.
const OPTIONAL: [(usize, usize, u8); 10] = [
    (29, 4, 0),     // speed
    (33, 12, 0),    // velocity
    (49, 8, 0),     // weapon
    (57, 8, 0),     // vehicle
    (65, 8, 0),     // model
    (73, 4, 0),     // pitch
    (77, 4, 0),     // roll
    (81, 1, 0x80),  // seat: NO_SEAT
    (82, 12, 0),    // aim
    (94, 1, 0),     // doors
];
const KNOWN: u16 = (1 << OPTIONAL.len()) - 1;
/// Longer than any legacy state the decoder takes (its extensions included).
const LIMIT: usize = 256;

/// The compact form of a legacy state or object datagram; `None` if it is
/// not one this can take back exactly.
pub(crate) fn pack(b: &[u8]) -> Option<Vec<u8>> {
    let tag = match *b.first()? {
        1 => STATE,
        3 => OBJECT,
        _ => return None,
    };
    if b.len() < FIXED || b.len() > LIMIT {
        return None;
    }
    Datagram::decode(b)?;
    let mut out = Vec::with_capacity(b.len());
    out.push(tag);
    out.extend_from_slice(&b[HEAD]);
    out.extend_from_slice(&b[HEALTH_FLAGS]);
    let mut present = 0u16;
    let at = out.len();
    out.extend_from_slice(&[0, 0]);
    for (i, &(start, len, default)) in OPTIONAL.iter().enumerate() {
        let field = &b[start..start + len];
        if field.iter().any(|&x| x != default) {
            present |= 1 << i;
            out.extend_from_slice(field);
        }
    }
    out[at..at + 2].copy_from_slice(&present.to_le_bytes());
    out.extend_from_slice(&b[FIXED..]);
    Some(out)
}

/// The legacy bytes of a compact state; `None` for anything else.
pub(crate) fn unpack(b: &[u8]) -> Option<Vec<u8>> {
    let legacy = match *b.first()? {
        STATE => LEGACY[0],
        OBJECT => LEGACY[1],
        _ => return None,
    };
    if b.len() > LIMIT {
        return None;
    }
    let head = HEAD.len() + HEALTH_FLAGS.len();
    let present = u16::from_le_bytes(b.get(1 + head..3 + head)?.try_into().ok()?);
    if present & !KNOWN != 0 {
        return None;
    }
    let mut out = vec![0u8; FIXED];
    out[0] = legacy;
    out[HEAD].copy_from_slice(b.get(1..1 + HEAD.len())?);
    out[HEALTH_FLAGS].copy_from_slice(b.get(1 + HEAD.len()..1 + head)?);
    let mut at = 3 + head;
    for (i, &(start, len, default)) in OPTIONAL.iter().enumerate() {
        if present & (1 << i) != 0 {
            out[start..start + len].copy_from_slice(b.get(at..at + len)?);
            at += len;
        } else {
            out[start..start + len].fill(default);
        }
    }
    out.extend_from_slice(&b[at..]);
    Datagram::decode(&out)?;
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{flags, DriverInputs, PlayerState, VehicleLights};

    fn on_foot() -> PlayerState {
        PlayerState {
            seq: 7, time: 1234, model: 42, health: 200, heading: 93.5, speed: 3.25,
            velocity: [1.5, -2.0, 0.0], pos: [-1200.5, 3400.25, 31.0], flags: flags::RUNNING,
            ..Default::default()
        }
    }

    #[test]
    fn gives_back_the_same_bytes() {
        let foot = on_foot();
        let armed = PlayerState { weapon: 0x1234_5678_9abc_def0, aim: [1.0, 2.0, -3.0], ..foot };
        let still = PlayerState { speed: 0.0, velocity: [0.0; 3], ..foot };
        let negative_zero = PlayerState { speed: -0.0, ..foot };
        let car = PlayerState {
            vehicle: 99, seat: -1, seat_parent: 5, flags: flags::IN_VEHICLE | flags::DRIVER,
            pitch: 2.5, roll: -1.0, doors: 3,
            driver_inputs: Some(DriverInputs { steer: 0.2, throttle: 0.45, ..Default::default() }),
            lights: Some(VehicleLights { flags: 1, siren: 2 }),
            ..foot
        };
        for s in [foot, armed, still, negative_zero, car, PlayerState::default()] {
            for d in [Datagram::State { from: 9, state: s }, Datagram::Object { id: 11, state: s }] {
                let legacy = d.encode();
                let compact = pack(&legacy).unwrap();
                assert!(compact.len() <= legacy.len() + 2, "{} {}", compact.len(), legacy.len());
                assert_eq!(unpack(&compact).unwrap(), legacy);
                assert_eq!(Datagram::decode(&unpack(&compact).unwrap()), Datagram::decode(&legacy));
            }
        }
    }

    #[test]
    fn on_foot_is_much_smaller() {
        let legacy = Datagram::State { from: 9, state: on_foot() }.encode();
        let compact = pack(&legacy).unwrap();
        assert_eq!((legacy.len(), compact.len()), (95, 59));
    }

    #[test]
    fn refuses_what_it_does_not_know() {
        assert!(pack(&[2; 17]).is_none());
        assert!(unpack(&Datagram::State { from: 1, state: on_foot() }.encode()).is_none());
        let compact = pack(&Datagram::State { from: 1, state: on_foot() }.encode()).unwrap();
        for i in 0..compact.len() {
            assert!(unpack(&compact[..i]).is_none(), "{i}");
        }
        let mut unknown = compact.clone();
        unknown[34] |= 0x80;
        assert!(unpack(&unknown).is_none());
        let mut long = compact;
        long.resize(LIMIT + 1, 0);
        assert!(unpack(&long).is_none());
    }

    #[test]
    fn object_with_sp01_di01_vl01_ar01_and_cf01_round_trips_losslessly() {
        use crate::proto::{CombatState, combat_flags, light_flags};
        let s = PlayerState {
            vehicle: 0xDEAD_BEEF,
            seat: 0,
            seat_parent: 77,
            flags: flags::IN_VEHICLE | flags::SHOOTING,
            weapon: 0x1122_3344,
            pitch: 1.5,
            roll: -0.5,
            doors: 0b0000_0101,
            aim: [10.0, 20.0, 30.0],
            driver_inputs: Some(DriverInputs {
                steer: -1.0,
                throttle: 1.0,
                brake: 0.0,
                handbrake: false,
            }),
            lights: Some(VehicleLights {
                flags: light_flags::HEADLIGHTS | light_flags::SIREN,
                siren: 4,
            }),
            armour: Some(80.0),
            combat: Some(CombatState {
                flags: combat_flags::IN_COMBAT | combat_flags::VEHICLE_COMBAT,
                target: 5,
            }),
            ..on_foot()
        };
        for d in [
            Datagram::Object { id: 42, state: s },
            Datagram::State { from: 9, state: s },
        ] {
            let legacy = d.encode();
            let compact = pack(&legacy).unwrap();
            assert_eq!(unpack(&compact).unwrap(), legacy);
            assert_eq!(Datagram::decode(&unpack(&compact).unwrap()), Some(d));
        }
    }
}
