//! A follower can still have local pedestrians from before it joined.
use super::*;
use std::collections::HashSet;
use std::sync::LazyLock;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_ambient_walkers_can_leave() {
        assert!(WALKERS.contains(&0x32ed_cfd0_1740_03e8));
        for model in [0, 0x682f_7549_0eda_43fb, 0x2f9b_b2c2_bf20_d0c8] {
            assert!(!WALKERS.contains(&model));
        }
    }

    #[test]
    fn require_the_same_walker_and_source_on_consecutive_scans() {
        let now = Instant::now();
        let ped = Guid { low: 17, high: 1 };
        let mut scan = Scan::default();
        assert!(!scan.seen(1, ped, 2, now));
        scan.walkers.insert(ped, (1, 2, now));
        assert!(scan.seen(1, ped, 2, now + SCAN_EVERY));
        assert!(!scan.seen(9, ped, 2, now + SCAN_EVERY));
        assert!(!scan.seen(1, ped, 3, now + SCAN_EVERY));
        assert!(!scan.seen(1, ped, 2, now + Duration::from_secs(2)));
    }

    #[test]
    fn loading_a_street_stops_new_births_without_removing_existing_people() {
        let now = Instant::now();
        let here = Vector3::default();
        let mut coverage = Coverage::next(None, now, here, Some(1), [4, 0, 0], [3, 0, 0]);
        assert!(suppress(true, false, false));
        assert!(!suppress(false, false, false));
        assert!(!complete(&coverage, now, 4, 4));
        let later = now + COVERAGE_HOLD;
        assert!(!complete(&coverage, later, 4, 3));
        assert!(!complete(&coverage, later, 0, 0));
        assert!(complete(&coverage, later, 4, 4));
        coverage.foot_since = None;
        assert!(!complete(&coverage, later, 4, 4));
    }

    #[test]
    fn a_source_with_nobody_to_show_holds_our_street_back_only_for_a_while() {
        let now = Instant::now();
        let mut since = None;
        assert!(source_loading(&mut since, Some(7), now));
        assert!(source_loading(&mut since, Some(7), now + SOURCE_GRACE / 2));
        assert!(!source_loading(&mut since, Some(7), now + SOURCE_GRACE), "uncovered: our own people come back");
        assert!(!suppress(source_loading(&mut since, Some(7), now + SOURCE_GRACE * 3), false, false));
        assert!(suppress(false, true, false), "real coverage still holds them back");
        assert!(source_loading(&mut since, Some(8), now + SOURCE_GRACE * 3), "a new source gets its own grace");
        assert!(!source_loading(&mut since, None, now + SOURCE_GRACE * 3));
        assert!(source_loading(&mut since, Some(8), now + SOURCE_GRACE * 4), "and again after a gap");
    }

    #[test]
    fn people_near_a_viewer_get_the_first_slots() {
        let players = [(1, [0.; 3]), (2, [80., 0., 0.])];
        let rank = |x| priority(&players, 1, Vector3::new(x, 0., 0.));
        assert!(rank(78.) < rank(10.));
        assert!(rank(78.) < rank(90.));
    }
}

// Model names in the bundled list are from Kerosene (MIT). Exclude
// service, story and unknown models even if they look like ambient peds.
static WALKERS: LazyLock<HashSet<u64>> = LazyLock::new(|| {
    include_str!("../../../../apps/sixm-server/resources/peds/peds.txt")
        .lines()
        .filter_map(|line| {
            let (category, rest) = line.split_once('|')?;
            let (name, hash) = rest.split_once('|')?;
            if !matches!(category, "Men" | "Women") || !name.starts_with("a_") {
                return None;
            }
            u64::from_str_radix(hash, 16).ok()
        })
        .collect()
});

/// How long a newly assigned source may hold our own pedestrians back while
/// its crowd loads. After that, only real coverage does: a source that sends
/// poses but no usable people must not leave our street empty for good.
pub(super) const SOURCE_GRACE: Duration = Duration::from_secs(20);

/// Whether the source assigned now is still inside its loading grace.
/// `since` remembers which source and from when; a new source starts again.
pub(super) fn source_loading(since: &mut Option<(u32, Instant)>, chosen: Option<u32>, now: Instant) -> bool {
    match (chosen, *since) {
        (Some(id), Some((was, _))) if was == id => {}
        (Some(id), _) => *since = Some((id, now)),
        (None, _) => *since = None,
    }
    since.is_some_and(|(_, from)| now.saturating_duration_since(from) < SOURCE_GRACE)
}

pub(super) fn suppress(loading: bool, covered: bool, short: bool) -> bool {
    loading || covered || short
}

pub(super) fn complete(coverage: &Coverage, now: Instant, expected: usize, ready: usize) -> bool {
    coverage.foot(now) && expected >= 2 && ready == expected
}

pub(super) fn priority(players: &[(u32, [f32; 3])], me: u32, at: Vector3) -> f32 {
    players
        .iter()
        .filter(|(id, _)| *id != me)
        .map(|(_, p)| at.distance(Vector3::new(p[0], p[1], p[2])))
        .fold(f32::INFINITY, f32::min)
}

#[derive(Default)]
pub(super) struct Scan {
    walkers: HashMap<Guid, (u32, u64, Instant)>,
}

impl Scan {
    fn seen(&self, source: u32, ped: Guid, model: u64, now: Instant) -> bool {
        self.walkers.get(&ped).is_some_and(|&(owner, old, when)| {
            owner == source
                && old == model
                && now.saturating_duration_since(when) <= COVERAGE_MAX_AGE
        })
    }

    // Called only for unclaimed, on-foot ambient actors in the overlap.
    // A missing native result or a scan that skipped this actor breaks the chain.
    pub(super) fn removable(
        &mut self,
        previous: &Self,
        m: &Mod,
        source: u32,
        ped: Guid,
        model: u64,
        now: Instant,
    ) -> bool {
        let flag = |n| m.call(n, &Args::new().guid(ped)).map(|r| r.bool());
        if !WALKERS.contains(&model)
            || crate::ride::is_story_protagonist(model)
            || flag(n::IS_ENTITY_ON_SCREEN) != Some(false)
            || flag(n::IS_PED_A_PLAYER) != Some(false)
            || flag(n::IS_ENTITY_A_MISSION_ENTITY) != Some(false)
            || !m
                .call(n::GET_ENTITY_POPULATION_TYPE, &Args::new().guid(ped))
                .is_some_and(|r| matches!(r.int(), 4 | 6))
            || !world::health(m, ped).is_some_and(|hp| hp > 0)
            || !world::can_take_task(m, ped)
            || world::combat_read(m, ped) != Some(false)
        {
            return false;
        }
        if previous.seen(source, ped, model, now) {
            return true;
        }
        self.walkers.insert(ped, (source, model, now));
        false
    }
}
