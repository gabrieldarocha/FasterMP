//! Passive, bounded samples of two of the title's fixed pools, and whether
//! they have room for one more copy. Never call a title function or walk a
//! free list while another thread may be changing it.
//!
//! - Drawables: 200, one or more to each car and person.
//! - Movements: 600, taken by people while they act. Measured 2026-12-13:
//!   20 to 40 in use with the player alone, hardly one to each of 18 other
//!   players, but 4 to 5 to each copy of a pedestrian, which is always given
//!   something to do. A player who joined 17 others was given 78 such copies
//!   in 18 seconds, about 7 places each; the pool ran empty and the title
//!   stopped (an assert at title+F20D57, then title+11E4B97).
//!
//! Copies of traffic wait while either is short, so that other players
//! always find room.

struct Pool {
    /// Where the title keeps the pool's address.
    global: usize,
    /// Code that uses it: any other layout is rejected.
    signatures: &'static [(usize, &'static [u8])],
    size: u32,
    /// The free list's end, and the mark of a place in use.
    empty: u32,
    mask: u32,
    /// With no more free than this nothing is made (and again from the
    /// second number on), or only players are.
    hold: (u32, u32),
    players_only: (u32, u32),
}

static DRAWABLES: Pool = Pool {
    global: 0x8FE_0848,
    signatures: &[
        (0x142_6FEC, &[0x48, 0x8B, 0x0D, 0x55, 0x98, 0xBB, 0x07]),
        (0x142_7030, &[0xF0, 0xFF, 0x41, 0x10]),
        (0x16C_BEC1, &[0x48, 0x89, 0x06, 0x89, 0x5E, 0x08, 0x89, 0x7E, 0x0C]),
        (0x590_59A1, &[0x41, 0xB8, 0x00, 0x07, 0x00, 0x00]),
    ],
    size: 1792,
    empty: 0x1FFFE,
    mask: 0x1FFFF,
    // Counts are drawable records, not an assumed number of cars. Keep an
    // extra band for arrivals and hysteresis for ordinary traffic churn.
    hold: (20, 26),
    players_only: (40, 46),
};

static MOVEMENTS: Pool = Pool {
    global: 0xA9E_8AD0,
    signatures: &[
        // The place taken (and the stop when there is none), and the one
        // user that looks first: capacity at +0Ch, used at +10h.
        (0xF2_0CB4, &[0x48, 0x8B, 0x0D, 0x15, 0x7E, 0xAC, 0x09]),
        (0xF2_0CC9, &[0x3D, 0xFE, 0xFF, 0xFF, 0x00, 0x0F, 0x84]),
        (0x34F_051B, &[0x48, 0x8B, 0x0D, 0xAE, 0x85, 0x4F, 0x07, 0x8B, 0x41, 0x0C, 0x3B, 0x41, 0x10]),
    ],
    size: 1536,
    empty: 0xFF_FFFE,
    mask: 0xFF_FFFF,
    // Some 60 copies walking calmly reach this; the rest is for players and
    // for those 60 at their busiest (7 each).
    hold: (60, 90),
    players_only: (280, 320),
};

const LONGEST: usize = 16;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn ReadProcessMemory(h: isize, src: *const u8, dst: *mut u8, len: usize, copied: *mut usize) -> i32;
}

fn read(at: usize, dst: &mut [u8]) -> bool {
    if at < 0x10000 || at.checked_add(dst.len()).is_none() { return false; }
    let mut copied = 0;
    // SAFETY: -1 is the current process. Windows validates the source page,
    // including concurrent unmaps; dst and copied live through the call.
    unsafe {
        ReadProcessMemory(-1, at as *const u8, dst.as_mut_ptr(), dst.len(), &mut copied) != 0
            && copied == dst.len()
    }
}

fn pointer(at: usize) -> Option<usize> {
    let mut buf = [0; size_of::<usize>()];
    read(at, &mut buf).then(|| usize::from_ne_bytes(buf))
}

#[derive(Debug, PartialEq)]
struct Slots { used: u32, capacity: u32 }

fn slots(pool: &Pool, buf: &[u8; 52]) -> Option<Slots> {
    let word = |at: usize| u32::from_le_bytes(buf[at..at + 4].try_into().unwrap());
    let present = |at: usize| buf[at..at + 8].iter().any(|&b| b != 0);
    let (capacity, used, head) = (word(12), word(16), word(32));
    // Allocation and release adjust head and used separately. Don't report
    // inconsistent observations, uninitialized pools or impossible counts.
    if !present(0) || !present(40) || word(8) != pool.size || word(48) != pool.mask
        || capacity == 0 || capacity > pool.empty || used > capacity
        || (head != pool.empty && head >= capacity) || (head == pool.empty) != (used == capacity)
    { return None; }
    Some(Slots { used, capacity })
}

/// The pool's numbers as an event line, or why they can't be read.
fn read_slots(pool: &Pool) -> Result<Slots, String> {
    let base = crate::pool::title_at_hand().ok_or("the title's image isn't loaded")?;
    for &(rva, expected) in pool.signatures {
        let mut bytes = [0u8; LONGEST];
        let dst = &mut bytes[..expected.len()];
        if !read(base + rva, dst) { return Err(format!("title+{rva:x} can't be read")); }
        if dst != expected { return Err(format!("title+{rva:x} is {dst:02x?}, not {expected:02x?}")); }
    }
    let global = base + pool.global;
    let p = pointer(global).filter(|&p| p != 0).ok_or("no pool yet")?;
    let mut buf = [0; 52];
    if !read(p, &mut buf) || pointer(global) != Some(p) { return Err("the pool moved".into()); }
    let s = slots(pool, &buf).ok_or_else(|| format!("the pool's header doesn't add up: {buf:02x?}"))?;
    Ok(s)
}

pub(super) fn sample() -> Result<String, String> {
    let s = read_slots(&DRAWABLES)?;
    // The allocation site chooses its heap through thread-local state.
    // System RAM, process working set and this pool are not that heap.
    Ok(format!("ev=drawable_health used={} capacity={} slots_left={} heap_known=0",
        s.used, s.capacity, s.capacity - s.used))
}

// Lowest valid free count since the previous successful health report.
// Only observe existing reads; never inspect the pool in an exception filter.
static LOW: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);

/// How full the movements are.
pub(super) fn movement_sample() -> Result<String, String> {
    let s = read_slots(&MOVEMENTS)?;
    let state = match look(&MOVEMENTS, &MOVEMENT_STATE) {
        Pressure::Normal => "open",
        Pressure::PlayersOnly => "players_only",
        Pressure::Hold => "hold",
    };
    let free = s.capacity - s.used;
    let low = LOW.swap(u32::MAX, std::sync::atomic::Ordering::Relaxed).min(free);
    Ok(format!("ev=movement_pool used={} capacity={} slots_left={} copies={state} sampled_low={low}", s.used, s.capacity, free))
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Pressure { Normal, PlayersOnly, Hold }

fn pressure(pool: &Pool, last: Pressure, free: u32) -> Pressure {
    if free <= pool.hold.0 || (last == Pressure::Hold && free < pool.hold.1) { Pressure::Hold }
    else if free <= pool.players_only.0 || (last != Pressure::Normal && free < pool.players_only.1) { Pressure::PlayersOnly }
    else { Pressure::Normal }
}

type Cached = std::sync::Mutex<(Option<std::time::Instant>, Pressure)>;
static MOVEMENT_STATE: Cached = Cached::new((None, Pressure::Normal));

/// How short a pool is, looked at again when the last look is old.
fn look(pool: &Pool, cache: &Cached) -> Pressure {
    use std::time::{Duration, Instant};
    let mut c = cache.lock().unwrap_or_else(|e| e.into_inner());
    if c.0.is_none_or(|t| t.elapsed() >= Duration::from_millis(100)) {
        c.0 = Some(Instant::now());
        // Unknown at startup preserves the original gates. Never reopen a
        // previously pressured pool on a transient inconsistent read.
        if let Ok(s) = read_slots(pool) {
            let free = s.capacity - s.used;
            if std::ptr::eq(pool, &MOVEMENTS) {
                LOW.fetch_min(free, std::sync::atomic::Ordering::Relaxed);
            }
            c.1 = pressure(pool, c.1, free);
        }
    }
    c.1
}

fn room(pool: &Pool, cache: &Cached, player: bool) -> bool {
    let now = look(pool, cache);
    now == Pressure::Normal || (player && now == Pressure::PlayersOnly)
}

/// Whether copies of traffic people have to wait for movements. The game's
/// own people take them too, so those are held off meanwhile where another
/// player's are shown, and copies far away give theirs back.
pub(super) fn people_short() -> bool {
    look(&MOVEMENTS, &MOVEMENT_STATE) != Pressure::Normal
}

/// Whether there is room for one more copy of a car.
pub(super) fn admits(player: bool) -> bool {
    static CACHE: Cached = Cached::new((None, Pressure::Normal));
    room(&DRAWABLES, &CACHE, player)
}

/// Whether there is room for one more copy of a person.
pub(super) fn admits_person(player: bool) -> bool {
    admits(player) && room(&MOVEMENTS, &MOVEMENT_STATE, player)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reserve_preserves_player_band_and_has_hysteresis() {
        use Pressure::*;
        let pressure = |last, free| pressure(&DRAWABLES, last, free);
        assert_eq!(pressure(Normal, 71), Normal);
        assert_eq!(pressure(Normal, 40), PlayersOnly);
        assert_eq!(pressure(PlayersOnly, 45), PlayersOnly);
        assert_eq!(pressure(PlayersOnly, 46), Normal);
        assert_eq!(pressure(PlayersOnly, 20), Hold);
        assert_eq!(pressure(Hold, 25), Hold);
        assert_eq!(pressure(Hold, 26), PlayersOnly);
    }
    #[test]
    fn traffic_waits_long_before_players_do() {
        use Pressure::*;
        let pressure = |last, free| pressure(&MOVEMENTS, last, free);
        assert_eq!([579, 281].map(|free| pressure(Normal, free)), [Normal; 2]);
        assert_eq!([280, 61].map(|free| pressure(Normal, free)), [PlayersOnly; 2]);
        assert_eq!([60, 0].map(|free| pressure(Normal, free)), [Hold; 2]);
        assert_eq!([319, 320].map(|free| pressure(PlayersOnly, free)), [PlayersOnly, Normal]);
        assert_eq!([89, 90].map(|free| pressure(Hold, free)), [Hold, PlayersOnly]);
    }
    #[test]
    fn the_movement_pool_is_read_as_the_title_lays_it_out() {
        // As read in the running game, the player alone (2026-12-13).
        let mut b = [0u8; 52];
        b[0] = 8;
        b[40] = 8;
        for (i, v) in [(8, 1536u32), (12, 600), (16, 21), (32, 0x23), (48, 0xFF_FFFF)] {
            b[i..i + 4].copy_from_slice(&v.to_le_bytes());
        }
        assert_eq!(slots(&MOVEMENTS, &b), Some(Slots { used: 21, capacity: 600 }));
        assert_eq!(slots(&DRAWABLES, &b), None);
    }
    fn header(used: u32, head: u32) -> [u8; 52] {
        let mut b = [0u8; 52];
        b[0] = 8;
        b[40] = 8;
        for (i, v) in [(8, 1792), (12, 64), (16, used), (32, head), (48, 0x1FFFF)] {
            b[i..i+4].copy_from_slice(&v.to_le_bytes());
        }
        b
    }
    #[test]
    fn every_signature_fits_its_buffer() {
        for pool in [&DRAWABLES, &MOVEMENTS] {
            assert!(pool.signatures.iter().all(|(_, s)| !s.is_empty() && s.len() <= LONGEST));
        }
    }
    #[test]
    fn counts_come_from_capacity_and_used_not_the_free_head() {
        const EMPTY: u32 = 0x1FFFE;
        let slots = |b: &[u8; 52]| slots(&DRAWABLES, b);
        assert_eq!(slots(&header(4, 19)), Some(Slots { used: 4, capacity: 64 }));
        assert_eq!(slots(&header(64, EMPTY)), Some(Slots { used: 64, capacity: 64 }));
    }
    #[test]
    fn transient_corrupt_and_uninitialized_samples_are_unknown() {
        const EMPTY: u32 = 0x1FFFE;
        let slots = |b: &[u8; 52]| slots(&DRAWABLES, b);
        for (used,head) in [(1, EMPTY),(64,1),(65,1),(63,64)] {
            assert_eq!(slots(&header(used,head)),None);
        }
        for off in [0,9,12,40,48] {
            let mut h = header(0,0); h[off]=0; assert_eq!(slots(&h),None);
        }
    }
}

pub(super) fn people_free() -> String {
    let free = |pool| read_slots(pool).map_or_else(|_| "na".to_string(), |s| (s.capacity-s.used).to_string());
    format!("movement_free={} drawable_free={}", free(&MOVEMENTS), free(&DRAWABLES))
}
