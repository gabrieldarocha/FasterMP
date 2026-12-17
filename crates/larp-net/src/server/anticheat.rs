//! Server-side god mode detection.
//!
//! Compares PvP impacts relayed to each player against the health, armour, and
//! death states that player reports back. Catches external mod menus
//! (invincibility/damage-proof toggles, auto-heal loops) and memory editors on
//! unmodified clients without a client update. A custom client that falsifies
//! its own reported health/armour states can still bypass this check.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::proto::{PlayerState, ServerMsg, flags};

/// Reason shown to the kicked player.
pub const KICK_REASON: &str = "god mode detected";

/// Enforcement mode for server-side god mode anticheat.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum AnticheatMode {
    #[default]
    Off = 0,
    Log = 1,
    Kick = 2,
}

impl AnticheatMode {
    pub fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::Log,
            2 => Self::Kick,
            _ => Self::Off,
        }
    }

    pub fn is_enabled(self) -> bool {
        self != Self::Off
    }

    pub fn kicks(self) -> bool {
        self == Self::Kick
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Log => "log",
            Self::Kick => "kick",
        }
    }
}

/// Public chat announcement broadcast when anticheat kicks `name` for god mode.
pub fn announcement(name: &str) -> ServerMsg {
    let safe: String = name
        .chars()
        .filter(|c| !c.is_control() && !matches!(*c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .take(32)
        .collect();
    let who = if safe.trim().is_empty() { "player" } else { safe.trim() };
    ServerMsg::Event {
        name: "chat:add".into(),
        args: vec![serde_json::json!({
            "kind": "server",
            "text": format!("{who} was kicked by anticheat for god mode"),
        })],
    }
}

/// Ignore impacts right after joining while the player's ped finishes loading.
const JOIN_GRACE: Duration = Duration::from_secs(2);
/// Ignore impacts right after respawning (in-flight hits from before death).
const RESPAWN_GRACE: Duration = Duration::from_secs(3);
/// Ignore impacts right after a resource releases an exemption.
const EXEMPT_GRACE: Duration = Duration::from_secs(2);
/// Ignore upward health jumps right after a server resource reports a heal.
const HEAL_GRACE: Duration = Duration::from_secs(3);
/// Minimum and maximum time given for a relayed impact to show up in a state.
const SETTLE_MIN: Duration = Duration::from_millis(600);
const SETTLE_MAX: Duration = Duration::from_secs(3);
/// Extra margin on top of `2 * rtt` for frame time and datagram cadence.
const SETTLE_MARGIN: Duration = Duration::from_millis(450);
/// A gap longer than this between states looks like a client freeze/stall:
/// push pending impacts' settlement deadlines back instead of faulting lag.
const STALL_GAP: Duration = Duration::from_secs(2);
/// Rolling window for settled PvP hits and observed health changes.
const WINDOW: Duration = Duration::from_secs(15);
/// Tolerance before the earliest settled hit when counting observed HP loss.
const LOSS_LEAD: Duration = Duration::from_millis(500);
/// Per-player cooldown between logged triggers in log-only mode.
const TRIGGER_LOG_COOLDOWN: Duration = Duration::from_secs(5);
/// Per-player cooldown between logged near-misses.
const NEAR_MISS_COOLDOWN: Duration = Duration::from_secs(10);

/// Ignore tiny scratches that natural regeneration or rounding can hide.
const MIN_HIT_DAMAGE: i32 = 5;
/// Cap how much one hit can count toward the window so one freak hit cannot
/// trip the detector on its own.
const MAX_SINGLE_HIT_CREDIT: i32 = 100;

/// Invincibility / frozen-HP thresholds.
/// GTA VI bullets commonly hit for 10-17 HP, so 3+ hits totaling >=40 dmg over
/// >=600 ms kicks within ~1-2 seconds without tripping on single-frame bursts.
const INVINCIBLE_MIN_HITS: usize = 3;
const INVINCIBLE_MIN_SPAN: Duration = Duration::from_millis(600);
const INVINCIBLE_MIN_DAMAGE: i32 = 40;
/// Near-miss thresholds (over half the trigger thresholds) for telemetry.
const INVINCIBLE_NEAR_HITS: usize = 2;
const INVINCIBLE_NEAR_SPAN: Duration = Duration::from_millis(300);
const INVINCIBLE_NEAR_DAMAGE: i32 = 20;

/// Combat auto-heal / heal-spam thresholds (evaluated separately for HP and
/// armour refills while the player stays alive).
const AUTO_HEAL_MIN_HITS: usize = 4;
const AUTO_HEAL_MIN_SPAN: Duration = Duration::from_millis(1200);
const AUTO_HEAL_MIN_DAMAGE: i32 = 160;
const AUTO_HEAL_MIN_GAIN: i32 = 120;
/// Minimum single-tick upward jump counted as a discrete combat refill
/// (filters out slow +1 HP natural regeneration ticks).
const AUTO_HEAL_REFILL_STEP: i32 = 10;
/// Minimum HP/s gain rate required for a discrete HP jump to count as a
/// combat refill (filters out natural regeneration coalesced across dropped
/// or delayed state datagrams).
const AUTO_HEAL_MIN_HP_RATE_PER_SEC: i64 = 100;
/// Floor on the inter-state gap used in gain-rate checks so bursty UDP
/// delivery does not divide by a near-zero interval.
const AUTO_HEAL_RATE_MIN_GAP_MS: u64 = 50;
/// Most the sender's clock (`PlayerState::time`) may lengthen the server's own
/// arrival gap in gain-rate checks. Enough to undo the jitter of a late
/// datagram followed by an on-time one, but bounded so a modified client cannot
/// hide an instant refill behind a claimed long interval.
const AUTO_HEAL_MAX_JITTER_CREDIT_MS: u64 = 200;
/// Sender-clock steps above this are not used as a gap (a freeze or a jump).
const AUTO_HEAL_MAX_CLIENT_CLOCK_DELTA_MS: u32 = 5_000;
/// How far the sender's clock may run ahead of the server's clock since the
/// anchor (first timed state after join, death, respawn or exemption) before
/// its gaps are ignored and the server's arrival gap is used alone.
const CLIENT_CLOCK_AHEAD_TOLERANCE_MS: u64 = 250;
/// Minimum combat stalls (`> STALL_GAP` while PvP impacts are pending) within
/// `WINDOW` before logging a dedicated `stall_pattern` near-miss signal.
const STALL_PATTERN_MIN_STALLS: usize = 3;
/// Require at least three refills on the same track (HP alone or armour
/// alone) to trigger, and two for near-miss telemetry, so a vest plus a
/// health pickup (or two pickups) cannot false-kick an honest player.
const AUTO_HEAL_MIN_REFILLS: usize = 3;
const AUTO_HEAL_NEAR_REFILLS: usize = 2;
/// GTA natural health regeneration stops at 50% (100 HP); gradual healing
/// past this threshold cannot be natural regen.
const AUTO_HEAL_REGEN_CAP_HEALTH: i16 = 105;
/// Near-miss thresholds (half the trigger thresholds) for telemetry.
const AUTO_HEAL_NEAR_HITS: usize = 2;
const AUTO_HEAL_NEAR_SPAN: Duration = Duration::from_millis(600);
const AUTO_HEAL_NEAR_DAMAGE: i32 = 80;
const AUTO_HEAL_NEAR_GAIN: i32 = 60;
const AUTO_HEAL_NEAR_SMOOTH_GAIN: i32 = 80;

/// Cap single-tick armour deltas before accumulating fractional carry so
/// extreme or memory-edited `f32` values cannot poison carry or overflow.
const MAX_SINGLE_ARMOUR_DELTA: f32 = 10_000.0;

/// Normal GTA VI ped health is capped around 200 and armour around 100-200;
/// values past these caps indicate memory-edited health or armour.
const MAX_LEGIT_HEALTH: i16 = 1000;
const NEAR_LEGIT_HEALTH: i16 = MAX_LEGIT_HEALTH / 2;
const MAX_LEGIT_ARMOUR: f32 = 1000.0;
const NEAR_LEGIT_ARMOUR: f32 = MAX_LEGIT_ARMOUR / 2.0;
const ABNORMAL_HEALTH_SAMPLES: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Detection {
    Invincible,
    AutoHeal,
    AbnormalHealth,
    AbnormalArmour,
    StallPattern,
}

impl Detection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Invincible => "invincible",
            Self::AutoHeal => "auto_heal",
            Self::AbnormalHealth => "abnormal_health",
            Self::AbnormalArmour => "abnormal_armour",
            Self::StallPattern => "stall_pattern",
        }
    }
}

/// Metrics captured at the moment a trigger or near-miss is evaluated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    pub kind: Detection,
    pub hits: usize,
    pub damage: i32,
    pub hp_lost: i32,
    pub armour_lost: i32,
    pub healed: i32,
    pub health: i16,
    pub armour: Option<i32>,
    pub span_ms: u64,
    pub ping_ms: u64,
    pub state_gap_ms: u64,
}

impl Report {
    /// Formats a single-line structured server event with player ID only (no names or IPs).
    pub fn event_line(self, player_id: u32, action: &str) -> String {
        let mut line = format!(
            "ev=anticheat action={action} kind={} player={player_id} dmg={} hits={} hp_lost={} armour_lost={} healed={} hp={} span_ms={} ping_ms={} state_gap_ms={}",
            self.kind.as_str(),
            self.damage,
            self.hits,
            self.hp_lost,
            self.armour_lost,
            self.healed,
            self.health,
            self.span_ms,
            self.ping_ms,
            self.state_gap_ms,
        );
        if let Some(armour) = self.armour {
            use std::fmt::Write;
            let _ = write!(line, " armour={armour}");
        }
        line
    }
}

/// Result of checking a player's state update against relayed combat hits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Trigger(Report),
    NearMiss(Report),
}

#[derive(Clone, Copy)]
struct PendingHit {
    at: Instant,
    settle_at: Instant,
    damage: i32,
    deferred: bool,
}

#[derive(Clone, Copy)]
struct SettledHit {
    at: Instant,
    damage: i32,
    /// True when this hit experienced a `> STALL_GAP` gap before or upon
    /// settling. Post-stall hits only feed `NearMiss` logs, never `Trigger`
    /// kicks, because a state packet after a gap does not prove queued
    /// impacts were delivered and applied on a lagging client.
    after_stall: bool,
}

#[derive(Clone, Copy)]
struct LossChange {
    at: Instant,
    hp: i32,
    armour: i32,
}

#[derive(Clone, Copy)]
struct HealthChange {
    at: Instant,
    hp: i32,
    hp_above_cap: i32,
    armour: i32,
    gap_ms: u64,
}

#[derive(Default)]
struct WindowMetrics {
    hits: usize,
    damage: i32,
    hp_lost: i32,
    armour_lost: i32,
    hp_healed: i32,
    hp_fast_refills: usize,
    hp_above_cap_healed: i32,
    hp_above_cap_ticks: usize,
    armour_healed: i32,
    armour_refills: usize,
    span: Duration,
}

impl WindowMetrics {
    fn total_healed(&self) -> i32 {
        self.hp_healed.saturating_add(self.armour_healed)
    }
}

/// Per-peer god mode detector.
pub struct GodModeGuard {
    grace_until: Instant,
    heal_grace_until: Option<Instant>,
    dead: bool,
    kicked: bool,
    last_health: Option<i16>,
    last_armour: Option<f32>,
    armour_carry: f32,
    armour_gain_carry: f32,
    last_state_at: Option<Instant>,
    last_state_time: Option<u32>,
    /// Server instant and sender clock of the first timed state since the last
    /// death, respawn or exemption: the sender's clock may not run ahead of it.
    clock_anchor: Option<(Instant, u32)>,
    /// Set when an in-order state went back on the sender's clock; its gaps are
    /// then ignored until the next anchor.
    clock_distrusted: bool,
    last_trigger_log_at: Option<Instant>,
    last_near_miss_at: Option<Instant>,
    last_stall_pattern_at: Option<Instant>,
    high_health_streak: u8,
    near_high_health_streak: u8,
    high_armour_streak: u8,
    near_high_armour_streak: u8,
    exempt_holders: Vec<Arc<()>>,
    pending: VecDeque<PendingHit>,
    settled: VecDeque<SettledHit>,
    losses: VecDeque<LossChange>,
    gains: VecDeque<HealthChange>,
    combat_stalls: VecDeque<Instant>,
}

impl GodModeGuard {
    pub fn new(now: Instant) -> Self {
        Self {
            grace_until: now + JOIN_GRACE,
            heal_grace_until: None,
            dead: false,
            kicked: false,
            last_health: None,
            last_armour: None,
            armour_carry: 0.0,
            armour_gain_carry: 0.0,
            last_state_at: None,
            last_state_time: None,
            clock_anchor: None,
            clock_distrusted: false,
            last_trigger_log_at: None,
            last_near_miss_at: None,
            last_stall_pattern_at: None,
            high_health_streak: 0,
            near_high_health_streak: 0,
            high_armour_streak: 0,
            near_high_armour_streak: 0,
            exempt_holders: Vec::new(),
            pending: VecDeque::new(),
            settled: VecDeque::new(),
            losses: VecDeque::new(),
            gains: VecDeque::new(),
            combat_stalls: VecDeque::new(),
        }
    }

    /// Clears combat tracking (used on death, respawn, exemption, or toggling anticheat).
    pub fn reset(&mut self) {
        self.high_health_streak = 0;
        self.near_high_health_streak = 0;
        self.high_armour_streak = 0;
        self.near_high_armour_streak = 0;
        self.armour_carry = 0.0;
        self.armour_gain_carry = 0.0;
        self.pending.clear();
        self.settled.clear();
        self.losses.clear();
        self.gains.clear();
        self.combat_stalls.clear();
    }

    /// Whether any server resource currently exempts this player.
    pub fn is_exempt(&self) -> bool {
        !self.exempt_holders.is_empty()
    }

    /// Marks or unmarks this player exempt on behalf of a server resource.
    pub fn set_exempt(&mut self, holder: &Arc<()>, on: bool, now: Instant) {
        if on {
            if !self.exempt_holders.iter().any(|h| Arc::ptr_eq(h, holder)) {
                self.exempt_holders.push(holder.clone());
            }
            self.reset();
        } else {
            self.release_holder(holder, now);
        }
    }

    /// Releases any exemption held by `holder` (e.g. when that resource stops).
    pub fn release_holder(&mut self, holder: &Arc<()>, now: Instant) {
        let before = self.exempt_holders.len();
        self.exempt_holders.retain(|h| !Arc::ptr_eq(h, holder));
        if before > 0 && self.exempt_holders.is_empty() {
            self.reset();
            self.grace_until = self.grace_until.max(now + EXEMPT_GRACE);
        }
    }

    /// Notes a legitimate script-initiated heal so it is not flagged as combat auto-heal.
    pub fn note_heal(&mut self, now: Instant) {
        self.gains.clear();
        self.armour_gain_carry = 0.0;
        let until = now + HEAL_GRACE;
        self.heal_grace_until = Some(self.heal_grace_until.map_or(until, |prev| prev.max(until)));
    }

    pub fn mark_kicked(&mut self) -> bool {
        let was = self.kicked;
        self.kicked = true;
        !was
    }

    pub fn on_died(&mut self) {
        self.dead = true;
        self.last_health = Some(0);
        self.last_armour = Some(0.0);
        self.last_state_time = None;
        self.clear_clock_anchor();
        self.reset();
    }

    fn clear_clock_anchor(&mut self) {
        self.clock_anchor = None;
        self.clock_distrusted = false;
    }

    fn anchor_clock(&mut self, now: Instant, time: u32) {
        self.clock_anchor = (time != 0).then_some((now, time));
        self.clock_distrusted = false;
    }

    /// The interval (ms) a health/armour gain in this state is judged over.
    ///
    /// Starts from the server's arrival gap. The sender's clock may lengthen it
    /// (a late datagram followed by an on-time one arrives closer together than
    /// it was sent), but only by at most `AUTO_HEAL_MAX_JITTER_CREDIT_MS`, only
    /// while the sender's clock moves forward, and only while it has not run
    /// ahead of the server's clock since the anchor. A client that inflates its
    /// clock to make an instant refill look slow falls back to the arrival gap.
    fn rate_gap_ms(&mut self, now: Instant, time: u32, prev_time: Option<u32>, state_gap_ms: u64) -> u64 {
        if time == 0 {
            return state_gap_ms;
        }
        let Some((anchor_at, anchor_time)) = self.clock_anchor else {
            self.clock_anchor = Some((now, time));
            return state_gap_ms;
        };
        let Some(prev) = prev_time.filter(|&p| p != 0) else {
            return state_gap_ms;
        };
        let step = time.wrapping_sub(prev);
        if step >= 1u32 << 31 {
            // The server drops states with an older `seq`, so an honest sender's
            // clock never goes back between the states that reach this point.
            self.clock_distrusted = true;
        }
        if self.clock_distrusted || step == 0 || step > AUTO_HEAL_MAX_CLIENT_CLOCK_DELTA_MS {
            return state_gap_ms;
        }
        let client_elapsed = time.wrapping_sub(anchor_time);
        let server_elapsed = now.saturating_duration_since(anchor_at).as_millis() as u64;
        if client_elapsed >= 1u32 << 31
            || u64::from(client_elapsed) > server_elapsed.saturating_add(CLIENT_CLOCK_AHEAD_TOLERANCE_MS)
        {
            return state_gap_ms;
        }
        state_gap_ms.max(u64::from(step).min(state_gap_ms.saturating_add(AUTO_HEAL_MAX_JITTER_CREDIT_MS)))
    }

    pub fn on_respawned(&mut self, now: Instant) {
        // Ignore unsolicited respawn messages while the peer is already alive
        // so a client cannot wipe pending impacts or grant free respawn grace.
        if !self.dead {
            return;
        }
        self.dead = false;
        self.grace_until = self.grace_until.max(now + RESPAWN_GRACE);
        self.last_health = None;
        self.last_armour = None;
        self.last_state_time = None;
        self.clear_clock_anchor();
        self.reset();
    }

    /// Records a PvP impact relayed to this player.
    pub fn on_impact(&mut self, now: Instant, damage: i32, rtt: Duration) {
        if self.kicked || self.dead || self.is_exempt() || now < self.grace_until || damage < MIN_HIT_DAMAGE {
            return;
        }
        // Wait until we have at least one living state baseline before judging.
        if !self.last_health.is_some_and(|h| h > 0) {
            return;
        }
        let delay = settle_delay(rtt);
        self.pending.push_back(PendingHit {
            at: now,
            settle_at: now + delay,
            damage: damage.min(MAX_SINGLE_HIT_CREDIT),
            deferred: false,
        });
        while self.pending.len() > 64 {
            self.pending.pop_front();
        }
    }

    /// Processes a freshly received `PlayerState` from this player.
    pub fn on_state(&mut self, now: Instant, state: &PlayerState, rtt: Duration, mode: AnticheatMode) -> Option<Outcome> {
        if self.kicked || !mode.is_enabled() {
            return None;
        }
        let cur_armour = state.armour.filter(|a| a.is_finite() && *a >= 0.0);
        let dead_now = state.flags & flags::DEAD != 0 || state.health <= 0;
        let prev_state_at = self.last_state_at.replace(now);
        let prev_state_time = self.last_state_time.replace(state.time);
        let state_gap_ms = prev_state_at.map_or(0, |prev| now.saturating_duration_since(prev).as_millis() as u64);
        let rate_gap_ms = self.rate_gap_ms(now, state.time, prev_state_time, state_gap_ms);
        let ping_ms = rtt.as_millis() as u64;
        if dead_now {
            self.on_died();
            return None;
        }
        if self.dead {
            // Transitioned from dead back to alive via state update.
            self.on_respawned(now);
            self.last_health = Some(state.health);
            self.last_armour = cur_armour;
            self.last_state_time = Some(state.time);
            self.anchor_clock(now, state.time);
            return None;
        }
        if self.is_exempt() {
            self.last_health = Some(state.health);
            self.last_armour = cur_armour;
            self.last_state_time = Some(state.time);
            self.anchor_clock(now, state.time);
            self.reset();
            return None;
        }

        // Abnormal health cap check (memory-edited max health).
        let mut abnormal_trigger = false;
        let mut abnormal_near = false;
        if state.health > MAX_LEGIT_HEALTH {
            self.high_health_streak = self.high_health_streak.saturating_add(1);
            self.near_high_health_streak = 0;
            if self.high_health_streak >= ABNORMAL_HEALTH_SAMPLES {
                abnormal_trigger = true;
            }
        } else if state.health > NEAR_LEGIT_HEALTH {
            self.high_health_streak = 0;
            self.near_high_health_streak = self.near_high_health_streak.saturating_add(1);
            if self.near_high_health_streak >= ABNORMAL_HEALTH_SAMPLES {
                abnormal_near = true;
            }
        } else {
            self.high_health_streak = 0;
            self.near_high_health_streak = 0;
        }

        // Abnormal armour cap check (memory-edited armour).
        let mut abnormal_armour_trigger = false;
        let mut abnormal_armour_near = false;
        if cur_armour.is_some_and(|a| a > MAX_LEGIT_ARMOUR) {
            self.high_armour_streak = self.high_armour_streak.saturating_add(1);
            self.near_high_armour_streak = 0;
            if self.high_armour_streak >= ABNORMAL_HEALTH_SAMPLES {
                abnormal_armour_trigger = true;
            }
        } else if cur_armour.is_some_and(|a| a > NEAR_LEGIT_ARMOUR) {
            self.high_armour_streak = 0;
            self.near_high_armour_streak = self.near_high_armour_streak.saturating_add(1);
            if self.near_high_armour_streak >= ABNORMAL_HEALTH_SAMPLES {
                abnormal_armour_near = true;
            }
        } else {
            self.high_armour_streak = 0;
            self.near_high_armour_streak = 0;
        }

        // If the client stalled/froze for a while, give each pending impact
        // one fresh settlement window once states resume; deferring at most
        // once keeps settlement bounded, and hits that settle after a stall
        // gap only count toward NearMiss telemetry (never Trigger kicks).
        let stalled_now = prev_state_at
            .is_some_and(|prev_at| now.saturating_duration_since(prev_at) > STALL_GAP);
        if stalled_now {
            if !self.pending.is_empty() {
                self.combat_stalls.push_back(now);
            }
            let defer_to = now + settle_delay(rtt);
            for hit in &mut self.pending {
                if !hit.deferred && hit.settle_at < defer_to {
                    hit.settle_at = defer_to;
                    hit.deferred = true;
                }
            }
        }

        // Track health and armour deltas only outside grace so spawn/respawn
        // fills don't look like combat heals.
        if now >= self.grace_until {
            let mut hp_loss = 0i32;
            let mut armour_loss = 0i32;
            let mut hp_gain = 0i32;
            let mut hp_above_cap = 0i32;
            let mut armour_gain = 0i32;
            let heal_grace = self.heal_grace_until.is_some_and(|until| now < until);
            if let Some(prev_hp) = self.last_health {
                if state.health < prev_hp {
                    hp_loss = i32::from(prev_hp) - i32::from(state.health);
                } else if state.health > prev_hp && !heal_grace {
                    hp_gain = i32::from(state.health) - i32::from(prev_hp);
                    if state.health > AUTO_HEAL_REGEN_CAP_HEALTH {
                        hp_above_cap = (i32::from(state.health) - i32::from(AUTO_HEAL_REGEN_CAP_HEALTH)).min(hp_gain);
                    }
                }
            }
            if let (Some(prev_a), Some(cur_a)) = (self.last_armour, cur_armour) {
                if cur_a < prev_a {
                    let delta = (prev_a - cur_a).min(MAX_SINGLE_ARMOUR_DELTA);
                    self.armour_carry += delta;
                    let whole = self.armour_carry.floor() as i32;
                    if whole > 0 {
                        self.armour_carry = (self.armour_carry - whole as f32).clamp(0.0, 1.0);
                        armour_loss = whole;
                    }
                } else if cur_a > prev_a && !heal_grace {
                    let delta = (cur_a - prev_a).min(MAX_SINGLE_ARMOUR_DELTA);
                    self.armour_gain_carry += delta;
                    let whole = self.armour_gain_carry.floor() as i32;
                    if whole > 0 {
                        self.armour_gain_carry = (self.armour_gain_carry - whole as f32).clamp(0.0, 1.0);
                        armour_gain = whole;
                    }
                }
            }
            if hp_loss > 0 || armour_loss > 0 {
                self.losses.push_back(LossChange { at: now, hp: hp_loss, armour: armour_loss });
            }
            if hp_gain > 0 || armour_gain > 0 {
                self.gains.push_back(HealthChange {
                    at: now,
                    hp: hp_gain,
                    hp_above_cap,
                    armour: armour_gain,
                    gap_ms: rate_gap_ms,
                });
            }
        }
        self.last_health = Some(state.health);
        self.last_armour = cur_armour;

        // Settle impacts whose deadline has passed now that we have a fresh
        // post-deadline state from this client.
        while let Some(&front) = self.pending.front() {
            if now >= front.settle_at {
                self.pending.pop_front();
                self.settled.push_back(SettledHit {
                    at: front.at,
                    damage: front.damage,
                    after_stall: front.deferred || stalled_now,
                });
            } else {
                break;
            }
        }

        self.prune(now);

        let report_armour = cur_armour.map(|a| a.round() as i32);
        let raw = if abnormal_trigger {
            Some(Outcome::Trigger(self.build_report(
                Detection::AbnormalHealth,
                state.health,
                report_armour,
                ping_ms,
                state_gap_ms,
            )))
        } else if abnormal_armour_trigger {
            Some(Outcome::Trigger(self.build_report(
                Detection::AbnormalArmour,
                state.health,
                report_armour,
                ping_ms,
                state_gap_ms,
            )))
        } else {
            self.evaluate(state.health, report_armour, ping_ms, state_gap_ms)
                .or_else(|| {
                    abnormal_near.then(|| {
                        Outcome::NearMiss(self.build_report(
                            Detection::AbnormalHealth,
                            state.health,
                            report_armour,
                            ping_ms,
                            state_gap_ms,
                        ))
                    })
                })
                .or_else(|| {
                    abnormal_armour_near.then(|| {
                        Outcome::NearMiss(self.build_report(
                            Detection::AbnormalArmour,
                            state.health,
                            report_armour,
                            ping_ms,
                            state_gap_ms,
                        ))
                    })
                })
        };

        match raw {
            Some(Outcome::Trigger(report)) => {
                if mode.kicks() {
                    Some(Outcome::Trigger(report))
                } else if self
                    .last_trigger_log_at
                    .is_some_and(|t| now.saturating_duration_since(t) < TRIGGER_LOG_COOLDOWN)
                {
                    None
                } else {
                    // Log-only mode: record one line per trigger episode and reset
                    // the window so the same hits do not log again on the next frame.
                    self.last_trigger_log_at = Some(now);
                    self.reset();
                    Some(Outcome::Trigger(report))
                }
            }
            Some(Outcome::NearMiss(report)) => {
                let cd = if report.kind == Detection::StallPattern {
                    &mut self.last_stall_pattern_at
                } else {
                    &mut self.last_near_miss_at
                };
                if cd.is_some_and(|t| now.saturating_duration_since(t) < NEAR_MISS_COOLDOWN) {
                    None
                } else {
                    *cd = Some(now);
                    if report.kind == Detection::AbnormalHealth {
                        self.near_high_health_streak = 0;
                    } else if report.kind == Detection::AbnormalArmour {
                        self.near_high_armour_streak = 0;
                    }
                    Some(Outcome::NearMiss(report))
                }
            }
            None => None,
        }
    }

    fn prune(&mut self, now: Instant) {
        let cutoff = now.checked_sub(WINDOW);
        let expired = |at: Instant| cutoff.is_some_and(|c| at < c);
        while self.settled.front().is_some_and(|h| expired(h.at)) {
            self.settled.pop_front();
        }
        while self.losses.front().is_some_and(|c| expired(c.at)) {
            self.losses.pop_front();
        }
        while self.gains.front().is_some_and(|c| expired(c.at)) {
            self.gains.pop_front();
        }
        while self.combat_stalls.front().is_some_and(|&at| expired(at)) {
            self.combat_stalls.pop_front();
        }
    }

    fn window_metrics(&self, include_stalled: bool) -> WindowMetrics {
        let mut iter = self.settled.iter().filter(|h| include_stalled || !h.after_stall);
        let Some(first) = iter.next() else {
            return WindowMetrics::default();
        };
        let mut last = first;
        let mut hits = 1usize;
        let mut damage = first.damage;
        for h in iter {
            last = h;
            hits += 1;
            damage = damage.saturating_add(h.damage);
        }
        let span = last.at.saturating_duration_since(first.at);
        let loss_since = first.at.checked_sub(LOSS_LEAD).unwrap_or(first.at);
        let (mut hp_lost, mut armour_lost) = (0i32, 0i32);
        for c in self.losses.iter().filter(|c| c.at >= loss_since) {
            hp_lost = hp_lost.saturating_add(c.hp);
            armour_lost = armour_lost.saturating_add(c.armour);
        }
        let mut m = WindowMetrics { hits, damage, hp_lost, armour_lost, span, ..WindowMetrics::default() };
        for c in self.gains.iter().filter(|c| c.at >= first.at) {
            if c.hp > 0 {
                m.hp_healed = m.hp_healed.saturating_add(c.hp);
                if is_fast_hp_refill(c.hp, c.gap_ms) {
                    m.hp_fast_refills += 1;
                }
                if c.hp_above_cap > 0 {
                    m.hp_above_cap_healed = m.hp_above_cap_healed.saturating_add(c.hp_above_cap);
                    m.hp_above_cap_ticks += 1;
                }
            }
            if c.armour > 0 {
                m.armour_healed = m.armour_healed.saturating_add(c.armour);
                if c.armour >= AUTO_HEAL_REFILL_STEP {
                    m.armour_refills += 1;
                }
            }
        }
        m
    }

    fn build_report(&self, kind: Detection, health: i16, armour: Option<i32>, ping_ms: u64, state_gap_ms: u64) -> Report {
        let m = self.window_metrics(true);
        Report {
            kind,
            hits: m.hits,
            damage: m.damage,
            hp_lost: m.hp_lost,
            armour_lost: m.armour_lost,
            healed: m.total_healed(),
            health,
            armour,
            span_ms: m.span.as_millis() as u64,
            ping_ms,
            state_gap_ms,
        }
    }

    fn evaluate(&self, current_health: i16, armour: Option<i32>, ping_ms: u64, state_gap_ms: u64) -> Option<Outcome> {
        let make = |kind, m: &WindowMetrics| Report {
            kind,
            hits: m.hits,
            damage: m.damage,
            hp_lost: m.hp_lost,
            armour_lost: m.armour_lost,
            healed: m.total_healed(),
            health: current_health,
            armour,
            span_ms: m.span.as_millis() as u64,
            ping_ms,
            state_gap_ms,
        };

        // Kick-eligible triggers only consider hits that settled without a
        // >STALL_GAP freeze; post-stall hits can only emit NearMiss logs below.
        let clean = self.window_metrics(false);
        if clean.hits > 0 {
            let clean_lost = clean.hp_lost.saturating_add(clean.armour_lost);
            if clean.hits >= INVINCIBLE_MIN_HITS
                && clean.span >= INVINCIBLE_MIN_SPAN
                && clean.damage >= INVINCIBLE_MIN_DAMAGE
                && clean_lost.saturating_mul(4) < clean.damage
            {
                return Some(Outcome::Trigger(make(Detection::Invincible, &clean)));
            }

            let hp_auto_heal = (clean.hp_healed >= AUTO_HEAL_MIN_GAIN
                && clean.hp_fast_refills >= AUTO_HEAL_MIN_REFILLS)
                || (clean.hp_above_cap_healed >= AUTO_HEAL_MIN_GAIN
                    && clean.hp_above_cap_ticks >= AUTO_HEAL_MIN_REFILLS);
            let armour_auto_heal = clean.armour_healed >= AUTO_HEAL_MIN_GAIN
                && clean.armour_refills >= AUTO_HEAL_MIN_REFILLS;
            if clean.hits >= AUTO_HEAL_MIN_HITS
                && clean.span >= AUTO_HEAL_MIN_SPAN
                && clean.damage >= AUTO_HEAL_MIN_DAMAGE
                && (hp_auto_heal || armour_auto_heal)
            {
                return Some(Outcome::Trigger(make(Detection::AutoHeal, &clean)));
            }
        }

        let all = self.window_metrics(true);
        if all.hits == 0 {
            return None;
        }
        let all_lost = all.hp_lost.saturating_add(all.armour_lost);

        // Repeated combat freezes (>=3 within WINDOW) while absorbing hits
        // without HP loss emit a distinct `stall_pattern` log signal so admins
        // can spot state-throttling evasion without false-kicking laggy players.
        if self.combat_stalls.len() >= STALL_PATTERN_MIN_STALLS
            && all.hits >= INVINCIBLE_MIN_HITS
            && all.span >= INVINCIBLE_MIN_SPAN
            && all.damage >= INVINCIBLE_MIN_DAMAGE
            && all_lost.saturating_mul(4) < all.damage
        {
            return Some(Outcome::NearMiss(make(Detection::StallPattern, &all)));
        }

        if all.hits >= INVINCIBLE_NEAR_HITS
            && all.span >= INVINCIBLE_NEAR_SPAN
            && all.damage >= INVINCIBLE_NEAR_DAMAGE
            && all_lost.saturating_mul(2) < all.damage
        {
            return Some(Outcome::NearMiss(make(Detection::Invincible, &all)));
        }

        let hp_auto_heal_near = (all.hp_healed >= AUTO_HEAL_NEAR_GAIN
            && all.hp_fast_refills >= AUTO_HEAL_NEAR_REFILLS)
            || (all.hp_above_cap_healed >= AUTO_HEAL_NEAR_SMOOTH_GAIN
                && all.hp_above_cap_ticks >= AUTO_HEAL_MIN_REFILLS);
        let armour_auto_heal_near = all.armour_healed >= AUTO_HEAL_NEAR_GAIN
            && all.armour_refills >= AUTO_HEAL_NEAR_REFILLS;
        if all.hits >= AUTO_HEAL_NEAR_HITS
            && all.span >= AUTO_HEAL_NEAR_SPAN
            && all.damage >= AUTO_HEAL_NEAR_DAMAGE
            && (hp_auto_heal_near || armour_auto_heal_near)
        {
            return Some(Outcome::NearMiss(make(Detection::AutoHeal, &all)));
        }

        None
    }
}

fn is_fast_hp_refill(hp: i32, gap_ms: u64) -> bool {
    if hp < AUTO_HEAL_REFILL_STEP {
        return false;
    }
    let eff_gap = gap_ms.max(AUTO_HEAL_RATE_MIN_GAP_MS);
    i64::from(hp).saturating_mul(1000) >= AUTO_HEAL_MIN_HP_RATE_PER_SEC.saturating_mul(eff_gap as i64)
}

fn settle_delay(rtt: Duration) -> Duration {
    (rtt.saturating_mul(2) + SETTLE_MARGIN).clamp(SETTLE_MIN, SETTLE_MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alive(health: i16) -> PlayerState {
        PlayerState { health, ..PlayerState::default() }
    }

    fn alive_armoured(health: i16, armour: f32) -> PlayerState {
        PlayerState { health, armour: Some(armour), ..PlayerState::default() }
    }

    fn dead_state() -> PlayerState {
        PlayerState { health: 0, flags: flags::DEAD, ..PlayerState::default() }
    }

    #[test]
    fn catches_god_mode_absorbing_pvp_hits() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(50);
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive(200), rtt, AnticheatMode::Kick), None);

        // 3 rifle hits of 15 damage across 1 second while player streams states; health never moves.
        g.on_impact(t, 15, rtt);
        assert_eq!(g.on_state(t + Duration::from_millis(500), &alive(200), rtt, AnticheatMode::Kick), None);
        g.on_impact(t + Duration::from_millis(500), 15, rtt);
        assert_eq!(g.on_state(t + Duration::from_secs(1), &alive(200), rtt, AnticheatMode::Kick), None);
        g.on_impact(t + Duration::from_secs(1), 15, rtt);

        // At t+1300ms the first 2 hits (30 dmg, 500ms span) have settled -> near-miss telemetry, not a kick yet.
        let near = g.on_state(t + Duration::from_millis(1300), &alive(200), rtt, AnticheatMode::Kick);
        assert!(matches!(
            near,
            Some(Outcome::NearMiss(Report { kind: Detection::Invincible, hits: 2, damage: 30, hp_lost: 0, armour_lost: 0, .. }))
        ), "expected near-miss at 2 settled hits, got {near:?}");

        // Once the 3rd hit settles (~600ms after 3rd hit): full trigger.
        let trigger = g.on_state(t + Duration::from_millis(1650), &alive(200), rtt, AnticheatMode::Kick);
        assert!(matches!(
            trigger,
            Some(Outcome::Trigger(Report { kind: Detection::Invincible, hits: 3, damage: 45, hp_lost: 0, armour_lost: 0, ping_ms: 50, state_gap_ms: 350, .. }))
        ), "expected full trigger, got {trigger:?}");

        let line = match trigger.unwrap() {
            Outcome::Trigger(r) => r.event_line(7, "kick"),
            _ => unreachable!(),
        };
        assert_eq!(
            line,
            "ev=anticheat action=kick kind=invincible player=7 dmg=45 hits=3 hp_lost=0 armour_lost=0 healed=0 hp=200 span_ms=1000 ping_ms=50 state_gap_ms=350"
        );
    }

    #[test]
    fn log_only_mode_rate_limits_triggers_and_never_kicks() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(45);
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive(200), rtt, AnticheatMode::Log), None);

        g.on_impact(t, 20, rtt);
        g.on_impact(t + Duration::from_millis(400), 20, rtt);
        g.on_impact(t + Duration::from_millis(800), 20, rtt);

        let first = g.on_state(t + Duration::from_millis(1500), &alive(200), rtt, AnticheatMode::Log);
        assert!(matches!(
            first,
            Some(Outcome::Trigger(Report { kind: Detection::Invincible, hits: 3, damage: 60, .. }))
        ));
        // Next frame right after: must not spam another trigger.
        assert_eq!(g.on_state(t + Duration::from_millis(1550), &alive(200), rtt, AnticheatMode::Log), None);

        // New hits during the 5s trigger log cooldown are suppressed, then after cooldown a new episode logs.
        let t2 = t + Duration::from_secs(7);
        assert_eq!(g.on_state(t2, &alive(200), rtt, AnticheatMode::Log), None);
        g.on_impact(t2, 20, rtt);
        g.on_impact(t2 + Duration::from_millis(400), 20, rtt);
        g.on_impact(t2 + Duration::from_millis(800), 20, rtt);
        let second = g.on_state(t2 + Duration::from_millis(1500), &alive(200), rtt, AnticheatMode::Log);
        assert!(matches!(second, Some(Outcome::Trigger(Report { kind: Detection::Invincible, .. }))));
    }

    #[test]
    fn near_miss_logs_partial_loss_and_respects_cooldown() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(30);
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive_armoured(200, 100.0), rtt, AnticheatMode::Log), None);

        // Player takes 60 dmg across 3 hits over 1s, losing 10 HP + 10 armour (20 total: >= 25% so no trigger,
        // but < 50% so it logs a near-miss with separate hp_lost and armour_lost).
        g.on_impact(t, 20, rtt);
        assert_eq!(g.on_state(t + Duration::from_millis(300), &alive_armoured(190, 100.0), rtt, AnticheatMode::Log), None);
        g.on_impact(t + Duration::from_millis(500), 20, rtt);
        assert_eq!(g.on_state(t + Duration::from_millis(800), &alive_armoured(190, 90.0), rtt, AnticheatMode::Log), None);
        g.on_impact(t + Duration::from_secs(1), 20, rtt);

        let near = g.on_state(t + Duration::from_millis(1700), &alive_armoured(190, 90.0), rtt, AnticheatMode::Log);
        assert!(matches!(
            near,
            Some(Outcome::NearMiss(Report { kind: Detection::Invincible, hits: 3, damage: 60, hp_lost: 10, armour_lost: 10, .. }))
        ), "expected near-miss with hp_lost=10 armour_lost=10, got {near:?}");
        // Next frame within cooldown does not re-emit near-miss.
        assert_eq!(g.on_state(t + Duration::from_millis(1800), &alive_armoured(190, 90.0), rtt, AnticheatMode::Log), None);
    }

    #[test]
    fn allows_legit_damage_and_death() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(80);
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive(200), rtt, AnticheatMode::Kick), None);

        // Legit player loses HP on each hit and dies on the 4th.
        g.on_impact(t, 50, rtt);
        assert_eq!(g.on_state(t + Duration::from_millis(200), &alive(150), rtt, AnticheatMode::Kick), None);
        g.on_impact(t + Duration::from_secs(1), 50, rtt);
        assert_eq!(g.on_state(t + Duration::from_millis(1200), &alive(100), rtt, AnticheatMode::Kick), None);
        g.on_impact(t + Duration::from_secs(2), 50, rtt);
        assert_eq!(g.on_state(t + Duration::from_millis(2200), &alive(50), rtt, AnticheatMode::Kick), None);
        assert_eq!(g.on_state(t + Duration::from_secs(4), &alive(50), rtt, AnticheatMode::Kick), None);

        g.on_impact(t + Duration::from_secs(4), 50, rtt);
        assert_eq!(g.on_state(t + Duration::from_millis(4200), &dead_state(), rtt, AnticheatMode::Kick), None);
    }

    #[test]
    fn catches_combat_auto_heal_loop() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(40);
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive(200), rtt, AnticheatMode::Kick), None);

        // Player takes 50 damage four times over 1.8s, dropping to 150 then healing back to 200 each time.
        for i in 0..4u64 {
            let at = t + Duration::from_millis(i * 600);
            g.on_impact(at, 50, rtt);
            let _ = g.on_state(at + Duration::from_millis(100), &alive(150), rtt, AnticheatMode::Kick);
            let _ = g.on_state(at + Duration::from_millis(250), &alive(200), rtt, AnticheatMode::Kick);
        }

        let trigger = g.on_state(t + Duration::from_millis(2500), &alive(200), rtt, AnticheatMode::Kick);
        assert!(matches!(
            trigger,
            Some(Outcome::Trigger(Report { kind: Detection::AutoHeal, hits: 4, damage: 200, healed: 200, .. }))
        ), "expected AutoHeal trigger, got {trigger:?}");
    }

    #[test]
    fn catches_abnormal_health_cap() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(40);
        let mut g = GodModeGuard::new(t0);
        assert_eq!(g.on_state(t0 + Duration::from_millis(100), &alive(5000), rtt, AnticheatMode::Kick), None);
        assert_eq!(g.on_state(t0 + Duration::from_millis(200), &alive(5000), rtt, AnticheatMode::Kick), None);
        let trigger = g.on_state(t0 + Duration::from_millis(300), &alive(5000), rtt, AnticheatMode::Kick);
        assert!(matches!(
            trigger,
            Some(Outcome::Trigger(Report { kind: Detection::AbnormalHealth, health: 5000, .. }))
        ));
    }

    #[test]
    fn stalled_client_does_not_false_positive() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(50);
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive(200), rtt, AnticheatMode::Kick), None);

        // Client freezes for 4 seconds while taking 3 hits.
        g.on_impact(t + Duration::from_millis(100), 60, rtt);
        g.on_impact(t + Duration::from_millis(1100), 60, rtt);
        g.on_impact(t + Duration::from_millis(2100), 60, rtt);

        // First stale packet after unfreeze must defer settlement, not kick.
        assert_eq!(g.on_state(t + Duration::from_secs(4), &alive(200), rtt, AnticheatMode::Kick), None);
        // Next tick applies the queued damage cleanly.
        assert_eq!(g.on_state(t + Duration::from_millis(4100), &alive(20), rtt, AnticheatMode::Kick), None);
        assert_eq!(g.on_state(t + Duration::from_secs(6), &alive(20), rtt, AnticheatMode::Kick), None);
    }

    #[test]
    fn ignores_join_grace_respawn_grace_and_single_bursts() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(50);
        let mut g = GodModeGuard::new(t0);
        // During join grace: ignored.
        assert_eq!(g.on_state(t0 + Duration::from_millis(100), &alive(200), rtt, AnticheatMode::Kick), None);
        g.on_impact(t0 + Duration::from_millis(200), 80, rtt);
        g.on_impact(t0 + Duration::from_millis(900), 80, rtt);
        g.on_impact(t0 + Duration::from_millis(1800), 80, rtt);
        assert_eq!(g.on_state(t0 + Duration::from_secs(5), &alive(200), rtt, AnticheatMode::Kick), None);

        // Single-tick burst (span < 300ms): ignored even past grace.
        let t = t0 + Duration::from_secs(6);
        g.on_impact(t, 80, rtt);
        g.on_impact(t + Duration::from_millis(100), 80, rtt);
        g.on_impact(t + Duration::from_millis(200), 80, rtt);
        assert_eq!(g.on_state(t + Duration::from_secs(3), &alive(200), rtt, AnticheatMode::Kick), None);

        // After death + respawn grace: ignored.
        g.on_died();
        g.on_respawned(t + Duration::from_secs(4));
        assert_eq!(g.on_state(t + Duration::from_millis(4100), &alive(200), rtt, AnticheatMode::Kick), None);
        g.on_impact(t + Duration::from_millis(4500), 80, rtt);
        g.on_impact(t + Duration::from_millis(5500), 80, rtt);
        g.on_impact(t + Duration::from_millis(6500), 80, rtt);
        assert_eq!(g.on_state(t + Duration::from_secs(10), &alive(200), rtt, AnticheatMode::Kick), None);
    }

    #[test]
    fn respects_high_rtt_settlement() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(800); // settle_delay = 2050ms
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive(200), rtt, AnticheatMode::Kick), None);

        g.on_impact(t, 20, rtt);
        assert_eq!(g.on_state(t + Duration::from_secs(1), &alive(200), rtt, AnticheatMode::Kick), None);
        g.on_impact(t + Duration::from_secs(1), 20, rtt);
        assert_eq!(g.on_state(t + Duration::from_secs(2), &alive(200), rtt, AnticheatMode::Kick), None);
        g.on_impact(t + Duration::from_secs(2), 20, rtt);

        // At t+3.5s (1.5s after 3rd hit), high-RTT client hasn't settled yet (first 2 hits settled at 2.05s/3.05s).
        // Client reports the HP drop at t+3.9s (within 2050ms settle window of 3rd hit).
        assert!(!matches!(
            g.on_state(t + Duration::from_millis(3500), &alive(200), rtt, AnticheatMode::Kick),
            Some(Outcome::Trigger(_))
        ));
        assert_eq!(g.on_state(t + Duration::from_millis(3900), &alive(140), rtt, AnticheatMode::Kick), None);
        assert_eq!(g.on_state(t + Duration::from_secs(5), &alive(140), rtt, AnticheatMode::Kick), None);
    }

    #[test]
    fn allows_armour_absorbing_hits() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(50);
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive_armoured(200, 100.0), rtt, AnticheatMode::Kick), None);

        // Armour soaks 3 hits of 20 damage while HP stays at 200: legit.
        g.on_impact(t, 20, rtt);
        assert_eq!(g.on_state(t + Duration::from_millis(400), &alive_armoured(200, 80.0), rtt, AnticheatMode::Kick), None);
        g.on_impact(t + Duration::from_millis(500), 20, rtt);
        assert_eq!(g.on_state(t + Duration::from_millis(900), &alive_armoured(200, 60.0), rtt, AnticheatMode::Kick), None);
        g.on_impact(t + Duration::from_secs(1), 20, rtt);
        assert_eq!(g.on_state(t + Duration::from_millis(1400), &alive_armoured(200, 40.0), rtt, AnticheatMode::Kick), None);
        assert_eq!(g.on_state(t + Duration::from_secs(3), &alive_armoured(200, 40.0), rtt, AnticheatMode::Kick), None);

        // With god mode on and armour also frozen at 40, still caught.
        let t2 = t + Duration::from_secs(20);
        assert_eq!(g.on_state(t2, &alive_armoured(200, 40.0), rtt, AnticheatMode::Kick), None);
        g.on_impact(t2, 20, rtt);
        assert_eq!(g.on_state(t2 + Duration::from_millis(500), &alive_armoured(200, 40.0), rtt, AnticheatMode::Kick), None);
        g.on_impact(t2 + Duration::from_millis(500), 20, rtt);
        assert_eq!(g.on_state(t2 + Duration::from_secs(1), &alive_armoured(200, 40.0), rtt, AnticheatMode::Kick), None);
        g.on_impact(t2 + Duration::from_secs(1), 20, rtt);
        let trigger = g.on_state(t2 + Duration::from_millis(1650), &alive_armoured(200, 40.0), rtt, AnticheatMode::Kick);
        assert!(matches!(
            trigger,
            Some(Outcome::Trigger(Report { kind: Detection::Invincible, hits: 3, damage: 60, hp_lost: 0, armour_lost: 0, .. }))
        ));
    }

    #[test]
    fn resource_exemption_and_release_protects_non_admin() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(50);
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive(200), rtt, AnticheatMode::Kick), None);

        let res_a = Arc::new(());
        let res_b = Arc::new(());
        g.set_exempt(&res_a, true, t);
        g.set_exempt(&res_b, true, t);
        assert!(g.is_exempt());

        // Absorbing hits while protected by resources does not flag.
        g.on_impact(t + Duration::from_millis(100), 40, rtt);
        g.on_impact(t + Duration::from_millis(600), 40, rtt);
        g.on_impact(t + Duration::from_millis(1100), 40, rtt);
        assert_eq!(g.on_state(t + Duration::from_secs(3), &alive(200), rtt, AnticheatMode::Kick), None);

        // Releasing only one resource keeps the other's exemption active.
        g.release_holder(&res_a, t + Duration::from_secs(3));
        assert!(g.is_exempt());
        g.on_impact(t + Duration::from_millis(3100), 40, rtt);
        g.on_impact(t + Duration::from_millis(3600), 40, rtt);
        g.on_impact(t + Duration::from_millis(4100), 40, rtt);
        assert_eq!(g.on_state(t + Duration::from_secs(6), &alive(200), rtt, AnticheatMode::Kick), None);

        // Once both release, hits after the brief release grace are checked again.
        g.release_holder(&res_b, t + Duration::from_secs(6));
        assert!(!g.is_exempt());
        let t2 = t + Duration::from_secs(9);
        assert_eq!(g.on_state(t2, &alive(200), rtt, AnticheatMode::Kick), None);
        g.on_impact(t2, 20, rtt);
        g.on_impact(t2 + Duration::from_millis(500), 20, rtt);
        g.on_impact(t2 + Duration::from_secs(1), 20, rtt);
        let trigger = g.on_state(t2 + Duration::from_millis(1650), &alive(200), rtt, AnticheatMode::Kick);
        assert!(matches!(
            trigger,
            Some(Outcome::Trigger(Report { kind: Detection::Invincible, hits: 3, damage: 60, .. }))
        ));
    }

    #[test]
    fn note_heal_prevents_auto_heal_false_positive() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(40);
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive(200), rtt, AnticheatMode::Kick), None);

        // Script heals the player during a fight and calls note_heal before each heal.
        for i in 0..4u64 {
            let at = t + Duration::from_millis(i * 600);
            g.on_impact(at, 50, rtt);
            assert_eq!(g.on_state(at + Duration::from_millis(100), &alive(150), rtt, AnticheatMode::Kick), None);
            g.note_heal(at + Duration::from_millis(150));
            assert_eq!(g.on_state(at + Duration::from_millis(250), &alive(200), rtt, AnticheatMode::Kick), None);
        }
        assert_eq!(g.on_state(t + Duration::from_millis(2500), &alive(200), rtt, AnticheatMode::Kick), None);
    }

    #[test]
    fn catches_abnormal_armour_cap_and_armour_auto_refill() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(40);
        let mut g = GodModeGuard::new(t0);

        // Abnormal armour near-miss (>500) emits armour=<n> after 3 consecutive living samples.
        assert_eq!(g.on_state(t0 + Duration::from_millis(100), &alive_armoured(200, 600.0), rtt, AnticheatMode::Kick), None);
        assert_eq!(g.on_state(t0 + Duration::from_millis(200), &alive_armoured(200, 600.0), rtt, AnticheatMode::Kick), None);
        let near = g.on_state(t0 + Duration::from_millis(300), &alive_armoured(200, 600.0), rtt, AnticheatMode::Kick);
        assert!(matches!(
            near,
            Some(Outcome::NearMiss(Report { kind: Detection::AbnormalArmour, armour: Some(600), .. }))
        ), "expected AbnormalArmour near-miss with armour=600, got {near:?}");
        let near_line = match near.unwrap() {
            Outcome::NearMiss(r) => r.event_line(9, "near_miss"),
            _ => unreachable!(),
        };
        assert!(near_line.contains("kind=abnormal_armour ") && near_line.ends_with(" armour=600"), "unexpected near-miss line: {near_line}");

        // Abnormal armour (>1000) triggers after 3 consecutive living samples with armour=5000 in event_line.
        assert_eq!(g.on_state(t0 + Duration::from_millis(400), &alive_armoured(200, 5000.0), rtt, AnticheatMode::Kick), None);
        assert_eq!(g.on_state(t0 + Duration::from_millis(500), &alive_armoured(200, 5000.0), rtt, AnticheatMode::Kick), None);
        let trigger = g.on_state(t0 + Duration::from_millis(600), &alive_armoured(200, 5000.0), rtt, AnticheatMode::Kick);
        assert!(matches!(
            trigger,
            Some(Outcome::Trigger(Report { kind: Detection::AbnormalArmour, armour: Some(5000), .. }))
        ), "expected AbnormalArmour trigger, got {trigger:?}");
        let trig_line = match trigger.unwrap() {
            Outcome::Trigger(r) => r.event_line(9, "kick"),
            _ => unreachable!(),
        };
        assert!(trig_line.contains("kind=abnormal_armour ") && trig_line.ends_with(" armour=5000"), "unexpected trigger line: {trig_line}");

        // Armour auto-refill loop in combat (even while HP stays below 100) triggers AutoHeal.
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive_armoured(90, 100.0), rtt, AnticheatMode::Kick), None);
        for i in 0..4u64 {
            let at = t + Duration::from_millis(i * 600);
            g.on_impact(at, 50, rtt);
            let _ = g.on_state(at + Duration::from_millis(100), &alive_armoured(90, 50.0), rtt, AnticheatMode::Kick);
            let _ = g.on_state(at + Duration::from_millis(250), &alive_armoured(90, 100.0), rtt, AnticheatMode::Kick);
        }
        let trigger = g.on_state(t + Duration::from_millis(2500), &alive_armoured(90, 100.0), rtt, AnticheatMode::Kick);
        assert!(matches!(
            trigger,
            Some(Outcome::Trigger(Report { kind: Detection::AutoHeal, hits: 4, damage: 200, healed: 200, health: 90, armour: Some(100), .. }))
        ), "expected AutoHeal trigger on armour refill loop, got {trigger:?}");
    }

    #[test]
    fn single_armour_vest_in_combat_does_not_trigger_or_near_miss() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(40);
        for start_hp in [200i16, 170i16] {
            let mut g = GodModeGuard::new(t0);
            let t = t0 + Duration::from_secs(3);
            assert_eq!(g.on_state(t, &alive_armoured(start_hp, 0.0), rtt, AnticheatMode::Kick), None);

            // Two hits drop HP by 80 (ending at 120 > 105 or 90 <= 105), player equips ONE full vest (0 -> 100),
            // then takes two more 40-dmg hits on armour (total: 4 hits, 160 dmg).
            g.on_impact(t, 40, rtt);
            assert_eq!(g.on_state(t + Duration::from_millis(200), &alive_armoured(start_hp - 40, 0.0), rtt, AnticheatMode::Kick), None);
            g.on_impact(t + Duration::from_millis(600), 40, rtt);
            assert_eq!(g.on_state(t + Duration::from_millis(800), &alive_armoured(start_hp - 80, 0.0), rtt, AnticheatMode::Kick), None);
            assert_eq!(g.on_state(t + Duration::from_millis(1000), &alive_armoured(start_hp - 80, 100.0), rtt, AnticheatMode::Kick), None);
            g.on_impact(t + Duration::from_millis(1200), 40, rtt);
            assert_eq!(g.on_state(t + Duration::from_millis(1400), &alive_armoured(start_hp - 80, 60.0), rtt, AnticheatMode::Kick), None);
            g.on_impact(t + Duration::from_millis(1800), 40, rtt);
            assert_eq!(g.on_state(t + Duration::from_millis(2000), &alive_armoured(start_hp - 80, 20.0), rtt, AnticheatMode::Kick), None);
            assert_eq!(g.on_state(t + Duration::from_millis(3000), &alive_armoured(start_hp - 80, 20.0), rtt, AnticheatMode::Kick), None);
        }
    }

    #[test]
    fn natural_low_hp_regen_does_not_trigger_but_smooth_cheat_regen_does() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(40);

        // Legitimate +1 HP/tick natural regeneration up to 100 HP across a 4-hit / 160-dmg fight must not trigger.
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive(100), rtt, AnticheatMode::Kick), None);
        for i in 0..4u64 {
            let at = t + Duration::from_millis(i * 1000);
            g.on_impact(at, 40, rtt);
            assert_eq!(g.on_state(at + Duration::from_millis(50), &alive(60), rtt, AnticheatMode::Kick), None);
            for step in 1..=40i16 {
                let tick = at + Duration::from_millis(50 + (step as u64) * 20);
                assert_eq!(
                    g.on_state(tick, &alive(60 + step), rtt, AnticheatMode::Kick),
                    None,
                    "natural +1 regen up to 100 HP must not trigger or near-miss"
                );
            }
        }
        assert_eq!(g.on_state(t + Duration::from_secs(5), &alive(100), rtt, AnticheatMode::Kick), None);

        // Smooth gradual cheat regen (+5 HP/tick) above GTA's 100 HP natural cap is still caught.
        let mut g = GodModeGuard::new(t0);
        assert_eq!(g.on_state(t, &alive(200), rtt, AnticheatMode::Kick), None);
        for i in 0..4u64 {
            let at = t + Duration::from_millis(i * 600);
            g.on_impact(at, 50, rtt);
            let _ = g.on_state(at + Duration::from_millis(50), &alive(150), rtt, AnticheatMode::Kick);
            for step in 1..=10i16 {
                let tick = at + Duration::from_millis(50 + (step as u64) * 40);
                let _ = g.on_state(tick, &alive(150 + step * 5), rtt, AnticheatMode::Kick);
            }
        }
        let trigger = g.on_state(t + Duration::from_millis(2600), &alive(200), rtt, AnticheatMode::Kick);
        assert!(matches!(
            trigger,
            Some(Outcome::Trigger(Report { kind: Detection::AutoHeal, hits: 4, damage: 200, healed: 200, health: 200, .. }))
        ), "expected smooth cheat regen above 105 HP to trigger AutoHeal, got {trigger:?}");
    }

    #[test]
    fn extreme_armour_spikes_do_not_overflow_or_poison_carry() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(40);
        let t = t0 + Duration::from_secs(3);

        // Oscillating 0.0 -> 2.2e9 -> 0.0 must not panic, wrap `healed` negative, or poison carry.
        let mut g = GodModeGuard::new(t0);
        assert_eq!(g.on_state(t, &alive_armoured(200, 0.0), rtt, AnticheatMode::Kick), None);
        for i in 0..4u64 {
            let at = t + Duration::from_millis(i * 600);
            g.on_impact(at, 50, rtt);
            let _ = g.on_state(at + Duration::from_millis(100), &alive_armoured(200, 2.2e9), rtt, AnticheatMode::Kick);
            let _ = g.on_state(at + Duration::from_millis(250), &alive_armoured(200, 0.0), rtt, AnticheatMode::Kick);
        }
        let trigger = g.on_state(t + Duration::from_millis(2500), &alive_armoured(200, 0.0), rtt, AnticheatMode::Kick);
        match trigger {
            Some(Outcome::Trigger(r)) => {
                assert_eq!(r.kind, Detection::AutoHeal);
                assert!(r.healed > 0, "healed must stay positive without wrapping: {r:?}");
                assert!(r.armour_lost > 0, "armour_lost must stay positive: {r:?}");
            }
            other => panic!("expected AutoHeal trigger after 2.2e9 armour spikes, got {other:?}"),
        }
        assert!(g.armour_carry.is_finite() && (0.0..=1.0).contains(&g.armour_carry));
        assert!(g.armour_gain_carry.is_finite() && (0.0..=1.0).contains(&g.armour_gain_carry));

        // Oscillating 0.0 -> f32::MAX -> 0.0 keeps carry clean and allows subsequent fractional carry tracking.
        let mut g = GodModeGuard::new(t0);
        assert_eq!(g.on_state(t, &alive_armoured(200, 0.0), rtt, AnticheatMode::Kick), None);
        assert_eq!(g.on_state(t + Duration::from_millis(100), &alive_armoured(200, f32::MAX), rtt, AnticheatMode::Kick), None);
        assert_eq!(g.on_state(t + Duration::from_millis(200), &alive_armoured(200, 0.0), rtt, AnticheatMode::Kick), None);
        assert_eq!(g.on_state(t + Duration::from_millis(300), &alive_armoured(200, f32::MAX), rtt, AnticheatMode::Kick), None);
        assert_eq!(g.on_state(t + Duration::from_millis(400), &alive_armoured(200, 100.0), rtt, AnticheatMode::Kick), None);
        assert!(g.armour_carry.is_finite() && (0.0..=1.0).contains(&g.armour_carry));
        assert!(g.armour_gain_carry.is_finite() && (0.0..=1.0).contains(&g.armour_gain_carry));

        // Fractional armour loss still accumulates cleanly right after f32::MAX spikes.
        assert_eq!(g.on_state(t + Duration::from_millis(500), &alive_armoured(200, 99.6), rtt, AnticheatMode::Kick), None);
        assert_eq!(g.on_state(t + Duration::from_millis(600), &alive_armoured(200, 99.2), rtt, AnticheatMode::Kick), None);
        assert_eq!(g.on_state(t + Duration::from_millis(700), &alive_armoured(200, 98.8), rtt, AnticheatMode::Kick), None);
        assert_eq!(g.losses.back().map(|l| l.armour), Some(1));

        // 3 consecutive f32::MAX samples trigger AbnormalArmour cleanly with saturated armour=i32::MAX.
        let mut g = GodModeGuard::new(t0);
        assert_eq!(g.on_state(t0 + Duration::from_millis(100), &alive_armoured(200, f32::MAX), rtt, AnticheatMode::Kick), None);
        assert_eq!(g.on_state(t0 + Duration::from_millis(200), &alive_armoured(200, f32::MAX), rtt, AnticheatMode::Kick), None);
        let max_trig = g.on_state(t0 + Duration::from_millis(300), &alive_armoured(200, f32::MAX), rtt, AnticheatMode::Kick);
        assert!(matches!(
            max_trig,
            Some(Outcome::Trigger(Report { kind: Detection::AbnormalArmour, armour: Some(i32::MAX), .. }))
        ), "expected AbnormalArmour trigger with i32::MAX, got {max_trig:?}");
    }

    #[test]
    fn catches_low_hp_auto_heal_bypass() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(40);
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive(99), rtt, AnticheatMode::Kick), None);

        // Cheater auto-heals back to 99 HP after each 50-dmg hit.
        for i in 0..4u64 {
            let at = t + Duration::from_millis(i * 600);
            g.on_impact(at, 50, rtt);
            let _ = g.on_state(at + Duration::from_millis(100), &alive(49), rtt, AnticheatMode::Kick);
            let _ = g.on_state(at + Duration::from_millis(250), &alive(99), rtt, AnticheatMode::Kick);
        }
        let trigger = g.on_state(t + Duration::from_millis(2500), &alive(99), rtt, AnticheatMode::Kick);
        assert!(matches!(
            trigger,
            Some(Outcome::Trigger(Report { kind: Detection::AutoHeal, hits: 4, damage: 200, healed: 200, health: 99, .. }))
        ), "expected AutoHeal trigger at 99 HP, got {trigger:?}");
    }

    #[test]
    fn vest_plus_health_pickup_does_not_trigger_or_near_miss() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(40);
        for start_hp in [200i16, 150i16] {
            let mut g = GodModeGuard::new(t0);
            let t = t0 + Duration::from_secs(3);
            assert_eq!(g.on_state(t, &alive_armoured(start_hp, 0.0), rtt, AnticheatMode::Kick), None);

            // 4 settled hits (160 dmg): player takes 80 HP damage, equips ONE vest
            // (0 -> 100 armour) AND grabs ONE health pickup (+25 HP), then soaks 80
            // dmg on armour. Combined gain is 125 across 2 ticks, but HP and armour
            // are tracked separately so neither triggers nor near-misses.
            g.on_impact(t, 40, rtt);
            assert_eq!(g.on_state(t + Duration::from_millis(200), &alive_armoured(start_hp - 40, 0.0), rtt, AnticheatMode::Kick), None);
            g.on_impact(t + Duration::from_millis(600), 40, rtt);
            assert_eq!(g.on_state(t + Duration::from_millis(800), &alive_armoured(start_hp - 80, 0.0), rtt, AnticheatMode::Kick), None);
            assert_eq!(g.on_state(t + Duration::from_millis(1000), &alive_armoured(start_hp - 80, 100.0), rtt, AnticheatMode::Kick), None);
            assert_eq!(g.on_state(t + Duration::from_millis(1100), &alive_armoured(start_hp - 55, 100.0), rtt, AnticheatMode::Kick), None);
            g.on_impact(t + Duration::from_millis(1200), 40, rtt);
            assert_eq!(g.on_state(t + Duration::from_millis(1400), &alive_armoured(start_hp - 55, 60.0), rtt, AnticheatMode::Kick), None);
            g.on_impact(t + Duration::from_millis(1800), 40, rtt);
            assert_eq!(g.on_state(t + Duration::from_millis(2000), &alive_armoured(start_hp - 55, 20.0), rtt, AnticheatMode::Kick), None);
            assert_eq!(g.on_state(t + Duration::from_millis(3000), &alive_armoured(start_hp - 55, 20.0), rtt, AnticheatMode::Kick), None);
        }

        // Low-HP natural regen (60 -> 100) followed by ONE medkit (+80 -> 180, above 105)
        // plus ONE vest (+100 armour) must not combine regen ticks with the medkit.
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive_armoured(100, 0.0), rtt, AnticheatMode::Kick), None);
        g.on_impact(t, 40, rtt);
        assert_eq!(g.on_state(t + Duration::from_millis(50), &alive_armoured(60, 0.0), rtt, AnticheatMode::Kick), None);
        for step in 1..=40i16 {
            let tick = t + Duration::from_millis(50 + (step as u64) * 20);
            assert_eq!(g.on_state(tick, &alive_armoured(60 + step, 0.0), rtt, AnticheatMode::Kick), None);
        }
        // One medkit (+80 HP -> 180) and one vest (+100 armour), followed by 3 more 40-dmg hits.
        assert_eq!(g.on_state(t + Duration::from_millis(950), &alive_armoured(180, 0.0), rtt, AnticheatMode::Kick), None);
        assert_eq!(g.on_state(t + Duration::from_millis(1050), &alive_armoured(180, 100.0), rtt, AnticheatMode::Kick), None);
        g.on_impact(t + Duration::from_millis(1100), 40, rtt);
        assert_eq!(g.on_state(t + Duration::from_millis(1200), &alive_armoured(180, 60.0), rtt, AnticheatMode::Kick), None);
        g.on_impact(t + Duration::from_millis(1600), 40, rtt);
        assert_eq!(g.on_state(t + Duration::from_millis(1700), &alive_armoured(180, 20.0), rtt, AnticheatMode::Kick), None);
        g.on_impact(t + Duration::from_millis(2100), 40, rtt);
        assert_eq!(g.on_state(t + Duration::from_millis(2200), &alive_armoured(160, 0.0), rtt, AnticheatMode::Kick), None);
        assert_eq!(g.on_state(t + Duration::from_millis(3200), &alive_armoured(160, 0.0), rtt, AnticheatMode::Kick), None);
    }

    #[test]
    fn dropped_datagrams_during_natural_low_hp_regen_do_not_trigger() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(40);
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive(100), rtt, AnticheatMode::Kick), None);

        // Same +1 HP / 20ms (50 HP/s) low-HP regen as natural_low_hp_regen, but
        // with 200ms and 400ms UDP drops that coalesce gains into +10/+20 jumps
        // across 4 cycles (160 HP regenerated total, never exceeding 100 HP).
        for i in 0..4u64 {
            let at = t + Duration::from_millis(i * 1000);
            g.on_impact(at, 40, rtt);
            assert_eq!(g.on_state(at + Duration::from_millis(50), &alive(60), rtt, AnticheatMode::Kick), None);
            // 200ms gap -> +10 HP (50 HP/s)
            assert_eq!(g.on_state(at + Duration::from_millis(250), &alive(70), rtt, AnticheatMode::Kick), None);
            // 400ms gap -> +20 HP (50 HP/s)
            assert_eq!(g.on_state(at + Duration::from_millis(650), &alive(90), rtt, AnticheatMode::Kick), None);
            // 200ms gap -> +10 HP (50 HP/s)
            assert_eq!(g.on_state(at + Duration::from_millis(850), &alive(100), rtt, AnticheatMode::Kick), None);
        }
        assert_eq!(g.on_state(t + Duration::from_secs(5), &alive(100), rtt, AnticheatMode::Kick), None);
    }

    #[test]
    fn repeated_stall_gaps_only_log_near_miss_and_never_kick() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(50);
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive(200), rtt, AnticheatMode::Kick), None);

        // Three hits spread across 1s while client experiences back-to-back >STALL_GAP freezes.
        g.on_impact(t + Duration::from_millis(100), 50, rtt);
        g.on_impact(t + Duration::from_millis(600), 50, rtt);
        g.on_impact(t + Duration::from_millis(1100), 50, rtt);

        // First >2s gap defers each hit once without settling.
        assert_eq!(g.on_state(t + Duration::from_millis(2500), &alive(200), rtt, AnticheatMode::Kick), None);
        // Second >2s gap settles the deferred hits, but post-stall hits only emit
        // NearMiss telemetry and never Trigger a kick on a lagging/freezing player.
        let second = g.on_state(t + Duration::from_millis(5000), &alive(200), rtt, AnticheatMode::Kick);
        assert!(matches!(
            second,
            Some(Outcome::NearMiss(Report { kind: Detection::Invincible, hits: 3, damage: 150, hp_lost: 0, .. }))
        ), "expected NearMiss (log-only) after back-to-back stalls, got {second:?}");

        // A third >2s gap still cannot kick (cooldown suppresses duplicate NearMiss).
        assert_eq!(g.on_state(t + Duration::from_millis(7500), &alive(200), rtt, AnticheatMode::Kick), None);

        // Once the connection stabilizes and clean (non-stalled) hits are absorbed
        // without health moving, Invincible still triggers normally.
        let t2 = t + Duration::from_secs(8);
        assert_eq!(g.on_state(t2, &alive(200), rtt, AnticheatMode::Kick), None);
        g.on_impact(t2, 20, rtt);
        assert_eq!(g.on_state(t2 + Duration::from_millis(500), &alive(200), rtt, AnticheatMode::Kick), None);
        g.on_impact(t2 + Duration::from_millis(500), 20, rtt);
        assert_eq!(g.on_state(t2 + Duration::from_secs(1), &alive(200), rtt, AnticheatMode::Kick), None);
        g.on_impact(t2 + Duration::from_secs(1), 20, rtt);
        let trigger = g.on_state(t2 + Duration::from_millis(1650), &alive(200), rtt, AnticheatMode::Kick);
        assert!(matches!(
            trigger,
            Some(Outcome::Trigger(Report { kind: Detection::Invincible, hits: 3, damage: 60, hp_lost: 0, .. }))
        ), "expected Invincible trigger once clean hits settle after stalls, got {trigger:?}");
    }

    #[test]
    fn repeated_combat_stalls_emit_stall_pattern_near_miss_without_kicking() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(50);
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive(200), rtt, AnticheatMode::Kick), None);

        // Client freezes >2.1s across three consecutive combat bursts inside WINDOW.
        g.on_impact(t + Duration::from_millis(100), 50, rtt);
        g.on_impact(t + Duration::from_millis(200), 50, rtt);
        assert_eq!(g.on_state(t + Duration::from_millis(2200), &alive(200), rtt, AnticheatMode::Kick), None);

        g.on_impact(t + Duration::from_millis(2300), 50, rtt);
        let second = g.on_state(t + Duration::from_millis(4500), &alive(200), rtt, AnticheatMode::Kick);
        assert!(matches!(
            second,
            None | Some(Outcome::NearMiss(Report { kind: Detection::Invincible, .. }))
        ), "two stalls must never kick, got {second:?}");

        g.on_impact(t + Duration::from_millis(4600), 50, rtt);
        let third = g.on_state(t + Duration::from_millis(6800), &alive(200), rtt, AnticheatMode::Kick);
        match third {
            Some(Outcome::NearMiss(r)) => {
                assert_eq!(r.kind, Detection::StallPattern);
                assert!(r.event_line(11, "near_miss").contains("kind=stall_pattern "));
            }
            other => panic!("expected StallPattern near-miss after 3 combat stalls, got {other:?}"),
        }
    }

    #[test]
    fn network_jitter_with_client_timestamps_does_not_false_trigger_auto_heal() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(40);
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        let at_ms = |health: i16, client_ms: u32| PlayerState {
            health,
            time: client_ms,
            ..PlayerState::default()
        };
        assert_eq!(g.on_state(t, &at_ms(100, 1_000), rtt, AnticheatMode::Kick), None);

        // Simulate UDP arrival jitter: packet A arrives 150 ms late, followed 50 ms
        // later by an on-time packet carrying +10 HP of 50 HP/s natural regen
        // (server state_gap_ms = 50 ms, but sender clock advanced 200 ms).
        for i in 0..4u64 {
            let base = t + Duration::from_millis(i * 1200);
            let client_base = 1_000 + (i as u32) * 1_200;
            g.on_impact(base, 40, rtt);
            assert_eq!(g.on_state(base + Duration::from_millis(50), &at_ms(60, client_base + 50), rtt, AnticheatMode::Kick), None);
            // Delayed packet (client +250 ms arrives at server +400 ms) -> +10 HP over 200 ms.
            assert_eq!(g.on_state(base + Duration::from_millis(400), &at_ms(70, client_base + 250), rtt, AnticheatMode::Kick), None);
            // On-time packet right behind it (server gap = 50 ms, client gap = 200 ms) -> +10 HP (50 HP/s).
            assert_eq!(g.on_state(base + Duration::from_millis(450), &at_ms(80, client_base + 450), rtt, AnticheatMode::Kick), None);
            // Another jittered pair (server gap = 50 ms, client gap = 400 ms) -> +20 HP (50 HP/s).
            assert_eq!(g.on_state(base + Duration::from_millis(800), &at_ms(80, client_base + 450), rtt, AnticheatMode::Kick), None);
            assert_eq!(g.on_state(base + Duration::from_millis(850), &at_ms(100, client_base + 850), rtt, AnticheatMode::Kick), None);
        }
        assert_eq!(g.on_state(t + Duration::from_secs(6), &at_ms(100, 7_000), rtt, AnticheatMode::Kick), None);
    }

    #[test]
    fn inflated_client_clock_cannot_hide_instant_refills() {
        // Same loop as `catches_combat_auto_heal_loop`, but the client claims a
        // full second passed between every state so each +50 refill would read
        // as 50 HP/s. Its clock runs ahead of the server's, so it is ignored.
        let t0 = Instant::now();
        let rtt = Duration::from_millis(40);
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        let mut clock = 1_000u32;
        let mut state = |health: i16| {
            clock += 1_000;
            PlayerState { health, time: clock, ..PlayerState::default() }
        };
        assert_eq!(g.on_state(t, &state(200), rtt, AnticheatMode::Kick), None);
        let mut outcomes = Vec::new();
        for i in 0..4u64 {
            let at = t + Duration::from_millis(i * 600);
            g.on_impact(at, 50, rtt);
            outcomes.push(g.on_state(at + Duration::from_millis(100), &state(150), rtt, AnticheatMode::Kick));
            outcomes.push(g.on_state(at + Duration::from_millis(250), &state(200), rtt, AnticheatMode::Kick));
        }
        outcomes.push(g.on_state(t + Duration::from_millis(2500), &state(200), rtt, AnticheatMode::Kick));
        assert!(outcomes.iter().any(|o| matches!(o, Some(Outcome::Trigger(Report { kind: Detection::AutoHeal, .. })))),
            "an inflated sender clock hid the refills: {outcomes:?}");
    }

    #[test]
    fn client_clock_credit_is_capped_even_within_the_ahead_tolerance() {
        // The client keeps its clock inside the ahead tolerance by barely moving
        // it on damage states and jumping it on refill states. The credit per
        // state is capped, so a +50 refill over 150 ms of arrival gap is judged
        // over at most 350 ms (~143 HP/s) and still counts as fast.
        let t0 = Instant::now();
        let rtt = Duration::from_millis(40);
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        let base = 1_000u32;
        assert_eq!(
            g.on_state(t, &PlayerState { health: 200, time: base, ..PlayerState::default() }, rtt, AnticheatMode::Kick),
            None
        );
        let mut last = base;
        let mut outcomes = Vec::new();
        for i in 0..4u64 {
            let at = t + Duration::from_millis(i * 600);
            g.on_impact(at, 50, rtt);
            last += 1;
            let hurt = PlayerState { health: 150, time: last, ..PlayerState::default() };
            outcomes.push(g.on_state(at + Duration::from_millis(100), &hurt, rtt, AnticheatMode::Kick));
            let served = (i * 600 + 250) as u32;
            last = (base + served + CLIENT_CLOCK_AHEAD_TOLERANCE_MS as u32).max(last + 1);
            let healed = PlayerState { health: 200, time: last, ..PlayerState::default() };
            outcomes.push(g.on_state(at + Duration::from_millis(250), &healed, rtt, AnticheatMode::Kick));
        }
        last += 1;
        let tail = PlayerState { health: 200, time: last, ..PlayerState::default() };
        outcomes.push(g.on_state(t + Duration::from_millis(2500), &tail, rtt, AnticheatMode::Kick));
        assert!(outcomes.iter().any(|o| matches!(o, Some(Outcome::Trigger(Report { kind: Detection::AutoHeal, .. })))),
            "capped client-clock credit still hid the refills: {outcomes:?}");
    }

    #[test]
    fn a_sender_clock_that_goes_back_is_ignored_until_the_next_anchor() {
        let t0 = Instant::now();
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.rate_gap_ms(t, 1_000, None, 0), 0);
        // Honest jitter: 50 ms arrival gap, 200 ms on the sender's clock.
        assert_eq!(g.rate_gap_ms(t + Duration::from_millis(250), 1_250, Some(1_050), 50), 200);
        // Back on the sender's clock: distrusted from now on.
        assert_eq!(g.rate_gap_ms(t + Duration::from_millis(300), 1_200, Some(1_250), 50), 50);
        assert_eq!(g.rate_gap_ms(t + Duration::from_millis(350), 1_400, Some(1_200), 50), 50);
        // A respawn anchors again.
        g.anchor_clock(t + Duration::from_millis(400), 1_450);
        assert_eq!(g.rate_gap_ms(t + Duration::from_millis(450), 1_650, Some(1_450), 50), 200);
    }

    #[test]
    fn unsolicited_respawn_while_alive_cannot_wipe_pending_hits() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(50);
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive(200), rtt, AnticheatMode::Kick), None);

        g.on_impact(t, 20, rtt);
        g.on_respawned(t + Duration::from_millis(200));
        g.on_impact(t + Duration::from_millis(400), 20, rtt);
        g.on_respawned(t + Duration::from_millis(600));
        g.on_impact(t + Duration::from_millis(800), 20, rtt);

        let trigger = g.on_state(t + Duration::from_millis(1600), &alive(200), rtt, AnticheatMode::Kick);
        assert!(matches!(
            trigger,
            Some(Outcome::Trigger(Report { kind: Detection::Invincible, hits: 3, damage: 60, hp_lost: 0, .. }))
        ), "unsolicited on_respawned while alive must not reset guard: {trigger:?}");
    }
}
