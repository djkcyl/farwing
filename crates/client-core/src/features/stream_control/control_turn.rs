//! The control token (`docs/protocol/v2-design.md` §4.2). Only one
//! participant controls the host at a time: turning keyboard and mouse
//! control on takes the token, turning it off gives it back. While another
//! participant holds it, control stays off here.

/// `ControlTurn` (C→H): take (`true`) or release (`false`) the token.
#[derive(Clone, PartialEq, prost::Message)]
pub struct TurnRequest {
    #[prost(bool, tag = "1")]
    pub take: bool,
    /// The take restores the previous control state rather than answering a
    /// user action: the host grants it only to the holder or to a
    /// participant alone in the session.
    #[prost(bool, tag = "2")]
    pub automatic: bool,
    /// Without the `control` grant, ask the host's user for control in
    /// this session only.
    #[prost(bool, tag = "3")]
    pub ask: bool,
}
/// Why the host refused a take (`PeerError` code and reason).
pub mod refusal {
    use farwing_protocol::peer::error_code;
    /// This participant cannot control in this session.
    pub const UNAVAILABLE: (&str, &str) = (error_code::UNAVAILABLE, "unavailable");
    /// It was not granted control.
    pub const NOT_ALLOWED: (&str, &str) = (error_code::FORBIDDEN, "not_allowed");
    /// Another participant controls.
    pub const HELD: (&str, &str) = (error_code::BUSY, "held");
    /// Shared view: control is not taken automatically.
    pub const SHARED: (&str, &str) = (error_code::BUSY, "shared");
    /// The host's user declined a request for control (or nobody answered).
    pub const DECLINED: (&str, &str) = (error_code::FORBIDDEN, "declined");
}
