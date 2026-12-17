//! Local empty-world rules (stamina, focus). Remember only changes made to the current ped.
use larp_mod_api::{
    Guid, Mod,
    script::{ped, player},
};
use std::sync::Mutex;

struct Limits {
    entity: Guid,
    previous_drain: Option<f32>,
    reported: Option<f32>,
    disabled: [bool; 2],
}

static CURRENT: Mutex<Option<Limits>> = Mutex::new(None);

impl Limits {
    fn restore(self, m: &Mod) {
        if !crate::world::exists(m, self.entity) {
            return;
        }
        if let Some(rate) = self.previous_drain {
            ped::set_stamina_depletion_multiplier(m, self.entity, rate);
        }
        for (slot, changed) in self.disabled.into_iter().enumerate() {
            if changed {
                player::special_ability_set_disabled(m, self.entity, slot as i32, 0);
            }
        }
    }
}

pub fn clear(m: &Mod) {
    let previous = CURRENT.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(previous) = previous {
        previous.restore(m);
    }
}

/// `drain`: the stamina drain to hold (`None`: the game's own);
/// `no_focus`: the player's abilities (focus) off.
pub fn apply(m: &Mod, entity: Guid, drain: Option<f32>, no_focus: bool) {
    let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    if current.as_ref().is_some_and(|old| old.entity != entity) {
        if let Some(old) = current.take() {
            old.restore(m);
        }
    }
    let limits = current.get_or_insert_with(|| Limits {
        entity,
        previous_drain: None,
        reported: None,
        disabled: [false; 2],
    });
    let Some(drain) = drain else {
        // Stamina left as the game has it: give back a drain changed before.
        if let Some(rate) = limits.previous_drain.take() {
            ped::set_stamina_depletion_multiplier(m, entity, rate);
        }
        focus(m, entity, limits, no_focus);
        return;
    };
    if let Some(rate) = ped::get_stamina_depletion_multiplier(m, entity)
        .filter(|rate| rate.is_finite() && *rate != drain)
    {
        if ped::set_stamina_depletion_multiplier(m, entity, drain).is_some() {
            limits.previous_drain.get_or_insert(rate);
        }
    }
    // Restore spent stamina on entry and cover scripted drains that bypass the multiplier.
    if drain == 0.0
        && let Some((maximum, value)) =
            ped::get_ped_max_stamina(m, entity).zip(ped::get_ped_stamina(m, entity))
        && maximum.is_finite()
        && maximum > 0.0
        && value >= 0.0
        && value < maximum
    {
        ped::restore_ped_stamina(m, entity, maximum - value);
    }
    focus(m, entity, limits, no_focus);
    if limits.reported != Some(drain) {
        let actual = ped::get_stamina_depletion_multiplier(m, entity);
        let enabled = [0, 1].map(|slot| player::is_special_ability_enabled(m, entity, slot));
        let active = [0, 1].map(|slot| player::is_special_ability_active(m, entity, slot));
        m.log(&format!("empty world: stamina drain requested={drain} actual={actual:?}, abilities enabled={enabled:?} active={active:?}"));
        limits.reported = Some(drain);
    }
}

/// Focus off (`off`), or given back where this turned it off.
fn focus(m: &Mod, entity: Guid, limits: &mut Limits, off: bool) {
    // The title disables both player ability slots with (PLAYER_PED_ID, slot, 1).
    for (slot, changed) in limits.disabled.iter_mut().enumerate() {
        let slot = slot as i32;
        if off {
            if player::is_special_ability_enabled(m, entity, slot) == Some(true)
                && player::special_ability_set_disabled(m, entity, slot, 1).is_some()
            {
                *changed = true;
            }
        } else if *changed {
            player::special_ability_set_disabled(m, entity, slot, 0);
            *changed = false;
        }
    }
}
