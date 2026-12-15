//! Messages and live state shared by native clients.

pub mod network_control;
#[cfg(feature = "controller")]
pub mod participants;
pub mod remote_cursor;
#[cfg(feature = "controller")]
pub mod remote_input;
#[cfg(feature = "controller")]
pub mod viewing_settings;

#[cfg(feature = "host")]
pub mod host {
    pub mod access;
    pub mod assist;
    pub mod participants;
    pub mod settings;
    pub mod shared_view;
}

pub mod stream_control {
    pub mod camera;
    pub mod control_turn;
    #[cfg(feature = "controller")]
    pub mod controller;
    #[cfg(feature = "controller")]
    pub mod display;
    pub mod wire;

    pub const MAX_CUSTOM_BITRATE_MBPS: u32 = 500;
}

pub mod clipboard {
    pub mod exchange;
    pub mod wire;

    pub const MAX_FILES: usize = 100_000;
}

pub mod file_transfer {
    pub mod model;
    pub mod plan;
    #[cfg(feature = "controller")]
    pub mod state;
    pub mod wire;
}

pub mod port_mapping {
    pub mod rules;
    pub mod wire;
}

#[cfg(all(feature = "controller", feature = "publish"))]
pub mod chat {
    pub mod emoji;
    pub mod markdown;
    pub mod state;
}

#[cfg(all(feature = "controller", feature = "publish"))]
pub mod voice {
    pub mod keys;
}
