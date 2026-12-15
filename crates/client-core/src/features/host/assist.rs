//! Assistance permissions, code policy and stored settings.
use crate::i18n::t;
use anyhow::{Result, ensure};
use farwing_protocol::crypto;
use rand::Rng;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    #[default]
    Password,
    Confirmation,
    PasswordConfirmation,
}
impl Mode {
    pub const ALL: [Self; 3] = [
        Self::Password,
        Self::Confirmation,
        Self::PasswordConfirmation,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Password => t().features.assist_mode_code,
            Self::Confirmation => t().features.assist_mode_approval,
            Self::PasswordConfirmation => t().features.assist_mode_code_and_approval,
        }
    }
    pub fn wire(self) -> farwing_protocol::api::AssistMode {
        match self {
            Self::Password => farwing_protocol::api::AssistMode::Password,
            Self::Confirmation => farwing_protocol::api::AssistMode::Confirmation,
            Self::PasswordConfirmation => farwing_protocol::api::AssistMode::PasswordConfirmation,
        }
    }
    pub fn needs_password(self) -> bool {
        self != Self::Confirmation
    }
    pub fn needs_confirmation(self) -> bool {
        self != Self::Password
    }
}

// Deliberately no Debug: this configuration contains the local access code.
#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Passwords {
    #[default]
    Random,
    Custom,
    Both,
}
impl Passwords {
    pub const ALL: [Self; 3] = [Self::Random, Self::Custom, Self::Both];
    pub fn label(self) -> &'static str {
        match self {
            Self::Random => t().features.assist_code_temporary,
            Self::Custom => t().features.assist_code_fixed,
            Self::Both => t().features.assist_code_either,
        }
    }
    pub fn random(self) -> bool {
        self != Self::Custom
    }
    pub fn custom(self) -> bool {
        self != Self::Random
    }
}

/// When the temporary code changes by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Rotation {
    /// Once the visitors it let in have left.
    AfterVisit,
    Hours(u32),
    Never,
}
impl Default for Rotation {
    fn default() -> Self {
        Self::AfterVisit
    }
}
impl Rotation {
    pub const ALL: [Self; 5] = [
        Self::AfterVisit,
        Self::Hours(6),
        Self::Hours(24),
        Self::Hours(168),
        Self::Never,
    ];
    /// `after-visit`, `never`, or hours (`6h`) or days (`1d`) of [`Self::ALL`].
    pub fn parse(text: &str) -> Result<Self> {
        let rotation = match text {
            "after-visit" => Self::AfterVisit,
            "never" => Self::Never,
            _ => {
                let (number, unit) = text.split_at(text.len().saturating_sub(1));
                let number: u32 = number.parse().map_err(|_| anyhow::anyhow!("{text}"))?;
                match unit {
                    "h" => Self::Hours(number),
                    "d" => Self::Hours(number.saturating_mul(24)),
                    _ => anyhow::bail!("{text}"),
                }
            }
        };
        ensure!(Self::ALL.contains(&rotation), "{text}");
        Ok(rotation)
    }
    pub fn label(self) -> String {
        let text = &t().features;
        match self {
            Self::AfterVisit => text.assist_rotation_after_visit.into(),
            Self::Hours(hours) if hours % 24 == 0 => (text.assist_rotation_days)(hours / 24),
            Self::Hours(hours) => (text.assist_rotation_hours)(hours),
            Self::Never => text.assist_rotation_never.into(),
        }
    }
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    pub enabled: bool,
    pub mode: Mode,
    pub code: String,
    /// When `code` was made (Unix seconds).
    #[serde(default)]
    pub code_made_at: i64,
    #[serde(default)]
    pub rotation: Rotation,
    #[serde(default)]
    pub passwords: Passwords,
    #[serde(default)]
    pub custom_code: String,
    /// Capabilities an assisting participant gets; `None` is the default
    /// template (`farwing_protocol::caps::DEFAULT_ASSIST`).
    #[serde(default)]
    pub grants: Option<Vec<String>>,
}
impl Settings {
    /// Capabilities that may be offered to assistance. Power, ports and
    /// diagnostics stay with account devices and friends.
    pub const OFFERED: &[&str] = &[
        farwing_protocol::caps::CONTROL,
        farwing_protocol::caps::CLIPBOARD,
        farwing_protocol::caps::FILES,
        farwing_protocol::caps::AUDIO,
        farwing_protocol::caps::MICROPHONE,
        farwing_protocol::caps::ANNOTATION,
        farwing_protocol::caps::DISPLAY,
    ];
    /// The capabilities of an assisting participant; viewing is always
    /// included.
    pub fn grants(&self) -> Vec<String> {
        let mut grants: Vec<String> = match &self.grants {
            Some(grants) => grants
                .iter()
                .filter(|cap| Self::OFFERED.contains(&cap.as_str()))
                .cloned()
                .collect(),
            None => farwing_protocol::caps::DEFAULT_ASSIST
                .iter()
                .map(|cap| (*cap).to_owned())
                .collect(),
        };
        grants.push(farwing_protocol::caps::VIEW.to_owned());
        farwing_protocol::caps::normalize(&grants)
    }
    pub fn valid_custom_code(code: &str) -> bool {
        (8..=16).contains(&code.len())
            && code.bytes().all(|b| b.is_ascii_alphanumeric())
            && code.bytes().any(|b| b.is_ascii_alphabetic())
            && code.bytes().any(|b| b.is_ascii_digit())
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.code.is_empty()
                || ((8..=32).contains(&self.code.len())
                    && self.code.bytes().all(|b| b.is_ascii_alphanumeric())
                    && self.code.bytes().any(|b| b.is_ascii_alphabetic())
                    && self.code.bytes().any(|b| b.is_ascii_digit())),
            "{}",
            t().features.assist_temporary_code_invalid
        );
        ensure!(
            self.custom_code.is_empty() || Self::valid_custom_code(&self.custom_code),
            "{}",
            t().features.assist_fixed_code_invalid
        );
        ensure!(
            Rotation::ALL.contains(&self.rotation),
            "{}",
            t().features.assist_temporary_code_invalid
        );
        ensure!(
            self.grants.as_ref().is_none_or(|grants| grants
                .iter()
                .all(|cap| cap == farwing_protocol::caps::VIEW
                    || Self::OFFERED.contains(&cap.as_str()))),
            "{}",
            t().features.assist_grants_invalid
        );
        if self.enabled && self.mode.needs_password() {
            ensure!(
                !self.passwords.random() || !self.code.is_empty(),
                "{}",
                t().features.assist_no_temporary_code
            );
            ensure!(
                !self.passwords.custom() || !self.custom_code.is_empty(),
                "{}",
                t().features.assist_no_fixed_code
            );
        }
        Ok(())
    }
    /// The codes a controller may use, one per PAKE slot: the random code
    /// in slot 0 and the custom password in slot 1. Unused slots are `None`.
    pub fn slot_codes(&self) -> [Option<&str>; crypto::ASSIST_PAKE_SLOTS] {
        [
            (self.passwords.random() && !self.code.is_empty()).then_some(self.code.as_str()),
            (self.passwords.custom() && !self.custom_code.is_empty())
                .then_some(self.custom_code.as_str()),
        ]
    }
    /// Whether the temporary code is due for a new one: by its age, or
    /// `visit_ended` (the last visitor admitted while it was in use left).
    pub fn rotation_due(&self, now: i64, visit_ended: bool) -> bool {
        if !self.enabled || !self.mode.needs_password() || !self.passwords.random() {
            return false;
        }
        match self.rotation {
            Rotation::AfterVisit => visit_ended,
            Rotation::Hours(hours) => now >= self.code_made_at + i64::from(hours) * 3600,
            Rotation::Never => false,
        }
    }
    pub fn refresh_code(&mut self) {
        const LETTERS: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
        const DIGITS: &[u8] = b"23456789";
        const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
        let mut rng = rand::rng();
        let mut code = [0u8; 8];
        code[0] = LETTERS[rng.random_range(0..LETTERS.len())];
        code[1] = DIGITS[rng.random_range(0..DIGITS.len())];
        for byte in &mut code[2..] {
            *byte = ALPHABET[rng.random_range(0..ALPHABET.len())];
        }
        code.shuffle(&mut rng);
        self.code = code.into_iter().map(char::from).collect();
        self.code_made_at = chrono::Utc::now().timestamp();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_temporary_code_changes_when_due() {
        let mut settings = Settings {
            enabled: true,
            code: "AB2CD3EF".into(),
            code_made_at: 1_000,
            ..Settings::default()
        };
        // After each visit by default.
        assert!(!settings.rotation_due(10_000_000, false));
        assert!(settings.rotation_due(1_000, true));
        settings.rotation = Rotation::Hours(24);
        assert!(!settings.rotation_due(1_000 + 86_399, false));
        assert!(settings.rotation_due(1_000 + 86_400, false));
        settings.rotation = Rotation::Never;
        assert!(!settings.rotation_due(10_000_000, true));
        // Unused codes stay.
        settings.rotation = Rotation::Hours(6);
        settings.passwords = Passwords::Custom;
        assert!(!settings.rotation_due(10_000_000, true));
        settings.passwords = Passwords::Random;
        settings.mode = Mode::Confirmation;
        assert!(!settings.rotation_due(10_000_000, true));
        settings.rotation = Rotation::Hours(12);
        assert!(settings.validate().is_err());
    }

    #[test]
    fn rotations_parse_from_the_command_line() {
        assert_eq!(
            Rotation::parse("after-visit").unwrap(),
            Rotation::AfterVisit
        );
        assert_eq!(Rotation::parse("6h").unwrap(), Rotation::Hours(6));
        assert_eq!(Rotation::parse("7d").unwrap(), Rotation::Hours(168));
        assert_eq!(Rotation::parse("never").unwrap(), Rotation::Never);
        assert_eq!(Rotation::parse("1d").unwrap(), Rotation::Hours(24));
        assert!(Rotation::parse("12h").is_err());
        assert!(Rotation::parse("d").is_err());
    }
}
