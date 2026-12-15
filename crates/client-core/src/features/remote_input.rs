//! Controller input preferences.
use std::time::Duration;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MouseThrottleRate {
    #[serde(rename = "125")]
    Hz125,
    #[serde(rename = "500")]
    Hz500,
    #[default]
    #[serde(rename = "1000")]
    Hz1000,
}

impl MouseThrottleRate {
    pub const ALL: [Self; 3] = [Self::Hz125, Self::Hz500, Self::Hz1000];

    pub fn label(self) -> &'static str {
        match self {
            Self::Hz125 => "125 Hz",
            Self::Hz500 => "500 Hz",
            Self::Hz1000 => "1000 Hz",
        }
    }

    pub fn interval(self) -> Duration {
        Duration::from_millis(match self {
            Self::Hz125 => 8,
            Self::Hz500 => 2,
            Self::Hz1000 => 1,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MouseMode {
    #[default]
    View,
    Smart,
    Local,
    Remote,
}
