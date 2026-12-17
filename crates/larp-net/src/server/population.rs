//! A group can span several streets. The game responsible for each street
//! supplies new objects and decides when its own NPCs are gone. A change of
//! source alone leaves existing objects and their owners intact.
use super::{Peer, dist};
use crate::world::{LOCAL_JOIN as JOIN, LOCAL_LEAVE as LEAVE, LOCAL_POPULATION};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

const FRESH: Duration = Duration::from_secs(2);
type Pos = [f32; 3];

struct Member {
    id: u32,
    group: u32,
    at: Pos,
    age: Duration,
    alive: bool,
    capable: bool,
    passenger: bool,
    previous: Option<u32>,
    connected: Duration,
}

impl Member {
    fn can_lead(&self) -> bool {
        self.alive && !self.passenger && self.age <= FRESH
    }
}

fn passenger(p: &Peer) -> bool {
    p.car
        .is_some_and(|(_, driving, seat, _)| !driving && seat >= 0)
}

fn present(p: &Peer) -> bool {
    p.announced && !p.tx.is_closed() && p.conn.close_reason().is_none()
}

/// One zone at a time, using the same passenger links as the wider group.
pub(super) fn sources(
    peers: &BTreeMap<u32, Peer>,
    groups: &BTreeMap<u32, Option<u32>>,
    rides: &BTreeMap<u32, u32>,
    now: Instant,
) -> BTreeMap<u32, u32> {
    let members = groups
        .iter()
        .filter_map(|(&id, &leader)| {
            let p = peers.get(&id).filter(|p| present(p))?;
            Some(Member {
                id,
                group: leader.unwrap_or(id),
                at: p.pos?,
                age: now.saturating_duration_since(p.raw_pose?.1),
                alive: p.alive,
                capable: p.mod_bits & LOCAL_POPULATION != 0,
                passenger: passenger(p),
                previous: p.population_source,
                connected: now.saturating_duration_since(p.admitted_at),
            })
        })
        .collect();
    assign(members, rides)
}

fn nearest(at: Pos, sources: impl Iterator<Item = (u32, Pos)>) -> Option<u32> {
    sources
        .map(|(id, pos)| (id, dist(at, pos)))
        .min_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)))
        .map(|(id, _)| id)
}

fn follow(at: Pos, preferred: Option<u32>, sources: &[(u32, Pos)]) -> Option<u32> {
    let deck = sources
        .iter()
        .copied()
        .filter(|(_, pos)| (pos[2] - at[2]).abs() < 6.);
    if let Some((id, _)) = deck
        .clone()
        .find(|(id, pos)| Some(*id) == preferred && dist(at, *pos) < LEAVE)
    {
        return Some(id);
    }
    nearest(at, deck.filter(|(_, pos)| dist(at, *pos) < JOIN))
}

fn assign(mut members: Vec<Member>, rides: &BTreeMap<u32, u32>) -> BTreeMap<u32, u32> {
    let mut shared = BTreeSet::new();
    let mut legacy = BTreeSet::new();
    for p in &members {
        if p.id != p.group {
            shared.insert(p.group);
        }
        if !p.capable {
            legacy.insert(p.group);
        }
    }
    // Two players on the same street can be on opposite sides of the
    // wide group's boundary. Link the groups without changing streaming.
    // Only compare fresh neighbors within one street's width along x.
    if members
        .windows(2)
        .any(|pair| pair[0].group != pair[1].group)
    {
        let mut edges = BTreeMap::<u32, BTreeSet<u32>>::new();
        let mut nearby: Vec<_> = members.iter().filter(|p| p.age <= FRESH).collect();
        nearby.sort_unstable_by(|a, b| a.at[0].total_cmp(&b.at[0]));
        for (i, p) in nearby.iter().enumerate() {
            for other in &nearby[i + 1..] {
                if other.at[0] - p.at[0] >= LEAVE {
                    break;
                }
                if p.group == other.group
                    || (p.at[2] - other.at[2]).abs() >= 6.
                    || dist(p.at, other.at) >= LEAVE
                {
                    continue;
                }
                shared.extend([p.group, other.group]);
                edges.entry(p.group).or_default().insert(other.group);
                edges.entry(other.group).or_default().insert(p.group);
            }
        }
        // A group cannot safely use different admission rules on its two
        // edges. Keep each connected set on one policy.
        let mut pending: Vec<_> = legacy.iter().copied().collect();
        while let Some(group) = pending.pop() {
            if let Some(neighbors) = edges.get(&group) {
                pending.extend(neighbors.iter().copied().filter(|id| legacy.insert(*id)));
            }
        }
    }
    members.retain(|p| shared.contains(&p.group) && !legacy.contains(&p.group));

    // Let existing sources keep their streets when a lower ID arrives.
    // Only direct sources are candidates, so nobody follows a follower.
    // A reconnect can have an older ID than a player already on this street.
    members.sort_unstable_by_key(|p| {
        (
            p.previous != Some(p.id),
            std::cmp::Reverse(p.connected),
            p.id,
        )
    });
    let mut sources = Vec::new();
    let mut chosen = BTreeMap::new();
    for p in members.iter().filter(|p| p.can_lead()) {
        let source = follow(p.at, p.previous, &sources).unwrap_or_else(|| {
            sources.push((p.id, p.at));
            p.id
        });
        chosen.insert(p.id, source);
    }
    // The previous source can still scan its surroundings during a death
    // or a gap in its updates. Keep it following the active game.
    for p in members.iter().filter(|p| !p.can_lead()) {
        let driver = rides.get(&p.id).and_then(|id| chosen.get(id)).copied();
        if let Some(source) = follow(p.at, driver.or(p.previous), &sources) {
            chosen.insert(p.id, source);
        }
    }
    chosen
}

/// Recheck against the latest poses under the hub lock. Two sources can
/// cover the same junction even if they are too far apart to follow each
/// other. Both claims must pick the same winner there.
pub(super) fn source_at(peers: &BTreeMap<u32, Peer>, claimant: &Peer, at: Pos) -> Option<u32> {
    let now = Instant::now();
    // An inactive sender can lose its assignment while the game continues
    // reporting new objects. Respect a live source that still covers them.
    let active = claimant.alive
        && claimant
            .raw_pose
            .is_some_and(|(_, when)| now.saturating_duration_since(when) <= FRESH);
    if claimant.population_source.is_none() && (claimant.mod_bits & LOCAL_POPULATION == 0 || active)
    {
        return None;
    }
    let sources = peers.iter().filter_map(|(&id, p)| {
        if p.population_source != Some(id)
            || p.zone != claimant.zone
            || !p.alive
            || passenger(p)
            || now.saturating_duration_since(p.raw_pose?.1) > FRESH
            || !present(p)
        {
            return None;
        }
        Some((id, p.pos?))
    });
    covering_source(at, sources)
}

fn covering_source(at: Pos, sources: impl Iterator<Item = (u32, Pos)>) -> Option<u32> {
    crate::world::local_population_owner(at, sources)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn player(id: u32, x: f32) -> Member {
        Member {
            id,
            group: 1,
            at: [x, 0., 0.],
            age: Duration::ZERO,
            alive: true,
            capable: true,
            passenger: false,
            previous: None,
            connected: Duration::ZERO,
        }
    }

    #[test]
    fn a_rejoining_player_with_a_lower_id_follows_the_incumbent_until_they_leave() {
        let mut incumbent = player(7, 0.);
        incumbent.connected = Duration::from_secs(30);
        let joiner = player(1, 100.);
        let first = assign(vec![joiner, incumbent], &BTreeMap::new());
        assert_eq!(first, BTreeMap::from([(1, 7), (7, 7)]));
        for (x, expected) in [(130., 7), (141., 1)] {
            let mut joiner = player(1, x);
            joiner.previous = Some(7);
            let mut incumbent = player(7, 0.);
            incumbent.previous = Some(7);
            let chosen = assign(vec![joiner, incumbent], &BTreeMap::new());
            assert_eq!(chosen[&1], expected);
        }
    }

    #[test]
    fn one_interest_group_can_cover_two_streets_without_chaining_sources() {
        let members = vec![
            player(1, 0.),
            player(2, 300.),
            player(3, 320.),
            player(4, 430.),
        ];
        let chosen = assign(members, &BTreeMap::new());
        assert_eq!(chosen, BTreeMap::from([(1, 1), (2, 2), (3, 2), (4, 4)]));
    }

    #[test]
    fn a_source_is_kept_through_jitter_but_not_across_road_decks() {
        let pick = |x, z, previous| {
            let mut other = player(2, x);
            other.previous = previous;
            other.at[2] = z;
            assign(vec![player(1, 0.), other], &BTreeMap::new())[&2]
        };
        assert_eq!(pick(119., 0., None), 1);
        assert_eq!(pick(120., 0., None), 2);
        assert_eq!(pick(130., 0., Some(1)), 1);
        assert_eq!(pick(140., 0., Some(1)), 2);
        assert_eq!(pick(20., 6., Some(1)), 2);
    }

    #[test]
    fn passengers_follow_the_driver_even_when_another_source_is_closer() {
        let mut passenger = player(1, 69.);
        passenger.passenger = true;
        passenger.previous = Some(1);
        let members = vec![passenger, player(2, 0.), player(3, 130.), player(4, 61.)];
        let chosen = assign(members, &BTreeMap::from([(1, 4)]));
        assert_eq!(chosen[&4], 2);
        assert_eq!(chosen[&1], 2);
        assert!(!chosen.values().any(|&id| id == 1));
    }

    #[test]
    fn a_stale_or_dead_source_cannot_keep_a_street() {
        let mut stale = player(1, 0.);
        stale.age = Duration::from_millis(2001);
        let mut dead = player(2, 15.);
        dead.alive = false;
        let mut viewer = player(3, 30.);
        viewer.previous = Some(1);
        viewer.age = Duration::from_secs(2);
        let chosen = assign(vec![stale, dead, viewer, player(4, 40.)], &BTreeMap::new());
        assert_eq!(chosen, BTreeMap::from([(1, 3), (2, 3), (3, 3), (4, 3)]));
    }

    #[test]
    fn a_dead_leader_follows_the_survivor_through_respawn() {
        let pick = |alive, previous| {
            let mut first = player(1, 0.);
            first.alive = alive;
            first.previous = Some(previous);
            let mut second = player(2, 10.);
            second.previous = Some(previous);
            assign(vec![first, second], &BTreeMap::new())
        };
        assert_eq!(pick(true, 1), BTreeMap::from([(1, 1), (2, 1)]));
        assert_eq!(pick(false, 1), BTreeMap::from([(1, 2), (2, 2)]));
        assert_eq!(pick(true, 2), BTreeMap::from([(1, 2), (2, 2)]));
    }

    #[test]
    fn close_players_across_a_wide_group_boundary_share_one_source() {
        let mut third = player(3, 405.);
        third.group = 3;
        let mut alone = player(4, 900.);
        alone.group = 4;
        let chosen = assign(
            vec![player(1, 0.), player(2, 395.), third, alone],
            &BTreeMap::new(),
        );
        assert_eq!(chosen, BTreeMap::from([(1, 1), (2, 2), (3, 2)]));
    }

    #[test]
    fn a_mixed_group_keeps_a_neighboring_street_on_the_same_rules() {
        let pick = |x, z| {
            let mut old = player(1, 0.);
            old.capable = false;
            let mut third = player(3, x);
            third.at[2] = z;
            third.group = 3;
            let mut fourth = player(4, 650.);
            fourth.group = 3;
            assign(vec![old, player(2, 395.), third, fourth], &BTreeMap::new())
        };
        assert!(pick(534., 0.).is_empty());
        assert_eq!(pick(535., 0.).len(), 2);
        assert_eq!(pick(405., 6.).len(), 2);
    }

    #[test]
    fn mixed_groups_keep_their_legacy_assignment_without_disabling_other_groups() {
        let mut old = player(2, 10.);
        old.capable = false;
        let mut first = player(3, 900.);
        first.group = 3;
        let mut second = player(4, 910.);
        second.group = 3;
        let chosen = assign(vec![player(1, 0.), old, first, second], &BTreeMap::new());
        assert_eq!(chosen, BTreeMap::from([(3, 3), (4, 3)]));
        assert!(assign(vec![player(1, 0.)], &BTreeMap::new()).is_empty());
    }

    #[test]
    fn only_the_nearest_source_can_add_to_an_overlapping_street() {
        let sources = [(9, [100., 0., 0.]), (2, [0., 0., 0.])];
        let pick = |x, z| covering_source([x, 0., z], sources.into_iter());
        assert_eq!(pick(49., 0.), Some(2));
        assert_eq!(pick(50., 0.), Some(2));
        assert_eq!(pick(51., 0.), Some(9));
        assert_eq!(pick(299., 0.), Some(9));
        assert_eq!(pick(300., 0.), None);
        assert_eq!(pick(50., 6.), None);
    }
}
