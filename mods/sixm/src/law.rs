//! Synchronized law-enforcement units (vehicles, officers, and pursuit authority).
//!
//! When a server enables `wanted` and negotiates [`larp_net::world::LAW_SYNC`],
//! one player per pursuit cluster acts as the authoritative law owner
//! (`view.law_owner`):
//! - **Owner:** discovers nearby native police/SWAT vehicles and officers,
//!   shares them as [`larp_net::proto::LawUnit`] objects (vehicles first so
//!   officers bind via `seat_parent`), streams combat telemetry (latched
//!   gunfire, resolved player targets, aim coordinates, vehicle combat), takes
//!   over handed-off officers into active combat, and applies remote player
//!   impacts to owned officers.
//! - **Follower (non-owner):** suppresses local native wanted/police spawning
//!   and retires unmanaged local native law entities so every peer sees one
//!   shared pursuit rather than duplicate client-side police forces.
//! - **Inactive / Idle:** zero-overhead fast path when `wanted` is off,
//!   `LAW_SYNC` was not negotiated, in story mode, or during a race lock.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use larp_mod_api::natives as n;
use larp_mod_api::{Args, Guid, Mod, Vector3, game};
use larp_net::proto::{CombatState, LAW_TAG, LawUnit, combat_flags, law_flags};
use larp_net::server::{MAX_LAW_PEDS_EACH, MAX_LAW_VEHICLES_EACH};
use larp_net::{
    Client, EntityRef, Impact, NO_SEAT, ObjectKind, PARKED_TAG, PlayerState, View, flags,
};

use crate::{objects, parked, puppets, world};

/// TTL for cached ped law classification.
const PED_CLASS_TTL: Duration = Duration::from_secs(2);
/// TTL for cached vehicle law classification.
const VEH_CLASS_TTL: Duration = Duration::from_secs(1);
/// Maximum entries retained in each classification cache.
const CLASS_CACHE_MAX: usize = 512;

/// Cadence for re-applying follower random-cop suppression and report clearing.
const SUPPRESS_EVERY: Duration = Duration::from_secs(1);
/// Cadence for follower scans retiring unmanaged local native law entities.
const CLEANUP_EVERY: Duration = Duration::from_millis(500);
/// Maximum unmanaged native law entities retired per follower scan.
const MAX_CLEANUP_PER_SCAN: usize = 8;

/// Owner discovery scan cadence (vehicles first, then officers).
const SCAN_EVERY: Duration = Duration::from_millis(250);
/// Discovery radius for law vehicles (metres).
const VEHICLE_SHARE_RADIUS: f32 = 280.0;
/// Discovery radius for law officers (metres).
const PED_SHARE_RADIUS: f32 = 220.0;
/// Maximum new law vehicles shared per scan.
const MAX_NEW_VEHICLES_PER_SCAN: usize = 4;
/// Maximum new law officers shared per scan.
const MAX_NEW_PEDS_PER_SCAN: usize = 6;

/// State publish interval for officers in combat, shooting, or inside a vehicle.
const SEND_ACTIVE_EVERY: Duration = Duration::from_millis(50);
/// State publish interval for idle officers on foot.
const SEND_IDLE_EVERY: Duration = Duration::from_millis(100);
/// Unacknowledged shares expire after this duration.
const PENDING_WAIT: Duration = Duration::from_secs(5);
/// Grace window waiting for a handed-off remote law clone to finish streaming in.
const HANDOFF_WAIT: Duration = Duration::from_secs(3);
/// Dead owned officers remain replicated this long before retirement.
const DEAD_KEEP: Duration = Duration::from_secs(15);
/// Owned law units further than this from all peers and the local player retire.
const RETIRE_RANGE: f32 = 280.0;
/// Minimum retry interval for `remove_object`, matching transport dedup window.
const REMOVE_RETRY: Duration = Duration::from_secs(6);
/// Freshness bound for peer state positions when checking observers.
const OBSERVER_GRACE: Duration = Duration::from_secs(6);
/// Fallback aim ray distance (metres) when firing/aiming without a resolved target.
const FALLBACK_AIM_DIST: f32 = 25.0;

/// Sequence-bit mask for law share tags (leaves [`PARKED_TAG`] clear and sets [`LAW_TAG`]).
const TAG_MASK: u32 = !(PARKED_TAG | LAW_TAG);

// Names and model hashes from Kerosene's ped list (github.com/ACDevkit/Kerosene), MIT licence,
// matching apps/sixm-server/resources/peds/peds.txt.
/// All 111 Police/SWAT/ranger/heli/boat/bike ped model hashes from
/// `apps/sixm-server/resources/peds/peds.txt` (lines 8..=118), sorted ascending
/// for binary search.
const LAW_PED_MODELS: &[u64] = &[
    0x027e_03fe_868f_7130, // s_f_x_mc_policedispatch_00
    0x02db_4873_81e8_c063, // s_m_x_lx_policeboat_00
    0x04a8_09e3_ac04_cbc5, // s_f_x_lx_policeambient_00
    0x083a_aead_0124_3a3c, // ie_copsc_m_02
    0x0919_d05f_dcaf_3819, // s_m_x_vd_policeairport_00
    0x0956_ba27_f24b_bcb1, // s_m_x_wb_policeambient_00
    0x0baf_7d0d_002f_6ffe, // s_m_x_vb_policeambient_00
    0x104f_c936_332e_200b, // s_f_x_vb_policeambient_00
    0x14d4_5c85_ef35_f23e, // s_m_x_ha_policedispatch_00
    0x1607_3856_c0ba_c7f1, // s_m_x_mc_policedispatch_00
    0x1790_f600_f07b_321b, // s_f_m_dirtycops_00
    0x19bb_042a_267e_2a4f, // s_m_x_lx_policedispatch_00
    0x1a9f_4471_1fcc_6bce, // s_f_x_vb_policedispatch_00
    0x1bea_588a_cacf_75ad, // cs_dirtycop_02
    0x1d37_423f_bf83_f041, // s_f_x_ws_policedispatch_00
    0x1dbe_f8dd_e258_d670, // s_f_x_vd_policedispatch_00
    0x2018_99b2_a249_f0fc, // s_m_x_vd_policedispatch_00
    0x2078_e097_d898_3d22, // s_m_x_vd_policeboat_00
    0x21ad_a89b_44b3_b02c, // s_f_x_pg_policedispatch_00
    0x22e4_2094_ed66_23d4, // s_m_x_kl_policeboat_00
    0x2521_655e_94e6_119f, // s_f_x_wb_policeambient_00
    0x291d_791a_c94a_7815, // s_m_x_kc_policedispatch_00
    0x2b13_d818_f3e5_e50d, // s_f_x_ha_policeambient_00
    0x2b5d_69dd_7dec_6241, // s_f_x_mc_policeboat_00
    0x2b78_72bf_7b55_11a1, // s_m_x_aa_securityguardgolfmarshal_00
    0x2e71_3f3a_837d_de71, // s_m_x_ca_policeambient_00
    0x2f9b_b2c2_bf20_d0c8, // ci_up_mmcops_f_00
    0x3242_bde3_9388_4576, // s_m_x_lc_policeboat_00
    0x350e_ec4e_368c_d615, // s_m_x_ca_policedispatch_00
    0x3544_d53f_5e91_b166, // cs_deputy_giordano
    0x36cb_5213_a451_39f9, // s_f_x_kl_policedispatch_00
    0x38f7_2c47_5916_5f35, // s_m_m_dirtycops_00
    0x3b07_0ee7_7eac_ce7e, // s_f_x_kc_policeambient_00
    0x3bb4_bb96_07ae_1c3f, // s_m_x_aa_mutandis_agents_00
    0x3fe6_0145_3841_b7c1, // s_f_x_bv_policeambient_00
    0x40b1_153d_d19c_b3bd, // s_m_x_mc_policeboat_00
    0x40f1_169c_cd74_4a82, // s_f_x_lx_policeboat_00
    0x4133_3c63_5034_c573, // ie_copsc_f_01
    0x4209_8156_3abb_7f00, // s_f_x_pg_policeambient_00
    0x43aa_f174_38e2_447f, // s_m_x_lc_policehelicopter_00
    0x48fa_43a3_052a_9f80, // s_m_x_kl_policedispatch_00
    0x4cf4_289e_7bd2_a4c3, // ie_copsc_f_00
    0x4cf7_0d90_5763_200f, // s_m_x_aa_wildernessranger_00
    0x4f03_0637_2e5c_b13c, // s_m_x_kc_policeboat_00
    0x4fd2_a894_3b7e_153c, // cs_deputy_preci
    0x51e8_5dcd_e2e4_76a1, // s_f_x_lc_policedispatch_00
    0x59d9_2c70_37b2_2b6b, // s_m_x_lx_policeambient_00
    0x5e3e_a502_45dd_7619, // s_m_x_vb_policebeach_00
    0x5eaa_8db4_e0d4_c9eb, // s_f_x_ab_policeboat_00
    0x5f3c_e8b7_99b5_fdbd, // s_m_x_kc_policeambient_00
    0x6280_0ec4_67a9_9c0b, // ie_copsc_m_01
    0x6b37_26ae_056e_0a24, // s_f_x_bv_policedispatch_00
    0x72c8_f878_30f7_2363, // s_m_x_vd_policebike_00
    0x72ea_d83e_260c_5ace, // s_f_x_wb_policedispatch_00
    0x76a5_41ab_1fd8_78b1, // s_f_x_pg_policeboat_00
    0x771f_3f79_d380_15c0, // s_f_x_kl_policeboat_00
    0x7b01_df10_13d9_f4d7, // s_m_x_vb_policebike_00
    0x7d20_4229_0c62_83ef, // s_m_x_vc_policehelicopter_00
    0x83d0_a21e_7ffb_cd25, // s_f_x_vd_policebike_00
    0x887d_7a64_9088_4a6d, // s_m_x_lx_policehelicopter_00
    0x8a27_53de_d23e_a94c, // ex_discopa_m_00
    0x8b7c_3775_d51a_d4d4, // s_f_x_lx_policedispatch_00
    0x8d0a_b576_0482_38d2, // s_f_x_vd_policeairport_00
    0x905a_7874_6780_8668, // s_m_x_vc_policedispatch_00
    0x9415_8a5f_6b0c_450a, // s_m_x_vb_policedispatch_00
    0x94d0_7ef2_a436_a0d3, // s_f_x_kc_policeboat_00
    0x95b5_ea04_9863_cc93, // s_m_x_lc_policeambient_00
    0x98de_1b2a_94c0_e721, // s_m_x_bv_policeambient_00
    0x9a48_388b_0ad1_e29f, // s_m_x_pg_policeambient_00
    0x9b6f_2398_3acb_ef8a, // s_f_x_aa_parkranger_00
    0x9df4_06f1_4714_7eed, // s_f_x_ca_policeboat_00
    0x9fe4_6b49_f4d9_a5ea, // s_f_x_ca_policedispatch_00
    0xa18b_a334_ebda_2c28, // s_m_x_vd_policeairporttacticallight_00
    0xa562_4d7f_943b_f2d0, // s_m_x_aa_parkranger_00
    0xa818_def9_0575_e389, // s_m_m_dirtycops_01
    0xabf1_e920_8e7f_21ea, // s_m_x_pg_policedispatch_00
    0xb16c_fc62_94db_bbdc, // s_m_x_vc_policebike_00
    0xb626_fc18_5e06_8812, // s_m_x_lc_policedispatch_00
    0xb6a8_ec0e_a3e4_1801, // ci_up_mmcops_m_00
    0xb6cc_503e_51e6_0839, // s_m_x_ab_policeboat_00
    0xbb49_149e_2d33_cde9, // cs_fire_marshal
    0xbc5f_27fd_146c_4dc7, // s_m_x_ws_policedispatch_00
    0xbfd1_19ed_676e_d92e, // s_f_x_vd_policeboat_00
    0xc371_0a82_6b81_4ad4, // s_f_x_lc_policeambient_00
    0xc92a_7b24_e328_1567, // s_m_x_lx_policelighttactical_00
    0xc982_0854_0e81_0aba, // s_f_x_lc_policeboat_00
    0xcd43_f959_09c7_5ebe, // s_f_x_kc_policedispatch_00
    0xcd6d_e099_0eee_91c2, // s_f_x_ha_policedispatch_00
    0xd65c_e02a_47b2_4b92, // s_m_x_ca_policeboat_00
    0xd751_4b92_6f90_f07d, // s_f_x_vc_policedispatch_00
    0xd76b_8c48_6afe_330f, // s_f_x_mc_policeambient_00
    0xd958_ff6a_147a_4dfc, // s_m_x_bv_policedispatch_00
    0xdaac_0ef7_3e8c_7ce7, // s_m_x_pg_policeboat_00
    0xdfd6_736e_ae43_be37, // cs_dirtycop_01
    0xdff4_7734_7fac_5072, // s_f_x_vc_policebike_00
    0xe0d2_27a4_4387_b3e9, // s_f_x_ab_policedispatch_00
    0xe101_f0c4_12d9_9452, // s_m_x_kc_policehelicopter_00
    0xe254_f90c_e174_c4d6, // ie_copsc_f_02
    0xe309_3586_4a8f_db5a, // s_m_x_aa_armoredswat_00
    0xe666_670d_0d08_27cf, // s_m_x_vd_policehelicopter_00
    0xe91a_0b19_5db4_537f, // s_m_x_wb_policedispatch_00
    0xe966_a3d1_fad6_c01c, // m_air_scope_m_00
    0xeaf0_f930_68c2_2048, // s_m_x_ha_policeambient_00
    0xed75_019e_c9f6_e151, // s_f_x_ca_policeambient_00
    0xef6b_3ffb_9c2f_c569, // s_f_x_vb_policebike_00
    0xf3de_794c_9bfd_8990, // s_m_x_aa_lightarmoredswat_00
    0xf5bc_a40c_6708_4b25, // ie_copsc_m_00
    0xf77b_9af8_aff2_d484, // s_m_x_mc_policehelicopter_00
    0xf9f1_5f93_b83e_e75d, // s_f_x_vb_policebeach_00
    0xfb38_739e_1536_b27f, // s_m_x_ab_policedispatch_00
    0xfcd7_e3a6_de7a_1ca3, // s_m_x_mc_policeambient_00
];

/// Sorted subset of [`LAW_PED_MODELS`] for tactical/SWAT/agent units.
const TACTICAL_PED_MODELS: &[u64] = &[
    0x3bb4_bb96_07ae_1c3f, // s_m_x_aa_mutandis_agents_00
    0xa18b_a334_ebda_2c28, // s_m_x_vd_policeairporttacticallight_00
    0xc92a_7b24_e328_1567, // s_m_x_lx_policelighttactical_00
    0xe309_3586_4a8f_db5a, // s_m_x_aa_armoredswat_00
    0xf3de_794c_9bfd_8990, // s_m_x_aa_lightarmoredswat_00
];

/// Whether `model` is a known police/SWAT/ranger/heli/boat/bike ped model hash.
pub fn is_law_ped_model(model: u64) -> bool {
    LAW_PED_MODELS.binary_search(&model).is_ok()
}

fn is_tactical_ped_model(model: u64) -> bool {
    TACTICAL_PED_MODELS.binary_search(&model).is_ok()
}

#[derive(Default)]
struct ClassCache {
    peds: HashMap<Guid, (bool, Instant)>,
    vehicles: HashMap<Guid, (bool, Instant)>,
}

impl ClassCache {
    fn get(
        map: &HashMap<Guid, (bool, Instant)>,
        key: Guid,
        ttl: Duration,
        now: Instant,
    ) -> Option<bool> {
        map.get(&key)
            .filter(|(_, at)| now.saturating_duration_since(*at) < ttl)
            .map(|(v, _)| *v)
    }

    fn put(
        map: &mut HashMap<Guid, (bool, Instant)>,
        key: Guid,
        val: bool,
        ttl: Duration,
        now: Instant,
    ) {
        if !map.contains_key(&key) && map.len() >= CLASS_CACHE_MAX {
            map.retain(|_, (_, at)| now.saturating_duration_since(*at) < ttl);
            if map.len() >= CLASS_CACHE_MAX
                && let Some(&oldest) = map.iter().min_by_key(|(_, (_, at))| *at).map(|(k, _)| k)
            {
                map.remove(&oldest);
            }
        }
        map.insert(key, (val, now));
    }

    fn clear(&mut self) {
        self.peds.clear();
        self.vehicles.clear();
    }
}

static CLASS_CACHE: Mutex<Option<ClassCache>> = Mutex::new(None);

fn with_cache<R>(f: impl FnOnce(&mut ClassCache) -> R) -> R {
    let mut g = CLASS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(ClassCache::default))
}

static LAW_ACTIVE: AtomicBool = AtomicBool::new(false);

/// True only while synchronized law pursuit is actively running in free roam
/// (`wanted` on, `LAW_SYNC` negotiated, no race lock, and a cluster owner exists).
pub(crate) fn is_active() -> bool {
    LAW_ACTIVE.load(Ordering::Relaxed)
}

/// True while local native wanted/police dispatch is suppressed as a pursuit follower.
pub(crate) fn is_suppressed() -> bool {
    crate::combat::law_suppressed()
}

/// Whether `ped` is a law-enforcement officer (cached for 2 s, bounded at 512 entries).
pub fn is_law_ped(m: &Mod, ped: Guid) -> bool {
    if !ped.is_some() {
        return false;
    }
    let now = Instant::now();
    if let Some(hit) = with_cache(|c| ClassCache::get(&c.peds, ped, PED_CLASS_TTL, now)) {
        return hit;
    }
    if !world::exists(m, ped) {
        return false;
    }
    let result = world::model_of(m, ped).is_some_and(is_law_ped_model)
        || world::rel_group_default(m, ped).is_some_and(world::is_law_rel_group)
        || world::rel_group(m, ped).is_some_and(world::is_law_rel_group);
    with_cache(|c| ClassCache::put(&mut c.peds, ped, result, PED_CLASS_TTL, now));
    result
}

/// Whether `veh` is a law-enforcement vehicle (cached for 1 s, bounded at 512 entries).
///
/// Matches known synced/pending law objects or vehicles occupied exclusively by
/// non-player peds including at least one active law officer across all seats
/// (`-1..max_pass`). Never matches bare sirens (which falsely match EMS/fire/stolen cars).
pub fn is_law_vehicle(m: &Mod, veh: Guid) -> bool {
    if !veh.is_some() {
        return false;
    }
    if objects::is_law_object(veh) || pending_vehicle(veh) {
        return true;
    }
    let now = Instant::now();
    if let Some(hit) = with_cache(|c| ClassCache::get(&c.vehicles, veh, VEH_CLASS_TTL, now)) {
        return hit;
    }
    if !world::exists(m, veh) {
        return false;
    }
    let Some(max_pass) = world::max_passengers(m, veh) else {
        return false;
    };
    let local_player = game::player_ped(m);
    let mut has_law_occ = false;
    for seat in -1..max_pass {
        match world::seat_occupant(m, veh, seat) {
            None => return false,
            Some(Some(occ)) => {
                if local_player == Some(occ)
                    || crate::skin::is_own(occ)
                    || puppets::player_of(occ).is_some()
                {
                    with_cache(|c| {
                        ClassCache::put(&mut c.vehicles, veh, false, VEH_CLASS_TTL, now)
                    });
                    return false;
                }
                if is_law_ped(m, occ) {
                    has_law_occ = true;
                }
            }
            Some(None) => {}
        }
    }
    with_cache(|c| ClassCache::put(&mut c.vehicles, veh, has_law_occ, VEH_CLASS_TTL, now));
    has_law_occ
}

/// Allocates the next non-zero share tag with [`LAW_TAG`] set and [`PARKED_TAG`] clear.
fn next_law_tag(counter: &mut u32) -> u32 {
    let mut seq = counter.wrapping_add(1) & TAG_MASK;
    if seq == 0 {
        seq = 1;
    }
    *counter = seq;
    (seq | LAW_TAG) & !PARKED_TAG
}

fn matches_claim(model: u64, pos: [f32; 3], grant_model: u64, grant_pos: [f32; 3]) -> bool {
    model != 0 && model == grant_model && pos == grant_pos
}

/// Advances a carried send deadline so periodic publishes keep true cadence
/// (e.g. 20 Hz at 30/60 FPS) without frame-time drift or catch-up bursts after stalls.
fn advance_deadline(prev: Option<Instant>, now: Instant, period: Duration) -> Instant {
    match prev {
        Some(due) if now >= due && now.saturating_duration_since(due) < period => due + period,
        _ => now + period,
    }
}

struct MineLawPed {
    guid: Guid,
    model: u64,
    next_send: Option<Instant>,
    dead_since: Option<Instant>,
    remove_requested: Option<Instant>,
    shot_latched: bool,
    in_combat: bool,
    in_vehicle: bool,
}

impl MineLawPed {
    fn new(guid: Guid, model: u64) -> Self {
        Self {
            guid,
            model,
            next_send: None,
            dead_since: None,
            remove_requested: None,
            shot_latched: false,
            in_combat: false,
            in_vehicle: false,
        }
    }

    fn observe_shooting(&mut self, shooting_now: bool) {
        if shooting_now {
            self.shot_latched = true;
        }
    }

    fn take_shot(&mut self) -> bool {
        std::mem::take(&mut self.shot_latched)
    }

    fn ask_remove(&mut self, now: Instant) -> bool {
        if self
            .remove_requested
            .is_some_and(|at| now.saturating_duration_since(at) < REMOVE_RETRY)
        {
            return false;
        }
        self.remove_requested = Some(now);
        true
    }
}

#[derive(Default)]
struct Law {
    next_veh_tag: u32,
    next_ped_tag: u32,
    pending_vehicles: HashMap<u32, (Guid, Instant, u64, [f32; 3])>,
    pending_peds: HashMap<u32, (Guid, Instant, u64, [f32; 3])>,
    owned_vehicles: HashSet<Guid>,
    mine_peds: BTreeMap<u32, MineLawPed>,
    handoff_wait: HashMap<u32, Instant>,
    ped_remove_requested: HashMap<u32, Instant>,
    veh_remove_requested: HashMap<u32, Instant>,
    suppressed: bool,
    last_suppress_tick: Option<Instant>,
    last_cleanup: Option<Instant>,
    last_scan: Option<Instant>,
    seq: u32,
    peds_shared: u32,
    vehicles_shared: u32,
    taken: u32,
    retired: u32,
}

impl Law {
    fn clear_session(&mut self) {
        LAW_ACTIVE.store(false, Ordering::Relaxed);
        self.pending_vehicles.clear();
        self.pending_peds.clear();
        self.owned_vehicles.clear();
        self.mine_peds.clear();
        self.handoff_wait.clear();
        self.ped_remove_requested.clear();
        self.veh_remove_requested.clear();
        self.suppressed = false;
        self.last_suppress_tick = None;
        self.last_cleanup = None;
        self.last_scan = None;
        self.peds_shared = 0;
        self.vehicles_shared = 0;
        self.taken = 0;
        self.retired = 0;
    }

    fn is_shared(&self, g: Guid) -> bool {
        self.mine_peds.values().any(|m| m.guid == g)
            || self.pending_peds.values().any(|(p, ..)| *p == g)
            || self.pending_vehicles.values().any(|(v, ..)| *v == g)
            || self.owned_vehicles.contains(&g)
    }
}

static LAW: Mutex<Option<Law>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Law) -> R) -> R {
    let mut g = LAW.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(Law::default))
}

/// True if `g` is an owned or pending law ped or vehicle.
pub fn is_shared(g: Guid) -> bool {
    with(|s| s.is_shared(g))
}

/// True if `g` has an unacknowledged pending law vehicle share.
pub fn pending_vehicle(g: Guid) -> bool {
    with(|s| s.pending_vehicles.values().any(|(v, ..)| *v == g))
}

/// Redeems a local native law vehicle handle for an acknowledged server grant,
/// mirroring [`parked::claim`]'s exact `(model, pos)` and liveness verification.
pub fn claim_vehicle(m: &Mod, tag: u32, model: u64, pos: [f32; 3]) -> parked::Claim {
    let Some((g, _, asked, at)) = with(|s| s.pending_vehicles.get(&tag).copied()) else {
        return parked::Claim::Reject;
    };
    if !matches_claim(asked, at, model, pos) {
        return parked::Claim::Reject;
    }
    match world::existence(m, g) {
        Some(false) => return parked::Claim::Reject,
        None => return parked::Claim::Defer,
        Some(true) => {}
    }
    match world::model_of(m, g) {
        None | Some(0) => parked::Claim::Defer,
        Some(actual) if actual == model => {
            with(|s| {
                s.pending_vehicles.remove(&tag);
                s.owned_vehicles.insert(g);
            });
            parked::Claim::Bound(g)
        }
        _ => parked::Claim::Reject,
    }
}

/// Living owned law peds (`(object_id, guid)`) for skeleton pose streaming.
pub fn running_peds() -> Vec<(u32, Guid)> {
    with(|s| {
        s.mine_peds
            .iter()
            .filter(|(_, x)| x.dead_since.is_none() && x.remove_requested.is_none())
            .map(|(id, x)| (*id, x.guid))
            .collect()
    })
}

/// Applies a remote player's impact to an owned law ped. Returns `false` if the
/// target is not one of our owned law peds.
pub fn apply(m: &Mod, impact: &Impact, source: Option<Guid>) -> bool {
    let EntityRef::Object(id) = impact.target else {
        return false;
    };
    let Some(g) = with(|s| s.mine_peds.get(&id).map(|x| x.guid)) else {
        return false;
    };
    if world::exists(m, g) && !world::is_dead(m, g) {
        let before = world::health(m, g);
        world::apply_damage(m, g, impact.damage, impact.bone, source, impact.weapon);
        m.log(&format!(
            "law: object {id} ({g}) took a {:?} for {}: health {before:?} -> {:?}",
            impact.kind,
            impact.damage,
            world::health(m, g)
        ));
    }
    true
}

/// Clears connection-scoped law tracking state and classifier cache while
/// preserving monotonic tag counters across reconnects.
pub fn clear() {
    LAW_ACTIVE.store(false, Ordering::Relaxed);
    crate::combat::set_law_suppressed(false);
    with(Law::clear_session);
    with_cache(ClassCache::clear);
}

fn unsuppress(m: &Mod) {
    crate::combat::set_law_suppressed(false);
    let was = with(|s| {
        let was = s.suppressed;
        s.suppressed = false;
        s.last_suppress_tick = None;
        s.last_cleanup = None;
        was
    });
    if was {
        world::set_create_random_cops(m, true);
    }
}

fn refresh_against_view(view: &View, now: Instant) {
    let me = view.id;
    let owned_ped_ids: HashSet<u32> = view
        .objects
        .values()
        .filter(|o| o.kind == ObjectKind::Ped && o.is_law() && Some(o.owner) == me)
        .map(|o| o.id)
        .collect();
    let owned_veh_ids: HashSet<u32> = view
        .objects
        .values()
        .filter(|o| o.kind == ObjectKind::Vehicle && o.is_law() && Some(o.owner) == me)
        .map(|o| o.id)
        .collect();
    let owned_veh_guids: HashSet<Guid> = owned_veh_ids
        .iter()
        .filter_map(|&id| objects::seat_vehicle(id))
        .collect();
    with(|s| {
        s.mine_peds.retain(|id, _| owned_ped_ids.contains(id));
        s.handoff_wait.retain(|id, _| owned_ped_ids.contains(id));
        s.ped_remove_requested
            .retain(|id, _| owned_ped_ids.contains(id));
        s.owned_vehicles = owned_veh_guids;
        s.veh_remove_requested
            .retain(|id, _| owned_veh_ids.contains(id));
        s.pending_peds
            .retain(|_, (_, at, ..)| now.saturating_duration_since(*at) < PENDING_WAIT);
        s.pending_vehicles
            .retain(|_, (_, at, ..)| now.saturating_duration_since(*at) < PENDING_WAIT);
    });
}

/// Fail-closed seat scan across all `max_pass + 1` seats (`-1..max_pass`, up to 16).
/// Unreadable passenger count or any unreadable seat returns `true` (treat as occupied/defer).
fn seats_have_player(
    max_pass: Option<i32>,
    mut seat: impl FnMut(i32) -> Option<Option<Guid>>,
    mut is_player: impl FnMut(Guid) -> bool,
) -> bool {
    let Some(count) = max_pass.and_then(world::capped_passengers) else {
        return true;
    };
    for idx in -1..count {
        match seat(idx) {
            None => return true,
            Some(Some(occ)) if is_player(occ) => return true,
            Some(_) => {}
        }
    }
    false
}

fn vehicle_has_player(m: &Mod, veh: Guid, local_player: Option<Guid>) -> bool {
    let local_veh = local_player.and_then(|p| world::vehicle_of(m, p));
    if local_veh == Some(veh) {
        return true;
    }
    seats_have_player(
        world::max_passengers(m, veh),
        |seat| world::seat_occupant(m, veh, seat),
        |occ| {
            local_player == Some(occ)
                || crate::skin::is_own(occ)
                || puppets::player_of(occ).is_some()
        },
    )
}

fn far_from_everyone(at: Vector3, here: Vector3, view: &View, me: u32, now: Instant) -> bool {
    let local_dist = at.distance(here);
    if !local_dist.is_finite() || local_dist <= RETIRE_RANGE {
        return false;
    }
    !view.states.iter().any(|(id, (s, seen))| {
        *id != me
            && now.saturating_duration_since(*seen) <= OBSERVER_GRACE
            && at.distance(Vector3::new(s.pos[0], s.pos[1], s.pos[2])) <= RETIRE_RANGE
    })
}

fn resolve_player_target(
    target: Option<Guid>,
    local_player: Option<Guid>,
    local_id: Option<u32>,
) -> Option<u32> {
    let tg = target?;
    if local_player == Some(tg) {
        return local_id;
    }
    puppets::player_of(tg)
}

fn tick_follower(m: &Mod, view: &View, now: Instant) {
    crate::combat::set_law_suppressed(true);
    let do_suppress = with(|s| {
        let first = !s.suppressed;
        s.suppressed = true;
        let due = first
            || s.last_suppress_tick
                .is_none_or(|t| now.saturating_duration_since(t) >= SUPPRESS_EVERY);
        if due {
            s.last_suppress_tick = Some(now);
        }
        due
    });
    if do_suppress {
        world::set_create_random_cops(m, false);
        world::cancel_police_reports(m);
    }
    let player = game::player_ped(m);
    if let Some(p) = player {
        let _ = world::suppress_crime_this_frame(m, p, 0, 0, 0, 0);
    }
    refresh_against_view(view, now);

    let cleanup_due = with(|s| {
        if s.last_cleanup
            .is_some_and(|t| now.saturating_duration_since(t) < CLEANUP_EVERY)
        {
            return false;
        }
        s.last_cleanup = Some(now);
        true
    });
    if !cleanup_due {
        return;
    }

    let mut retired = 0usize;
    if let Some(peds) = crate::pool::peds() {
        for ped in peds {
            if retired >= MAX_CLEANUP_PER_SCAN {
                break;
            }
            if Some(ped) == player
                || puppets::is_puppet(ped)
                || puppets::retired(ped)
                || crate::skin::is_own(ped)
                || objects::is_object(ped)
                || crate::is_ours(ped)
                || crate::npcs::is_shared(ped)
                || is_shared(ped)
                || !world::exists(m, ped)
                || !world::non_mission_entity(m, ped)
                || !world::population_type(m, ped).is_some_and(|pt| pt < 7)
                || !is_law_ped(m, ped)
            {
                continue;
            }
            let (Some(model), Some(pos)) = (world::model_of(m, ped), game::coords(m, ped)) else {
                continue;
            };
            if puppets::pending_player_ped(ped, model, pos) {
                continue;
            }
            m.call(
                n::SET_ENTITY_AS_MISSION_ENTITY,
                &Args::new().guid(ped).bool(true).bool(true),
            );
            puppets::retire_law_ped(m, ped);
            retired += 1;
        }
    }
    if retired < MAX_CLEANUP_PER_SCAN
        && let Some(vehicles) = crate::pool::vehicles()
    {
        for veh in vehicles {
            if retired >= MAX_CLEANUP_PER_SCAN {
                break;
            }
            if puppets::is_puppet(veh)
                || puppets::retired(veh)
                || puppets::verifying_car(veh)
                || objects::is_object(veh)
                || !objects::private_car(view, veh)
                || crate::is_ours(veh)
                || parked::protected_car(veh)
                || parked::pending_car(veh)
                || is_shared(veh)
                || !world::exists(m, veh)
                || !world::non_mission_entity(m, veh)
                || vehicle_has_player(m, veh, player)
                || !puppets::car_is_clear(m, veh)
                || !is_law_vehicle(m, veh)
            {
                continue;
            }
            let (Some(model), Some(pos)) = (world::model_of(m, veh), game::coords(m, veh)) else {
                continue;
            };
            if puppets::possible_copy(veh, model, pos) {
                continue;
            }
            crate::npcs::delete_car(m, veh);
            retired += 1;
        }
    }
    if retired > 0 {
        with(|s| s.retired = s.retired.saturating_add(retired as u32));
    }
}

fn finite_v3(v: Vector3) -> bool {
    [v.x, v.y, v.z].iter().all(|c| c.is_finite())
}

fn ped_state(
    m: &Mod,
    view: &View,
    ped: Guid,
    local_player: Option<Guid>,
    seq: u32,
    time: u32,
    shot_latched: bool,
) -> Option<(PlayerState, bool, bool)> {
    let ped_pos = game::coords(m, ped).filter(|&v| finite_v3(v))?;
    let dead = world::is_dead(m, ped);
    let health = if dead {
        0
    } else {
        world::health(m, ped)
            .unwrap_or(0)
            .clamp(0, i32::from(i16::MAX)) as i16
    };
    let model = world::model_of(m, ped).unwrap_or(0);
    let weapon = world::weapon(m, ped);

    let mut f = 0u16;
    let mut s = PlayerState {
        seq,
        time,
        pos: [ped_pos.x, ped_pos.y, ped_pos.z],
        heading: world::heading(m, ped).unwrap_or(0.0),
        speed: world::speed(m, ped),
        health,
        weapon,
        model,
        seat: NO_SEAT,
        ..PlayerState::default()
    };

    let mut in_vehicle = false;
    if let Some(veh) = world::vehicle_of(m, ped)
        && let Some(seat) = world::seat_of(m, ped, veh)
    {
        in_vehicle = true;
        let veh_pos = game::coords(m, veh)
            .filter(|&v| finite_v3(v))
            .unwrap_or(ped_pos);
        let veh_vel = world::velocity(m, veh);
        let veh_model = world::model_of(m, veh).unwrap_or(0);
        s.pos = [veh_pos.x, veh_pos.y, veh_pos.z];
        s.heading = world::heading(m, veh).unwrap_or(s.heading);
        s.speed = world::speed(m, veh);
        s.velocity = [veh_vel.x, veh_vel.y, veh_vel.z];
        s.vehicle = veh_model;
        s.seat = seat;
        s.seat_parent =
            objects::object_id_for_vehicle(veh).unwrap_or(larp_net::UNRESOLVED_SEAT_PARENT);
        f |= flags::IN_VEHICLE;
        if seat == -1 {
            f |= flags::DRIVER;
            if world::engine_running(m, veh) {
                f |= flags::ENGINE;
            }
        }
        if let Some(r) = world::rotation(m, veh) {
            (s.pitch, s.roll) = (r.x, r.y);
            if crate::flight::flies(m, veh_model) {
                s.heading = r.z.rem_euclid(360.0);
            }
        }
    } else {
        let vel = world::velocity(m, ped);
        s.velocity = [vel.x, vel.y, vel.z];
        f |= world::move_flags(m, ped);
        if world::is_crouching(m, ped) {
            f |= flags::CROUCHING;
        }
    }

    if world::is_ragdoll(m, ped) {
        f |= flags::RAGDOLL;
    }

    let in_combat = !dead && world::in_combat(m, ped);
    let driveby = !dead && in_vehicle && world::is_doing_driveby(m, ped);
    let shooting = !dead && shot_latched;
    let in_cover = !dead && !in_vehicle && world::is_going_into_cover(m, ped);

    if !dead && world::is_reloading(m, ped) {
        f |= flags::RELOADING;
    }

    let target_guid = if !dead && (in_combat || shooting || driveby) {
        world::current_target(m, ped)
    } else {
        None
    };
    let target_player = resolve_player_target(target_guid, local_player, view.id).unwrap_or(0);

    let armed = weapon != 0 && weapon != world::UNARMED;
    if shooting {
        f |= flags::SHOOTING | flags::AIMING;
    } else if (in_combat && (target_guid.is_some() || armed)) || driveby {
        f |= flags::AIMING;
    }

    if f & (flags::AIMING | flags::SHOOTING) != 0 {
        if let Some(tc) = target_guid
            .and_then(|tg| game::coords(m, tg))
            .filter(|&tc| finite_v3(tc) && (tc.z + 0.5).is_finite())
        {
            s.aim = [tc.x, tc.y, tc.z + 0.5];
        } else if let Some(fwd) = world::forward_vector(m, ped) {
            let aim = [
                ped_pos.x + fwd.x * FALLBACK_AIM_DIST,
                ped_pos.y + fwd.y * FALLBACK_AIM_DIST,
                ped_pos.z + fwd.z * FALLBACK_AIM_DIST,
            ];
            if aim.iter().all(|v| v.is_finite()) {
                s.aim = aim;
            }
        }
    }

    if dead {
        f |= flags::DEAD;
    }
    s.flags = f;

    let active_combat = in_combat || shooting || driveby;
    if active_combat {
        let mut cflags = combat_flags::IN_COMBAT;
        if in_vehicle {
            cflags |= combat_flags::VEHICLE_COMBAT;
        }
        if in_cover {
            cflags |= combat_flags::IN_COVER;
        }
        s.combat = Some(CombatState {
            flags: cflags,
            target: target_player,
        });
    }

    Some((s, active_combat, in_vehicle))
}

fn tick_owner(m: &Mod, client: &Client, view: &View, me: u32, now: Instant) {
    unsuppress(m);
    let Some(player) = game::player_ped(m) else {
        return;
    };
    let Some(here) = game::coords(m, player) else {
        return;
    };

    // 1. Bind acknowledged ped shares & take over handed-off law peds.
    let ours: Vec<(u32, u32)> = view
        .objects
        .values()
        .filter(|o| o.kind == ObjectKind::Ped && o.is_law() && o.owner == me)
        .map(|o| (o.id, o.tag))
        .collect();

    for &(id, tag) in &ours {
        if with(|s| s.mine_peds.contains_key(&id)) {
            continue;
        }
        let retry_remove = with(|s| {
            let Some(&at) = s.ped_remove_requested.get(&id) else {
                return None;
            };
            if now.saturating_duration_since(at) < REMOVE_RETRY {
                Some(false)
            } else {
                s.ped_remove_requested.insert(id, now);
                Some(true)
            }
        });
        if let Some(send) = retry_remove {
            if send {
                client.remove_object(id);
            }
            continue;
        }
        let object = &view.objects[&id];
        let known = puppets::known_npc(id);
        let pending = with(|s| s.pending_peds.get(&tag).copied());
        let candidate = pending.filter(|(_, _, model, pos)| {
            puppets::ped_identity::original_share(
                tag,
                known,
                *model,
                *pos,
                object.model,
                object.pos,
            )
        });
        if let Some((guid, _, _, _)) = candidate {
            match world::existence(m, guid) {
                Some(false) => {
                    with(|s| {
                        s.pending_peds.remove(&tag);
                        s.ped_remove_requested.insert(id, now);
                    });
                    client.remove_object(id);
                    continue;
                }
                None => continue,
                Some(true) => {}
            }
            let Some(actual) = world::model_of(m, guid) else {
                continue;
            };
            if actual == 0 {
                continue;
            }
            if actual != object.model {
                with(|s| {
                    s.pending_peds.remove(&tag);
                    s.ped_remove_requested.insert(id, now);
                });
                client.remove_object(id);
                continue;
            }
            with(|s| {
                s.pending_peds.remove(&tag);
                s.handoff_wait.remove(&id);
                s.mine_peds.insert(id, MineLawPed::new(guid, actual));
            });
            continue;
        }

        // Handed to us: wait up to HANDOFF_WAIT while the remote replica streams in
        // (Slot::Asked or not yet present) before giving up and removing it.
        let ready_clone = known
            && puppets::bound_npc_guids()
                .iter()
                .any(|&(oid, _, _)| oid == id);
        if !ready_clone {
            let expired = with(|s| {
                let since = *s.handoff_wait.entry(id).or_insert(now);
                now.saturating_duration_since(since) >= HANDOFF_WAIT
            });
            if expired {
                let (_, made) = if known {
                    puppets::take_npc(m, id)
                } else {
                    (None, None)
                };
                if let Some(car) = made {
                    puppets::retire_car(m, car);
                }
                with(|s| {
                    s.handoff_wait.remove(&id);
                    s.ped_remove_requested.insert(id, now);
                });
                client.remove_object(id);
            }
            continue;
        }

        // Adopt the bound remote clone, restore COP rel-group, and resume combat on foot.
        let (ped, made) = puppets::take_npc(m, id);
        match ped {
            Some(guid)
                if world::existence(m, guid) == Some(true)
                    && world::model_of(m, guid) == Some(object.model)
                    && guid != player
                    && !crate::skin::is_own(guid) =>
            {
                m.call(
                    n::FREEZE_ENTITY_POSITION,
                    &Args::new().guid(guid).bool(false),
                );
                world::block_events(m, guid, false);
                world::set_rel_group(m, guid, world::REL_GROUP_COP);
                if world::can_take_task(m, guid) {
                    world::end_tasks(m, guid);
                    // Re-task both on-foot and in-vehicle officers so a cruiser
                    // handed off mid-pursuit resumes chasing/shooting instead of idling.
                    world::task_combat_hated_targets(m, guid, 120.0);
                }
                if let Some(car) = made {
                    world::release(m, car);
                }
                world::release(m, guid);
                with(|s| {
                    s.handoff_wait.remove(&id);
                    s.mine_peds.insert(id, MineLawPed::new(guid, object.model));
                    s.taken = s.taken.saturating_add(1);
                });
                m.log(&format!(
                    "law: object {id} handed to us; officer resumes combat"
                ));
            }
            _ => {
                if let Some(car) = made {
                    puppets::retire_car(m, car);
                }
                with(|s| {
                    s.handoff_wait.remove(&id);
                    s.ped_remove_requested.insert(id, now);
                });
                client.remove_object(id);
            }
        }
    }

    refresh_against_view(view, now);

    // 2. Verify owned law peds, latch gunfire after existence/model/life checks,
    // publish states on a carried deadline, and retire missing, reused, dead > 15 s,
    // or far > 280 m peds.
    let snapshot: Vec<_> = with(|s| {
        s.mine_peds
            .iter()
            .map(|(id, x)| {
                (
                    *id,
                    x.guid,
                    x.model,
                    x.next_send,
                    x.dead_since,
                    x.remove_requested,
                    x.shot_latched,
                    x.in_combat,
                    x.in_vehicle,
                )
            })
            .collect()
    });
    let request_remove = |id: u32| {
        if with(|s| s.mine_peds.get_mut(&id).is_some_and(|x| x.ask_remove(now))) {
            client.remove_object(id);
        }
    };
    for (
        id,
        guid,
        model,
        next_send,
        dead_since,
        removing,
        mut shot_latched,
        was_combat,
        was_vehicle,
    ) in snapshot
    {
        if removing.is_some() {
            request_remove(id);
            continue;
        }
        match world::existence(m, guid) {
            Some(false) => {
                request_remove(id);
                continue;
            }
            None => continue,
            Some(true) => {}
        }
        match world::model_of(m, guid) {
            None | Some(0) => continue,
            Some(actual) if actual != model => {
                request_remove(id);
                continue;
            }
            Some(_) => {}
        }
        let Some(at) = game::coords(m, guid) else {
            continue;
        };
        let dead = world::is_dead(m, guid);
        if dead && dead_since.is_none() {
            with(|s| {
                if let Some(x) = s.mine_peds.get_mut(&id) {
                    x.dead_since = Some(now);
                }
            });
        }
        let stale_dead =
            dead && dead_since.is_some_and(|t| now.saturating_duration_since(t) > DEAD_KEEP);
        let far = far_from_everyone(at, here, view, me, now);
        if stale_dead || far {
            request_remove(id);
            continue;
        }

        if !dead && world::is_ped_shooting(m, guid) {
            shot_latched = true;
            with(|s| {
                if let Some(x) = s.mine_peds.get_mut(&id) {
                    x.observe_shooting(true);
                }
            });
        }

        let was_fast = was_combat || was_vehicle;
        let due = next_send.is_none_or(|deadline| now >= deadline) || (shot_latched && !was_fast);
        if due {
            let seq = with(|s| {
                s.seq = s.seq.wrapping_add(1);
                s.seq
            });
            if let Some((state, in_combat, in_vehicle)) = ped_state(
                m,
                view,
                guid,
                Some(player),
                seq,
                crate::net::sample_clock(),
                shot_latched,
            ) {
                client.send_object_state(id, state);
                let next_period = if in_combat || in_vehicle {
                    SEND_ACTIVE_EVERY
                } else {
                    SEND_IDLE_EVERY
                };
                with(|s| {
                    if let Some(x) = s.mine_peds.get_mut(&id) {
                        let _ = x.take_shot();
                        x.next_send = Some(advance_deadline(x.next_send, now, next_period));
                        x.in_combat = in_combat;
                        x.in_vehicle = in_vehicle;
                    }
                });
            }
        }
    }

    // 3. Two-phase discovery scan every 250 ms: vehicles first, officers second.
    let scan_due = with(|s| {
        if s.last_scan
            .is_some_and(|t| now.saturating_duration_since(t) < SCAN_EVERY)
        {
            return false;
        }
        s.last_scan = Some(now);
        true
    });
    if !scan_due {
        return;
    }

    // Retire owned law vehicles that moved > 280 m from every player (when unoccupied by players).
    let owned_vehs: Vec<(u32, [f32; 3])> = view
        .objects
        .values()
        .filter(|o| o.kind == ObjectKind::Vehicle && o.is_law() && o.owner == me)
        .map(|o| {
            (
                o.id,
                view.object_states.get(&o.id).map_or(o.pos, |s| s.0.pos),
            )
        })
        .collect();
    for &(id, p) in &owned_vehs {
        let Some(veh) = objects::seat_vehicle(id) else {
            continue;
        };
        if world::existence(m, veh) != Some(true) || vehicle_has_player(m, veh, Some(player)) {
            continue;
        }
        let at = game::coords(m, veh).unwrap_or(Vector3::new(p[0], p[1], p[2]));
        if far_from_everyone(at, here, view, me, now) {
            let ask = with(|s| {
                if s.veh_remove_requested
                    .get(&id)
                    .is_some_and(|t| now.saturating_duration_since(*t) < REMOVE_RETRY)
                {
                    return false;
                }
                s.veh_remove_requested.insert(id, now);
                true
            });
            if ask {
                client.remove_object(id);
            }
        }
    }

    let primary_target = view.law_involved.first().copied().or(Some(me));

    // Phase 1: Law vehicles (within 280 m, cap MAX_LAW_VEHICLES_EACH, max 4 new/scan).
    let mut veh_count = owned_vehs.len() + with(|s| s.pending_vehicles.len());
    let mut new_vehs = 0usize;
    if veh_count < MAX_LAW_VEHICLES_EACH
        && let Some(all_vehs) = crate::pool::vehicles()
    {
        let mut candidates: Vec<(f32, Guid, Vector3)> = all_vehs
            .into_iter()
            .filter_map(|g| {
                let c = game::coords(m, g)?;
                let d = c.distance(here);
                (d.is_finite() && d <= VEHICLE_SHARE_RADIUS).then_some((d, g, c))
            })
            .collect();
        candidates.sort_by(|a, b| a.0.total_cmp(&b.0));

        for (_, veh, c) in candidates {
            if veh_count >= MAX_LAW_VEHICLES_EACH || new_vehs >= MAX_NEW_VEHICLES_PER_SCAN {
                break;
            }
            if objects::is_object(veh)
                || !objects::private_car(view, veh)
                || puppets::is_puppet(veh)
                || puppets::retired(veh)
                || puppets::verifying_car(veh)
                || crate::is_ours(veh)
                || parked::protected_car(veh)
                || parked::pending_car(veh)
                || is_shared(veh)
                || !world::exists(m, veh)
                || !world::non_mission_entity(m, veh)
                || vehicle_has_player(m, veh, Some(player))
                || !is_law_vehicle(m, veh)
            {
                continue;
            }
            let Some(model) = world::model_of(m, veh).filter(|&mo| mo != 0) else {
                continue;
            };
            if puppets::possible_copy(veh, model, c) {
                continue;
            }
            let heading = world::heading(m, veh).unwrap_or(0.0);
            let pos = [c.x, c.y, c.z];
            let mut lflags = law_flags::VEHICLE;
            if crate::flight::flies(m, model) {
                lflags |= law_flags::AIR;
            }
            let tag = with(|s| {
                let tag = next_law_tag(&mut s.next_veh_tag);
                s.pending_vehicles.insert(tag, (veh, now, model, pos));
                s.vehicles_shared = s.vehicles_shared.saturating_add(1);
                tag
            });
            client.share_law(
                ObjectKind::Vehicle,
                model,
                pos,
                heading,
                tag,
                LawUnit {
                    wanted_tier: view.law_cluster_level,
                    target: primary_target,
                    flags: lflags,
                    source: None,
                },
            );
            veh_count += 1;
            new_vehs += 1;
        }
    }

    // Phase 2: Law officers (within 220 m, cap MAX_LAW_PEDS_EACH, max 6 new/scan).
    let mut ped_count = with(|s| s.mine_peds.len() + s.pending_peds.len());
    let mut new_peds = 0usize;
    if ped_count < MAX_LAW_PEDS_EACH
        && let Some(all_peds) = crate::pool::peds()
    {
        let mut candidates: Vec<(f32, Guid, Vector3)> = all_peds
            .into_iter()
            .filter_map(|g| {
                let c = game::coords(m, g)?;
                let d = c.distance(here);
                (d.is_finite() && d <= PED_SHARE_RADIUS).then_some((d, g, c))
            })
            .collect();
        candidates.sort_by(|a, b| a.0.total_cmp(&b.0));

        for (_, ped, c) in candidates {
            if ped_count >= MAX_LAW_PEDS_EACH || new_peds >= MAX_NEW_PEDS_PER_SCAN {
                break;
            }
            if ped == player
                || puppets::is_puppet(ped)
                || puppets::retired(ped)
                || crate::skin::is_own(ped)
                || objects::is_object(ped)
                || crate::is_ours(ped)
                || crate::npcs::is_shared(ped)
                || is_shared(ped)
                || !world::exists(m, ped)
                || !world::non_mission_entity(m, ped)
                || !world::population_type(m, ped).is_some_and(|pt| pt < 7)
                || world::is_dead(m, ped)
                || !is_law_ped(m, ped)
            {
                continue;
            }
            let Some(model) = world::model_of(m, ped).filter(|&mo| mo != 0) else {
                continue;
            };
            if puppets::pending_player_ped(ped, model, c) {
                continue;
            }
            let heading = world::heading(m, ped).unwrap_or(0.0);
            let pos = [c.x, c.y, c.z];
            let mut lflags = 0u8;
            if world::in_combat(m, ped) {
                lflags |= law_flags::IN_COMBAT;
            }
            if is_tactical_ped_model(model) {
                lflags |= law_flags::TACTICAL;
            }
            if let Some(veh) = world::vehicle_of(m, ped)
                && world::model_of(m, veh).is_some_and(|vm| crate::flight::flies(m, vm))
            {
                lflags |= law_flags::AIR;
            }
            let target =
                resolve_player_target(world::current_target(m, ped), Some(player), view.id)
                    .or(primary_target);
            let tag = with(|s| {
                let tag = next_law_tag(&mut s.next_ped_tag);
                s.pending_peds.insert(tag, (ped, now, model, pos));
                s.peds_shared = s.peds_shared.saturating_add(1);
                tag
            });
            client.share_law(
                ObjectKind::Ped,
                model,
                pos,
                heading,
                tag,
                LawUnit {
                    wanted_tier: view.law_cluster_level,
                    target,
                    flags: lflags,
                    source: None,
                },
            );
            ped_count += 1;
            new_peds += 1;
        }
    }
}

/// Every connected tick: drives the owner/follower/idle law-sync coordinator.
pub fn tick(m: &Mod, client: &Client, view: &View) {
    let active = view
        .world_now()
        .is_some_and(|w| w.effective_wanted_with(view.mod_bits))
        && crate::story::free(m)
        && crate::race::current_lock().is_none()
        && (view.mod_bits & larp_net::world::LAW_SYNC != 0);
    if !active {
        LAW_ACTIVE.store(false, Ordering::Relaxed);
        unsuppress(m);
        if crate::race::current_lock().is_some() {
            let owned_ids: Vec<u32> = with(|s| s.mine_peds.keys().copied().collect());
            for id in owned_ids {
                client.remove_object(id);
            }
        }
        with(|s| {
            if !s.mine_peds.is_empty()
                || !s.pending_peds.is_empty()
                || !s.pending_vehicles.is_empty()
                || !s.owned_vehicles.is_empty()
                || !s.handoff_wait.is_empty()
                || !s.ped_remove_requested.is_empty()
            {
                s.clear_session();
            }
        });
        return;
    }
    if !world::screen_faded_in(m) {
        LAW_ACTIVE.store(false, Ordering::Relaxed);
        return;
    }
    let now = Instant::now();
    match (view.law_owner, view.id) {
        (Some(owner), Some(me)) if owner != me => {
            LAW_ACTIVE.store(true, Ordering::Relaxed);
            tick_follower(m, view, now);
        }
        (Some(owner), Some(me)) if owner == me => {
            LAW_ACTIVE.store(true, Ordering::Relaxed);
            tick_owner(m, client, view, me, now);
        }
        _ => {
            LAW_ACTIVE.store(false, Ordering::Relaxed);
            unsuppress(m);
            refresh_against_view(view, now);
        }
    }
}

/// Status summary appended to `mod sixm fights` when `wanted` is enabled.
pub fn report(view: Option<&View>) -> String {
    let Some(view) = view else {
        return "law: not connected".into();
    };
    if view.mod_bits & larp_net::world::LAW_SYNC == 0 {
        return "law: sync off (server does not advertise LAW_SYNC)".into();
    }
    let role = match (view.law_owner, view.id) {
        (Some(o), Some(me)) if o == me => "owner".to_owned(),
        (Some(o), _) => format!("follower (owner #{o})"),
        (None, _) => "idle".to_owned(),
    };
    let (mut owned_vehs, mut remote_peds, mut remote_vehs) = (0usize, 0usize, 0usize);
    for o in view.objects.values().filter(|o| o.is_law()) {
        let ours = Some(o.owner) == view.id;
        match (o.kind, ours) {
            (ObjectKind::Vehicle, true) => owned_vehs += 1,
            (ObjectKind::Vehicle, false) => remote_vehs += 1,
            (ObjectKind::Ped, false) => remote_peds += 1,
            (ObjectKind::Ped, true) => {}
        }
    }
    with(|s| {
        format!(
            "law: {role} (tier {}, {} involved); mine {} peds ({} pending), {owned_vehs} vehicles ({} pending); remote {remote_peds} peds, {remote_vehs} vehicles; total shared {} peds / {} vehicles, {} taken, {} retired",
            view.law_cluster_level,
            view.law_involved.len(),
            s.mine_peds.len(),
            s.pending_peds.len(),
            s.pending_vehicles.len(),
            s.peds_shared,
            s.vehicles_shared,
            s.taken,
            s.retired,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn law_ped_models_table_is_sorted_unique_and_matches_known_officers() {
        assert_eq!(LAW_PED_MODELS.len(), 111);
        for pair in LAW_PED_MODELS.windows(2) {
            assert!(
                pair[0] < pair[1],
                "LAW_PED_MODELS must be strictly sorted and unique: {:016x} >= {:016x}",
                pair[0],
                pair[1]
            );
        }
        // Known officers across dispatch, SWAT, ranger, heli, boat, bike:
        for known in [
            0x2f9b_b2c2_bf20_d0c8, // ci_up_mmcops_f_00
            0xe309_3586_4a8f_db5a, // s_m_x_aa_armoredswat_00
            0xa562_4d7f_943b_f2d0, // s_m_x_aa_parkranger_00
            0x7d20_4229_0c62_83ef, // s_m_x_vc_policehelicopter_00
            0x5eaa_8db4_e0d4_c9eb, // s_f_x_ab_policeboat_00
            0x72c8_f878_30f7_2363, // s_m_x_vd_policebike_00
            0xbc5f_27fd_146c_4dc7, // s_m_x_ws_policedispatch_00
        ] {
            assert!(is_law_ped_model(known), "expected law model {known:016x}");
        }
        // Protagonists, gangs, zero, and player fallback must not match:
        for non_law in [
            0,
            world::PLAYER_MODEL_FALLBACK,
            0x682f_7549_0eda_43fb, // ag_beu_player01_m_00
            0xbd77_0653_8568_67a6, // g_f_m_cashcity_00
        ] {
            assert!(
                !is_law_ped_model(non_law),
                "unexpected law match {non_law:016x}"
            );
        }
    }

    #[test]
    fn shot_latch_captures_single_frame_gunfire_until_publish() {
        let mut ped = MineLawPed::new(Guid { low: 7, high: 1 }, 0x1234);
        assert!(!ped.shot_latched);
        // Idle frame: stays unlatched.
        ped.observe_shooting(false);
        assert!(!ped.shot_latched);
        // Single firing frame latches true even when subsequent frames are false.
        ped.observe_shooting(true);
        ped.observe_shooting(false);
        ped.observe_shooting(false);
        assert!(ped.shot_latched);
        // Publish consumes the latch once, resetting it for the next interval.
        assert!(ped.take_shot());
        assert!(!ped.shot_latched);
        assert!(!ped.take_shot());
    }

    #[test]
    fn carried_deadline_maintains_20hz_and_resets_after_stall() {
        let t0 = Instant::now();
        let period = SEND_ACTIVE_EVERY; // 50 ms
        // First send schedules one period out.
        let mut next = advance_deadline(None, t0, period);
        assert_eq!(next, t0 + period);
        // On-time / slightly late 60 FPS frame (66 ms >= 50 ms, lag 16 ms < 50 ms) carries
        // the deadline forward from `due` (100 ms), avoiding 15 Hz frame-time drift.
        next = advance_deadline(Some(next), t0 + Duration::from_millis(66), period);
        assert_eq!(next, t0 + period * 2);
        // Next frame at 100 ms advances cleanly to 150 ms.
        next = advance_deadline(Some(next), t0 + Duration::from_millis(100), period);
        assert_eq!(next, t0 + period * 3);
        // Long stall (lag >= period) resets from `now` instead of bursting catch-up sends.
        let stalled = t0 + Duration::from_millis(500);
        next = advance_deadline(Some(next), stalled, period);
        assert_eq!(next, stalled + period);
        // Early immediate send (e.g., idle -> gunshot) resets from `now`.
        let early = stalled + Duration::from_millis(10);
        next = advance_deadline(Some(next), early, period);
        assert_eq!(next, early + period);
    }

    #[test]
    fn client_law_unit_construction_leaves_source_none() {
        let unit = LawUnit {
            wanted_tier: 3,
            target: Some(42),
            flags: law_flags::IN_COMBAT | law_flags::TACTICAL,
            source: None,
        };
        assert_eq!(unit.wanted_tier, 3);
        assert_eq!(unit.target, Some(42));
        assert_eq!(unit.flags, law_flags::IN_COMBAT | law_flags::TACTICAL);
        assert_eq!(unit.source, None);
    }

    #[test]
    fn seat_player_scan_covers_all_16_seats_and_fails_closed() {
        let player = Guid { low: 9, high: 1 };
        let cop = Guid { low: 10, high: 1 };
        // Unreadable or negative passenger count fails closed.
        assert!(seats_have_player(None, |_| Some(None), |_| false));
        assert!(seats_have_player(Some(-1), |_| Some(None), |_| false));
        // Unreadable seat native in a rear seat fails closed.
        assert!(seats_have_player(
            Some(7),
            |s| if s == 6 { None } else { Some(None) },
            |_| false,
        ));
        // Player seated in the 16th seat (index 14, max_pass = 15) is detected.
        assert!(seats_have_player(
            Some(15),
            |s| Some((s == 14).then_some(player)),
            |g| g == player,
        ));
        // Full 8-seat SWAT van with only cops and empty seats reports false.
        assert!(!seats_have_player(
            Some(7),
            |s| Some(if s <= 1 { Some(cop) } else { None }),
            |g| g == player,
        ));
    }

    #[test]
    fn law_tag_allocation_sets_law_bit_and_never_parked_bit() {
        let mut counter = 0u32;
        for expected in 1..=8u32 {
            let tag = next_law_tag(&mut counter);
            assert_eq!(tag, expected | LAW_TAG);
            assert_ne!(tag & LAW_TAG, 0);
            assert_eq!(tag & PARKED_TAG, 0);
        }
        // Wrapping past the 30-bit sequence space skips 0 and never touches PARKED_TAG.
        counter = TAG_MASK;
        let wrapped = next_law_tag(&mut counter);
        assert_eq!(wrapped, 1 | LAW_TAG);
        assert_ne!(wrapped & LAW_TAG, 0);
        assert_eq!(wrapped & PARKED_TAG, 0);

        // High bits pre-populated in counter are masked off cleanly.
        counter = u32::MAX;
        let sanitized = next_law_tag(&mut counter);
        assert_eq!(sanitized, 1 | LAW_TAG);
        assert_ne!(sanitized & LAW_TAG, 0);
        assert_eq!(sanitized & PARKED_TAG, 0);
    }

    #[test]
    fn claim_match_requires_exact_model_and_position() {
        let pos = [120.5, -340.25, 14.0];
        assert!(matches_claim(0x1234, pos, 0x1234, pos));
        assert!(!matches_claim(0, pos, 0, pos));
        assert!(!matches_claim(0x1234, pos, 0x5678, pos));
        assert!(!matches_claim(0x1234, pos, 0x1234, [120.5, -340.25, 14.1]));
        assert!(!matches_claim(
            0x1234,
            [f32::NAN, 0.0, 0.0],
            0x1234,
            [f32::NAN, 0.0, 0.0]
        ));
    }

    #[test]
    fn class_cache_respects_ttl_and_max_bound() {
        let mut map = HashMap::new();
        let t0 = Instant::now();
        let g = |i: u64| Guid { low: i, high: 1 };

        ClassCache::put(&mut map, g(1), true, PED_CLASS_TTL, t0);
        assert_eq!(
            ClassCache::get(&map, g(1), PED_CLASS_TTL, t0 + Duration::from_secs(1)),
            Some(true)
        );
        assert_eq!(
            ClassCache::get(&map, g(1), PED_CLASS_TTL, t0 + PED_CLASS_TTL),
            None
        );

        for i in 1..=(CLASS_CACHE_MAX as u64 + 64) {
            ClassCache::put(
                &mut map,
                g(i),
                i % 2 == 0,
                PED_CLASS_TTL,
                t0 + Duration::from_millis(i),
            );
        }
        assert!(map.len() <= CLASS_CACHE_MAX);
    }
}
