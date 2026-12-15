pub mod encoder;

pub const MAX_VOLUME: u8 = 200;
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct AudioSettings {
    pub volume: u8,
    pub muted: bool,
}

#[derive(Clone, Default)]
pub struct AudioSnapshot {
    pub device: String,
    pub error: Option<String>,
    pub receiving: bool,
}

#[derive(Clone, Default)]
pub struct MicrophoneSnapshot {
    pub enabled: bool,
    pub pending: bool,
    pub remote_active: bool,
    pub capturing: bool,
    pub device: String,
    pub error: Option<String>,
    pub level: f32,
}
