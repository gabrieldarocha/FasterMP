//! The server list in the game: `site [url]` sets which list (the website,
//! `apps/sixm-list`; kept in the mod's data folder), `servers` reads it, and
//! `join <n>` joins the nth server shown, or `join <host:port> <fingerprint>`
//! one given (what the website's Join links and Copy button send). A join
//! from the list checks the server's certificate against the listed
//! fingerprint, on every connection to it.
//!
//! The list is read on a thread of its own (a request can take seconds);
//! what it found is shown and logged at the next tick. For the F8 browser the
//! same thread then measures each server's round trip ([`larp_net::ping`]),
//! when the player turned that on, and reads the list's news: they arrive
//! after the list, which never waits on them, and a new read of the list can
//! start while they are still coming.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use larp_mod_api::Mod;
use larp_net::list::{self, Listed};

use crate::net;

struct Browse {
    /// The last list read, and when.
    servers: Vec<Listed>,
    at: Option<Instant>,
    /// Why the last read failed.
    error: Option<String>,
    /// The read in flight was asked for by the browser: no notice.
    quiet: bool,
    /// The list is still to come from a read in flight.
    reading: bool,
    /// Reads in flight: what each finds arrives on its channel, the list first.
    answers: Vec<Read>,
    /// Round trips in ms by server key (None: no answer), and when measured.
    pings: Option<HashMap<String, (Instant, Option<u32>)>>,
    /// The list's news, and when it is next due (None: now).
    news: Vec<list::News>,
    news_due: Option<Instant>,
}

struct Read {
    rx: Receiver<Got>,
    /// Its list is still to come.
    list: bool,
    /// It measures round trips or reads news after the list.
    extras: bool,
}

/// What a read sends back, in this order.
enum Got {
    List(Result<Vec<Listed>, String>),
    Pings(Vec<(String, Option<u32>)>),
    /// None: the news could not be read; the last kept is shown on.
    News(Option<Vec<list::News>>),
}

static BROWSE: Mutex<Browse> = Mutex::new(Browse { servers: Vec::new(), at: None, error: None, quiet: false, reading: false, answers: Vec::new(), pings: None, news: Vec::new(), news_due: None });

/// A server's round trip is measured again after this long.
const PING_AGAIN: Duration = Duration::from_secs(60);
/// How long a server has to answer a ping.
const PING_WAIT: Duration = Duration::from_millis(1500);
/// Servers measured in one read, at most.
const PING_MOST: usize = 32;
/// The news is read again after this long.
const NEWS_AGAIN: Duration = Duration::from_secs(600);
/// News that could not be read is asked for again after this long.
const NEWS_RETRY: Duration = Duration::from_secs(60);

/// Whether the player turned on round trips (Settings › General): asking a
/// server shows it this player's internet address, so it is their choice.
/// 0: not read yet, 1: off, 2: on.
static PINGS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
const PINGS_FILE: &str = "server-pings.txt";

pub fn pings_on(m: &Mod) -> bool {
    use std::sync::atomic::Ordering;
    match PINGS.load(Ordering::Relaxed) {
        0 => {
            let on = std::fs::read_to_string(m.data_dir().join(PINGS_FILE)).is_ok_and(|s| s.trim() == "on");
            PINGS.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
        v => v == 2,
    }
}

/// Whether a ping may go out now: the player has it on and the browser is
/// open. Asked by the reading thread right before it pings, since the player
/// can turn it off or close the browser while the list is still on its way.
fn may_ping() -> bool {
    PINGS.load(std::sync::atomic::Ordering::Relaxed) == 2 && crate::menu::browser_open()
}

/// Measures `due` if `allowed` still says so when it is time to: `None` when
/// it doesn't, and nothing is sent.
fn measure(due: &[(String, larp_net::ping::Target)], allowed: impl Fn() -> bool) -> Option<Vec<(String, Option<u32>)>> {
    if due.is_empty() || !allowed() {
        return None;
    }
    let found = larp_net::ping::round_trips(&due.iter().map(|(_, t)| t.clone()).collect::<Vec<_>>(), PING_WAIT);
    let ms = |d: Duration| u32::try_from(d.as_millis()).unwrap_or(u32::MAX).max(1);
    Some(due.iter().map(|(key, _)| key.clone()).zip(found).map(|(key, rtt)| (key, rtt.map(ms))).collect())
}

pub fn set_pings(m: &Mod, on: bool) -> Result<String, String> {
    std::fs::create_dir_all(m.data_dir()).map_err(|e| e.to_string())?;
    std::fs::write(m.data_dir().join(PINGS_FILE), if on { "on" } else { "off" }).map_err(|e| e.to_string())?;
    PINGS.store(if on { 2 } else { 1 }, std::sync::atomic::Ordering::Relaxed);
    if on {
        Ok("Ping is measured to listed servers while the browser is open.".into())
    } else {
        browse().pings = None;
        Ok("No server is asked until you join it.".into())
    }
}

fn browse() -> std::sync::MutexGuard<'static, Browse> {
    BROWSE.lock().unwrap_or_else(|e| e.into_inner())
}

/// A list read this recently is shown as it is (and read again).
const FRESH: Duration = Duration::from_secs(20);

/// Whether a kept list that is no longer read was already said so: said once.
static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn site(m: &Mod) -> String {
    let Some(kept) = std::fs::read_to_string(m.data_dir().join("site.txt")).ok().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()) else {
        return list::DEFAULT_LIST.to_owned();
    };
    if site_allowed(&kept) {
        return kept;
    }
    // Said once, so that it can be found: the list was over http:// from somewhere else.
    if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
        m.log(&format!("list: not read from {kept}: over http:// a list is read from this machine or its own network only; the usual list is read instead (`site <https://...>` sets another)"));
    }
    list::DEFAULT_LIST.to_owned()
}

/// Whether the list may be read from `url`: over `https://` from anywhere; over `http://`, only from this
/// machine or from a private address on its own network (a list of one's own, for tests and for a LAN).
/// From anywhere else it passes in the clear, and can be taken away or cut off on the way.
fn site_allowed(url: &str) -> bool {
    match url.split_once("://") {
        Some(("https", _)) => true,
        Some(("http", rest)) => {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            // What stands before an `@` is a user name, and the host is what comes after it: a list
            // is not asked for one, so such an address is not taken.
            if authority.contains('@') {
                return false;
            }
            // An IPv6 address stands in brackets, a port after them.
            let host = match authority.rsplit_once(']') {
                Some((address, _)) => address.trim_start_matches('['),
                None => authority.split(':').next().unwrap_or(""),
            };
            host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(larp_net::nearby::is_private)
        }
        _ => false,
    }
}

pub fn set_site(m: &Mod, url: &str) -> Result<String, String> {
    let url = url.trim().trim_end_matches('/');
    if !url.contains("://") {
        return Err("site <https://...>".into());
    }
    if !site_allowed(url) {
        return Err("a list is read over http:// from this machine or its own network only; give an https:// address".into());
    }
    std::fs::create_dir_all(m.data_dir()).map_err(|e| e.to_string())?;
    std::fs::write(m.data_dir().join("site.txt"), url).map_err(|e| e.to_string())?;
    // Nothing of the last list carries over: what is still coming from it is dropped.
    let mut b = browse();
    b.at = None;
    b.answers.clear();
    b.reading = false;
    b.pings = None;
    b.news.clear();
    b.news_due = None;
    Ok(format!("server list: {url}"))
}

/// Starts a read of `site`, unless its list is still to come from one in
/// flight; for the browser (`more`), with the news and, when `pings`, the
/// round trips that are due, unless an earlier read is still at those.
fn read(b: &mut Browse, site: &str, more: bool, pings: bool) {
    if b.answers.iter().any(|r| r.list) {
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let from = site.to_owned();
    let busy = b.answers.iter().any(|r| r.extras);
    let pings = more && pings && !busy;
    let measured: Vec<String> = b.pings.iter().flatten().filter(|(_, (at, _))| at.elapsed() < PING_AGAIN).map(|(key, _)| key.clone()).collect();
    let news = more && !busy && b.news_due.is_none_or(|at| Instant::now() >= at);
    // A list read from this machine or its own network (only those go over http://) may name servers there.
    let local_list = from.starts_with("http://");
    std::thread::spawn(move || {
        let near = std::thread::spawn(|| larp_net::nearby::ask("*"));
        let near = near.join().unwrap_or_default();
        let found: Near = near.iter().map(|n| (n.key.clone(), n.join.clone())).collect();
        let listed = with_near(list::fetch(&from).map_err(|e| e.to_string()), near);
        let due = if pings { due_pings(listed.as_deref().unwrap_or_default(), &measured, local_list, &found) } else { Vec::new() };
        if tx.send(Got::List(listed)).is_err() {
            return;
        }
        if let Some(found) = measure(&due, may_ping) {
            let _ = tx.send(Got::Pings(found));
        }
        if news {
            let _ = tx.send(Got::News(list::news(&from).ok()));
        }
    });
    b.reading = true;
    b.answers.push(Read { rx, list: true, extras: pings || news });
}

/// The servers to measure: those of this protocol, with a certificate to
/// check, not measured lately. A server may be at a private address only
/// when the list is read from this network, or this PC found it there at that
/// address: what a public list says (its key, its tags) is not taken for it.
fn due_pings(servers: &[Listed], measured: &[String], local_list: bool, near: &Near) -> Vec<(String, larp_net::ping::Target)> {
    servers
        .iter()
        .filter(|s| s.listing.version == larp_net::proto::VERSION && s.listing.fingerprint.len() == 64 && !measured.contains(&s.key))
        .take(PING_MOST)
        .map(|s| {
            let target = larp_net::ping::Target {
                address: s.join.clone(),
                fingerprint: s.listing.fingerprint.clone(),
                private_ok: local_list || near.get(&s.key).is_some_and(|at| *at == s.join),
            };
            (s.key.clone(), target)
        })
        .collect()
}

/// The round trips measured, in ms, by server key.
pub fn pings() -> HashMap<String, u32> {
    browse().pings.iter().flatten().filter_map(|(key, (_, ms))| Some((key.clone(), (*ms)?))).collect()
}

/// The list's news as last read.
pub fn news() -> Vec<list::News> {
    browse().news.clone()
}

/// The tag of a server in this home (shown on its card).
pub const NEAR_TAG: &str = "your network";

/// Where each server this PC found on its network is, by key.
type Near = HashMap<String, String>;

/// The list, with the servers on this PC and in this home: those not on the
/// list are added, joined where they are. With one of those found, a list that
/// could not be read is no error.
fn with_near(listed: Result<Vec<Listed>, String>, near: Vec<Listed>) -> Result<Vec<Listed>, String> {
    let mut all = match listed {
        Err(e) if near.is_empty() => return Err(e),
        listed => listed.unwrap_or_default(),
    };
    // Only this PC finds out that a server is in this home: a list can't say so.
    for s in &mut all {
        s.listing.tags.retain(|t| !t.trim().eq_ignore_ascii_case(NEAR_TAG));
    }
    for mut n in near {
        match all.iter_mut().find(|s| s.key == n.key) {
            Some(s) => s.listing.tags.insert(0, NEAR_TAG.into()),
            None => {
                n.listing.tags.insert(0, NEAR_TAG.into());
                all.push(n);
            }
        }
    }
    Ok(all)
}

/// For the browser: reads the list again, quietly.
pub fn refresh(m: &Mod) {
    let site = site(m);
    // Only for the browser on screen: the launcher reads the list before it opens.
    let pings = pings_on(m) && crate::menu::browser_open();
    let mut b = browse();
    if !b.answers.iter().any(|r| r.list) {
        b.quiet = true;
        read(&mut b, &site, true, pings);
    }
}

/// The list as last read, whether a read is under way, and why the last
/// one failed.
pub fn now() -> (Vec<Listed>, bool, Option<String>) {
    let b = browse();
    (b.servers.clone(), b.reading, b.error.clone())
}

/// `servers`: the list as last read if that was recent, and a new read.
pub fn servers(m: &Mod) -> String {
    let site = site(m);
    let mut b = browse();
    b.quiet = false;
    read(&mut b, &site, false, false);
    match b.at {
        Some(at) if at.elapsed() < FRESH => format!("{}\n(reading {site} again)", show(&b.servers)),
        _ => format!("reading the server list at {site}..."),
    }
}

fn show(servers: &[Listed]) -> String {
    if servers.is_empty() {
        return "no servers are listed".into();
    }
    let mut lines = vec![format!("{} servers (join <n>):", servers.len())];
    for (i, s) in servers.iter().enumerate() {
        let l = &s.listing;
        let tags = if l.tags.is_empty() { String::new() } else { format!(" [{}]", l.tags.join(", ")) };
        let old = if l.version == larp_net::proto::VERSION { "" } else { " (another protocol)" };
        lines.push(format!("{}. {} - {}/{}{tags}{old}", i + 1, l.name, l.occupancy(), l.max_players));
    }
    lines.join("\n")
}

/// Every tick: a list read that came back is shown, and the round trips and
/// news after it are kept.
pub fn tick(m: &Mod) {
    loop {
        let got = {
            let mut b = browse();
            let mut found = None;
            let mut i = 0;
            while i < b.answers.len() {
                match b.answers[i].rx.try_recv() {
                    Ok(got) => {
                        if matches!(got, Got::List(_)) {
                            b.answers[i].list = false;
                        }
                        found = Some(got);
                        break;
                    }
                    Err(TryRecvError::Empty) => i += 1,
                    Err(TryRecvError::Disconnected) => {
                        let gone = b.answers.remove(i);
                        if gone.list {
                            found = Some(Got::List(Err("the read stopped".into())));
                            break;
                        }
                    }
                }
            }
            let Some(got) = found else { return };
            got
        };
        match got {
            Got::List(listed) => {
                {
                    let mut b = browse();
                    b.reading = b.answers.iter().any(|r| r.list);
                }
                listed_back(m, listed);
            }
            // Round trips still on their way when ping was turned off are dropped.
            Got::Pings(_) if !pings_on(m) => {}
            Got::Pings(found) => {
                let now = Instant::now();
                let mut b = browse();
                let pings = b.pings.get_or_insert_with(HashMap::new);
                pings.retain(|_, (at, _)| at.elapsed() < PING_AGAIN * 10);
                for (key, ms) in found {
                    pings.insert(key, (now, ms));
                }
            }
            Got::News(news) => {
                let mut b = browse();
                let ok = news.is_some();
                if let Some(news) = news {
                    b.news = news;
                }
                b.news_due = Some(Instant::now() + if ok { NEWS_AGAIN } else { NEWS_RETRY });
            }
        }
    }
}

fn listed_back(m: &Mod, got: Result<Vec<Listed>, String>) {
    let quiet = std::mem::take(&mut browse().quiet);
    match got {
        Ok(servers) if quiet => {
            let mut b = browse();
            b.servers = servers;
            b.error = None;
            b.at = Some(Instant::now());
        }
        Ok(servers) => {
            let text = show(&servers);
            for line in text.lines() {
                m.log(&format!("list: {line}"));
            }
            crate::ui::notify(&m, &format!("sixm: {}", text.lines().take(6).collect::<Vec<_>>().join("\n")), 8000);
            let mut b = browse();
            b.servers = servers;
            b.error = None;
            b.at = Some(Instant::now());
        }
        Err(e) => {
            m.log(&format!("list: not read: {e}"));
            browse().error = Some(e.clone());
            if !quiet {
                crate::ui::notify(&m, &format!("sixm: the server list: {e}"), 5000);
            }
        }
    }
}

/// `join <n>` or `join <host:port> <fingerprint>`.
pub fn join(m: &Mod, args: &[&str]) -> Result<String, String> {
    match args {
        [n] if n.parse::<usize>().is_ok() => {
            let i = n.parse::<usize>().unwrap_or(0);
            let s = {
                let b = browse();
                b.servers.get(i.wrapping_sub(1)).cloned().ok_or_else(|| format!("no server {n} (`servers` lists them)"))?
            };
            if s.listing.version != larp_net::proto::VERSION {
                return Err(format!("{} speaks protocol {}, this game {}", s.listing.name, s.listing.version, larp_net::proto::VERSION));
            }
            if let Some(prompt) = crate::menu::join_from_console(m, &s) {
                return Ok(prompt);
            }
            let said = net::connect_pinned(m, &s.join, Some(&s.listing.fingerprint))?;
            Ok(format!("joining {}: {said}", s.listing.name))
        }
        [addr, fp] => {
            let fp = fp.to_ascii_lowercase();
            if fp.len() != 64 || !fp.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err("the fingerprint is 64 hex digits".into());
            }
            net::connect_pinned(m, addr, Some(&fp))
        }
        _ => Err("join <n> | join <host:port> <fingerprint>".into()),
    }
}

/// The name the server this game is in goes by on the list last read (its
/// mode's suffix left off), for scripts (`roster_session`). Only a list
/// already read: none is asked for here, so a server joined without the
/// browser (the launcher, `connect`) goes by the default name until the list
/// is read (F8). Noted here and not asked by scripts: the resources' tick runs
/// with the network locked.
static CURRENT: Mutex<Noted> = Mutex::new(Noted { from: None, name: None });

/// The server joined (address and pinned fingerprint) and when the list was read.
type Seen = (Option<(String, Option<String>)>, Option<Instant>);

struct Noted {
    /// What the name was found from: looked up again only when that changes.
    from: Option<Seen>,
    name: Option<String>,
}

impl Noted {
    /// Looks the name up again if the server or the list changed; whether it did.
    fn note(&mut self, seen: Seen, servers: &[Listed]) -> bool {
        if self.from.as_ref() == Some(&seen) {
            return false;
        }
        self.name = seen.0.as_ref().and_then(|(address, pin)| name_on_list(servers, address, pin.as_deref()));
        self.from = Some(seen);
        true
    }
}

fn name_on_list(servers: &[Listed], address: &str, pin: Option<&str>) -> Option<String> {
    let here = crate::ui::list::Connected { address, pin };
    let s = servers.iter().find(|s| here.is(&s.listing.fingerprint, &s.join))?;
    let name: String = crate::ui::list::mode(&s.listing.name).1.trim().chars().take(48).collect();
    (!name.is_empty()).then_some(name)
}

/// Notes the current server's name; call outside the resources' tick.
pub fn note_current() {
    let at = net::destination();
    let b = browse();
    CURRENT.lock().unwrap_or_else(|e| e.into_inner()).note((at, b.at), &b.servers);
}

/// The current server's name, as last noted; None off the list or in none.
pub fn current_name() -> Option<String> {
    CURRENT.lock().unwrap_or_else(|e| e.into_inner()).name.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_servers_of_this_protocol_with_a_certificate_are_measured_and_not_twice() {
        let s = |key: &str, version: u32, fingerprint: &str| Listed {
            key: key.into(),
            join: format!("{key}.example:1"),
            listing: larp_net::list::Listing { version, fingerprint: fingerprint.into(), ..Default::default() },
            seen: 0,
        };
        let fp = "ab".repeat(32);
        let v = larp_net::proto::VERSION;
        let due = due_pings(&[s("new", v, &fp), s("newer", v + 1, &fp), s("bare", v, ""), s("seen", v, &fp)], &["seen".into()], false, &Near::new());
        assert_eq!(due.len(), 1);
        assert_eq!((due[0].0.as_str(), due[0].1.address.as_str(), due[0].1.fingerprint.as_str()), ("new", "new.example:1", fp.as_str()));
        let many: Vec<Listed> = (0..40).map(|i| s(&format!("s{i}"), v, &fp)).collect();
        assert_eq!(due_pings(&many, &[], false, &Near::new()).len(), PING_MOST);
    }

    #[test]
    fn only_a_server_found_at_home_or_on_a_list_from_home_may_be_private() {
        let fp = "ab".repeat(32);
        let mut listed = Listed {
            key: "k".into(),
            join: "192.168.1.5:30120".into(),
            listing: larp_net::list::Listing { version: larp_net::proto::VERSION, fingerprint: fp, ..Default::default() },
            seen: 0,
        };
        let none = Near::new();
        assert!(!due_pings(std::slice::from_ref(&listed), &[], false, &none)[0].1.private_ok, "from a public list");
        assert!(due_pings(std::slice::from_ref(&listed), &[], true, &none)[0].1.private_ok, "a list read from home");
        // A public list's own tag says nothing: only where this PC found the server counts.
        listed.listing.tags.insert(0, NEAR_TAG.into());
        assert!(!due_pings(std::slice::from_ref(&listed), &[], false, &none)[0].1.private_ok, "a list's tag");
        let elsewhere = Near::from([("k".to_owned(), "192.168.1.9:30120".to_owned())]);
        assert!(!due_pings(std::slice::from_ref(&listed), &[], false, &elsewhere)[0].1.private_ok, "its key, found at another address");
        let here = Near::from([("k".to_owned(), "192.168.1.5:30120".to_owned())]);
        assert!(due_pings(&[listed], &[], false, &here)[0].1.private_ok, "found on this network");
    }

    #[test]
    fn servers_at_home_join_the_list() {
        let s = |key: &str, join: &str| Listed { key: key.into(), join: join.into(), listing: Default::default(), seen: 0 };
        let all = with_near(Ok(vec![s("a", "1.2.3.4:1"), s("b", "1.2.3.5:1")]), vec![s("b", "127.0.0.1:1"), s("c", "127.0.0.1:2")]).unwrap();
        // One on the list keeps its place; the join itself finds it at home.
        assert_eq!(all.iter().map(|s| (s.key.as_str(), s.join.as_str(), s.listing.tags.len())).collect::<Vec<_>>(), [("a", "1.2.3.4:1", 0), ("b", "1.2.3.5:1", 1), ("c", "127.0.0.1:2", 1)]);
        assert!(with_near(Err("down".into()), vec![]).is_err());
        assert_eq!(with_near(Err("down".into()), vec![s("c", "x")]).unwrap().len(), 1);
    }

    #[test]
    fn nothing_is_pinged_once_the_player_has_said_no() {
        // A server that only listens: it sees whether anything was sent at all.
        let server = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        server.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let target = larp_net::ping::Target { address: server.local_addr().unwrap().to_string(), fingerprint: "a".repeat(64), private_ok: true };
        let due = vec![("k".to_owned(), target)];
        let asked = std::cell::Cell::new(0);
        assert!(measure(&due, || { asked.set(asked.get() + 1); false }).is_none());
        assert_eq!(asked.get(), 1, "the permission is asked when it is time to ping");
        assert!(server.recv(&mut [0; 2048]).is_err(), "nothing was sent");
        let measured = measure(&due, || true).expect("allowed");
        assert_eq!(measured.len(), 1);
        assert!(server.recv(&mut [0; 2048]).is_ok(), "allowed, the server is asked");
        assert!(measure(&[], || panic!("nothing due, nothing to ask")).is_none());
    }

    #[test]
    fn a_list_cannot_say_a_server_is_in_this_home() {
        let s = |key: &str, tags: &[&str]| Listed {
            key: key.into(),
            join: "1.2.3.4:1".into(),
            listing: larp_net::list::Listing { tags: tags.iter().map(|t| (*t).into()).collect(), ..Default::default() },
            seen: 0,
        };
        let all = with_near(Ok(vec![s("a", &[NEAR_TAG, "rp"]), s("b", &[" Your Network "])]), vec![]).unwrap();
        assert_eq!(all.iter().map(|s| s.listing.tags.clone()).collect::<Vec<_>>(), [vec!["rp".to_owned()], vec![]]);
    }

    #[test]
    fn the_current_server_is_named_as_listed_without_its_mode() {
        let s = |name: &str, fp: &str, join: &str| Listed {
            key: fp.into(),
            join: join.into(),
            listing: larp_net::list::Listing { name: name.into(), fingerprint: fp.into(), ..Default::default() },
            seen: 0,
        };
        let fp = "ab".repeat(32);
        let list = [s("Other", &"cd".repeat(32), "1.2.3.4:30120"), s("Tide's place (Free Roam)", &fp, "5.6.7.8:30120")];
        // The pinned fingerprint decides; then the address.
        assert_eq!(name_on_list(&list, "9.9.9.9:1", Some(&fp)).as_deref(), Some("Tide's place"));
        assert_eq!(name_on_list(&list, "1.2.3.4:30120", None).as_deref(), Some("Other"));
        assert_eq!(name_on_list(&list, "7.7.7.7:30120", None), None);
        assert_eq!(name_on_list(&[s("  ", &fp, "5.6.7.8:30120")], "5.6.7.8:30120", None), None);
        let long = "x".repeat(80);
        assert_eq!(name_on_list(&[s(&long, &fp, "5.6.7.8:30120")], "5.6.7.8:30120", None).map(|n| n.chars().count()), Some(48));
    }

    #[test]
    fn the_name_is_looked_up_again_only_when_the_server_or_the_list_changes() {
        let fp = "ab".repeat(32);
        let list = [Listed {
            key: fp.clone(),
            join: "5.6.7.8:30120".into(),
            listing: larp_net::list::Listing { name: "Tide's place (Free Roam)".into(), fingerprint: fp, ..Default::default() },
            seen: 0,
        }];
        let mut c = Noted { from: None, name: None };
        let there = || Some(("5.6.7.8:30120".to_string(), None));
        let read = Some(Instant::now());
        // Not on any list read: no name (the default shows), and nothing asked.
        assert!(c.note((Some(("7.7.7.7:1".into(), None)), None), &[]));
        assert_eq!(c.name, None);
        // Nothing changed: no look-up.
        assert!(!c.note((Some(("7.7.7.7:1".into(), None)), None), &[]));
        // Another server, on the list read.
        assert!(c.note((there(), read), &list));
        assert_eq!(c.name.as_deref(), Some("Tide's place"));
        assert!(!c.note((there(), read), &list));
        // Left: no name.
        assert!(c.note((None, read), &list));
        assert_eq!(c.name, None);
    }

    #[test]
    fn a_list_is_read_over_https_or_from_this_machine() {
        for good in ["https://sixm.example.com", "https://sixm.example.com/api", "http://127.0.0.1:3000", "http://localhost:3000/api", "http://[::1]:3000/", "http://192.168.1.4:3000", "http://10.0.0.5:3000", "https://"] {
            assert!(site_allowed(good), "{good}");
        }
        for bad in ["http://sixm.example.com", "http://8.8.8.8:3000", "http://172.32.0.1:3000", "http://[2001:db8::1]:3000", "http://localhost.sixm.example.com", "http://127.0.0.1:80@sixm.example.com", "ftp://sixm.example.com", "sixm.example.com", ""] {
            assert!(!site_allowed(bad), "{bad}");
        }
    }
}
