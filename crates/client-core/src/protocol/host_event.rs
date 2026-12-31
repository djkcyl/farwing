//! `HOST_EVENT` (host → controller, session channel): host lifecycle events
//! that end or interrupt the session for a while (`docs/protocol/v2-design.md`
//! §10), and `PERMISSIONS` (host → controller): the capabilities in effect for
//! this participant (§3.4).

use crate::protocol::peer::{self, FrameType};
use anyhow::Result;
use prost::Message as _;

#[derive(Clone, PartialEq, prost::Message)]
pub struct HostEvent {
    /// One of [`kind`].
    #[prost(int32, tag = "1")]
    pub kind: i32,
    /// `DISPLAY_CHANGING`: the nickname of the participant who changed the
    /// displays (empty when unknown). The receiver words every event in its
    /// own language.
    #[prost(string, tag = "3")]
    pub actor: String,
}

pub mod kind {
    /// The host installs an update and restarts Farwing.
    pub const UPDATING: i32 = 1;
    pub const RESTARTING: i32 = 2;
    pub const SLEEPING: i32 = 3;
    pub const SHUTTING_DOWN: i32 = 4;
    /// The interactive Windows session changed (user switch, remote desktop).
    pub const SESSION_SWITCH: i32 = 5;
    pub const DISPLAY_CHANGING: i32 = 6;
}

pub fn encode(kind: i32, actor: impl Into<String>) -> Vec<u8> {
    peer::message(
        FrameType::HostEvent,
        &HostEvent {
            kind,
            actor: actor.into(),
        },
    )
}

pub fn decode(body: &[u8]) -> Result<HostEvent> {
    Ok(HostEvent::decode(body)?)
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Permissions {
    /// Session capability names (`farwing_protocol::caps`).
    #[prost(string, repeated, tag = "1")]
    pub grants: Vec<String>,
    /// Independent of ordinary ink. Missing on older peers means disabled.
    #[prost(bool, tag = "2")]
    pub annotation_images: bool,
}

pub fn encode_permissions(grants: Vec<String>) -> Vec<u8> {
    encode_access(&Permissions {
        grants,
        annotation_images: false,
    })
}

pub fn encode_access(access: &Permissions) -> Vec<u8> {
    peer::message(FrameType::Permissions, access)
}

pub fn decode_permissions(body: &[u8]) -> Result<Permissions> {
    let mut access = Permissions::decode(body)?;
    access.grants = farwing_protocol::caps::normalize(&access.grants);
    Ok(access)
}
