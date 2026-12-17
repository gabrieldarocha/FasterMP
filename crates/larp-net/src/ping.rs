//! How far a listed server is, for the F8 browser: the round trip a QUIC
//! handshake with it measures. The connection is closed with [`CLOSE`] at once,
//! before any hello, so nothing joins. A server that knows the code doesn't log
//! it ([`closed_as_ping`]); an older one logs it as a connection that left.
//!
//! A listing can name any address, so a server from a public list is asked
//! only at a public one ([`is_public`]): never this machine or a network of
//! the player's own.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

/// The application close code of a ping.
pub const CLOSE: u32 = 0x7069;

/// Whether a connection ended this way was closed by the other side as a
/// ping. The server asks only before the hello: a peer that closes so later
/// does not hide what went wrong.
pub fn closed_as_ping(e: &quinn::ConnectionError) -> bool {
    matches!(e, quinn::ConnectionError::ApplicationClosed(c) if c.error_code == quinn::VarInt::from_u32(CLOSE))
}

/// One server to measure.
#[derive(Clone, Debug)]
pub struct Target {
    /// `host:port`.
    pub address: String,
    pub fingerprint: String,
    /// It may be on this machine or a private network: one found there, or
    /// on a list read from there. Otherwise only a public address is asked.
    pub private_ok: bool,
}

/// Whether `ip` is on the internet: not this machine, a private or
/// link-local network, carrier-grade NAT, a documentation range, or an
/// address no one answers from (unspecified, multicast, broadcast).
pub fn is_public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || matches!((a, b, c), (192, 0, 2) | (198, 51, 100) | (203, 0, 113))
                || (a == 198 && (b == 18 || b == 19))
                || a == 0
                || (a == 100 && (64..128).contains(&b))
                || a >= 240)
        }
        // Only global unicast (2000::/3), which leaves out this machine, link- and site-local, unique
        // local, NAT64, IPv4-compatible and multicast in one go; less the documentation ranges in it.
        IpAddr::V6(v6) => {
            let [first, second, ..] = v6.segments();
            (first & 0xe000) == 0x2000
                && !(first == 0x2001 && second == 0x0db8)
                && (first & 0xfff0) != 0x3ff0
        }
    }
}

/// The round trip to each target, in order; None for one that didn't answer
/// within `wait`, answered with another certificate, or is at an address it
/// may not be asked at. All are asked at once, each from a socket of its own.
pub fn round_trips(targets: &[Target], wait: Duration) -> Vec<Option<Duration>> {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return vec![None; targets.len()];
    };
    let out = rt.block_on(async {
        let mut set = tokio::task::JoinSet::new();
        for (i, t) in targets.iter().cloned().enumerate() {
            set.spawn(async move {
                (
                    i,
                    tokio::time::timeout(wait, one(&t.address, t.fingerprint, t.private_ok))
                        .await
                        .ok()
                        .flatten(),
                )
            });
        }
        let mut out = vec![None; targets.len()];
        while let Some(Ok((i, rtt))) = set.join_next().await {
            out[i] = rtt;
        }
        out
    });
    // A name lookup that timed out still runs on a blocking thread, for as
    // long as Windows takes: dropping the runtime would wait for it.
    rt.shutdown_background();
    out
}

async fn one(address: &str, fingerprint: String, private_ok: bool) -> Option<Duration> {
    let to: SocketAddr = tokio::net::lookup_host(address).await.ok()?.next()?;
    if !private_ok && !is_public(to.ip()) {
        return None;
    }
    let bind: SocketAddr = if to.is_ipv6() {
        "[::]:0".parse().ok()?
    } else {
        "0.0.0.0:0".parse().ok()?
    };
    let socket = crate::socket::Shared::new(std::net::UdpSocket::bind(bind).ok()?, false).ok()?;
    let endpoint = socket.endpoint(None).ok()?;
    let config = crate::tls::client_config_pinned(Some(fingerprint)).ok()?;
    let conn = endpoint.connect_with(config, to, "sixm").ok()?.await.ok()?;
    let rtt = conn.rtt();
    conn.close(quinn::VarInt::from_u32(CLOSE), b"ping");
    // Long enough for the close to leave, not for the drain.
    let _ = tokio::time::timeout(Duration::from_millis(250), endpoint.wait_idle()).await;
    Some(rtt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ping_measures_the_server_and_leaves_no_trace_in_its_log() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (logs, lines) = std::sync::mpsc::channel();
        let opts = crate::server::ServerOptions {
            bind: (std::net::Ipv4Addr::LOCALHOST, 0).into(),
            ..Default::default()
        };
        let server = rt
            .block_on(crate::server::start(opts, move |line| {
                let _ = logs.send(line);
            }))
            .unwrap();
        let here = server.addr.to_string();
        let t = |address: &str, fingerprint: &str, private_ok| Target {
            address: address.into(),
            fingerprint: fingerprint.into(),
            private_ok,
        };
        let found = round_trips(
            &[
                t(&here, &server.fingerprint, true),
                t(&here, &"ab".repeat(32), true),
                // From a public list: this machine is not asked.
                t(&here, &server.fingerprint, false),
            ],
            Duration::from_secs(5),
        );
        assert!(
            found[0].is_some_and(|rtt| rtt < Duration::from_secs(1)),
            "{found:?}"
        );
        // Another certificate: not the server listed, so no answer.
        assert_eq!(found[1], None);
        assert_eq!(found[2], None);
        std::thread::sleep(Duration::from_millis(300));
        let said: Vec<String> = lines.try_iter().collect();
        assert!(
            !said
                .iter()
                .any(|l| l.contains("127.0.0.1") && !l.contains("handshake failed")),
            "{said:?}"
        );
    }

    #[test]
    fn nothing_there_is_no_round_trip() {
        let t = |address: &str| Target {
            address: address.into(),
            fingerprint: "ab".repeat(32),
            private_ok: true,
        };
        let found = round_trips(
            &[t("127.0.0.1:1"), t("no-such-host.invalid:7777")],
            Duration::from_millis(600),
        );
        assert_eq!(found, [None, None]);
    }

    #[test]
    fn only_internet_addresses_are_public() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.20",
            "169.254.1.1",
            "0.0.0.0",
            "100.64.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "192.0.2.1",
            "::1",
            "::",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "ff02::1",
            "2001:db8::1",
            "3fff::1",
            "::ffff:192.168.1.1",
            "64:ff9b::c0a8:101",
            "fec0::1",
            "::c0a8:101",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "1.1.1.1",
            "8.8.8.8",
            "100.128.0.1",
            "2606:4700::1111",
            "::ffff:1.1.1.1",
        ] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
    }
}
