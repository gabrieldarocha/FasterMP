//! The server's own radio station, in our cars.
//!
//! A server may put a station on the air (its `station` script API). The
//! server fetches the stream and sends it on as Opus to the players in and
//! around a car tuned to it; this game never connects to the station.
//!
//! The driver tunes a car (`station.tune`, from the `radio` resource's F3
//! page and `/radio`); the car's radio then tells the others the reserved
//! station [`SERVER_STATION_HASH`], so passengers and players nearby follow
//! as with any station, and the game's own radio in that car is off. Picking
//! a station on the game's radio wheel tunes it away. What we hear is full
//! inside a tuned car and fades out over [`FADE`] around it.
//!
//! Players who want none of it switch it off: `serverradio off` (kept), or
//! `SIXM_SERVER_RADIO=0`. Their game then doesn't ask the server for it.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use larp_mod_api::{Guid, Mod, game};
use larp_net::client::OFFER_STATION_AUDIO;
use larp_net::proto::SERVER_STATION_HASH;
use larp_net::{Client, ObjectKind, RADIO_ENABLED, VehicleRadio, View};

use crate::world;

/// The file that keeps it switched off, in the mod's data folder.
const OFF_FILE: &str = "server-radio-off.txt";
/// Around a tuned car the station fades out over this (m). The server sends
/// it a little further ([`larp_net::station::STATION_RANGE`]).
pub const FADE: f32 = 25.0;
/// Just outside a tuned car, as loud as this (1 inside).
const OUTSIDE: f32 = 0.8;
/// After tuning, or getting in at the wheel again, the game's own radio has
/// this long to go off before a station on it counts as picked by the player.
pub const GRACE: Duration = Duration::from_millis(1500);
/// A tuned car not ours to read (gone, or someone else's now) this long is
/// untuned.
const LOST: Duration = Duration::from_secs(5);
/// Another player's tuned car counts while its radio was heard this lately.
const FRESH: Duration = Duration::from_secs(10);

static ON: AtomicBool = AtomicBool::new(true);
static STATE: Mutex<State> = Mutex::new(State::new());

struct State {
    /// The station on the server's air, as the server told us.
    station: Option<String>,
    tuned: Option<Tuned>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Tuned {
    car: Guid,
    /// The game's radio may still be on until then.
    grace_until: Instant,
    /// Since when we haven't read the car.
    missing: Option<Instant>,
    at_wheel: bool,
}

impl State {
    const fn new() -> Self {
        Self { station: None, tuned: None }
    }
}

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether the player lets the server's station play.
pub fn enabled() -> bool {
    ON.load(Ordering::Relaxed)
}

fn set_enabled(on: bool) {
    ON.store(on, Ordering::Relaxed);
    // Asked for at the next join: the server sends nothing to a game that
    // didn't ask.
    OFFER_STATION_AUDIO.store(on, Ordering::Relaxed);
    if !on {
        state().tuned = None;
        playback::stop();
    }
}

/// Reads the switch at load: off when the file is there or the environment
/// says so.
pub fn start(m: &Mod) {
    let env_off = std::env::var("SIXM_SERVER_RADIO").is_ok_and(|v| matches!(v.trim(), "0" | "off" | "false"));
    let file_off = m.data_dir().join(OFF_FILE).exists();
    set_enabled(!(env_off || file_off));
    if !enabled() {
        m.log("server radio: off (serverradio on to hear servers' stations)");
    }
}

/// The mod unloads.
pub fn stop() {
    playback::unload();
}

/// `serverradio [on|off]`.
pub fn command(m: &Mod, word: Option<&str>) -> Result<String, String> {
    let file = m.data_dir().join(OFF_FILE);
    match word {
        None | Some("status") => Ok(format!(
            "server radio: {}{}",
            if enabled() { "on" } else { "off" },
            state().station.as_deref().map_or(String::new(), |n| format!("; this server plays {n}"))
        )),
        Some("on") => {
            let _ = std::fs::remove_file(&file);
            set_enabled(true);
            Ok(if crate::net::has_client() {
                "server radio: on from the next join".into()
            } else {
                "server radio: on".into()
            })
        }
        Some("off") => {
            std::fs::create_dir_all(m.data_dir()).and_then(|()| std::fs::write(&file, "off\n")).map_err(|e| format!("could not keep it off: {e}"))?;
            set_enabled(false);
            Ok("server radio: off, and kept off".into())
        }
        Some(_) => Err("serverradio [on|off]".into()),
    }
}

/// The server put a station on the air (its name) or took it off.
pub fn set_station(name: Option<String>) {
    let mut s = state();
    if name.is_none() {
        s.tuned = None;
    }
    s.station = name;
}

/// A new session, or none: nothing on the air, nothing tuned.
pub fn reset() {
    *state() = State::new();
    playback::stop();
}

/// The station on the air, when the player lets it play.
pub fn name() -> Option<String> {
    if !enabled() {
        return None;
    }
    state().station.clone()
}

pub fn tuned() -> bool {
    state().tuned.is_some()
}

/// Tunes the car we drive to the server's station, or off it.
pub fn tune(m: &Mod, on: bool) -> Result<(), String> {
    if !on {
        state().tuned = None;
        return Ok(());
    }
    if !enabled() {
        return Err("Server radio is off on this game (serverradio on).".into());
    }
    if state().station.is_none() {
        return Err("This server has no radio station on the air.".into());
    }
    let me = game::player_ped(m).ok_or("Not while loading.")?;
    let car = world::vehicle_of(m, me).ok_or("Get in a car first.")?;
    if world::seat_occupant(m, car, -1) != Some(Some(me)) {
        return Err("Only the driver tunes the radio.".into());
    }
    state().tuned = Some(Tuned { car, grace_until: Instant::now() + GRACE, missing: None, at_wheel: true });
    Ok(())
}

/// What the car radio sync does with a car of ours this tick (`radio::tick`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reading {
    /// Not the tuned car: the game's reading goes as it is.
    Game,
    /// The tuned car: this goes instead; `off` turns the game's radio off.
    Station { off: bool },
    /// The player picked a station on the game's radio: untuned.
    Untune,
}

/// The server station's reading on the wire.
pub fn station_radio() -> VehicleRadio {
    VehicleRadio { flags: RADIO_ENABLED, station_hash: SERVER_STATION_HASH, ..VehicleRadio::default() }
}

/// For the tuned car: the game's radio on (`game_on`) during the grace is
/// turned off; after it, it was the player's pick.
pub fn decide(game_on: bool, in_grace: bool) -> Reading {
    match (game_on, in_grace) {
        (false, _) => Reading::Station { off: false },
        (true, true) => Reading::Station { off: true },
        (true, false) => Reading::Untune,
    }
}

/// Called by the car radio sync for each car of ours it reads: what to do
/// with `car`, whose game radio is on or not. `at_wheel` while we drive it.
pub fn reading(car: Guid, game_on: bool, at_wheel: bool, now: Instant) -> Reading {
    let mut s = state();
    let Some(t) = s.tuned.as_mut().filter(|t| t.car == car) else {
        return Reading::Game;
    };
    t.missing = None;
    // Getting in at the wheel turns the game's radio on: a new grace.
    if at_wheel && !t.at_wheel {
        t.grace_until = now + GRACE;
    }
    t.at_wheel = at_wheel;
    let r = decide(game_on, now < t.grace_until);
    if r == Reading::Untune {
        s.tuned = None;
    }
    r
}

/// Called once a tick by the car radio sync with the cars of ours it read:
/// a tuned car missing from them too long is untuned.
pub fn read_cars(cars: &[Guid], now: Instant) {
    let mut s = state();
    if let Some(t) = s.tuned.as_mut() {
        if cars.contains(&t.car) {
            t.missing = None;
        } else if now.saturating_duration_since(*t.missing.get_or_insert(now)) >= LOST {
            s.tuned = None;
        }
    }
}

/// How loud a tuned car is: 1 inside, else fading out over [`FADE`].
pub fn gain(inside: bool, distance: f32) -> f32 {
    if inside {
        return 1.0;
    }
    if !distance.is_finite() || distance >= FADE {
        return 0.0;
    }
    let left = 1.0 - distance.max(0.0) / FADE;
    OUTSIDE * left * left
}

fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    let (x, y, z) = (a[0] - b[0], a[1] - b[1], a[2] - b[2]);
    (x * x + y * y + z * z).sqrt()
}

fn is_station(radio: &VehicleRadio) -> bool {
    radio.enabled() && radio.station_hash == SERVER_STATION_HASH
}

/// Each net tick: what the server sent goes to the speakers, as loud as the
/// nearest tuned car makes it.
pub fn tick(m: &Mod, client: &Client, view: &View) {
    let frames = client.take_station_audio();
    if !enabled() || state().station.is_none() {
        playback::stop();
        return;
    }
    let now = Instant::now();
    let me = view.id;
    let player = game::player_ped(m);
    let here = player.and_then(|p| game::coords(m, p)).map(|c| [c.x, c.y, c.z]);
    let inside_car = player.and_then(|p| world::vehicle_of(m, p));
    let mut loudest = 0.0f32;
    let mut hear = |car: Option<Guid>, pos: Option<[f32; 3]>| {
        let inside = car.is_some() && car == inside_car;
        let d = match (here, pos) {
            (Some(a), Some(b)) => distance(a, b),
            _ => f32::INFINITY,
        };
        loudest = loudest.max(gain(inside, d));
    };
    let tuned = state().tuned.map(|t| t.car);
    if let Some(car) = tuned {
        hear(Some(car), game::coords(m, car).map(|c| [c.x, c.y, c.z]));
    }
    for (&oid, &(_, radio, at)) in &view.object_radios {
        let Some(net) = view.objects.get(&oid) else { continue };
        if net.kind != ObjectKind::Vehicle || Some(net.owner) == me || !is_station(&radio) || now.saturating_duration_since(at) > FRESH {
            continue;
        }
        let car = crate::objects::seat_vehicle(oid);
        let pos = car
            .and_then(|g| game::coords(m, g))
            .map(|c| [c.x, c.y, c.z])
            .or_else(|| view.object_states.get(&oid).map(|(s, _)| s.pos))
            .unwrap_or(net.pos);
        hear(car, Some(pos));
    }
    for (&pid, &(_, radio, at)) in &view.player_radios {
        if Some(pid) == me || !is_station(&radio) || now.saturating_duration_since(at) > FRESH {
            continue;
        }
        let car = crate::puppets::driver_car(pid);
        let pos = car.and_then(|g| game::coords(m, g)).map(|c| [c.x, c.y, c.z]).or_else(|| view.states.get(&pid).map(|(s, _)| s.pos));
        hear(car, pos);
    }
    playback::feed(frames, loudest);
}

/// The order frames come in: a new one goes on, an old or repeated one is
/// dropped, and a big jump (the station or the server started over) begins
/// afresh.
#[derive(Debug, Default)]
pub struct Order {
    last: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// The next one; `lost` went missing before it.
    On { lost: u32 },
    /// A jump: the decoder starts over.
    Afresh,
    /// Older than one played, or the same: dropped.
    Old,
}

impl Order {
    pub fn next(&mut self, seq: u32) -> Next {
        let Some(last) = self.last else {
            self.last = Some(seq);
            return Next::Afresh;
        };
        let ahead = seq.wrapping_sub(last);
        let behind = last.wrapping_sub(seq);
        let n = if ahead == 0 {
            Next::Old
        } else if ahead <= 3 {
            Next::On { lost: ahead - 1 }
        } else if behind <= 100 {
            return Next::Old;
        } else {
            Next::Afresh
        };
        if n != Next::Old {
            self.last = Some(seq);
        }
        n
    }
}

/// Sound waiting to be played: nothing comes out until [`PRIME`] is here, so
/// a late frame doesn't break it, and never more than [`MOST`] waits, so it
/// stays close to the others in the car.
#[derive(Debug, Default)]
pub struct Waiting {
    pcm: std::collections::VecDeque<f32>,
    playing: bool,
}

/// 200 ms and 600 ms at 48 kHz.
pub const PRIME: usize = 9_600;
pub const MOST: usize = 28_800;

impl Waiting {
    pub fn push(&mut self, pcm: &[f32]) {
        self.pcm.extend(pcm.iter().map(|x| if x.is_finite() { x.clamp(-1.0, 1.0) } else { 0.0 }));
        if self.pcm.len() > MOST {
            let extra = self.pcm.len() - PRIME;
            self.pcm.drain(..extra);
        }
        if self.pcm.len() >= PRIME {
            self.playing = true;
        }
    }

    /// The next sample, or silence while it gathers.
    pub fn next(&mut self) -> f32 {
        if !self.playing {
            return 0.0;
        }
        match self.pcm.pop_front() {
            Some(x) => x,
            None => {
                self.playing = false;
                0.0
            }
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.pcm.len()
    }
}

#[cfg(windows)]
mod playback {
    //! The station's own speaker: decoding on a thread of its own, played
    //! through the default output. It goes when nothing has come for a while.
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{FromSample, SampleFormat, SizedSample};
    use opus_pure::OpusDecoder;

    use super::{Next, Order, Waiting};

    const RATE: u32 = 48_000;
    const FRAME: usize = 960;
    /// Nothing came for this long: the speaker goes.
    const IDLE: Duration = Duration::from_secs(3);

    struct Speaker {
        tx: SyncSender<(u32, Arc<[u8]>)>,
        gain: Arc<AtomicU32>,
        stop: Arc<AtomicBool>,
        worker: JoinHandle<()>,
    }

    static SPEAKER: Mutex<Option<Speaker>> = Mutex::new(None);
    /// Speakers called off and still ending: nobody waits for them but an unload.
    static ENDING: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

    /// Calls the speaker off. Never waits for its thread (this runs on the
    /// game's tick): it sees the flag within 100 ms and ends by itself.
    pub fn stop() {
        let old = SPEAKER.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(s) = old {
            s.stop.store(true, Ordering::Release);
            let mut ending = ENDING.lock().unwrap_or_else(|e| e.into_inner());
            ending.retain(|w| !w.is_finished());
            ending.push(s.worker);
        }
    }

    /// The mod is unloading: its code goes away, so the thread must have
    /// ended first (it does within 100 ms of the flag).
    pub fn unload() {
        let old = SPEAKER.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(s) = old {
            s.stop.store(true, Ordering::Release);
            let _ = s.worker.join();
        }
        for w in std::mem::take(&mut *ENDING.lock().unwrap_or_else(|e| e.into_inner())) {
            let _ = w.join();
        }
    }

    /// Frames that came, and how loud they play now (0 when no tuned car is near).
    pub fn feed(frames: Vec<(u32, Arc<[u8]>, Instant)>, gain: f32) {
        let mut g = SPEAKER.lock().unwrap_or_else(|e| e.into_inner());
        if g.as_ref().is_some_and(|s| s.worker.is_finished()) {
            *g = None;
        }
        if frames.is_empty() && g.is_none() {
            return;
        }
        if g.is_none() {
            if gain <= 0.0 {
                return;
            }
            *g = start();
        }
        let Some(s) = g.as_ref() else { return };
        s.gain.store(gain.to_bits(), Ordering::Relaxed);
        for (seq, opus, _) in frames {
            if let Err(TrySendError::Disconnected(_)) = s.tx.try_send((seq, opus)) {
                break;
            }
        }
    }

    fn start() -> Option<Speaker> {
        let (tx, rx) = sync_channel(64);
        let gain = Arc::new(AtomicU32::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (g, st) = (gain.clone(), stop.clone());
        let worker = thread::Builder::new().name("sixm-server-radio".into()).spawn(move || run(rx, g, st)).ok()?;
        Some(Speaker { tx, gain, stop, worker })
    }

    fn run(rx: Receiver<(u32, Arc<[u8]>)>, gain: Arc<AtomicU32>, stop: Arc<AtomicBool>) {
        let waiting = Arc::new(Mutex::new(Waiting::default()));
        let Some(_stream) = speaker(waiting.clone(), gain) else { return };
        let Ok(mut decoder) = OpusDecoder::new(RATE as i32, 1) else { return };
        let mut order = Order::default();
        let mut last = Instant::now();
        let mut pcm = [0.0f32; FRAME];
        while !stop.load(Ordering::Acquire) {
            let (seq, opus) = match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(f) => f,
                Err(RecvTimeoutError::Timeout) if last.elapsed() < IDLE => continue,
                Err(_) => return,
            };
            last = Instant::now();
            match order.next(seq) {
                Next::Old => continue,
                Next::Afresh => {
                    let _ = decoder.reset_state();
                }
                Next::On { lost } => {
                    // One missing: the decoder fills it in.
                    if lost == 1 && decoder.decode(&[], FRAME, &mut pcm).ok() == Some(FRAME) {
                        waiting.lock().unwrap_or_else(|e| e.into_inner()).push(&pcm);
                    }
                }
            }
            if decoder.decode(&opus, FRAME, &mut pcm).ok() == Some(FRAME) {
                waiting.lock().unwrap_or_else(|e| e.into_inner()).push(&pcm);
            } else {
                let _ = decoder.reset_state();
            }
        }
    }

    fn speaker(waiting: Arc<Mutex<Waiting>>, gain: Arc<AtomicU32>) -> Option<cpal::Stream> {
        let device = cpal::default_host().default_output_device()?;
        let supported = device.default_output_config().ok()?;
        let config = supported.config();
        let ch = usize::from(config.channels);
        let rate = config.sample_rate;
        if ch == 0 || rate < 8000 {
            return None;
        }
        fn build<T: SizedSample + FromSample<f32>>(
            device: &cpal::Device,
            config: &cpal::StreamConfig,
            ch: usize,
            rate: u32,
            waiting: Arc<Mutex<Waiting>>,
            gain: Arc<AtomicU32>,
        ) -> Option<cpal::Stream> {
            let mut phase = rate;
            let mut current = 0.0f32;
            let mut level = 0.0f32;
            device
                .build_output_stream(
                    config,
                    move |buf: &mut [T], _| {
                        let target = f32::from_bits(gain.load(Ordering::Relaxed)).clamp(0.0, 1.0);
                        // Never wait on the decoder: a busy moment plays silence.
                        let mut w = match waiting.try_lock() {
                            Ok(w) => Some(w),
                            Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
                            Err(std::sync::TryLockError::WouldBlock) => None,
                        };
                        for out in buf.chunks_mut(ch) {
                            while phase >= rate {
                                phase -= rate;
                                current = w.as_mut().map_or(0.0, |w| w.next());
                            }
                            phase += RATE;
                            // Moving between cars glides, never clicks.
                            level += (target - level) * 0.0005;
                            out.fill(T::from_sample(current * level));
                        }
                    },
                    |_| {},
                    None,
                )
                .ok()
        }
        let stream = match supported.sample_format() {
            SampleFormat::F32 => build::<f32>(&device, &config, ch, rate, waiting, gain),
            SampleFormat::I16 => build::<i16>(&device, &config, ch, rate, waiting, gain),
            SampleFormat::U16 => build::<u16>(&device, &config, ch, rate, waiting, gain),
            SampleFormat::I32 => build::<i32>(&device, &config, ch, rate, waiting, gain),
            _ => None,
        }?;
        stream.play().ok()?;
        Some(stream)
    }
}

#[cfg(not(windows))]
mod playback {
    pub fn stop() {}
    pub fn unload() {}
    pub fn feed(_: Vec<(u32, std::sync::Arc<[u8]>, std::time::Instant)>, _: f32) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reserved_station_is_the_hash_of_its_name() {
        assert_eq!(crate::game_text::joaat("fastermp_server_station"), SERVER_STATION_HASH);
        assert!(!crate::radio::is_concrete_station_hash(SERVER_STATION_HASH), "copies of a tuned car play no game station");
        let r = station_radio();
        assert!(r.enabled() && !r.has_track() && is_station(&r));
    }

    #[test]
    fn full_inside_fading_out_around() {
        assert_eq!(gain(true, f32::INFINITY), 1.0);
        assert_eq!(gain(false, 0.0), OUTSIDE);
        assert!(gain(false, 5.0) > gain(false, 10.0));
        assert!(gain(false, 10.0) > gain(false, 20.0));
        assert!(gain(false, 24.0) > 0.0);
        assert_eq!(gain(false, FADE), 0.0);
        assert_eq!(gain(false, 100.0), 0.0);
        assert_eq!(gain(false, f32::NAN), 0.0);
        assert_eq!(gain(false, -1.0), OUTSIDE);
    }

    #[test]
    fn the_game_radio_is_turned_off_then_counts_as_the_players_pick() {
        assert_eq!(decide(false, true), Reading::Station { off: false });
        assert_eq!(decide(false, false), Reading::Station { off: false });
        assert_eq!(decide(true, true), Reading::Station { off: true });
        assert_eq!(decide(true, false), Reading::Untune);
    }

    #[test]
    fn a_tuned_car_is_read_as_the_station_until_the_player_picks_another() {
        let car = Guid { low: 0x42, high: 1 };
        let other = Guid { low: 0x43, high: 1 };
        let t = Instant::now();
        reset();
        ON.store(true, Ordering::Relaxed);
        set_station(Some("Night FM".into()));
        state().tuned = Some(Tuned { car, grace_until: t + GRACE, missing: None, at_wheel: true });
        assert_eq!(reading(other, true, false, t), Reading::Game, "other cars keep their own");
        assert_eq!(reading(car, true, true, t), Reading::Station { off: true });
        assert_eq!(reading(car, false, true, t + GRACE), Reading::Station { off: false });
        // Out and back in at the wheel: the game turns its radio on, and gets a grace again.
        assert_eq!(reading(car, false, false, t + GRACE * 2), Reading::Station { off: false });
        assert_eq!(reading(car, true, true, t + GRACE * 3), Reading::Station { off: true });
        assert!(tuned());
        assert_eq!(reading(car, true, true, t + GRACE * 5), Reading::Untune);
        assert!(!tuned());
        assert_eq!(reading(car, true, true, t + GRACE * 5), Reading::Game);
        // A car we no longer read is untuned after a while.
        state().tuned = Some(Tuned { car, grace_until: t, missing: None, at_wheel: true });
        read_cars(&[other], t);
        read_cars(&[other], t + LOST - Duration::from_millis(1));
        assert!(tuned());
        read_cars(&[car], t + LOST);
        read_cars(&[], t + LOST * 2);
        assert!(tuned(), "seen again in between");
        read_cars(&[], t + LOST * 3);
        assert!(!tuned());
        // Off the air: untuned.
        state().tuned = Some(Tuned { car, grace_until: t, missing: None, at_wheel: true });
        set_station(None);
        assert!(!tuned());
        reset();
    }

    #[test]
    fn frames_play_in_order_and_a_restart_begins_afresh() {
        let mut o = Order::default();
        assert_eq!(o.next(10), Next::Afresh);
        assert_eq!(o.next(11), Next::On { lost: 0 });
        assert_eq!(o.next(11), Next::Old);
        assert_eq!(o.next(13), Next::On { lost: 1 });
        assert_eq!(o.next(12), Next::Old, "late");
        assert_eq!(o.next(20), Next::Afresh, "a gap too big to fill");
        assert_eq!(o.next(0), Next::Old, "a little behind: late");
        assert_eq!(o.next(u32::MAX), Next::Old);
        let mut o = Order { last: Some(5000) };
        assert_eq!(o.next(1), Next::Afresh, "far behind: the server started over");
        let mut o = Order { last: Some(u32::MAX) };
        assert_eq!(o.next(0), Next::On { lost: 0 }, "wraps");
    }

    #[test]
    fn sound_gathers_before_it_plays_and_never_lags_far() {
        let mut w = Waiting::default();
        w.push(&[0.5; PRIME - 1]);
        assert_eq!(w.next(), 0.0, "still gathering");
        w.push(&[0.5]);
        assert_eq!(w.next(), 0.5);
        for _ in 0..PRIME - 1 {
            w.next();
        }
        assert_eq!(w.len(), 0);
        assert_eq!(w.next(), 0.0);
        w.push(&[0.25; 960]);
        assert_eq!(w.next(), 0.0, "ran dry: gathers again");
        w.push(&vec![0.25; MOST]);
        assert_eq!(w.len(), PRIME, "too far behind: the oldest goes");
        w.push(&[f32::NAN, 7.0]);
        assert_eq!(w.len(), PRIME + 2);
        assert_eq!(w.pcm.back(), Some(&1.0));
    }
}
