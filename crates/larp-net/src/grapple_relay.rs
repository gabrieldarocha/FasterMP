//! A capture can show what a swing did on the attacker's machine. The
//! server can check the pair and reach, but cannot verify their animation.
use super::{Hub, MapViewer, Outbox, dist};
use crate::{grapple::Frame, world::GRAPPLE};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Relay(Option<Aim>);

struct Aim {
    actor: MapViewer,
    target: MapViewer,
    at: Instant,
    last: Option<u32>,
}

fn pair(a: MapViewer, b: MapViewer) -> bool {
    a.id != b.id
        && a.zone == b.zone
        && a.bits & b.bits & GRAPPLE != 0
        && a.walking
        && b.walking
        && a.pos.zip(b.pos).is_some_and(|(x, y)| dist(x, y) <= 3.0)
}

#[test]
fn both_ends_must_be_present_in_reach_on_foot_and_opted_in() {
    let a = MapViewer {
        id: 2,
        session: 8,
        view: 1,
        zone: 0,
        bits: GRAPPLE,
        pos: Some([0.; 3]),
        walking: true,
        driving: false,
    };
    let b = MapViewer {
        id: 3,
        pos: Some([0.75, 0., 0.]),
        ..a
    };
    assert!(pair(a, b));
    for bad in [
        MapViewer { bits: 0, ..b },
        MapViewer {
            walking: false,
            ..b
        },
        MapViewer { pos: None, ..b },
        MapViewer {
            pos: Some([4., 0., 0.]),
            ..b
        },
        MapViewer {
            pos: Some([0., f32::NAN, 0.]),
            ..b
        },
        MapViewer { zone: 1, ..b },
        a,
    ] {
        assert!(!pair(a, bad) && !pair(bad, a));
    }
}

impl Relay {
    pub(super) fn aim(&mut self, hub: &Hub, id: u32, session: u64, target: Option<u32>) {
        self.0 = target.and_then(|to| {
            let actor = MapViewer::of(hub.peers.get(&id)?);
            let target = MapViewer::of(hub.peers.get(&to)?);
            (actor.session == session && pair(actor, target)).then(|| Aim {
                actor,
                target,
                at: Instant::now(),
                last: None,
            })
        });
    }

    pub(super) fn recipient(
        &mut self,
        hub: &Hub,
        id: u32,
        session: u64,
        f: &Frame,
    ) -> Option<(quinn::Connection, Outbox)> {
        let aim = self.0.as_mut()?;
        if f.actor != id
            || f.target != aim.target.id
            || aim.actor.session != session
            || aim.at.elapsed() > Duration::from_secs(8)
            || aim
                .last
                .is_some_and(|last| f.seq.wrapping_sub(last) as i32 <= 0)
        {
            return None;
        }
        let a = hub.peers.get(&id)?;
        let b = hub.peers.get(&f.target)?;
        if !a.announced
            || !b.announced
            || a.session != session
            || b.session != aim.target.session
            || a.mod_view != aim.actor.view
            || b.mod_view != aim.target.view
            || !pair(MapViewer::of(a), MapViewer::of(b))
        {
            self.0 = None;
            return None;
        }
        aim.last = Some(f.seq);
        if f.pose.is_empty() {
            self.0 = None;
        }
        Some((b.conn.clone(), b.out.clone()))
    }
}
