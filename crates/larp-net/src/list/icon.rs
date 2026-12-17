//! A server's icon on the list: a small square PNG its owner chose, shown
//! in the server browser instead of the initials tile.
//!
//! The signed heartbeat carries only the icon's SHA-256 ([`Listing::icon`]).
//! When the list doesn't have those bytes yet it answers `"icon": "send"`
//! ([`asked`]), and the server posts the PNG ([`send`]). The list takes
//! only bytes whose hash a listed server named, so nobody can store other
//! pictures there. Games read it by its hash ([`url`], [`fetch`]), at most
//! once each ([`Icons`]).
//!
//! [`Listing::icon`]: super::Listing::icon

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::Error;

/// The most an icon may be, in bytes. A game hands an icon to the F8 page
/// in a message of its own, and those are at most 32 KiB, base64 included.
pub const MOST: usize = 16 * 1024;
/// The widest (and tallest) an icon may be, in pixels. 64-128 is plenty.
pub const SIDE_MOST: u32 = 256;

const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

/// Checks that `png` is an icon the list takes: a still PNG, whole, square,
/// at most [`SIDE_MOST`] a side and [`MOST`] bytes. Gives its side, or why
/// not, in words a host can act on.
pub fn check(png: &[u8]) -> Result<u32, String> {
    if png.len() > MOST {
        return Err(format!(
            "{} bytes, and an icon is at most {MOST} (16 KiB)",
            png.len()
        ));
    }
    if !png.starts_with(&SIGNATURE) {
        return Err("not a PNG".into());
    }
    let broken = || "a broken PNG (its parts don't add up)".to_owned();
    let mut at = SIGNATURE.len();
    let mut side = None;
    let mut pictures = 0;
    loop {
        // Checked sums: a length near u32::MAX must not wrap on 32-bit.
        let body = at.checked_add(8).ok_or_else(broken)?;
        let head = png.get(at..body).ok_or_else(broken)?;
        let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let kind = &head[4..8];
        let data_end = body.checked_add(len).ok_or_else(broken)?;
        let data = png.get(body..data_end).ok_or_else(broken)?;
        let end = data_end.checked_add(4).ok_or_else(broken)?;
        if end > png.len() {
            return Err(broken());
        }
        if side.is_none() {
            // The header comes first and says the size.
            if kind != b"IHDR" || len != 13 {
                return Err(broken());
            }
            let w = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
            let h = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
            if w == 0 || h == 0 {
                return Err(broken());
            }
            if w != h {
                return Err(format!("{w}×{h}, and an icon is square"));
            }
            if w > SIDE_MOST {
                return Err(format!(
                    "{w}×{h}, and an icon is at most {SIDE_MOST}×{SIDE_MOST}"
                ));
            }
            side = Some(w);
        }
        match kind {
            b"acTL" => return Err("an animated PNG; use a still one".into()),
            b"IDAT" => pictures += 1,
            // Nothing may follow the end: no file hidden behind the picture.
            b"IEND" if len == 0 && end == png.len() && pictures > 0 => {
                return side.ok_or_else(broken);
            }
            b"IEND" => return Err(broken()),
            _ => {}
        }
        at = end;
    }
}

/// The icon's SHA-256, in lower-case hex: what a listing names it by.
pub fn hash(png: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, png)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Whether `h` can be an icon's hash (64 lower-case hex digits).
pub fn valid_hash(h: &str) -> bool {
    h.len() == 64
        && h.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Where the list at `list` serves the icon `hash`:
/// `<list>/api/icon?h=<hash>`. None for anything that isn't a hash.
pub fn url(list: &str, hash: &str) -> Option<String> {
    valid_hash(hash).then(|| format!("{}?h={hash}", super::api(list, "icon")))
}

/// Whether the list's answer to a heartbeat asks for the icon's bytes.
pub fn asked(reply: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(reply).is_ok_and(|v| v["icon"] == "send")
}

/// Gives the list at `list` this server's icon, after it asked
/// ([`asked`]). Blocks for the request (at most 10 s).
pub fn send(list: &str, png: &[u8]) -> Result<(), Error> {
    let mut r = super::agent()
        .post(&super::api(list, "icon"))
        .header("Content-Type", "image/png")
        .send(png)
        .map_err(|e| Error::Io(format!("the list: {e}")))?;
    let status = r.status();
    if !status.is_success() {
        let text = r.body_mut().read_to_string().unwrap_or_default();
        return Err(Error::Refused(format!(
            "the list said {status}: {}",
            text.trim()
        )));
    }
    Ok(())
}

/// Downloads the icon `hash` from the list at `list`: a PNG that passes
/// [`check`] and has that hash. No redirects, at most [`MOST`] bytes, 8 s.
/// Blocks for the request; [`Icons`] keeps what it got.
pub fn fetch(list: &str, hash: &str) -> Result<Vec<u8>, String> {
    let url = url(list, hash).ok_or("not an icon's hash")?;
    // One agent for every icon: F8 asks for a page of them at once, and the
    // agent keeps the connection (and its TLS) between them.
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    let agent = AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(8)))
            .http_status_as_error(false)
            .max_redirects(0)
            .build()
            .into()
    });
    let mut r = agent.get(&url).call().map_err(|e| e.to_string())?;
    if r.status() != 200 {
        return Err(format!("status {}", r.status()));
    }
    let bytes = r
        .body_mut()
        .with_config()
        .limit(MOST as u64)
        .read_to_vec()
        .map_err(|e| e.to_string())?;
    check(&bytes)?;
    // Named by its hash: anything else is not this icon.
    if self::hash(&bytes) != hash {
        return Err("not the icon asked for".into());
    }
    Ok(bytes)
}

/// How long an icon that couldn't be had is left before it is asked for
/// again (the list may not have it yet, a few seconds after a server starts).
pub const RETRY_AFTER: Duration = Duration::from_secs(120);
/// How many icons are kept, at most [`MOST`] bytes each.
const KEPT: usize = 256;

enum Slot {
    Got(Arc<[u8]>),
    Fetching,
    Failed(Instant),
}

/// Takes away a slot still `Fetching` when dropped: after the fetch it has
/// its answer, so this does something only when the fetch panicked.
struct Unstick<'a>(&'a Mutex<HashMap<String, Slot>>, &'a str);

impl Drop for Unstick<'_> {
    fn drop(&mut self) {
        let mut slots = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(slots.get(self.1), Some(Slot::Fetching)) {
            slots.remove(self.1);
        }
    }
}

/// Icons already fetched, by hash, so each is downloaded once. Clones of
/// the bytes are cheap ([`Arc`]).
#[derive(Default)]
pub struct Icons {
    slots: Mutex<HashMap<String, Slot>>,
}

impl Icons {
    /// The icon `hash` if it was fetched already, without asking for it.
    pub fn cached(&self, hash: &str) -> Option<Arc<[u8]>> {
        match self.slots.lock().ok()?.get(hash) {
            Some(Slot::Got(png)) => Some(png.clone()),
            _ => None,
        }
    }

    /// The icon `hash` from the list at `list`, fetched now unless it was
    /// fetched before (or failed less than [`RETRY_AFTER`] ago, or another
    /// thread is fetching it). Blocks while it fetches: call it off the
    /// game's threads.
    pub fn get(&self, list: &str, hash: &str) -> Option<Arc<[u8]>> {
        self.get_with(hash, || fetch(list, hash))
    }

    fn get_with(
        &self,
        hash: &str,
        fetch: impl FnOnce() -> Result<Vec<u8>, String>,
    ) -> Option<Arc<[u8]>> {
        if !valid_hash(hash) {
            return None;
        }
        {
            let mut slots = self.slots.lock().ok()?;
            match slots.get(hash) {
                Some(Slot::Got(png)) => return Some(png.clone()),
                Some(Slot::Fetching) => return None,
                Some(Slot::Failed(when)) if when.elapsed() < RETRY_AFTER => return None,
                _ => {}
            }
            slots.insert(hash.to_owned(), Slot::Fetching);
        }
        // Should `fetch` panic, the slot isn't left Fetching for good (that
        // icon would never be asked for again): asked again next time.
        let _unstick = Unstick(&self.slots, hash);
        let got = fetch().ok().map(Arc::<[u8]>::from);
        let mut slots = self.slots.lock().ok()?;
        if slots.len() > KEPT {
            // Room first from what failed, then from anything not under way.
            slots.retain(|_, s| !matches!(s, Slot::Failed(_)));
            let extra = slots.len().saturating_sub(KEPT);
            let drop: Vec<String> = slots
                .iter()
                .filter(|(k, s)| !matches!(s, Slot::Fetching) && *k != hash)
                .map(|(k, _)| k.clone())
                .take(extra)
                .collect();
            for k in drop {
                slots.remove(&k);
            }
        }
        slots.insert(
            hash.to_owned(),
            got.clone()
                .map_or_else(|| Slot::Failed(Instant::now()), Slot::Got),
        );
        got
    }
}

/// The game's icons: [`Icons::get`] on one shared cache.
pub fn icon(list: &str, hash: &str) -> Option<Arc<[u8]>> {
    static ICONS: OnceLock<Icons> = OnceLock::new();
    ICONS.get_or_init(Icons::default).get(list, hash)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn crc(kind: &[u8], data: &[u8]) -> u32 {
        let mut c = !0u32;
        for &b in kind.iter().chain(data) {
            c ^= u32::from(b);
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xedb8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
        }
        !c
    }

    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&crc(kind, data).to_be_bytes());
    }

    /// A real (grey, 8-bit) PNG of `w`×`h`, its pixels in stored zlib
    /// blocks, with `extra` chunks before the picture.
    pub(crate) fn png(w: u32, h: u32, extra: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut out = SIGNATURE.to_vec();
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&w.to_be_bytes());
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[8, 0, 0, 0, 0]);
        chunk(&mut out, b"IHDR", &ihdr);
        for (kind, data) in extra {
            chunk(&mut out, kind, data);
        }
        // Each row: filter 0, then its pixels.
        let raw: Vec<u8> = (0..h)
            .flat_map(|y| std::iter::once(0).chain((0..w).map(move |x| (x ^ y) as u8)))
            .collect();
        let mut z = vec![0x78, 0x01];
        let blocks: Vec<&[u8]> = raw.chunks(65535).collect();
        for (i, b) in blocks.iter().enumerate() {
            z.push(u8::from(i + 1 == blocks.len()));
            z.extend_from_slice(&(b.len() as u16).to_le_bytes());
            z.extend_from_slice(&(!(b.len() as u16)).to_le_bytes());
            z.extend_from_slice(b);
        }
        let (mut a, mut b) = (1u32, 0u32);
        for &x in &raw {
            a = (a + u32::from(x)) % 65521;
            b = (b + a) % 65521;
        }
        z.extend_from_slice(&((b << 16) | a).to_be_bytes());
        chunk(&mut out, b"IDAT", &z);
        chunk(&mut out, b"IEND", &[]);
        out
    }

    #[test]
    fn a_small_square_png_is_an_icon() {
        for side in [1, 64, 96] {
            assert_eq!(check(&png(side, side, &[])), Ok(side));
        }
        // The size is the header's: 256 a side passes (here with a text chunk).
        let mut big = png(16, 16, &[(b"tEXt", b"Comment\0hi")]);
        big[16..24].copy_from_slice(&[0, 0, 1, 0, 0, 0, 1, 0]);
        assert_eq!(check(&big), Ok(256));
    }

    #[test]
    fn too_big_is_refused() {
        // 128×128 in stored blocks is about 16.5 KB: over the cap.
        let fat = png(128, 128, &[]);
        assert!(fat.len() > MOST);
        assert!(check(&fat).unwrap_err().contains("at most 16384"));
        let mut wide = png(8, 8, &[]);
        wide[16..24].copy_from_slice(&[0, 0, 1, 1, 0, 0, 1, 1]);
        assert!(check(&wide).unwrap_err().contains("at most 256×256"));
    }

    #[test]
    fn not_a_png_is_refused() {
        assert_eq!(check(b"GIF89a....").unwrap_err(), "not a PNG");
        assert_eq!(check(b"").unwrap_err(), "not a PNG");
        let good = png(8, 8, &[]);
        // Cut short, something after the end, no picture, header not first.
        assert!(
            check(&good[..good.len() - 3])
                .unwrap_err()
                .contains("broken")
        );
        let mut tail = good.clone();
        tail.extend_from_slice(b"<script>");
        assert!(check(&tail).unwrap_err().contains("broken"));
        let mut empty = SIGNATURE.to_vec();
        empty.extend_from_slice(&good[8..33]);
        chunk(&mut empty, b"IEND", &[]);
        assert!(check(&empty).unwrap_err().contains("broken"));
        let mut swapped = SIGNATURE.to_vec();
        chunk(&mut swapped, b"tEXt", b"a\0b");
        swapped.extend_from_slice(&good[8..]);
        assert!(check(&swapped).unwrap_err().contains("broken"));
        // A length that runs past the end.
        let mut long = good.clone();
        long[33..37].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(check(&long).unwrap_err().contains("broken"));
        assert!(
            check(&png(8, 8, &[(b"acTL", &[0; 8])]))
                .unwrap_err()
                .contains("animated")
        );
    }

    #[test]
    fn a_wrong_shape_is_refused() {
        assert!(
            check(&png(64, 32, &[]))
                .unwrap_err()
                .contains("64×32, and an icon is square")
        );
        assert!(check(&png(1, 2, &[])).unwrap_err().contains("square"));
        let mut zero = png(8, 8, &[]);
        zero[16..24].copy_from_slice(&[0; 8]);
        assert!(check(&zero).unwrap_err().contains("broken"));
    }

    #[test]
    fn hashes_and_urls() {
        let h = hash(b"abc");
        assert_eq!(
            h,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(valid_hash(&h));
        assert!(!valid_hash(&h.to_uppercase()) && !valid_hash(&h[1..]) && !valid_hash("x/../y"));
        assert_eq!(
            url("https://list.test/", &h).unwrap(),
            format!("https://list.test/api/icon?h={h}")
        );
        assert_eq!(url("https://list.test", "../servers"), None);
        assert!(asked(r#"{"ok":true,"icon":"send"}"#));
        assert!(!asked(r#"{"ok":true}"#) && !asked("not json") && !asked(r#"{"icon":"ok"}"#));
    }

    #[test]
    fn a_fetch_that_panics_is_asked_again() {
        let icons = Icons::default();
        let good = png(8, 8, &[]);
        let h = hash(&good);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            icons.get_with(&h, || panic!("a fetch that panics"))
        }));
        assert!(panicked.is_err());
        assert_eq!(
            icons.get_with(&h, || Ok(good.clone())).as_deref(),
            Some(&good[..]),
            "not stuck as fetching"
        );
    }

    #[test]
    fn a_huge_chunk_length_is_broken_not_a_panic() {
        let mut bad = png(8, 8, &[]);
        // The IHDR's length, then a chunk claiming u32::MAX bytes after it.
        let ihdr_end = 8 + 8 + 13 + 4;
        bad.splice(
            ihdr_end..ihdr_end,
            [0xff, 0xff, 0xff, 0xff, b't', b'E', b'X', b't'],
        );
        assert_eq!(
            check(&bad),
            Err("a broken PNG (its parts don't add up)".into())
        );
    }

    #[test]
    fn each_icon_is_fetched_once() {
        let icons = Icons::default();
        let good = png(8, 8, &[]);
        let h = hash(&good);
        let mut calls = 0;
        for _ in 0..3 {
            let got = icons.get_with(&h, || {
                calls += 1;
                Ok(good.clone())
            });
            assert_eq!(got.as_deref(), Some(&good[..]));
        }
        assert_eq!(calls, 1);
        assert_eq!(icons.cached(&h).as_deref(), Some(&good[..]));
        // A failure is not asked again straight away.
        let other = hash(b"other");
        let mut tries = 0;
        for _ in 0..3 {
            assert!(
                icons
                    .get_with(&other, || {
                        tries += 1;
                        Err("status 404".into())
                    })
                    .is_none()
            );
        }
        assert_eq!(tries, 1);
        assert!(icons.get_with("not a hash", || unreachable!()).is_none());
    }

    #[test]
    fn the_cache_stays_small() {
        let icons = Icons::default();
        for i in 0..KEPT + 40 {
            let h = hash(&i.to_le_bytes());
            icons.get_with(&h, || Ok(vec![i as u8]));
        }
        assert!(icons.slots.lock().unwrap().len() <= KEPT + 1);
    }

    /// One HTTP answer per connection, from a thread: the bytes to send.
    fn serve(answers: Vec<Vec<u8>>) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for answer in answers {
                let Ok((mut s, _)) = listener.accept() else {
                    return;
                };
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let _ = s.write_all(&answer);
            }
        });
        at
    }

    fn ok(body: &[u8]) -> Vec<u8> {
        let mut a = format!("HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).into_bytes();
        a.extend_from_slice(body);
        a
    }

    #[test]
    fn fetch_takes_only_the_icon_asked_for() {
        let good = png(16, 16, &[]);
        let h = hash(&good);
        let fat = png(128, 128, &[]);
        let redirect = format!("HTTP/1.1 302 Found\r\nLocation: /api/icon?h={h}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes();
        let list = serve(vec![
            ok(&good),
            redirect,
            ok(&png(8, 8, &[])),
            ok(b"<html>nope</html>"),
            ok(&fat),
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        ]);
        assert_eq!(fetch(&list, &h).unwrap(), good);
        // Not followed: a redirect is not the icon.
        assert!(fetch(&list, &h).unwrap_err().starts_with("status 302"));
        assert_eq!(fetch(&list, &h).unwrap_err(), "not the icon asked for");
        assert_eq!(fetch(&list, &h).unwrap_err(), "not a PNG");
        assert!(fetch(&list, &hash(&fat)).is_err());
        assert!(fetch(&list, &h).unwrap_err().starts_with("status 404"));
        assert_eq!(fetch(&list, "nope").unwrap_err(), "not an icon's hash");
    }

    #[test]
    fn no_png_on_the_list_means_the_initials() {
        // The listing names an icon the list hasn't got (not given yet,
        // refused, expired) or serves something else: no picture, so the
        // browser draws the initials, and nothing is kept to show later.
        let good = png(8, 8, &[]);
        let h = hash(&good);
        let missing = b"HTTP/1.1 404 Not Found\r\nContent-Length: 12\r\nConnection: close\r\n\r\nno such icon".to_vec();
        let list = serve(vec![missing, ok(b"<html>a login page</html>")]);
        let icons = Icons::default();
        assert!(icons.get(&list, &h).is_none());
        assert!(icons.cached(&h).is_none());
        let other = hash(b"other");
        assert!(icons.get(&list, &other).is_none());
        assert!(icons.cached(&other).is_none());
        // No icon at all: nothing is asked for.
        assert!(icons.get(&list, "").is_none());
    }

    #[test]
    fn send_posts_the_png() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let list = format!("http://{}", listener.local_addr().unwrap());
        let got = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for answer in [
                "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
                "HTTP/1.1 409 Conflict\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"e\":\"no\"} ",
            ] {
                let (mut s, _) = listener.accept().unwrap();
                let mut req = Vec::new();
                let mut buf = [0u8; 8192];
                // Read the head and the body (Content-Length long).
                loop {
                    let n = s.read(&mut buf).unwrap();
                    req.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&req);
                    if let Some(end) = text.find("\r\n\r\n") {
                        let len = text
                            .lines()
                            .find_map(|l| {
                                let l = l.to_ascii_lowercase();
                                l.strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if req.len() >= end + 4 + len {
                            break;
                        }
                    }
                    if n == 0 {
                        break;
                    }
                }
                s.write_all(answer.as_bytes()).unwrap();
                seen.push(req);
            }
            seen
        });
        let good = png(8, 8, &[]);
        send(&list, &good).unwrap();
        assert!(send(&list, &good).unwrap_err().to_string().contains("409"));
        let seen = got.join().unwrap();
        let head = String::from_utf8_lossy(&seen[0]).to_ascii_lowercase();
        assert!(head.starts_with("post /api/icon ") && head.contains("content-type: image/png"));
        assert!(seen[0].ends_with(&good));
    }
}
