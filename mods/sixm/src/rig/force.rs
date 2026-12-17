//! Force feedback for a wheel with a motor. On when the player turns it on in
//! wheel setup (saved), at the strength they pick. The tick hands off a latest
//! value, not a queue. Only the worker touches the exclusive device; authority
//! is the existing drive epoch.
//!
//! What the wheel feels, from the car the game moves (see `feel`):
//! - it pulls towards where the car is going: straight ahead it centres, in a
//!   slide it turns into the slide (counter-steer) by itself;
//! - it gets heavier with speed and goes light when the front tyres give up
//!   (understeer) or the car is in the air;
//! - a light centring and some weight (a damper on the wheel itself) when slow;
//! - a kick when the car is hit from the side.
use super::*;
use sixm_egui::egui;
use std::{
    ffi::c_void,
    sync::atomic::AtomicI32,
    thread::{self, JoinHandle},
};

// How long a push lasts without a new one (matches direct.c). The game often
// needs 30 to 60 ms a frame; shorter than that would start from zero each time.
const EFFECT: u64 = 100;
const BUDGET: u64 = 200;
const GUARD: u64 = 20;
/// DirectInput's full force.
const CAP: i32 = 10_000;
/// A positive DirectInput force moves the axis towards its higher values on
/// the wheels we know of; `reverse` in setup is for the others.
const CONVENTION: i32 = 1;
const WAITING: u8 = 1;
const RUNNING: u8 = 2;
const FAILED: u8 = 3;
const SPRING: u8 = 4;
const RESTORE: u8 = 5;
static MODE: AtomicU8 = AtomicU8::new(0);
static OWNER: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
static LOST_FOCUS: AtomicBool = AtomicBool::new(false);
static PAUSE: AtomicU64 = AtomicU64::new(0);
static SLOT: Mutex<Option<Packet>> = Mutex::new(None);
static CLOSED: AtomicBool = AtomicBool::new(false);
static SENT: AtomicI32 = AtomicI32::new(0);
static WHY: AtomicU8 = AtomicU8::new(0);
/// The player's choice (setup): on, the strength in DirectInput units, reverse.
static ON: AtomicBool = AtomicBool::new(false);
static LIMIT: AtomicI32 = AtomicI32::new(5_000);
static REVERSE: AtomicBool = AtomicBool::new(false);
/// When Esc or a stop last ended it: it comes back on its own after a pause.
static STOPPED: AtomicU64 = AtomicU64::new(0);
const RESUME: u64 = 2_000;
const RUNAWAY: u8 = 6;

/// Why it ended by itself, for the player and the local log.
fn fail<T>(why: u8) -> Option<T> {
    WHY.store(why, SeqCst);
    #[cfg(test)]
    tests::LAST.set(why);
    None
}
fn reason(why: u8) -> &'static str {
    match why {
        RUNAWAY => {
            "The wheel ran to its end while FasterMP pulled it back, so force feedback was switched off. If the wheel pulls away from the centre, tick Reverse. Then press Try again."
        }
        _ => {
            "Force feedback couldn't start. Check that the wheel's software allows it, that no other program holds the wheel, and that you are in the driver's seat with the game in front."
        }
    }
}

/// For the local test log: the mode, how far opening the motor came, the
/// driver's answer about it, its last error, and the push sent last.
pub(in crate::rig) fn facts() -> ([u32; 5], i32) {
    let mut note = [0; 3];
    // SAFETY: three numbers into our own buffer.
    unsafe { sixm_motor_note(note.as_mut_ptr()) };
    let mode = u32::from(MODE.load(SeqCst));
    let why = u32::from(WHY.load(SeqCst));
    ([mode, note[0], note[1], note[2], why], SENT.load(SeqCst))
}

/// The saved choice takes effect: on or off, strength, direction.
pub(in crate::rig) fn apply(f: &ForceFeedback) {
    let was = ON.swap(f.on, SeqCst);
    LIMIT.store(i32::from(f.strength.clamp(10, 100)) * 100, SeqCst);
    REVERSE.store(f.reverse, SeqCst);
    if !f.on || was != f.on {
        // Off now, or on again after a failure: start from the beginning.
        stop();
        WHY.store(0, SeqCst);
        let _ = MODE.compare_exchange(FAILED, 0, SeqCst, SeqCst);
        STOPPED.store(0, SeqCst);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Key {
    epoch: u64,
    window: usize,
    car: Car,
    source: (u64, [u64; 3]),
    guid: [u8; 16],
    slot: usize,
}
#[derive(Clone, Copy)]
struct Packet {
    pause: u64,
    id: Key,
    oldest: u64,
    at: u64,
    /// Part of half the wheel's turn, right positive.
    angle: f32,
    /// 1 when the steering value grows to the right, -1 when it shrinks.
    axis: i32,
    speed: f32,
    road: Road,
}
impl Packet {
    fn fresh(self, now: u64) -> bool {
        self.oldest > 0
            && self.oldest <= self.at
            && self.at <= now
            && now - self.oldest + EFFECT + GUARD < BUDGET
            && (-1.0..=1.).contains(&self.angle)
            && self.axis.abs() == 1
            && self.speed.is_finite()
            && self.speed >= 0.
            && self.road.ok()
    }
    fn continues(self, last: Self, t: u64) -> bool {
        self.id == last.id && self.fresh(t) && last.fresh(t)
    }
    fn live(self) -> bool {
        MODE.load(SeqCst) == RUNNING
            && ON.load(SeqCst)
            && PAUSE.load(SeqCst) == self.pause
            && ENABLED.load(SeqCst)
            && EPOCH.load(SeqCst) == self.id.epoch
            && WINDOW.load(SeqCst) == self.id.window
            && direct::foreground(self.id.window)
            && !crate::game_input::blocked()
            && !escape()
    }
}

fn escape() -> bool {
    // SAFETY: read only; an additional emergency stop independent of tick progress.
    let pressed =
        unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(0x1b) < 0 };
    if pressed {
        stop();
    }
    pressed
}
fn now() -> u64 {
    ms(Instant::now())
}

pub(super) fn stop() {
    STOPPED.store(now().max(1), SeqCst);
    cancel(&MODE);
}
fn cancel(mode: &AtomicU8) {
    let _ = mode.fetch_update(SeqCst, SeqCst, |m| {
        (!matches!(m, RESTORE | SPRING | FAILED)).then_some(0)
    });
}
pub(super) fn unload() {
    CLOSED.store(true, SeqCst);
    let mut owner = OWNER.lock().unwrap_or_else(|e| e.into_inner());
    stop();
    if let Some(handle) = owner.take() {
        let _ = handle.join();
    }
}

/// Setup's part. True when the player changed something to save.
pub(crate) fn show(ui: &mut egui::Ui, f: &mut ForceFeedback) -> bool {
    ui.separator();
    let before = *f;
    ui.checkbox(&mut f.on, "Force feedback");
    if f.on {
        let mut pct = f.strength.clamp(10, 100);
        ui.add(egui::Slider::new(&mut pct, 10..=100).text("Strength (%)"));
        f.strength = pct;
        ui.checkbox(&mut f.reverse, "Reverse (if the wheel pulls away from the centre)");
        ui.small("Start low on a strong wheel. The wheel's own software sets the most it can give; this is a part of that. Esc stops it for a moment, and so does any menu. Keep the wheel's off switch in reach.");
        match MODE.load(SeqCst) {
            RUNNING => {
                ui.label("Force feedback is on.");
            }
            FAILED => {
                ui.label(reason(WHY.load(SeqCst)));
                if ui.button("Try again").clicked() {
                    WHY.store(0, SeqCst);
                    let _ = MODE.compare_exchange(FAILED, 0, SeqCst, SeqCst);
                    STOPPED.store(0, SeqCst);
                }
            }
            SPRING => {
                ui.label("The wheel's own centring spring couldn't be switched off, so FasterMP leaves the wheel alone. Turn it off in the wheel's software.");
            }
            RESTORE => {
                ui.label("The wheel's own centring spring couldn't be put back. Restart the game and check the wheel's software.");
            }
            _ => {
                ui.label("It starts when you drive.");
            }
        }
    }
    if *f != before {
        apply(f);
        return true;
    }
    false
}

struct Latch;
impl Drop for Latch {
    fn drop(&mut self) {
        for old in [RUNNING, WAITING] {
            let _ = MODE.compare_exchange(old, FAILED, SeqCst, SeqCst);
        }
    }
}

/// Once a tick while the wheel drives: starts the worker when force feedback
/// is on and not running, failed or paused by Esc a moment ago.
pub(super) fn keep() {
    if !ON.load(SeqCst) || CLOSED.load(SeqCst) || MODE.load(SeqCst) != 0 {
        return;
    }
    let stopped = STOPPED.load(SeqCst);
    if stopped != 0 && now().saturating_sub(stopped) < RESUME {
        return;
    }
    let Ok(mut owner) = OWNER.try_lock() else {
        return;
    };
    if owner.as_ref().is_some_and(|h| h.is_finished()) {
        if let Some(h) = owner.take() {
            let _ = h.join();
        }
    }
    if owner.is_some() {
        return;
    }
    let Ok(settings) = SETTINGS.try_lock() else {
        return;
    };
    let Some(binding) = settings.as_ref().and_then(|p| p.bindings[0].as_ref()) else {
        return;
    };
    let signature = binding.id.layout.clone();
    drop(settings);
    if let Ok(mut slot) = SLOT.try_lock() {
        *slot = None;
    }
    LOST_FOCUS.store(false, SeqCst);
    WHY.store(0, SeqCst);
    MODE.store(WAITING, SeqCst);
    *owner = thread::Builder::new()
        .name("wheel-output".into())
        .spawn(move || {
            let _guard = Latch;
            let _ = run(&signature);
        })
        .ok();
    if owner.is_none() {
        MODE.store(FAILED, SeqCst);
    }
}

pub(super) fn interested() -> bool {
    matches!(MODE.load(SeqCst), WAITING | RUNNING)
}

/// How the car moves, from the game, in the car's own frame.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
struct Road {
    /// m/s along the car's nose, and to its right.
    forward: f32,
    side: f32,
    air: bool,
    /// A kick to the right (positive) or left, -1 to 1, already fading.
    jolt: f32,
}
impl Road {
    fn ok(self) -> bool {
        self.forward.is_finite() && self.side.is_finite() && (-1.0..=1.).contains(&self.jolt)
    }
}

thread_local! {
    /// The car's last velocity (world) and the last kick, on the game thread.
    static MOTION: Cell<Option<(u64, Guid, [f32; 3])>> = const { Cell::new(None) };
    static KICK: Cell<(u64, f32)> = const { Cell::new((0, 0.)) };
}
/// A change of velocity faster than this, m/s², is a hit, not driving.
const HIT: f32 = 30.;
const KICK_MS: u64 = 200;

/// The kick from one change of velocity: `dv` in the world, `right` the car's
/// right (world), `dt` in ms. None when it isn't a hit.
fn kick(dv: [f32; 3], right: [f32; 2], dt: u64) -> Option<f32> {
    if !(1..=150).contains(&dt) {
        return None;
    }
    let size = (dv[0] * dv[0] + dv[1] * dv[1] + dv[2] * dv[2]).sqrt();
    if !size.is_finite() || size * 1000. / dt as f32 <= HIT {
        return None;
    }
    let sideways = dv[0] * right[0] + dv[1] * right[1];
    Some((sideways / 5.).clamp(-1., 1.))
}
fn fading((at, v): (u64, f32), t: u64) -> f32 {
    let age = t.saturating_sub(at);
    if at == 0 || age >= KICK_MS {
        0.
    } else {
        v * (1. - age as f32 / KICK_MS as f32)
    }
}

fn road(m: &Mod, car: Guid, at: u64) -> Option<Road> {
    let v = crate::world::velocity_read(m, car)?;
    let h = game::heading(m, car).filter(|h| h.is_finite())?;
    let (sin, cos) = h.sin_cos();
    let right = [cos, sin];
    let forward = -sin * v.x + cos * v.y;
    let side = right[0] * v.x + right[1] * v.y;
    let air = m.call(n::IS_ENTITY_IN_AIR, &Args::new().guid(car)).is_some_and(|r| r.bool());
    let now = [v.x, v.y, v.z];
    let last = MOTION.replace(Some((at, car, now)));
    if let Some((then, was, old)) = last
        && was == car
        && let Some(k) = kick([now[0] - old[0], now[1] - old[1], now[2] - old[2]], right, at.saturating_sub(then))
        && k.abs() > fading(KICK.get(), at).abs()
    {
        KICK.set((at, k));
    }
    Some(Road { forward, side, air, jolt: fading(KICK.get(), at) })
}

pub(super) fn publish(
    m: &Mod,
    d: &Drive,
    s: Sample,
    car: Car,
    at: u64,
    window: usize,
) -> Option<()> {
    LOST_FOCUS.store(false, SeqCst);
    let steering = &d.controls.0[0];
    let guid = u128::from_str_radix(steering.id.local.strip_prefix("di:")?, 16)
        .ok()?
        .to_le_bytes();
    let curve = &steering.curve;
    let delta = s.raw[0] - curve.rest?;
    let right = curve.full? - curve.rest?;
    let angle = if delta * right >= 0. {
        delta / right
    } else {
        -delta / (curve.left? - curve.rest?)
    };
    let axis = if right >= 0. { 1 } else { -1 };
    let speed = m
        .call(n::GET_ENTITY_SPEED, &Args::new().guid(car.vehicle))?
        .float();
    let road = road(m, car.vehicle, at)?;
    let p = Packet {
        pause: PAUSE.load(SeqCst),
        id: Key {
            epoch: d.epoch,
            window,
            car,
            source: s.source,
            guid,
            slot: s.slot,
        },
        oldest: at.min(ms(s.at)).min(OBSERVED.load(SeqCst)),
        at,
        angle: angle.clamp(-1., 1.),
        axis,
        speed,
        road,
    };
    if escape() {
        return None;
    }
    if !p.fresh(now()) {
        return None;
    }
    if let Ok(mut slot) = SLOT.try_lock() {
        *slot = Some(p);
    }
    Some(())
}
pub(super) fn suspend(status: u8, window: usize) {
    if escape() {
        return;
    }
    if !direct::foreground(window) {
        LOST_FOCUS.store(true, SeqCst);
    } else if status == DEVICE && !LOST_FOCUS.load(SeqCst) {
        // A foreground read failure is not a menu transition.
        stop();
    }
    invalid();
}
pub(super) fn invalid() {
    PAUSE.fetch_add(1, SeqCst);
    if let Ok(mut slot) = SLOT.try_lock() {
        *slot = None;
    }
}

trait Motor {
    fn ready(&mut self) -> bool;
    fn current(&self, p: Packet) -> bool;
    /// The push and the wheel's own damper (0 to CAP), both for EFFECT ms.
    fn once(&mut self, value: i32, damper: i32) -> bool;
    fn quiet(&mut self) -> bool;
}
type Ptr = *mut c_void;
unsafe extern "C" {
    fn sixm_di_start() -> Ptr;
    fn sixm_di_notice(ctx: Ptr) -> i32;
    fn sixm_di_finish(ctx: Ptr);
    #[cfg(test)]
    fn sixm_motor_cleanup_ok(hr: i32, lost: i32) -> i32;
    fn sixm_motor_open(
        window: Ptr,
        id: *const u8,
        slot: u32,
        signature: *const u32,
        count: u32,
        fault: *mut i32,
    ) -> Ptr;
    fn sixm_motor_note(out: *mut u32);
    fn sixm_motor_ready(m: Ptr) -> i32;
    fn sixm_motor_once(m: Ptr, value: i32, damper: i32) -> i32;
    fn sixm_motor_stop(m: Ptr) -> i32;
    fn sixm_motor_close(m: Ptr) -> i32;
    #[cfg(test)]
    fn sixm_motor_allowed(state: u32) -> i32;
}
fn report(fault: i32) {
    if fault != 0 {
        MODE.store(
            match fault {
                1 => SPRING,
                2 => RESTORE,
                _ => FAILED,
            },
            SeqCst,
        );
    }
}
// Independent of the nonexclusive reader, including while it is out of
// focus. Any HID topology event invalidates the motor, even a same-GUID swap.
struct Watch(Ptr);
impl Watch {
    fn start() -> Option<Self> {
        // SAFETY: private worker-owned SDK context, no device acquisition.
        let raw = unsafe { sixm_di_start() };
        if raw.is_null() {
            return None;
        }
        let watch = Self(raw);
        // SAFETY: register before opening the motor.
        if unsafe { sixm_di_notice(raw) } != 1 {
            return None;
        }
        Some(watch)
    }
    fn intact(&self) -> bool {
        // SAFETY: poll our registration only; consumed events permanently cancel.
        let change = unsafe { sixm_di_notice(self.0) };
        continuity(&MODE, change)
    }
}
fn continuity(state: &AtomicU8, notice: i32) -> bool {
    if notice != 0 {
        cancel(state);
        return false;
    }
    matches!(state.load(SeqCst), RUNNING | WAITING)
}
impl Drop for Watch {
    fn drop(&mut self) {
        // SAFETY: unregister and drain the callback before dropping this worker.
        unsafe { sixm_di_finish(self.0) }
    }
}
struct DirectMotor(Ptr);
impl DirectMotor {
    fn open(key: Key, sig: &[u32]) -> Option<Self> {
        if key.slot >= 64 || sig.is_empty() || sig.len() > 480 {
            return None;
        }
        // SAFETY: both borrowed buffers remain valid throughout synchronous open.
        let mut fault = 3;
        let h = unsafe {
            sixm_motor_open(
                key.window as Ptr,
                key.guid.as_ptr(),
                key.slot as u32,
                sig.as_ptr(),
                sig.len() as u32,
                &mut fault,
            )
        };
        if h.is_null() {
            report(fault);
            None
        } else {
            Some(Self(h))
        }
    }
}
// SAFETY: non-null exclusive SDK handle stays on the creating thread until Drop.
impl Motor for DirectMotor {
    fn current(&self, p: Packet) -> bool {
        latest().is_some_and(|q| q.at == p.at && q.id == p.id && q.oldest == p.oldest)
    }
    fn ready(&mut self) -> bool {
        match unsafe { sixm_motor_ready(self.0) } {
            1 => true,
            -2 => {
                invalid();
                false
            }
            -1 => {
                report(1);
                false
            }
            _ => {
                report(3);
                false
            }
        }
    }
    fn once(&mut self, v: i32, damper: i32) -> bool {
        match unsafe { sixm_motor_once(self.0, v, damper) } {
            1 => {
                SENT.store(v, SeqCst);
                true
            }
            -2 => {
                invalid();
                false
            }
            _ => {
                report(3);
                false
            }
        }
    }
    fn quiet(&mut self) -> bool {
        SENT.store(0, SeqCst);
        unsafe { sixm_motor_stop(self.0) != 0 }
    }
}
impl Drop for DirectMotor {
    fn drop(&mut self) {
        SENT.store(0, SeqCst);
        // SAFETY: exactly one close on the creating worker, even on early failures.
        report(unsafe { sixm_motor_close(self.0) });
    }
}

#[derive(Default)]
struct Ramp {
    since: Option<u64>,
    last: u64,
    value: i32,
}
impl Ramp {
    /// Grows to `limit` over the first second, and moves at most twice the
    /// limit in 150 ms, so the wheel never jumps.
    fn apply(&mut self, t: u64, target: i32, limit: i32) -> i32 {
        let limit = limit.clamp(0, CAP);
        let start = *self.since.get_or_insert(t);
        let ceiling = limit * (t.saturating_sub(start).min(1000) as i32) / 1000;
        let step = 2 * limit * (t.saturating_sub(self.last).min(150) as i32) / 150;
        self.value = target
            .clamp(-ceiling, ceiling)
            .clamp(self.value - step, self.value + step);
        self.last = t;
        self.value
    }
}

/// The road wheels' angle at full steering, radians (about 35°).
const LOCK: f32 = 0.6;
/// The front tyres' slip at which they pull hardest, radians; past it they let go.
const PEAK: f32 = 0.15;
/// How hard the tyres pull back at most, a part of the strength.
const ALIGN: f32 = 0.8;
/// Always some centring, and some weight, so a parked wheel isn't loose.
const CENTRE: f32 = 0.1;

/// The tyres' pull back for a front slip, -1 to 1: grows to PEAK, then falls
/// to half (the wheel goes light when the front washes out).
fn tyre(slip: f32) -> f32 {
    let x = slip.abs();
    let pull = if x <= PEAK {
        x / PEAK
    } else {
        1. - 0.5 * ((x - PEAK) / 0.35).min(1.)
    };
    pull * slip.signum()
}

/// What the wheel should do, from the car and the wheel's angle: the force (a
/// part of the strength, right positive) and the damper (a part of the strength).
fn feel(angle: f32, speed: f32, r: Road) -> (f32, f32) {
    let slow = (speed / 20.).clamp(0., 1.);
    if r.air {
        return ((-angle * CENTRE * 0.5 + r.jolt * 0.6).clamp(-1., 1.), 0.05);
    }
    // Full feel from about 36 km/h, smoothly.
    let g = (speed / 10.).clamp(0., 1.);
    let mut grip = g * g * (3. - 2. * g);
    // Reversing the tyres don't pull much.
    if r.forward < 0. {
        grip *= 0.3;
    }
    // Which way the car goes against where it points.
    let slip = if speed > 2. {
        r.side.atan2(r.forward.abs().max(0.5))
    } else {
        0.
    };
    let front = angle * LOCK - slip;
    let force = -tyre(front) * ALIGN * grip - angle * CENTRE + r.jolt * 0.6;
    let damper = 0.12 + 0.18 * (1. - slow);
    (force.clamp(-1., 1.), damper)
}

/// A wheel turning the wrong way: we pull it back and it runs out to its end,
/// or sits there.
#[derive(Default)]
struct Runaway {
    go: Option<Go>,
    end: Option<u64>,
    /// Since when it has sat at its end against a pull back, at speed.
    pinned: Option<u64>,
    /// When each of the last pins began (those that lasted PIN ms).
    pins: [u64; PINS],
}
#[derive(Debug, PartialEq)]
enum Verdict {
    Go,
    /// No force for now, only the damper: the wheel sits at its end against us.
    Fade,
    Trip,
}
/// Above this, m/s, holding full lock is not normal driving.
const PIN_SPEED: f32 = 3.;
/// At its end against a pull back this long, ms: the force fades out.
const PIN: u64 = 300;
/// This long, or PINS times within PIN_WINDOW: force feedback ends.
const PIN_LONG: u64 = 3_000;
const PINS: usize = 3;
const PIN_WINDOW: u64 = 60_000;
struct Go {
    at: u64,
    angle: f32,
    peak: f32,
    grew: u64,
}
impl Runaway {
    /// `pull` is the force we want, right positive, a part of the strength.
    fn check(&mut self, t: u64, angle: f32, pull: f32, speed: f32) -> Verdict {
        if self.trips(t, angle, pull) {
            return Verdict::Trip;
        }
        let pinned = speed > PIN_SPEED && angle.abs() >= 0.95 && pull * angle < 0. && pull.abs() >= 0.1;
        if !pinned {
            self.pinned = None;
            return Verdict::Go;
        }
        let since = *self.pinned.get_or_insert(t);
        let held = t.saturating_sub(since);
        if held >= PIN_LONG {
            return Verdict::Trip;
        }
        if held < PIN {
            return Verdict::Go;
        }
        if !self.pins.contains(&since) {
            self.pins.rotate_right(1);
            self.pins[0] = since;
            if self.pins.iter().all(|&p| p != 0 && t.saturating_sub(p) <= PIN_WINDOW) {
                return Verdict::Trip;
            }
        }
        Verdict::Fade
    }
    fn trips(&mut self, t: u64, angle: f32, pull: f32) -> bool {
        let out = angle.abs();
        let back = pull * angle < 0.;
        // Held at its end against a strong pull back.
        let at_end = out >= 0.95 && back && pull.abs() >= 0.5;
        self.end = at_end.then(|| self.end.unwrap_or(t));
        if self.end.is_some_and(|e| t.saturating_sub(e) >= 400) {
            return true;
        }
        match &mut self.go {
            // Still on its way out, on the same side, pulled back all the way.
            Some(go)
                if go.angle.signum() == angle.signum()
                    && out >= go.peak - 0.01
                    && t.saturating_sub(go.grew) <= 300
                    && back
                    && pull.abs() >= 0.3 =>
            {
                if out >= go.peak + 0.01 {
                    (go.peak, go.grew) = (out, t);
                }
                go.angle.abs() <= 0.3 && out >= 0.95 && t.saturating_sub(go.at) <= 400
            }
            _ => {
                self.go = Some(Go {
                    at: t,
                    angle,
                    peak: out,
                    grew: t,
                });
                false
            }
        }
    }
}

// One call per new input. No retry on a delayed result. A driver blocking
// inside SetParameters cannot be interrupted or timed out by DirectInput.
fn dispatch(
    m: &mut impl Motor,
    p: Packet,
    command: impl FnOnce(u64) -> Option<(i32, i32)>,
    clock: impl Fn() -> u64,
    live: impl Fn() -> bool,
) -> Option<(u64, i32)> {
    let before = clock();
    if !live() || !p.fresh(before) || !m.ready() || !live() || !m.current(p) {
        return None;
    }
    let after = clock();
    if !p.fresh(after) || after.checked_sub(before)? >= EFFECT {
        return None;
    }
    let (v, damper) = command(after)?;
    if !(-CAP..=CAP).contains(&v) || !(0..=CAP).contains(&damper) {
        return None;
    }
    let ok = m.once(v, damper);
    let returned = clock();
    if !ok || !live() || !p.fresh(returned) || returned.saturating_sub(after) >= EFFECT {
        let _ = m.quiet();
        return None;
    }
    Some((returned, v))
}

fn reset_gap(prev: u64, sent: Option<u64>, now: u64) -> bool {
    now.saturating_sub(prev) >= EFFECT || sent.is_some_and(|s| now.saturating_sub(s) >= EFFECT)
}
fn next(
    ramp: &mut Ramp,
    sent: Option<u64>,
    wake: u64,
    at: u64,
    goal: i32,
    limit: i32,
) -> Option<i32> {
    if at.checked_sub(wake)? >= EFFECT || at.checked_sub(sent.unwrap_or(wake))? >= EFFECT {
        return None;
    }
    Some(ramp.apply(at, goal, limit))
}
fn latest() -> Option<Packet> {
    *SLOT.lock().ok()?
}
/// The push for one packet, in DirectInput units on the motor's own axis.
fn push(p: Packet, limit: i32, reverse: bool) -> (i32, i32, f32) {
    let (force, damper) = feel(p.angle, p.speed, p.road);
    let way = p.axis * CONVENTION * if reverse { -1 } else { 1 };
    let limit = limit.clamp(0, CAP);
    ((force * limit as f32) as i32 * way, (damper * limit as f32) as i32, force)
}

fn run(signature: &[u32]) -> Option<()> {
    let watch = Watch::start()?;
    let mut runaway = Runaway::default();
    loop {
        // Wait for the car: the first fresh input from the driver's seat.
        let first = loop {
            thread::sleep(Duration::from_millis(4));
            if !watch.intact() || !matches!(MODE.load(SeqCst), WAITING | RUNNING) || escape() {
                return None;
            }
            let Some(p) = latest() else { continue };
            if !p.fresh(now()) {
                continue;
            }
            let _ = MODE.compare_exchange(WAITING, RUNNING, SeqCst, SeqCst);
            if p.live() {
                break p;
            }
        };
        lease(first, signature, &watch, &mut runaway)?;
    }
}

/// Holds the motor while one stream of input lasts. Some(()) when it ends
/// normally (a menu, out of the car), None to stop.
fn lease(first: Packet, signature: &[u32], watch: &Watch, runaway: &mut Runaway) -> Option<()> {
    if !watch.intact() || !first.live() || !first.fresh(now()) || latest()?.id != first.id {
        return Some(());
    }
    let mut motor = DirectMotor::open(first.id, signature)?;
    let opened = now();
    if !watch.intact() || !first.live() || !first.fresh(opened) {
        return Some(());
    }
    let mut last = first;
    let mut prev = opened;
    let mut floor = opened;
    let mut sent = None;
    let mut ramp = Ramp::default();
    loop {
        thread::sleep(Duration::from_millis(4));
        if !watch.intact() || MODE.load(SeqCst) != RUNNING || escape() {
            return None;
        }
        let Some(p) = latest() else { return Some(()) };
        let t = now();
        if !direct::foreground(first.id.window) {
            LOST_FOCUS.store(true, SeqCst);
        }
        if p.pause == last.pause
            && p.id.epoch == last.id.epoch
            && (p.id.source != last.id.source || !last.fresh(t) || !p.fresh(t))
        {
            return Some(());
        }
        if !p.live() || !p.continues(last, t) || p.pause != last.pause {
            return Some(());
        }
        if reset_gap(prev, sent, t) {
            ramp = Ramp::default();
            sent = None;
        }
        prev = t;
        if p.at <= last.at || p.oldest <= last.oldest || p.oldest <= floor {
            continue;
        }
        last = p;
        let limit = LIMIT.load(SeqCst).clamp(0, CAP);
        let (goal, damper, force) = push(p, limit, REVERSE.load(SeqCst));
        let goal = match runaway.check(t, p.angle, force, p.speed) {
            Verdict::Go => goal,
            Verdict::Fade => 0,
            Verdict::Trip => {
                let _ = motor.quiet();
                return fail(RUNAWAY);
            }
        };
        let Some((returned, _)) = dispatch(
            &mut motor,
            p,
            |at| {
                let v = next(&mut ramp, sent, t, at, goal, limit)?;
                sent = Some(at);
                Some((v, damper))
            },
            now,
            || watch.intact() && p.live(),
        ) else {
            // Late/superseded readiness is not a queued request. Require a
            // sample taken AFTER the call, never reuse even the newest in-flight one.
            if !watch.intact() || MODE.load(SeqCst) != RUNNING || escape() {
                return None;
            }
            if !p.live() {
                return Some(());
            }
            if !motor.quiet() {
                return None;
            }
            floor = now();
            if !p.fresh(floor) {
                return Some(());
            }
            ramp = Ramp::default();
            sent = None;
            continue;
        };
        // Charge transport time against the next slew allowance, never as extra credit.
        ramp.last = returned;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    thread_local! {
        /// The last reason on this test's own thread.
        pub(super) static LAST: Cell<u8> = const { Cell::new(0) };
    }
    fn send(
        m: &mut impl Motor,
        p: Packet,
        v: i32,
        clock: impl Fn() -> u64,
        live: impl Fn() -> bool,
    ) -> Option<()> {
        dispatch(m, p, |_| Some((v, 0)), clock, live).map(|_| ())
    }
    fn road(forward: f32, side: f32) -> Road {
        Road { forward, side, ..Road::default() }
    }
    #[test]
    fn slow_ready_cannot_bridge_effect_gap_or_buy_slew() {
        let mut f = Fake::default();
        let mut r = Ramp::default();
        r.apply(100, CAP, CAP);
        let t = Cell::new(190);
        let p = Packet {
            oldest: 170,
            at: 180,
            ..packet()
        };
        assert!(
            dispatch(
                &mut f,
                p,
                |at| next(&mut r, Some(100), 190, at, CAP, CAP).map(|v| (v, 0)),
                || {
                    let x = t.get();
                    t.set(x + 10);
                    x
                },
                || true
            )
            .is_none()
        );
        assert!(f.calls.is_empty());
        r.since = Some(0);
        r.last = 1100;
        assert_eq!(next(&mut r, Some(1080), 1100, 1101, CAP, CAP), Some(133));
        assert!(next(&mut r, None, 1101, 1201, CAP, CAP).is_none());
    }
    #[test]
    fn escape_cancels_running_but_keeps_faults() {
        for initial in [WAITING, RUNNING, RESTORE, SPRING, FAILED] {
            let state = AtomicU8::new(initial);
            cancel(&state);
            assert_eq!(
                state.load(SeqCst),
                if matches!(initial, WAITING | RUNNING) { 0 } else { initial }
            );
        }
    }
    #[test]
    fn a_new_car_is_a_new_stream() {
        let p = packet();
        let new_car = Key {
            epoch: 42,
            car: Car {
                model: 9,
                ..p.id.car
            },
            ..p.id
        };
        assert!(!Packet { id: new_car, ..p }.continues(p, 121));
    }
    #[test]
    fn a_slow_frame_goes_on_and_an_expired_push_restarts_at_zero() {
        let mut r = Ramp::default();
        r.apply(0, CAP, CAP);
        assert_eq!(r.apply(1000, CAP, CAP), CAP);
        assert!(!reset_gap(1056, Some(1000), 1060));
        assert!(reset_gap(1116, Some(1000), 1120));
        if reset_gap(1000, Some(1000), 1120) {
            r = Ramp::default();
        }
        assert_eq!(next(&mut r, None, 1120, 1120, CAP, CAP), Some(0));
        assert_eq!(next(&mut r, Some(1120), 1140, 1140, CAP, CAP), Some(200));
    }
    #[test]
    fn unknown_or_disabled_sdk_safety_never_enables() {
        let ok = 0x10 | 0x40 | 0x100 | 0x400;
        // SAFETY: pure SDK flag predicate; no objects or hardware.
        unsafe {
            assert_ne!(sixm_motor_allowed(ok), 0);
            for bit in [0x10, 0x40, 0x100, 0x400] {
                assert_eq!(sixm_motor_allowed(ok & !bit), 0)
            }
            for bit in [4, 0x20, 0x80, 0x200, 0x800, 0x80000000] {
                assert_eq!(sixm_motor_allowed(ok | bit), 0)
            }
        }
    }
    #[test]
    fn cleanup_fault_needs_positively_observed_focus_loss() {
        // SAFETY: pure HRESULT classifier, no hardware.
        unsafe {
            assert_eq!(sixm_motor_cleanup_ok(0, 0), 1);
            assert_eq!(sixm_motor_cleanup_ok(0x80040205u32 as i32, 0), 0);
            assert_eq!(sixm_motor_cleanup_ok(0x80040205u32 as i32, 1), 1);
            assert_eq!(sixm_motor_cleanup_ok(0x80004005u32 as i32, 1), 0);
        }
    }
    #[test]
    fn hid_event_cannot_be_hidden_by_same_id_after_focus() {
        for event in [1, -1] {
            let mode = AtomicU8::new(RUNNING);
            assert!(continuity(&mode, 0));
            assert!(!continuity(&mode, event));
            assert!(!continuity(&mode, 0));
        }
    }
    fn packet() -> Packet {
        Packet {
            pause: 0,
            id: Key {
                epoch: 7,
                window: 1,
                car: Car {
                    ped: Guid { low: 1, high: 0 },
                    vehicle: Guid { low: 2, high: 0 },
                    model: 3,
                },
                source: (1, [1, 2, 2]),
                guid: [1; 16],
                slot: 0,
            },
            at: 120,
            oldest: 100,
            angle: 0.,
            axis: 1,
            speed: 0.,
            road: Road::default(),
        }
    }
    #[derive(Default)]
    struct Fake {
        calls: Vec<i32>,
        stops: usize,
        unsupported: bool,
        superseded: bool,
    }
    impl Motor for Fake {
        fn current(&self, _p: Packet) -> bool {
            !self.superseded
        }
        fn ready(&mut self) -> bool {
            !self.unsupported
        }
        fn once(&mut self, v: i32, _damper: i32) -> bool {
            self.calls.push(v);
            true
        }
        fn quiet(&mut self) -> bool {
            self.stops += 1;
            true
        }
    }
    #[test]
    fn ramp_grows_over_a_second_and_never_jumps() {
        for cap in [1000, 5000, CAP] {
            let mut r = Ramp::default();
            for t in 0..=1000 {
                assert_eq!(r.apply(t, 99999, cap), (t as i32 * cap) / 1000);
            }
            assert!(r.apply(1149, -99999, cap) > -cap);
            assert_eq!(r.apply(1151, -99999, cap), -cap);
        }
    }
    #[test]
    fn dispatch_uses_oldest_time_and_never_retries() {
        let mut f = Fake::default();
        let p = packet();
        assert!(send(&mut f, p, 500, || 179, || true).is_some());
        assert!(send(&mut f, p, 500, || 180, || true).is_none());
        let time = Cell::new(178);
        assert!(
            send(
                &mut f,
                p,
                500,
                || {
                    let t = time.get();
                    time.set(t + 1);
                    t
                },
                || true
            )
            .is_none()
        );
        assert_eq!(f.calls, [500, 500]);
        assert_eq!(f.stops, 1);
    }
    #[test]
    fn bad_samples_revocation_and_driver_failure_are_silent() {
        let mut f = Fake::default();
        let p = packet();
        for speed in [f32::NAN, f32::INFINITY, -1.] {
            assert!(send(&mut f, Packet { speed, ..p }, 500, || 120, || true).is_none());
        }
        assert!(send(&mut f, Packet { road: road(f32::NAN, 0.), ..p }, 500, || 120, || true).is_none());
        assert!(send(&mut f, Packet { axis: 0, ..p }, 500, || 120, || true).is_none());
        assert!(send(&mut f, p, 500, || 120, || false).is_none());
        assert!(send(&mut f, p, CAP + 1, || 120, || true).is_none());
        f.superseded = true;
        assert!(send(&mut f, p, 500, || 120, || true).is_none());
        f.superseded = false;
        f.unsupported = true;
        assert!(send(&mut f, p, 500, || 120, || true).is_none());
        assert!(f.calls.is_empty());
    }
    #[test]
    fn straight_ahead_it_centres_harder_with_speed() {
        let mut last = 0.;
        for speed in [0., 5., 10., 20., 40.] {
            let (right, _) = feel(0.2, speed, road(speed, 0.));
            let (left, _) = feel(-0.2, speed, road(speed, 0.));
            assert!(right < 0. && left > 0., "{speed}");
            assert!((right + left).abs() < 1e-6);
            assert!(-right >= last, "{speed}");
            last = -right;
        }
        // Parked: only the light centring.
        assert!((feel(0.5, 0., road(0., 0.)).0 + 0.05).abs() < 1e-6);
        // Centred and going straight: nothing.
        assert_eq!(feel(0., 30., road(30., 0.)).0, 0.);
    }
    #[test]
    fn in_a_slide_it_turns_into_the_slide() {
        // The car goes left of where it points (its tail out to the right).
        let (force, _) = feel(0., 20., road(19., -6.));
        assert!(force < -0.5, "{force}");
        // Counter-steered just enough, the tyres let it be (only the light centring).
        let slip = (-6f32).atan2(19.);
        let (rest, _) = feel(slip / LOCK, 20., road(19., -6.));
        assert!((rest + slip / LOCK * CENTRE).abs() < 1e-4, "{rest}");
    }
    #[test]
    fn it_goes_light_when_the_front_lets_go_and_in_the_air() {
        let grip = feel(0.2, 20., road(20., 0.)).0.abs();
        let washed = feel(1., 20., road(20., 0.)).0.abs();
        assert!(grip > 0.6, "{grip}");
        assert!(washed < grip, "{washed} {grip}");
        let (air, damper) = feel(0.5, 20., Road { air: true, ..road(20., 0.) });
        assert!(air.abs() < 0.05 && damper < 0.1);
    }
    #[test]
    fn heavier_when_slow_from_the_damper() {
        let (_, parked) = feel(0., 0., road(0., 0.));
        let (_, fast) = feel(0., 40., road(40., 0.));
        assert!(parked > fast && fast > 0.);
    }
    #[test]
    fn reversing_pulls_less() {
        let ahead = feel(0.3, 10., road(10., 0.)).0;
        let back = feel(0.3, 10., road(-10., 0.)).0;
        assert!(back.abs() < ahead.abs() && back < 0.);
    }
    #[test]
    fn a_hit_kicks_sideways_and_fades() {
        // Right of the car is +x. Pushed left by 10 m/s in one frame.
        let k = kick([-10., 0., 0.], [1., 0.], 25).unwrap();
        assert_eq!(k, -1.);
        // Hard cornering, about 1 g, is no hit.
        assert!(kick([0.25, 0., 0.], [1., 0.], 25).is_none());
        // A long gap is no hit either.
        assert!(kick([-10., 0., 0.], [1., 0.], 400).is_none());
        assert_eq!(fading((1000, -1.), 1000), -1.);
        assert_eq!(fading((1000, -1.), 1100), -0.5);
        assert_eq!(fading((1000, -1.), 1200), 0.);
        assert_eq!(fading((0, 0.), 5), 0.);
    }
    #[test]
    fn the_push_follows_the_axis_and_reverse() {
        let p = Packet { angle: 0.2, speed: 20., road: road(20., 0.), ..packet() };
        let (normal, damper, force) = push(p, 5000, false);
        assert!(normal < 0 && force < 0.);
        assert!(damper > 0);
        assert_eq!(push(p, 5000, true).0, -normal);
        assert_eq!(push(Packet { axis: -1, ..p }, 5000, false).0, -normal);
        assert!(push(p, 99_999, false).0 >= -CAP);
    }
    /// A pretend wheel with its hands off: `motor` 1 turns as we ask, -1 the
    /// other way round. True when it was let go.
    fn hands_off(motor: f32, speed: f32, start: f32) -> bool {
        let mut runaway = Runaway::default();
        let (mut angle, mut turning) = (start, 0f32);
        (0..2_000).any(|i| {
            let (force, damper) = feel(angle, speed, road(speed, 0.));
            turning += (motor * force * 40. - damper * turning * 20.) * 0.03;
            angle = (angle + turning * 0.03).clamp(-1., 1.);
            if angle.abs() == 1. {
                turning = 0.;
            }
            runaway.trips(1000 + i * 30, angle, force)
        })
    }
    #[test]
    fn a_wheel_that_turns_the_wrong_way_is_let_go() {
        for speed in [10., 15., 20., 30., 60.] {
            assert!(hands_off(-1., speed, 0.1), "{speed}");
            assert!(!hands_off(1., speed, 0.6), "{speed}");
        }
    }
    /// Like `hands_off`, through `check`: a faded push is no push.
    fn checked(motor: f32, speed: f32, start: f32, steps: u64) -> Option<u64> {
        let mut runaway = Runaway::default();
        let (mut angle, mut turning) = (start, 0f32);
        for i in 0..steps {
            let t = 1000 + i * 30;
            let (want, damper) = feel(angle, speed, road(speed, 0.));
            let force = match runaway.check(t, angle, want, speed) {
                Verdict::Go => want,
                Verdict::Fade => 0.,
                Verdict::Trip => return Some(t - 1000),
            };
            turning += (motor * force * 40. - damper * turning * 20.) * 0.03;
            angle = (angle + turning * 0.03).clamp(-1., 1.);
            if angle.abs() == 1. {
                turning = 0.;
            }
        }
        None
    }
    #[test]
    fn a_reversed_wheel_that_starts_turned_or_slow_is_let_go() {
        // Astra's case: 5 m/s, full lock asks for only 0.3, started turned.
        for start in [0.5, 0.8, 1.0] {
            let at = checked(-1., 5., start, 400).expect("let go");
            assert!(at <= PIN_LONG + 1000, "{start}: {at}");
        }
        // The right way round it centres and is never let go.
        for start in [0.5, 0.8, 1.0] {
            assert_eq!(checked(1., 5., start, 400), None, "{start}");
        }
    }
    #[test]
    fn a_reversed_wheel_gets_no_push_while_it_sits_at_its_end() {
        let mut r = Runaway::default();
        let pull = feel(1., 5., road(5., 0.)).0;
        assert!(pull < -0.25 && pull > -0.5);
        assert_eq!(r.check(1000, 1., pull, 5.), Verdict::Go);
        assert_eq!(r.check(1290, 1., pull, 5.), Verdict::Go);
        assert_eq!(r.check(1300, 1., pull, 5.), Verdict::Fade);
        assert_eq!(r.check(3999, 1., pull, 5.), Verdict::Fade);
        assert_eq!(r.check(4000, 1., pull, 5.), Verdict::Trip);
    }
    #[test]
    fn a_driver_holding_full_lock_in_a_tight_turn_is_not_let_go() {
        // Held for 1.5 s at 15 km/h, then back: faded meanwhile, never off.
        let mut r = Runaway::default();
        for i in 0..50u64 {
            let pull = feel(1., 4., road(4., 0.)).0;
            assert_ne!(r.check(1000 + i * 30, 1., pull, 4.), Verdict::Trip);
        }
        assert_eq!(r.check(2600, 0.5, feel(0.5, 4., road(4., 0.)).0, 4.), Verdict::Go);
        // Parking at full lock, slowly: nothing at all.
        let mut r = Runaway::default();
        for i in 0..300u64 {
            assert_eq!(r.check(1000 + i * 30, 1., feel(1., 2., road(2., 0.)).0, 2.), Verdict::Go);
        }
    }
    #[test]
    fn three_pins_in_a_minute_end_it() {
        let mut r = Runaway::default();
        let pull = feel(1., 5., road(5., 0.)).0;
        let mut t = 1000;
        for n in 0..3 {
            assert_eq!(r.check(t, 1., pull, 5.), Verdict::Go);
            let v = r.check(t + PIN, 1., pull, 5.);
            assert_eq!(v, if n == 2 { Verdict::Trip } else { Verdict::Fade }, "{n}");
            assert_eq!(r.check(t + PIN + 30, 0.2, feel(0.2, 5., road(5., 0.)).0, 5.), Verdict::Go);
            t += 10_000;
        }
        // Spread over more than a minute: no.
        let mut r = Runaway::default();
        for n in 0..3u64 {
            let t = 1000 + n * 40_000;
            r.check(t, 1., pull, 5.);
            assert_eq!(r.check(t + PIN, 1., pull, 5.), Verdict::Fade);
            r.check(t + PIN + 30, 0.2, 0., 5.);
        }
    }
    #[test]
    fn hard_driving_is_not_a_runaway() {
        // A quick swerve to 0.6 and back at speed.
        let mut r = Runaway::default();
        for i in 0..40u64 {
            let angle = 0.6 * ((i as f32 / 8.).min(1.) - ((i as f32 - 20.) / 8.).clamp(0., 1.));
            assert!(!r.trips(1000 + i * 25, angle, feel(angle, 30., road(30., 0.)).0));
        }
        // Parking at full lock, slowly: only the light centring.
        let mut r = Runaway::default();
        for i in 0..200u64 {
            let angle = (i as f32 / 40.).min(1.);
            assert!(!r.trips(1000 + i * 30, angle, feel(angle, 1., road(1., 0.)).0));
        }
        // A long bend on a fast road: slowly out, held, back.
        let mut r = Runaway::default();
        for i in 0..300u64 {
            let angle = 0.35 * (i as f32 / 60.).min(1.) * (5. - i as f32 / 60.).min(1.);
            assert!(!r.trips(1000 + i * 30, angle, feel(angle, 30., road(30., 0.)).0));
        }
    }
    #[test]
    fn no_epoch_device_window_or_seat_handoff() {
        let p = packet();
        let k = p.id;
        for id in [
            Key { epoch: 8, ..k },
            Key { window: 2, ..k },
            Key {
                car: Car {
                    vehicle: Guid::NONE,
                    ..k.car
                },
                ..k
            },
            Key {
                source: (1, [2, 2, 2]),
                ..k
            },
            Key { guid: [3; 16], ..k },
        ] {
            assert!(!Packet { id, ..p }.continues(p, 120));
        }
        assert!(
            !Packet {
                at: 250,
                oldest: 250,
                ..p
            }
            .continues(p, 250)
        );
        assert!(
            Packet {
                at: 130,
                oldest: 125,
                ..p
            }
            .continues(p, 130)
        );
    }
}
