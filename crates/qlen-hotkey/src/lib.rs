#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod mac;
#[cfg(target_os = "windows")]
pub mod win;

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum HotkeyError {
    #[error("invalid hotkey specification: {0}")]
    InvalidSpec(String),

    #[error("hotkey registration conflict (owned by another app)")]
    Conflict,

    #[error("hotkey backend not yet implemented on this platform ({0})")]
    UnsupportedPlatform(&'static str),
}

pub type HotkeyResult<T> = Result<T, HotkeyError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HotkeyAction {
    SaveReplay,
    ToggleRecord,
    AddBookmark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeyCombo {
    pub modifiers: Modifiers,
    pub key: String,
}

impl KeyCombo {
    /// Parses a human-readable hotkey like `"Alt+F10"` or `"Ctrl+Shift+R"`.
    pub fn parse(spec: &str) -> HotkeyResult<Self> {
        let mut modifiers = Modifiers::default();
        let mut key: Option<String> = None;

        for raw in spec.split('+').map(str::trim).filter(|s| !s.is_empty()) {
            match raw.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => modifiers.ctrl = true,
                "alt" | "option" => modifiers.alt = true,
                "shift" => modifiers.shift = true,
                "win" | "super" | "cmd" | "meta" => modifiers.meta = true,
                _ => {
                    if key.is_some() {
                        return Err(HotkeyError::InvalidSpec(spec.to_string()));
                    }
                    key = Some(raw.to_ascii_uppercase());
                }
            }
        }

        let key = key.ok_or_else(|| HotkeyError::InvalidSpec(spec.to_string()))?;
        Ok(Self { modifiers, key })
    }
}

/// Checks hotkeys the user typed. The error text is for the user.
pub fn check_hotkeys(specs: [&str; 3]) -> Result<(), String> {
    const NAMED_KEYS: [&str; 14] = [
        "SPACE",
        "ENTER",
        "RETURN",
        "ESC",
        "ESCAPE",
        "TAB",
        "HOME",
        "END",
        "INSERT",
        "INS",
        "DELETE",
        "DEL",
        "PAUSE",
        "PRINTSCREEN",
    ];
    let mut seen = HashSet::new();
    for spec in specs {
        let combo =
            KeyCombo::parse(spec).map_err(|_| format!("{spec} is not a key combination"))?;
        let key = combo.key.as_str();
        let is_f_key = key
            .strip_prefix('F')
            .and_then(|n| n.parse::<u32>().ok())
            .is_some_and(|n| (1..=24).contains(&n));
        let is_char = key.len() == 1 && key.bytes().all(|b| b.is_ascii_alphanumeric());
        if !is_f_key && !is_char && !NAMED_KEYS.contains(&key) {
            return Err(format!(
                "{spec} cannot be used. Try a letter, a digit or F1 to F24"
            ));
        }
        let m = combo.modifiers;
        let works_alone = is_f_key || key == "PAUSE" || key == "PRINTSCREEN";
        if !works_alone && !(m.ctrl || m.alt || m.meta) {
            // Shift+A would block typing a capital A in every program.
            return Err(format!("{spec} would block normal typing. Add Ctrl or Alt"));
        }
        if !seen.insert(combo) {
            return Err(format!("{spec} is already used for another action"));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedRegistration {
    pub action: HotkeyAction,
    pub combo: KeyCombo,
    pub is_primary: bool,
}

/// Plans hotkey registrations following ZergVOD Lesson #18:
/// 1. Register all primary hotkeys first.
/// 2. Add `+Shift`, `+Ctrl`, and `+Ctrl+Shift` combat-modifier tolerance variants ONLY when
///    they do not collide with any primary hotkey or previously planned variant.
pub fn plan_combat_tolerant_registrations(
    bindings: &[(HotkeyAction, KeyCombo)],
    combat_tolerance: bool,
) -> Vec<PlannedRegistration> {
    let mut claimed: HashSet<KeyCombo> = HashSet::new();
    let mut plan = Vec::new();

    for (action, combo) in bindings {
        if claimed.insert(combo.clone()) {
            plan.push(PlannedRegistration {
                action: *action,
                combo: combo.clone(),
                is_primary: true,
            });
        }
    }

    if !combat_tolerance {
        return plan;
    }

    for (action, combo) in bindings {
        let mut variants = Vec::new();
        if !combo.modifiers.shift {
            let mut m = combo.modifiers;
            m.shift = true;
            variants.push(KeyCombo {
                modifiers: m,
                key: combo.key.clone(),
            });
        }
        if !combo.modifiers.ctrl {
            let mut m = combo.modifiers;
            m.ctrl = true;
            variants.push(KeyCombo {
                modifiers: m,
                key: combo.key.clone(),
            });
        }
        if !combo.modifiers.shift && !combo.modifiers.ctrl {
            let mut m = combo.modifiers;
            m.shift = true;
            m.ctrl = true;
            variants.push(KeyCombo {
                modifiers: m,
                key: combo.key.clone(),
            });
        }

        for variant in variants {
            if claimed.insert(variant.clone()) {
                plan.push(PlannedRegistration {
                    action: *action,
                    combo: variant,
                    is_primary: false,
                });
            }
        }
    }

    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_hotkeys_always_precede_and_never_collide_with_combat_variants() {
        let save = KeyCombo::parse("Alt+F10").expect("parse save");
        let rec = KeyCombo::parse("Ctrl+Alt+F10").expect("parse rec");
        let plan = plan_combat_tolerant_registrations(
            &[
                (HotkeyAction::SaveReplay, save),
                (HotkeyAction::ToggleRecord, rec.clone()),
            ],
            true,
        );

        // First two must be primary registrations.
        assert!(plan[0].is_primary && plan[0].action == HotkeyAction::SaveReplay);
        assert!(plan[1].is_primary && plan[1].action == HotkeyAction::ToggleRecord);

        // `Ctrl+Alt+F10` must stay owned by ToggleRecord and NOT be overwritten by SaveReplay's +Ctrl variant.
        let ctrl_alt_f10: Vec<_> = plan.iter().filter(|p| p.combo == rec).collect();
        assert_eq!(ctrl_alt_f10.len(), 1);
        assert_eq!(ctrl_alt_f10[0].action, HotkeyAction::ToggleRecord);
    }

    #[test]
    fn hotkeys_that_block_typing_or_clash_are_refused() {
        let check = |a| check_hotkeys([a, "Alt+F9", "Alt+M"]);
        for good in [
            "Alt+F10",
            "F10",
            "Shift+F5",
            "Ctrl+Alt+1",
            "Pause",
            "Win+Space",
        ] {
            assert_eq!(check(good), Ok(()), "{good}");
        }
        for bad in [
            "Shift+A", "A", "Home", "Alt+-", "Ctrl+F25", "Ctrl", "", "alt+f9",
        ] {
            assert!(check(bad).is_err(), "{bad}");
        }
    }
}
