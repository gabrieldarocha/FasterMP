//! The server's own 24/7 radio station.
//!
//! A server script puts one on the air (`station.set(name, url, volume)`).
//! Players tune a car to it from their game; everyone in and around that car
//! hears it, as the car radio sync carries the car's station to them
//! (`larp_net::station`). Their games never connect to the station: this
//! server fetches the stream ([`fetch`]: public addresses only), decodes it
//! and sends it on as one Opus stream ([`audio`]), only while someone hears
//! it ([`machine`]).
//!
//! The host needs the rights to stream what the station plays: the server
//! sends it on to the players, as an internet radio does.

pub mod audio;
pub mod fetch;
pub mod machine;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use larp_net::server::Handle;

use machine::{Do, Machine, Phase};

/// The longest station name (bytes), as the F3 menu shows it.
pub const MAX_NAME: usize = 48;
/// The volume a station plays at when none is given.
pub const DEFAULT_VOLUME: f32 = 0.6;
/// Sound kept before the first frame goes out, against a stream's hiccups.
const PRIME: usize = audio::RATE as usize;
/// The most sound kept ahead: the fetch waits (and stops reading the
/// stream) while this much is here.
const AHEAD: usize = audio::RATE as usize * 3;
/// Pieces of decoded sound the fetch may have waiting (each one read of the
/// stream, at most 16 KiB of MP3: about a second at 128 kbit/s).
const PIECES: usize = 8;
/// How often who hears it is asked.
const ASK_EVERY: Duration = Duration::from_millis(250);
const FRAME_TIME: Duration = Duration::from_millis(20);

/// A station as a script set it.
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub name: String,
    pub url: String,
    pub volume: f32,
}

impl Config {
    /// Checks what a script gave. The address is checked for its form here,
    /// and where it leads only when it is fetched.
    pub fn new(name: &str, url: &str, volume: Option<f64>) -> Result<Self, String> {
        let name = name.trim();
        if name.is_empty() || name.len() > MAX_NAME || name.chars().any(char::is_control) {
            return Err(format!("give a name of 1 to {MAX_NAME} bytes, without control characters"));
        }
        let parsed = fetch::parse(url)?;
        let volume = match volume {
            None => DEFAULT_VOLUME,
            Some(v) if v.is_finite() && (0.0..=1.0).contains(&v) => v as f32,
            Some(_) => return Err("volume runs from 0 to 1".into()),
        };
        Ok(Self { name: name.to_owned(), url: parsed.to_string(), volume })
    }
}

/// What the runner and the scripts share.
struct Shared {
    /// The station on the air and the resource holding it (it goes off when
    /// that resource stops).
    on_air: Option<(Config, Weak<()>)>,
    /// Bumped on each change, so the runner starts over.
    generation: u64,
    status: Status,
}

/// How the station is doing, for `station.get()`.
#[derive(Clone, Debug, Default)]
pub struct Status {
    pub state: &'static str,
    pub error: Option<String>,
    pub listeners: usize,
}

struct Station {
    shared: Arc<Mutex<Shared>>,
}

static STATION: OnceLock<Station> = OnceLock::new();

fn station(handle: &Handle) -> &'static Station {
    STATION.get_or_init(|| {
        let shared = Arc::new(Mutex::new(Shared { on_air: None, generation: 0, status: Status { state: "off", ..Status::default() } }));
        let (h, s) = (handle.clone(), shared.clone());
        let _ = thread::Builder::new().name("sixm-station".into()).spawn(move || run(&h, &s));
        Station { shared }
    })
}

fn lock(s: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where the station's name goes: the players' games ([`Handle::set_station`]).
/// Always told under the shared lock, so what they are told is never older
/// than the station on the air.
trait Air {
    fn publish(&self, name: Option<String>);
}

impl Air for Handle {
    fn publish(&self, name: Option<String>) {
        self.set_station(name);
    }
}

impl Shared {
    /// Puts `config` on the air, held by `holder`; whether it is a change.
    fn set(&mut self, air: &dyn Air, holder: &Arc<()>, config: Config) -> bool {
        let same = self.on_air.as_ref().is_some_and(|(c, _)| *c == config);
        self.on_air = Some((config, Arc::downgrade(holder)));
        if !same {
            self.generation += 1;
            self.status = Status { state: "idle", ..Status::default() };
        }
        self.publish(air);
        !same
    }

    /// Takes the station off the air if `holder` holds it (`None`: whoever
    /// does); the station taken off.
    fn clear(&mut self, air: &dyn Air, holder: Option<&Arc<()>>) -> Option<Config> {
        let (_, owner) = self.on_air.as_ref()?;
        if holder.is_some_and(|h| !std::ptr::eq(owner.as_ptr(), Arc::as_ptr(h))) {
            return None;
        }
        let (was, _) = self.on_air.take()?;
        self.generation += 1;
        self.status = Status { state: "off", ..Status::default() };
        self.publish(air);
        Some(was)
    }

    /// Takes the station off the air if the resource holding it has stopped.
    fn expire(&mut self, air: &dyn Air) -> Option<Config> {
        if !self.on_air.as_ref().is_some_and(|(_, holder)| holder.strong_count() == 0) {
            return None;
        }
        let (was, _) = self.on_air.take()?;
        self.generation += 1;
        self.status = Status { state: "off", ..Status::default() };
        self.publish(air);
        Some(was)
    }

    fn publish(&self, air: &dyn Air) {
        air.publish(self.on_air.as_ref().map(|(c, _)| c.name.clone()));
    }
}

/// Puts `config` on the air, held by `holder` (a resource's token).
pub fn set(handle: &Handle, holder: &Arc<()>, config: Config) {
    let s = station(handle);
    let name = config.name.clone();
    if lock(&s.shared).set(handle, holder, config) {
        handle.say(&format!("station: {name} on the air"));
    }
}

/// Takes the station `holder` put on the air off it; whether it was on.
/// Another resource's station stays.
pub fn clear(handle: &Handle, holder: &Arc<()>) -> bool {
    let Some(s) = STATION.get() else { return false };
    let was = lock(&s.shared).clear(handle, Some(holder));
    if let Some(c) = &was {
        handle.say(&format!("station: {} off the air", c.name));
    }
    was.is_some()
}

/// The station on the air and how it is doing.
pub fn get() -> Option<(Config, Status)> {
    let s = STATION.get()?;
    let g = lock(&s.shared);
    g.on_air.as_ref().map(|(c, _)| (c.clone(), g.status.clone()))
}

/// What a fetch's thread sends: decoded sound, or why it ended.
type Piece = Result<Vec<f32>, String>;

/// The fetch running on its own thread: decoded sound comes in pieces.
///
/// Nobody waits for the thread: dropping this calls it off, and it ends by
/// itself (its setup within [`fetch::SETUP`], at once once its socket is
/// shut). What it still sends goes nowhere, as only this held the other end.
/// Each thread holds a clone of the station's `alive` token while it runs, so
/// the runner starts no new one while an old one is still ending.
struct Fetch {
    stop: Arc<AtomicBool>,
    sound: Receiver<Piece>,
}

impl Fetch {
    /// Runs `work` on a thread of its own, with the stop flag and where its
    /// sound goes.
    fn with(alive: &Arc<()>, work: impl FnOnce(Arc<AtomicBool>, SyncSender<Piece>) + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, sound) = sync_channel(PIECES);
        let (flag, token) = (stop.clone(), alive.clone());
        let _ = thread::Builder::new().name("sixm-station-fetch".into()).spawn(move || {
            let _alive = token;
            work(flag, tx);
        });
        Self { stop, sound }
    }

    fn start(alive: &Arc<()>, url: String, volume: f32) -> Self {
        Self::with(alive, move |flag, tx| {
            let mut body = match fetch::open(&url, flag.clone()) {
                Ok(b) => b,
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            };
            // The only kind `fetch::open` lets through for now.
            let fetch::Kind::Mp3 = body.kind;
            let mut mp3 = audio::Mp3::new(volume);
            let mut buf = vec![0u8; 16 * 1024];
            loop {
                if flag.load(Ordering::Acquire) {
                    return;
                }
                let n = match std::io::Read::read(&mut body, &mut buf) {
                    Ok(0) => {
                        let _ = tx.send(Err("the station ended the stream".into()));
                        return;
                    }
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted && flag.load(Ordering::Acquire) => return,
                    Err(e) => {
                        let _ = tx.send(Err(format!("the stream broke: {e}")));
                        return;
                    }
                };
                let mut out = Vec::new();
                mp3.push(&buf[..n], false, &mut out);
                // Blocks while the runner has enough: the stream is then read
                // no faster than it plays. Fails once the runner let go.
                if !out.is_empty() && tx.send(Ok(out)).is_err() {
                    return;
                }
            }
        })
    }
}

impl Drop for Fetch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// Whether a fetch thread of this station is still running (ending, maybe).
fn fetching(alive: &Arc<()>) -> bool {
    Arc::strong_count(alive) > 1
}

/// The runner: asks who hears the station, starts and stops the fetch, and
/// sends a frame every 20 ms while there is sound.
fn run(handle: &Handle, shared: &Mutex<Shared>) {
    let mut machine = Machine::default();
    let mut generation = 0;
    let mut fetch: Option<Fetch> = None;
    let mut sound: VecDeque<f32> = VecDeque::new();
    let mut encoder: Option<audio::Encoder> = None;
    let mut primed = false;
    let mut next_frame = Instant::now();
    let mut asked: Option<Instant> = None;
    let mut heard = false;
    let mut listeners = 0;
    let mut seq: u32 = 0;
    let mut resting = false;
    // Held by each fetch thread while it runs; and a start waiting for the
    // last one to end.
    let alive = Arc::new(());
    let mut start_when_free = false;
    loop {
        // Off the air, or nobody near a tuned car: a look four times a second.
        thread::sleep(Duration::from_millis(if resting { 100 } else { 5 }));
        let now = Instant::now();
        // What is on the air now; a resource that stopped takes its station with it.
        let (config, changed) = {
            let mut g = lock(shared);
            // Checked and told in one go: a station set meanwhile stays on.
            if let Some(c) = g.expire(handle) {
                drop(g);
                handle.say(&format!("station: {} off the air (its resource stopped)", c.name));
                continue;
            }
            let changed = g.generation != generation;
            generation = g.generation;
            (g.on_air.as_ref().map(|(c, _)| c.clone()), changed)
        };
        if changed {
            machine.reset();
            start_when_free = false;
            fetch = None;
            sound.clear();
            primed = false;
        }
        if asked.is_none_or(|at| now.saturating_duration_since(at) >= ASK_EVERY) {
            asked = Some(now);
            heard = config.is_some() && handle.station_heard();
        }
        match machine.step(config.is_some(), heard, now) {
            Do::Start => {
                start_when_free = true;
                report(shared, generation, "connecting", None, listeners);
            }
            Do::Stop => {
                start_when_free = false;
                fetch = None;
                sound.clear();
                primed = false;
                report(shared, generation, "idle", None, 0);
                if let Some(c) = &config {
                    handle.say(&format!("station: {} paused, nobody is listening", c.name));
                }
            }
            Do::Nothing => {}
        }
        // At most one fetch thread at a time: a new one once the last has ended.
        if start_when_free && !fetching(&alive) {
            start_when_free = false;
            if let Some(c) = &config {
                fetch = Some(Fetch::start(&alive, c.url.clone(), c.volume));
                encoder = audio::Encoder::new().ok();
                sound.clear();
                primed = false;
            }
        }
        // Sound in, while there is room for it.
        if let Some(f) = &fetch {
            let mut broke = None;
            while sound.len() < AHEAD {
                match f.sound.try_recv() {
                    Ok(Ok(piece)) => {
                        if machine.phase() == Phase::Starting {
                            machine.sounding(now);
                            report(shared, generation, "playing", None, listeners);
                            if let Some(c) = &config {
                                handle.say(&format!("station: {} playing", c.name));
                            }
                        }
                        sound.extend(piece);
                    }
                    Ok(Err(e)) => {
                        broke = Some(e);
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        broke = Some("the fetch stopped".into());
                        break;
                    }
                }
            }
            if let Some(why) = broke {
                fetch = None;
                primed = false;
                let wait = machine.broke(now);
                report(shared, generation, "waiting", Some(why.clone()), listeners);
                handle.say(&format!("station: {why}; trying again in {} s", wait.as_secs()));
            }
        }
        resting = fetch.is_none() && !primed && !start_when_free;
        // Sound out: a frame every 20 ms, once a second of it is here.
        if !primed && sound.len() >= PRIME {
            primed = true;
            next_frame = now;
        }
        while primed && now >= next_frame {
            if sound.len() < audio::FRAME {
                // Ran dry: gather a second again.
                primed = false;
                break;
            }
            let pcm: Vec<f32> = sound.drain(..audio::FRAME).collect();
            if let Some(packet) = encoder.as_mut().and_then(|e| e.frame(&pcm)) {
                listeners = handle.send_station_audio(seq, &packet);
                seq = seq.wrapping_add(1);
                // Once a second, how many hear it, for `station.get()`.
                if seq % 50 == 0 {
                    let mut g = lock(shared);
                    if g.generation == generation {
                        g.status.listeners = listeners;
                    }
                }
            }
            next_frame += FRAME_TIME;
            // Far behind (the machine was busy): go on from now, not in a rush.
            if now.saturating_duration_since(next_frame) > Duration::from_millis(200) {
                next_frame = now;
            }
        }
    }
}

fn report(shared: &Mutex<Shared>, generation: u64, state: &'static str, error: Option<String>, listeners: usize) {
    let mut g = lock(shared);
    // Only for the station it was about.
    if g.generation == generation {
        g.status = Status { state, error, listeners };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// What the players' games were told, in order.
    #[derive(Default)]
    struct Told(RefCell<Vec<Option<String>>>);

    impl Air for Told {
        fn publish(&self, name: Option<String>) {
            self.0.borrow_mut().push(name);
        }
    }

    fn shared() -> Shared {
        Shared { on_air: None, generation: 0, status: Status::default() }
    }

    fn config(name: &str) -> Config {
        Config::new(name, "https://radio.example.com/live.mp3", None).unwrap()
    }

    #[test]
    fn an_old_owner_stopping_right_after_a_new_station_leaves_the_new_one_on() {
        let told = Told::default();
        let mut s = shared();
        let old = Arc::new(());
        s.set(&told, &old, config("Old FM"));
        // The old resource stops; before the runner looks, another one sets its station.
        drop(old);
        let new = Arc::new(());
        assert!(s.set(&told, &new, config("New FM")));
        assert_eq!(s.expire(&told), None, "the new owner is alive");
        assert_eq!(s.on_air.as_ref().map(|(c, _)| c.name.as_str()), Some("New FM"));
        assert_eq!(told.0.borrow().last(), Some(&Some("New FM".to_owned())), "the games were last told the new one");
        // The old owner's clear, late, takes nothing off either.
        let stale = Arc::new(());
        assert_eq!(s.clear(&told, Some(&stale)), None);
        assert!(s.on_air.is_some());
        // Its own owner stops: then it goes, and the games are told.
        drop(new);
        assert_eq!(s.expire(&told).map(|c| c.name), Some("New FM".to_owned()));
        assert_eq!(told.0.borrow().last(), Some(&None));
        assert_eq!(s.expire(&told), None);
    }

    #[test]
    fn the_owner_clears_its_own_station() {
        let told = Told::default();
        let mut s = shared();
        let owner = Arc::new(());
        assert!(s.set(&told, &owner, config("Night FM")));
        assert!(!s.set(&told, &owner, config("Night FM")), "the same again is no change");
        let generation = s.generation;
        assert_eq!(s.clear(&told, Some(&owner)).map(|c| c.name), Some("Night FM".to_owned()));
        assert!(s.generation > generation, "the runner starts over");
        assert_eq!(*told.0.borrow(), [Some("Night FM".to_owned()), Some("Night FM".to_owned()), None]);
        assert_eq!(s.clear(&told, Some(&owner)), None);
    }

    #[test]
    fn a_called_off_fetch_sends_nothing_more_and_ends_by_itself() {
        let alive = Arc::new(());
        let old = Fetch::with(&alive, |stop, tx| {
            while !stop.load(Ordering::Acquire) {
                if tx.send(Ok(vec![1.0])).is_err() {
                    return;
                }
            }
        });
        assert_eq!(old.sound.recv().unwrap(), Ok(vec![1.0]));
        assert!(fetching(&alive));
        drop(old);
        let until = Instant::now() + Duration::from_secs(5);
        while fetching(&alive) && Instant::now() < until {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!fetching(&alive), "the old thread ended without anyone waiting for it");
        let new = Fetch::with(&alive, |_, tx| {
            let _ = tx.send(Ok(vec![2.0]));
        });
        assert_eq!(new.sound.recv().unwrap(), Ok(vec![2.0]), "only the new one's sound");
        assert!(new.sound.recv().is_err());
    }

    #[test]
    fn what_a_script_gives_is_checked() {
        let c = Config::new(" Night FM ", "https://radio.example.com/live.mp3", None).unwrap();
        assert_eq!(c, Config { name: "Night FM".into(), url: "https://radio.example.com/live.mp3".into(), volume: DEFAULT_VOLUME });
        assert_eq!(Config::new("A", "http://example.org", Some(0.0)).unwrap().volume, 0.0);
        assert_eq!(Config::new("A", "http://example.org", Some(1.0)).unwrap().url, "http://example.org/");
        assert!(Config::new("", "http://example.org", None).is_err());
        assert!(Config::new(&"x".repeat(MAX_NAME + 1), "http://example.org", None).is_err());
        assert!(Config::new("a\nb", "http://example.org", None).is_err());
        assert!(Config::new("A", "http://example.org", Some(1.5)).is_err());
        assert!(Config::new("A", "http://example.org", Some(f64::NAN)).is_err());
        assert!(Config::new("A", "file:///etc/passwd", None).is_err());
        assert!(Config::new("A", "http://2130706433/", None).is_err());
    }
}
