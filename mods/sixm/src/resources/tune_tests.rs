//! `car.tune` and `car.tuned` for a resource, on a host that answers only
//! the natives the car you drive is found with and the two a tune calls.

use std::cell::RefCell;
use std::ffi::{CString, c_char, c_void};
use std::sync::MutexGuard;
use std::time::{Duration, Instant};

use larp_mod_api::{
    Api, CommandFn, Guid, Mod, RawPad, RawRow, ScriptStartFn, TickFn, VERSION, natives as n,
};
use larp_net::{NetObject, ObjectKind, PlayerInfo, PlayerState, flags};

use super::*;

const ME: [u64; 2] = [10, 1];
const OTHER: [u64; 2] = [11, 1];
const CAR: [u64; 2] = [30, 2];
const POWER: u64 = n::SET_VEHICLE_CHEAT_POWER_INCREASE;
const TOP: u64 = n::MODIFY_VEHICLE_TOP_SPEED;

struct Game {
    in_car: bool,
    /// Who sits in the driver's seat; nobody when zero.
    driver: [u64; 2],
    dead: bool,
    /// This game has neither tune function.
    no_native: bool,
    /// Each tune call the game was given: the native, the car and the number.
    calls: Vec<(u64, [u64; 2], f32)>,
}
impl Default for Game {
    fn default() -> Self {
        Game {
            in_car: true,
            driver: ME,
            dead: false,
            no_native: false,
            calls: vec![],
        }
    }
}
thread_local! {
    static GAME: RefCell<Game> = RefCell::new(Game::default());
    static DATA: RefCell<CString> = RefCell::new(CString::default());
}

extern "C" fn invoke(hash: u64, args: *const u64, count: u32, out: *mut u64) -> bool {
    // SAFETY: by the ABI, `count` slots and room for four results.
    let (args, out) = unsafe {
        (
            std::slice::from_raw_parts(args, count as usize),
            std::slice::from_raw_parts_mut(out, 4),
        )
    };
    out.fill(0);
    GAME.with_borrow_mut(|g| {
        match hash {
            n::PLAYER_PED_ID => out[..2].copy_from_slice(&ME),
            n::IS_PED_IN_ANY_VEHICLE => out[0] = g.in_car.into(),
            n::GET_VEHICLE_PED_IS_USING => out[..2].copy_from_slice(&CAR),
            n::GET_PED_IN_VEHICLE_SEAT => {
                if args[2] as u32 as i32 == -1 {
                    out[..2].copy_from_slice(&g.driver);
                }
            }
            n::DOES_ENTITY_EXIST => out[0] = 1,
            n::IS_ENTITY_DEAD => out[0] = g.dead.into(),
            n::IS_ENTITY_A_MISSION_ENTITY => {}
            POWER | TOP if !g.no_native => {
                g.calls
                    .push((hash, [args[0], args[1]], f32::from_bits(args[2] as u32)));
            }
            _ => return false,
        }
        true
    })
}

extern "C" fn log(_: *const c_char, _: *const c_char) {}
extern "C" fn register(_: TickFn, _: *mut c_void) {}
extern "C" fn key(_: u32) -> bool {
    false
}
extern "C" fn exists(_: u64) -> bool {
    GAME.with_borrow(|g| !g.no_native)
}
extern "C" fn ticks() -> u64 {
    0
}
extern "C" fn command(_: *const c_char, _: CommandFn, _: *mut c_void) {}
extern "C" fn reply(_: *const c_char) {}
extern "C" fn panel(_: u32, _: u16, _: *const RawRow, _: u32) -> bool {
    true
}
extern "C" fn hide(_: u32) {}
extern "C" fn notify(_: *const c_char, _: u32) {}
extern "C" fn toggle(_: bool) {}
extern "C" fn pad(_: *mut RawPad) -> bool {
    false
}
extern "C" fn data_dir() -> *const c_char {
    DATA.with_borrow(|d| d.as_ptr())
}
extern "C" fn seconds() -> f64 {
    0.0
}
extern "C" fn on_script_start(_: ScriptStartFn, _: *mut c_void) {}
extern "C" fn typed(_: *mut u32, _: u32) -> u32 {
    0
}
static API: Api = Api {
    size: std::mem::size_of::<Api>() as u32,
    version: VERSION,
    log,
    on_tick: register,
    invoke,
    key_pressed: key,
    key_down: key,
    native_exists: exists,
    tick_count: ticks,
    on_command: command,
    reply,
    show_panel: panel,
    hide_panel: hide,
    notify,
    capture_input: toggle,
    pad,
    pad_pressed: key,
    data_dir,
    on_unload: register,
    seconds,
    on_script_start,
    bare_content: toggle,
    want_text: toggle,
    typed,
};

/// A game, a player connected to a server, and a resource to script it. The
/// held guard keeps the game mode (a static that `ride` reads) to this test.
struct Rig {
    vm: Vm,
    shared: Rc<RefCell<Shared>>,
    m: Mod,
    t0: Instant,
    _alone: MutexGuard<'static, ()>,
}

impl Rig {
    fn new(name: &str, game: impl FnOnce(&mut Game)) -> Rig {
        let alone = crate::story::MODE_TEST
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::story::read_again();
        crate::car_tune::forget();
        // A road car unless a test says otherwise: this host has no class to read.
        crate::car_tune::fake_class(Some(crate::carinput::VehicleClass::Road));
        GAME.with_borrow_mut(|g| {
            *g = Game::default();
            game(g);
        });
        let m = Mod::new(&API, "car-tune-test").unwrap();
        let vm = Vm::new(name, Limits::CLIENT, |_| {}).unwrap();
        let shared = Rc::new(RefCell::new(Shared::default()));
        car_functions(&vm, &shared, &m).unwrap();
        shared.borrow_mut().view = Some(std::sync::Arc::new(View {
            id: Some(1),
            ..View::default()
        }));
        Rig {
            vm,
            shared,
            m,
            t0: Instant::now(),
            _alone: alone,
        }
    }

    fn run(&self, code: &str) {
        self.vm.load("test", code).unwrap();
    }

    /// One tick of the game, `ms` after the start; the calls it made.
    fn tick(&self, ms: u64) -> Vec<(u64, f32)> {
        let view = self.shared.borrow().view.clone();
        crate::car_tune::tick(
            &self.m,
            view.as_deref(),
            self.t0 + Duration::from_millis(ms),
        );
        GAME.with_borrow_mut(|g| {
            std::mem::take(&mut g.calls)
                .into_iter()
                .map(|(native, car, v)| {
                    assert_eq!(car, CAR, "always the car driven");
                    (native, v)
                })
                .collect()
        })
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        crate::car_tune::forget();
        crate::story::read_again();
    }
}

#[test]
fn a_game_no_script_tunes_is_never_called() {
    let rig = Rig::new("garage", |_| {});
    for ms in [0, 16, 1500, 3000] {
        assert!(rig.tick(ms).is_empty());
    }
    // Asking for nothing, asking for nothing again and reading are no tune.
    rig.run("car.tune(nil); car.tune({}); assert(car.tuned() == nil)");
    GAME.with_borrow_mut(|g| g.in_car = false);
    for ms in [3100, 4500, 9000] {
        assert!(rig.tick(ms).is_empty());
    }
}

#[test]
fn a_tune_goes_on_while_you_drive_and_comes_off_when_you_leave() {
    let rig = Rig::new("garage", |_| {});
    rig.run("assert(car.tune({power = 2, top = -20}) == true)");
    // Power x2 is called as 1.0: the game drives with one plus that.
    assert_eq!(rig.tick(0), vec![(POWER, 1.0), (TOP, -20.0)]);
    assert!(rig.tick(16).is_empty());
    GAME.with_borrow_mut(|g| g.in_car = false);
    // Back to the car's own values: power stored 0.0 (not 1.0), top speed 0.
    assert_eq!(rig.tick(32), vec![(POWER, 0.0), (TOP, 0.0)]);
    for ms in [48, 2000, 8000] {
        assert!(rig.tick(ms).is_empty(), "nothing on foot");
    }
    // Getting back in puts it on again.
    GAME.with_borrow_mut(|g| g.in_car = true);
    assert_eq!(rig.tick(9000), vec![(POWER, 1.0), (TOP, -20.0)]);
}

#[test]
fn the_tune_is_given_again_each_second_and_when_it_changes() {
    let rig = Rig::new("garage", |_| {});
    rig.run("car.tune({power = 2})");
    assert_eq!(rig.tick(0), vec![(POWER, 1.0)]);
    assert!(rig.tick(500).is_empty());
    assert!(rig.tick(999).is_empty());
    assert_eq!(rig.tick(1000), vec![(POWER, 1.0)]);
    // A script that sets it every frame costs the game one call a second.
    for ms in (1016..1990).step_by(16) {
        rig.run("car.tune({power = 2})");
        assert!(rig.tick(ms).is_empty());
    }
    rig.run("car.tune({power = 1.5, top = 30})");
    assert_eq!(rig.tick(2000), vec![(POWER, 0.5), (TOP, 30.0)]);
    // Taking the top speed out puts back the top speed and leaves the power.
    rig.run("car.tune({power = 1.5})");
    assert_eq!(rig.tick(2016), vec![(TOP, 0.0)]);
}

#[test]
fn every_number_is_clamped_before_the_game_gets_it() {
    let rig = Rig::new("garage", |_| {});
    rig.run("car.tune({power = 99, top = 1e9})");
    assert_eq!(rig.tick(0), vec![(POWER, 2.0), (TOP, 100.0)]);
    rig.run("car.tune({power = -5, top = -1e9})");
    assert_eq!(rig.tick(16), vec![(POWER, -0.5), (TOP, -50.0)]);
    rig.run("car.tune({power = 0.5, top = 100})");
    // The power is the same as before and is not given again.
    assert_eq!(rig.tick(32), vec![(TOP, 100.0)]);
}

#[test]
fn a_bad_call_raises_and_changes_nothing() {
    let rig = Rig::new("garage", |_| {});
    rig.run("car.tune({power = 2})");
    for bad in [
        "car.tune(5)",
        "car.tune(true)",
        "car.tune('fast')",
        "car.tune({power = '2'})",
        "car.tune({power = 0/0})",
        "car.tune({top = math.huge})",
        "car.tune({power = {}})",
    ] {
        assert!(rig.vm.load("bad", bad).is_err(), "{bad}");
    }
    // Still the tune before the mistakes.
    rig.run("local t = car.tuned(); assert(t.power == 2 and t.top == nil)");
    assert_eq!(rig.tick(0), vec![(POWER, 1.0)]);
}

#[test]
fn tuned_gives_what_was_set_and_nothing_after_it_is_cleared() {
    let rig = Rig::new("garage", |_| {});
    rig.run("assert(car.tuned() == nil)");
    // The same on foot: it is what was set, not what the car has.
    GAME.with_borrow_mut(|g| g.in_car = false);
    rig.run("car.tune({power = 2.5, top = 40})");
    rig.run("local t = car.tuned(); assert(t.power == 2.5 and t.top == 40)");
    // Out of range reads back as it was clamped.
    rig.run(
        "car.tune({power = 50}); local t = car.tuned(); assert(t.power == 3.0 and t.top == nil)",
    );
    rig.run("car.tune(nil); assert(car.tuned() == nil)");
}

#[test]
fn a_resource_that_stops_or_fails_to_start_gives_the_car_back() {
    for failed in [false, true] {
        let rig = Rig::new("garage", |_| {});
        rig.run("car.tune({power = 2, top = 10})");
        assert_eq!(rig.tick(0), vec![(POWER, 1.0), (TOP, 10.0)]);
        if failed {
            // The start failed after the script had asked: no VM runs to
            // stop, and `drop_claims` is what lets go.
            drop_claims(&rig.shared, "garage");
        } else {
            crate::car_tune::release("garage");
        }
        assert_eq!(
            rig.tick(16),
            vec![(POWER, 0.0), (TOP, 0.0)],
            "failed start: {failed}"
        );
        assert!(rig.tick(2000).is_empty());
        rig.run("assert(car.tuned() == nil)");
    }
}

#[test]
fn another_resource_keeps_its_tune_when_one_stops() {
    let rig = Rig::new("garage", |_| {});
    rig.run("car.tune({power = 2})");
    crate::car_tune::set(
        "race",
        crate::car_tune::Tune {
            power: None,
            top: Some(20.0),
        },
    );
    assert_eq!(rig.tick(0), vec![(POWER, 1.0), (TOP, 20.0)]);
    crate::car_tune::release("garage");
    assert_eq!(rig.tick(16), vec![(POWER, 0.0)]);
    crate::car_tune::release("race");
    assert_eq!(rig.tick(32), vec![(TOP, 0.0)]);
}

#[test]
fn only_the_driver_of_a_living_car_in_a_server_is_tuned() {
    let rig = Rig::new("garage", |_| {});
    rig.run("car.tune({power = 2, top = 10})");
    // Someone else drives (a passenger seat for us), nobody drives, the car
    // is a wreck, we are on foot, or no server: no call.
    GAME.with_borrow_mut(|g| g.driver = OTHER);
    assert!(rig.tick(0).is_empty());
    GAME.with_borrow_mut(|g| g.driver = [0, 0]);
    assert!(rig.tick(16).is_empty());
    GAME.with_borrow_mut(|g| (g.driver, g.dead) = (ME, true));
    assert!(rig.tick(32).is_empty());
    GAME.with_borrow_mut(|g| (g.dead, g.in_car) = (false, false));
    assert!(rig.tick(48).is_empty());
    GAME.with_borrow_mut(|g| g.in_car = true);
    rig.shared.borrow_mut().view = None;
    assert!(rig.tick(64).is_empty());
    rig.shared.borrow_mut().view = Some(std::sync::Arc::new(View {
        id: None,
        ..View::default()
    }));
    assert!(rig.tick(80).is_empty());
    // And once we do drive it, it goes on.
    rig.shared.borrow_mut().view = Some(std::sync::Arc::new(View {
        id: Some(1),
        ..View::default()
    }));
    assert_eq!(rig.tick(96), vec![(POWER, 1.0), (TOP, 10.0)]);
    // The car is taken from us mid-drive: what was given is put back.
    GAME.with_borrow_mut(|g| g.driver = OTHER);
    assert_eq!(rig.tick(112), vec![(POWER, 0.0), (TOP, 0.0)]);
}

#[test]
fn only_road_cars_and_motorbikes_are_tuned_and_car_tune_says_why() {
    use crate::carinput::VehicleClass;
    use crate::car_tune::POWER_ROAD_ONLY;
    for class in [VehicleClass::Road, VehicleClass::Bike] {
        let rig = Rig::new("garage", |_| {});
        crate::car_tune::fake_class(Some(class));
        rig.run("local ok, why = car.tune({power = 2, top = 10}); assert(ok == true and why == nil)");
        assert_eq!(rig.tick(0), vec![(POWER, 1.0), (TOP, 10.0)], "{class:?}");
    }
    for class in [VehicleClass::Boat, VehicleClass::Heli, VehicleClass::Plane, VehicleClass::Other] {
        let rig = Rig::new("garage", |_| {});
        crate::car_tune::fake_class(Some(class));
        // Kept all the same, with the reason it does not go on this one.
        rig.run(&format!(
            "local ok, why = car.tune({{power = 2, top = 10}}); assert(ok == true and why == {POWER_ROAD_ONLY:?}, tostring(why))"
        ));
        rig.run("local t = car.tuned(); assert(t.power == 2 and t.top == 10)");
        for ms in [0, 16, 1500, 3000] {
            assert!(rig.tick(ms).is_empty(), "{class:?}");
        }
        // Clearing it gives no reason.
        rig.run("local ok, why = car.tune(nil); assert(ok == true and why == nil)");
    }
    // A class not known yet: nothing goes on, and no reason is given.
    let rig = Rig::new("garage", |_| {});
    crate::car_tune::fake_class(None);
    rig.run("local ok, why = car.tune({power = 2}); assert(ok == true and why == nil)");
    assert!(rig.tick(0).is_empty());
    assert!(rig.tick(500).is_empty());
    // Read again a second later (`car.tune` read it a moment after the
    // start), now a road car: it goes on.
    crate::car_tune::fake_class(Some(VehicleClass::Road));
    assert_eq!(rig.tick(1500), vec![(POWER, 1.0)]);
    // On foot nothing is refused: the tune waits for a car.
    GAME.with_borrow_mut(|g| g.in_car = false);
    crate::car_tune::fake_class(Some(VehicleClass::Boat));
    rig.run("local ok, why = car.tune({power = 2}); assert(ok == true and why == nil)");
}

#[test]
fn a_game_without_the_functions_is_left_alone() {
    let rig = Rig::new("garage", |g| g.no_native = true);
    rig.run("car.tune({power = 2, top = 10})");
    for ms in [0, 16, 1500] {
        assert!(rig.tick(ms).is_empty());
    }
    GAME.with_borrow_mut(|g| g.in_car = false);
    assert!(rig.tick(1600).is_empty());
}

#[test]
fn leaving_a_server_takes_every_tune_off_at_once() {
    let rig = Rig::new("garage", |_| {});
    rig.run("car.tune({power = 2, top = 10})");
    assert_eq!(rig.tick(0), vec![(POWER, 1.0), (TOP, 10.0)]);
    crate::car_tune::clear(&rig.m);
    let put_back: Vec<_> = GAME.with_borrow_mut(|g| std::mem::take(&mut g.calls));
    assert_eq!(put_back, vec![(POWER, CAR, 0.0), (TOP, CAR, 0.0)]);
    assert!(rig.tick(16).is_empty());
    rig.run("assert(car.tuned() == nil)");
}

/// The calls the game was given since the last look, as (native, number).
fn given() -> Vec<(u64, f32)> {
    GAME.with_borrow_mut(|g| {
        std::mem::take(&mut g.calls)
            .into_iter()
            .map(|(native, car, v)| {
                assert_eq!(car, CAR, "always the car driven");
                (native, v)
            })
            .collect()
    })
}

fn in_server() -> Option<std::sync::Arc<View>> {
    Some(std::sync::Arc::new(View {
        id: Some(1),
        ..View::default()
    }))
}

#[test]
fn the_resource_tick_puts_the_tune_on_and_takes_it_off() {
    let rig = Rig::new("garage", |_| {});
    crate::car_tune::set(
        "garage",
        crate::car_tune::Tune {
            power: Some(2.0),
            top: Some(10.0),
        },
    );
    // Through the tick every resource runs on, not `car_tune::tick` itself:
    // cut the line that calls it and the whole feature is unwired.
    super::tick(&rig.m, None, in_server(), false);
    assert_eq!(given(), vec![(POWER, 1.0), (TOP, 10.0)]);
    crate::car_tune::release("garage");
    super::tick(&rig.m, None, in_server(), false);
    assert_eq!(given(), vec![(POWER, 0.0), (TOP, 0.0)]);
}

#[test]
fn unloading_sixm_puts_the_car_back_without_another_tick() {
    let rig = Rig::new("garage", |_| {});
    rig.run("car.tune({power = 2, top = 10})");
    assert_eq!(rig.tick(0), vec![(POWER, 1.0), (TOP, 10.0)]);
    // The only way back when sixm unloads: no tick comes after `stop_all`.
    stop_all(&rig.m);
    assert_eq!(given(), vec![(POWER, 0.0), (TOP, 0.0)]);
    assert!(rig.tick(16).is_empty());
    rig.run("assert(car.tuned() == nil)");
}

#[test]
fn a_car_another_player_drives_is_not_tuned() {
    let rig = Rig::new("garage", |_| {});
    rig.run("car.tune({power = 2, top = 10})");
    let car = NetObject {
        auto_place: false,
        id: 9030,
        owner: 2,
        kind: ObjectKind::Vehicle,
        model: 1,
        pos: [0.0; 3],
        heading: 0.0,
        tag: 0,
        parked_source: None,
        street: None,
        paint_epoch: None,
        paint: None,
        owner_epoch: 0,
        looks: None,
    };
    crate::objects::bind_for_test(
        &car,
        Guid {
            low: CAR[0],
            high: CAR[1],
        },
    );
    // Our game sees us in the driver's seat; the server says player 2 drives
    // this same shared car.
    {
        let mut s = rig.shared.borrow_mut();
        let view = std::sync::Arc::make_mut(s.view.as_mut().unwrap());
        view.players.insert(
            2,
            PlayerInfo {
                id: 2,
                name: "Sam".into(),
                key: "ab".into(),
                fluxer: None,
            },
        );
        view.states.insert(
            2,
            (
                PlayerState {
                    seat: -1,
                    seat_parent: 9030,
                    flags: flags::IN_VEHICLE | flags::DRIVER,
                    ..Default::default()
                },
                Instant::now(),
            ),
        );
    }
    assert!(rig.tick(0).is_empty(), "driven by someone else");
    // They get out: it is ours to tune.
    rig.shared
        .borrow_mut()
        .view
        .as_mut()
        .map(std::sync::Arc::make_mut)
        .unwrap()
        .states
        .clear();
    assert_eq!(rig.tick(16), vec![(POWER, 1.0), (TOP, 10.0)]);
    crate::objects::unbind_for_test(9030);
}
