//! Models of a name of their own. A model file with a `name` and no stock fingerprints is given a
//! donor: a stock prop that the free-roam world never places ([`DONORS`], from a census of the
//! whole map). Its parts get the donor's fingerprints, and map entries that use the name get the
//! donor's key, so every player's game sees an ordinary model file and map. The donor is the free
//! one whose box is nearest the shape's, so its collision is about the shape's size.
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::Mutex;

/// The donor table: built in, written by `tools/model-donors.py` from the census.
const DONORS: &str = include_str!("donors.json");

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Donor {
    pub key: String,
    pub parts: Vec<DonorPart>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DonorPart {
    pub part: u16,
    pub lod: u8,
    pub low: [f32; 3],
    pub high: [f32; 3],
    pub points: (u32, String),
    pub triangles: (u32, String),
}

impl Donor {
    fn key(&self) -> u64 {
        self.key.strip_prefix("0x").and_then(|k| u64::from_str_radix(k, 16).ok()).unwrap_or(0)
    }
    /// Whether it is one part at its finest detail. A named model is one part, put on the donor's
    /// first: on a donor of several, the others stay stock and the model never grows (seen live
    /// 2026-12-18 on 0x917f06f7a1a40d45, four parts: nothing grown, at any triangle count).
    fn one_part(&self) -> bool {
        self.parts.iter().filter(|p| p.lod == 0).count() == 1
    }
    /// The box of its first part at its finest detail: where its collision is.
    fn main_box(&self) -> Option<([f32; 3], [f32; 3])> {
        self.parts.iter().min_by_key(|p| (p.lod, p.part)).map(|p| (p.low, p.high))
    }
}

/// Donors left out of the table: the game never hands their blocks over while a server's models
/// are on (a live pass, 2026-12-18), so a model on one never grows. Shared with
/// `tools/model-donors.py`, which leaves them out of the table it writes.
const LEFT_OUT: &str = include_str!("donors-left-out.txt");

fn left_out(key: u64) -> bool {
    LEFT_OUT
        .lines()
        .filter_map(|l| l.trim().strip_prefix("0x"))
        .filter_map(|k| u64::from_str_radix(k, 16).ok())
        .any(|k| k == key)
}


pub(super) fn table() -> &'static [Donor] {
    static TABLE: std::sync::OnceLock<Vec<Donor>> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let list: Vec<Donor> = serde_json::from_str(DONORS).unwrap_or_default();
        list.into_iter().filter(|d| d.key() != 0 && d.main_box().is_some() && d.one_part() && !left_out(d.key())).collect()
    })
}

/// A name a model file may take: 1-48 of a-z, 0-9 and `_`, not a key.
pub(super) fn valid(name: &str) -> bool {
    (1..=48).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && !name.starts_with("0x")
}

/// A donor handed out: to which resource, for which name, and whether that resource runs it now.
/// One a model gave up (its resource stopped, or a restart left it out or renamed it) stays with
/// that resource and name, not running, until the server restarts: players who were there may
/// still have its old shape on that donor, and a server restart is when every one of them joins
/// again. Only the same model of the same resource gets it back.
#[derive(Clone, Debug, PartialEq)]
struct Held {
    resource: String,
    name: String,
    running: bool,
}
type Book = BTreeMap<u64, Held>;
static TAKEN: Mutex<Book> = Mutex::new(BTreeMap::new());

/// How far apart two boxes are: the sum of how far each face is from the other's (m).
fn mismatch(a: ([f32; 3], [f32; 3]), b: ([f32; 3], [f32; 3])) -> f32 {
    (0..3).map(|k| (a.0[k] - b.0[k]).abs() + (a.1[k] - b.1[k]).abs()).sum()
}

fn book() -> std::sync::MutexGuard<'static, Book> {
    TAKEN.lock().unwrap_or_else(|e| e.into_inner())
}

/// `resource`'s running named models and the donor key each is on, by name.
pub(super) fn given(resource: &str) -> Vec<(String, u64)> {
    let mut v: Vec<_> = book().iter().filter(|(_, h)| h.running && h.resource == resource).map(|(k, h)| (h.name.clone(), *k)).collect();
    v.sort();
    v
}

/// `resource` started with these picks (name -> key, from its bundle): they run from now on, and
/// any other donor it ran is given up (kept for it until the server restarts).
pub(super) fn commit(resource: &str, picks: &BTreeMap<String, u64>) {
    commit_into(&mut book(), resource, picks);
}
fn commit_into(book: &mut Book, resource: &str, picks: &BTreeMap<String, u64>) {
    give_up(book, resource);
    for (name, key) in picks {
        book.insert(*key, Held { resource: resource.to_owned(), name: name.clone(), running: true });
    }
}
fn give_up(book: &mut Book, resource: &str) {
    for h in book.values_mut().filter(|h| h.resource == resource) {
        h.running = false;
    }
}

/// `resource` stopped: its donors stay with it, not running, until the server restarts.
pub(super) fn release(resource: &str) {
    give_up(&mut book(), resource);
}

/// Donors for `resource`'s named shapes (name, box), in order: each the nearest box among those
/// held for no other model (a model's own, running or given up, is given back first by name).
/// Nothing is taken here: the start that succeeds commits the picks ([`commit`]).
pub(super) fn assign(resource: &str, shapes: &[(String, ([f32; 3], [f32; 3]))]) -> Result<Vec<&'static Donor>, String> {
    assign_from(table(), &book(), resource, shapes)
}

fn assign_from<'a>(
    table: &'a [Donor],
    book: &Book,
    resource: &str,
    shapes: &[(String, ([f32; 3], [f32; 3]))],
) -> Result<Vec<&'a Donor>, String> {
    let before: BTreeMap<String, u64> =
        book.iter().filter(|(_, h)| h.resource == resource).map(|(k, h)| (h.name.clone(), *k)).collect();
    // A donor is kept for one model of one resource: another resource, or another name in the
    // same one (a rename), never gets it while the server runs.
    let others = |k: u64, name: &str| book.get(&k).is_some_and(|h| h.resource != resource || h.name != name);
    let mut out = Vec::new();
    let mut mine = Vec::new();
    for (name, shape) in shapes {
        let free = |d: &&Donor| !others(d.key(), name) && !mine.contains(&d.key());
        // The donor it had, if still free: a restart changes nothing.
        let again = before.get(name).and_then(|k| table.iter().filter(free).find(|d| d.key() == *k));
        let best = again.or_else(|| {
            table.iter().filter(free).min_by(|a, b| {
                let (ma, mb) = (mismatch(a.main_box().unwrap_or(*shape), *shape), mismatch(b.main_box().unwrap_or(*shape), *shape));
                ma.partial_cmp(&mb).unwrap_or(std::cmp::Ordering::Equal).then(a.key().cmp(&b.key()))
            })
        });
        let Some(d) = best else {
            let resting = book.values().filter(|h| !h.running).count();
            return Err(format!(
                "no free donor left for model {name:?} ({} in the table, {resting} kept for stopped resources until the server restarts)",
                table.len()
            ));
        };
        mine.push(d.key());
        out.push(d);
    }
    Ok(out)
}

#[cfg(test)]
pub(super) fn test_table() -> Vec<Donor> {
    let sha = |c: char| std::iter::repeat_n(c, 64).collect::<String>();
    let donor = |key: &str, high: f32, c: char| Donor {
        key: key.into(),
        parts: vec![
            DonorPart { part: 0, lod: 0, low: [-high, -high, 0.], high: [high, high, 2. * high], points: (2400, sha(c)), triangles: (672, sha(c)) },
            DonorPart { part: 0, lod: 1, low: [-high, -high, 0.], high: [high, high, 2. * high], points: (800, sha(c)), triangles: (96, sha(c)) },
        ],
    };
    vec![donor("0x00000000000000a1", 0.5, 'a'), donor("0x00000000000000b2", 2.0, 'b'), donor("0x00000000000000c3", 8.0, 'c')]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(h: f32) -> ([f32; 3], [f32; 3]) {
        ([-h, -h, 0.], [h, h, 2. * h])
    }

    /// A start of `r` that succeeds: picked, then committed.
    fn start(t: &[Donor], book: &mut Book, r: &str, shapes: &[(String, ([f32; 3], [f32; 3]))]) -> Result<Vec<String>, String> {
        let chosen = assign_from(t, book, r, shapes)?;
        let picks = shapes.iter().zip(&chosen).map(|((n, _), d)| (n.clone(), d.key())).collect();
        commit_into(book, r, &picks);
        Ok(chosen.iter().map(|d| d.key.clone()).collect())
    }

    #[test]
    fn the_nearest_free_box_is_given_and_kept_over_a_restart() {
        let t = test_table();
        let mut book = BTreeMap::new();
        let a = start(&t, &mut book, "r1", &[("bench".into(), bx(1.8)), ("post".into(), bx(0.4))]).unwrap();
        assert_eq!(a, ["0x00000000000000b2", "0x00000000000000a1"]);
        // Another resource gets what is left.
        assert_eq!(start(&t, &mut book, "r2", &[("kiosk".into(), bx(1.9))]).unwrap(), ["0x00000000000000c3"]);
        // A restart of r1 keeps its donors, even listed the other way round.
        let a2 = start(&t, &mut book, "r1", &[("post".into(), bx(0.4)), ("bench".into(), bx(1.8))]).unwrap();
        assert_eq!(a2, ["0x00000000000000a1", "0x00000000000000b2"]);
        // None left: refused, and nothing half handed out.
        assert!(start(&t, &mut book, "r3", &[("x".into(), bx(1.))]).is_err());
        assert_eq!(book.len(), 3);
    }

    #[test]
    fn checks_and_failed_starts_take_no_donor() {
        let t = test_table();
        let book = BTreeMap::new();
        // Any number of loads that never start (a check, a start that fails later): nothing kept.
        for _ in 0..10 {
            assert!(assign_from(&t, &book, "checked", &[("a".into(), bx(1.8)), ("b".into(), bx(0.4)), ("c".into(), bx(8.))]).is_ok());
        }
        assert!(book.is_empty());
    }

    #[test]
    fn a_donor_given_up_goes_to_no_other_resource_until_the_server_restarts() {
        let t = test_table();
        let mut book = BTreeMap::new();
        start(&t, &mut book, "r1", &[("a".into(), bx(1.8)), ("b".into(), bx(0.4))]).unwrap();
        // A restart without "b": its donor is no longer running, but kept for r1.
        start(&t, &mut book, "r1", &[("a".into(), bx(1.8))]).unwrap();
        // Stopped: "a"'s donor is kept too.
        give_up(&mut book, "r1");
        assert!(given_in(&book, "r1").is_empty());
        // Another resource gets neither, even the nearest box: only the one never used.
        assert_eq!(start(&t, &mut book, "r2", &[("z".into(), bx(1.8))]).unwrap(), ["0x00000000000000c3"]);
        let e = start(&t, &mut book, "r3", &[("y".into(), bx(1.8))]).unwrap_err();
        assert!(e.contains("2 kept for stopped resources until the server restarts"), "{e}");
        // r1 comes back: each model gets its own again, by name.
        assert_eq!(start(&t, &mut book, "r1", &[("b".into(), bx(0.4)), ("a".into(), bx(1.8))]).unwrap(),
            ["0x00000000000000a1", "0x00000000000000b2"]);
    }

    #[test]
    fn a_renamed_model_gets_another_donor_not_the_old_names() {
        let t = test_table();
        let mut book = BTreeMap::new();
        assert_eq!(start(&t, &mut book, "r1", &[("bench".into(), bx(1.8))]).unwrap(), ["0x00000000000000b2"]);
        // Renamed in a restart of the same resource: players may still show bench on b2.
        // The next nearest box, never b2.
        assert_eq!(start(&t, &mut book, "r1", &[("seat".into(), bx(1.8))]).unwrap(), ["0x00000000000000a1"]);
        // Two models swapping names in one restart don't swap donors either.
        let mut book = BTreeMap::new();
        start(&t, &mut book, "r1", &[("a".into(), bx(1.8)), ("b".into(), bx(8.))]).unwrap();
        let e = start(&t, &mut book, "r1", &[("b".into(), bx(1.8)), ("a".into(), bx(8.)), ("c".into(), bx(1.))]);
        assert_eq!(e.unwrap(), ["0x00000000000000c3", "0x00000000000000b2", "0x00000000000000a1"],
            "each keeps its donor by name");
        // The old name, back again, gets its donor back.
        let mut book = BTreeMap::new();
        start(&t, &mut book, "r1", &[("bench".into(), bx(1.8))]).unwrap();
        start(&t, &mut book, "r1", &[("seat".into(), bx(1.8))]).unwrap();
        assert_eq!(start(&t, &mut book, "r1", &[("bench".into(), bx(1.8))]).unwrap(), ["0x00000000000000b2"]);
    }

    fn given_in(book: &Book, r: &str) -> Vec<u64> {
        book.iter().filter(|(_, h)| h.running && h.resource == r).map(|(k, _)| *k).collect()
    }

    #[test]
    fn names_are_plain() {
        assert!(valid("my_bench_2"));
        for bad in ["", "0x29d36e3922988b3d", "Bench", "a-b", "a b", &"x".repeat(49)] {
            assert!(!valid(bad), "{bad}");
        }
    }

    #[test]
    fn the_built_in_table_reads() {
        assert!(table().len() >= 32, "a donor table of {}", table().len());
        assert!(table().iter().all(Donor::one_part), "only donors of one part at their finest detail");
        assert!(table().iter().all(|d| d.key() != 0x917f_06f7_a1a4_0d45), "the four-part donor that never grew");
        assert!(table().iter().all(|d| !left_out(d.key())), "no donor the game never offered");
        assert_eq!(LEFT_OUT.lines().filter(|l| l.starts_with("0x")).count(), 23);
        assert!(left_out(0x98af_6f1f_b7f1_69df), "the one-part donor a TIE fighter never grew on");
        assert!(table().len() >= 39, "the donors that grew in the live pass: {}", table().len());
        assert!(table().iter().all(|d| d.key() != 0 && d.main_box().is_some()));
        let mut keys: Vec<u64> = table().iter().map(Donor::key).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), table().len(), "no donor twice");
        // A prop-sized shape (the docs' knot) gets a donor near its size.
        let knot = ([-1.04, -1.21, 0.83], [1.27, 1.21, 1.77]);
        let given = assign_from(table(), &Book::new(), "built-in-table-test", &[("knot".into(), knot)]).unwrap();
        let (lo, hi) = given[0].main_box().unwrap();
        let side = (0..3).map(|i| hi[i] - lo[i]).fold(0f32, f32::max);
        assert!((1.0..6.0).contains(&side), "the knot's donor has a largest side of {side}");
    }
}
