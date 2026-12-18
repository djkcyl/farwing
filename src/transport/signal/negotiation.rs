//! Signaling requests and negotiated session descriptions.
use super::{STREAMER_FLAG, STREAMER_FLAG_HEADER, STREAMER_VERSION, STREAMER_VERSION_HEADER};
use crate::diagnostics::performance::RemoteSenderInfo;
use anyhow::{Context as _, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue, Request};
use url::Url;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;

pub(super) enum ForwardSettingEvent {
    DeviceCapability(crate::protocol::capability::DeviceCapability),
    SenderParaInfo {
        ice_id: String,
        infos: Vec<RemoteSenderInfo>,
    },
    SwitchNetwork {
        transport_type: u8,
        ice_id: String,
        attempt_switch_type: u8,
    },
}

/// The `forward_setting` type an OpenUUYC host sends before turning down a
/// connection it will not serve, so the controller can show why instead of
/// waiting out the WebRTC deadline. Official clients ignore the unknown type.
pub(super) const REFUSAL: &str = "openuuyc_refusal";
/// Longest refusal reason shown; the host's reasons are one short sentence.
const REFUSAL_MAX_CHARS: usize = 200;

/// The host's reason for refusing this connection, if `args` is its
/// [`REFUSAL`] notice for this controller and this ICE session.
pub(super) fn refusal(args: &[Value], expected: &ControlSessionInfo) -> Option<String> {
    let envelope = args.first()?;
    if envelope.get("client_id").and_then(Value::as_str) != Some(expected.client_id.as_str()) {
        return None;
    }
    let data = envelope.get("data")?;
    if data.get("type").and_then(Value::as_str) != Some(REFUSAL) {
        return None;
    }
    let notice = data.get(REFUSAL)?;
    if notice.get("ice_id").and_then(Value::as_str) != Some(expected.ice_id.as_str()) {
        return None;
    }
    let reason: String = notice
        .get("reason")
        .and_then(Value::as_str)?
        .chars()
        .filter(|c| !c.is_control())
        .take(REFUSAL_MAX_CHARS)
        .collect();
    let reason = reason.trim();
    Some(if reason.is_empty() {
        "被控端拒绝了这次连接".to_owned()
    } else {
        reason.to_owned()
    })
}

pub(super) fn parse_forward_setting(
    args: &[Value],
    expected: &ControlSessionInfo,
) -> Result<Option<ForwardSettingEvent>> {
    let Some(envelope) = args.first() else {
        return Ok(None);
    };
    if envelope
        .get("client_id")
        .and_then(Value::as_str)
        .is_some_and(|client_id| client_id != expected.client_id)
    {
        return Ok(None);
    }
    let data = envelope
        .get("data")
        .context("forward_setting omitted data")?;
    match data.get("type").and_then(Value::as_str) {
        Some("device_capability") => {
            let payload = data
                .get("device_capability")
                .context("device_capability event omitted payload")?;
            Ok(Some(ForwardSettingEvent::DeviceCapability(
                serde_json::from_value(payload.clone()).context("decode device_capability")?,
            )))
        }
        Some("sender_para_info") => {
            let payload = data
                .get("sender_para_info")
                .context("sender_para_info event omitted payload")?;
            let ice_id = payload
                .get("ice_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if ice_id != expected.ice_id {
                return Ok(None);
            }
            let parse = |entry: &Value| RemoteSenderInfo {
                video_track_index: entry
                    .get("video_track_index")
                    .and_then(Value::as_u64)
                    .unwrap_or_default(),
                capture_impl: entry
                    .get("capture_impl")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                encoder_impl: entry
                    .get("encoder_impl")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            };
            // Current sender reports carry one entry per video track; fall back
            // to top-level fields when sender_media_infos is absent or empty.
            let infos = match payload.get("sender_media_infos").and_then(Value::as_array) {
                Some(entries) if !entries.is_empty() => entries.iter().map(parse).collect(),
                _ => {
                    let top = parse(payload);
                    if !top.capture_impl.is_empty() || !top.encoder_impl.is_empty() {
                        vec![top]
                    } else {
                        Vec::new()
                    }
                }
            };
            Ok(Some(ForwardSettingEvent::SenderParaInfo {
                ice_id: ice_id.to_owned(),
                infos,
            }))
        }
        Some("switch_network_notify") => {
            let payload = data
                .get("switch_network_notify")
                .context("switch_network_notify event omitted payload")?;
            let transport_type = payload
                .get("transport_type")
                .and_then(Value::as_u64)
                .and_then(|value| u8::try_from(value).ok())
                .unwrap_or_default();
            let attempt_switch_type = payload
                .get("attempt_switch_type")
                .and_then(Value::as_u64)
                .and_then(|value| u8::try_from(value).ok())
                .unwrap_or_default();
            Ok(Some(ForwardSettingEvent::SwitchNetwork {
                transport_type,
                ice_id: payload
                    .get("ice_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                attempt_switch_type,
            }))
        }
        _ => Ok(None),
    }
}

#[derive(Clone, Deserialize)]
pub struct ControlSessionInfo {
    pub code: i64,
    pub client_id: String,
    pub ice_id: String,
    #[serde(rename = "iceServers", default)]
    pub ice_servers: Vec<ControlIceServer>,
    #[serde(default)]
    pub force_relay: bool,
    #[serde(default)]
    pub auto_switch_network: bool,
    #[serde(default)]
    pub possible_auto_switch_pkt_loss: u32,
    #[serde(default)]
    pub possible_auto_switch_latency: u32,
    #[serde(default)]
    pub possible_auto_switch_min_latency: u32,
    #[serde(default)]
    pub force_auto_switch_pkt_loss: u32,
    #[serde(default)]
    pub force_auto_switch_latency: u32,
    #[serde(skip)]
    pub app_control_id: String,
    #[serde(skip)]
    pub(crate) local_capability: crate::protocol::capability::DeviceCapability,
}

#[derive(Clone, Deserialize)]
pub struct ControlIceServer {
    pub urls: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub credential: String,
}

impl std::fmt::Debug for ControlSessionInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlSessionInfo")
            .field("code", &self.code)
            .field("client_id", &"***REDACTED***")
            .field("ice_id", &"***REDACTED***")
            .field("ice_server_count", &self.ice_servers.len())
            .field("force_relay", &self.force_relay)
            .field("auto_switch_network", &self.auto_switch_network)
            .field(
                "possible_auto_switch_pkt_loss",
                &self.possible_auto_switch_pkt_loss,
            )
            .field(
                "possible_auto_switch_latency",
                &self.possible_auto_switch_latency,
            )
            .field(
                "possible_auto_switch_min_latency",
                &self.possible_auto_switch_min_latency,
            )
            .field(
                "force_auto_switch_pkt_loss",
                &self.force_auto_switch_pkt_loss,
            )
            .field("force_auto_switch_latency", &self.force_auto_switch_latency)
            .field("app_control_id", &"***REDACTED***")
            .finish()
    }
}

impl std::fmt::Debug for ControlIceServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlIceServer")
            .field("urls", &"***REDACTED***")
            .field("username", &"***REDACTED***")
            .field("credential", &"***REDACTED***")
            .finish()
    }
}

pub(super) enum RemoteSoac {
    Answer { sdp: String, restart_ice: bool },
    Candidate(RTCIceCandidateInit),
}

pub(super) fn parse_remote_soac(
    args: &[Value],
    expected: Option<&ControlSessionInfo>,
) -> Result<Option<RemoteSoac>> {
    let Some(data) = args
        .first()
        .and_then(|value| value.get("data"))
        .and_then(Value::as_object)
    else {
        return Ok(None);
    };
    if let Some(expected) = expected
        && (data.get("ice_id").and_then(Value::as_str) != Some(expected.ice_id.as_str())
            || data
                .get("app_control_id")
                .and_then(Value::as_str)
                .is_some_and(|value| value != expected.app_control_id.as_str()))
    {
        return Ok(None);
    }
    match data.get("type").and_then(Value::as_str) {
        Some(kind @ ("answer" | "restart_ice")) => {
            let sdp = data
                .get("sdp")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .context("soac answer did not contain SDP")?;
            Ok(Some(RemoteSoac::Answer {
                sdp: sdp.to_owned(),
                restart_ice: kind == "restart_ice",
            }))
        }
        Some("candidate") => {
            let candidate = data
                .get("candidate")
                .cloned()
                .context("soac candidate did not contain candidate data")?;
            let candidate = serde_json::from_value(candidate)
                .context("soac candidate has an unexpected payload")?;
            Ok(Some(RemoteSoac::Candidate(candidate)))
        }
        _ => Ok(None),
    }
}

pub(super) fn signaling_request(
    endpoint: &str,
    token: &str,
    controlling: bool,
    reconnect_key: Option<&str>,
) -> Result<Request<()>> {
    let mut url = if endpoint.contains("://") {
        Url::parse(endpoint)
    } else {
        Url::parse(&format!("wss://{endpoint}"))
    }
    .map_err(|_| anyhow!("room response contained an invalid signaling endpoint"))?;
    if url.scheme() != "wss" || url.host_str().is_none() {
        bail!("room response contained an unsupported signaling endpoint");
    }
    if url.path().is_empty() || url.path() == "/" {
        url.set_path("/socket.io/");
    }
    url.set_query(None);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before the Unix epoch")?
        .as_millis()
        .to_string();
    url.query_pairs_mut()
        .append_pair("EIO", "4")
        .append_pair("transport", "websocket")
        .append_pair("t", &timestamp);

    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|_| anyhow!("failed to build signaling WebSocket request"))?;
    let headers = request.headers_mut();
    let mut auth =
        HeaderValue::from_str(token).context("room token is not a valid header value")?;
    auth.set_sensitive(true);
    headers.insert(HeaderName::from_static("x-param-auth"), auth);
    headers.insert(
        HeaderName::from_static("x-param-controlling"),
        HeaderValue::from_static(if controlling { "1" } else { "0" }),
    );
    if let Some(reconnect_key) = reconnect_key.filter(|value| !value.is_empty()) {
        let mut value = HeaderValue::from_str(reconnect_key)
            .context("reconnect key is not a valid header value")?;
        value.set_sensitive(true);
        headers.insert(HeaderName::from_static("x-param-reconn-key"), value);
    }
    headers.insert(
        HeaderName::from_static(STREAMER_VERSION_HEADER),
        HeaderValue::from_static(STREAMER_VERSION),
    );
    headers.insert(
        HeaderName::from_static(STREAMER_FLAG_HEADER),
        HeaderValue::from_static(STREAMER_FLAG),
    );
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> ControlSessionInfo {
        serde_json::from_value(serde_json::json!({
            "code": 0, "client_id": "controller", "ice_id": "ice-1"
        }))
        .unwrap()
    }

    fn notice(client_id: &str, ice_id: &str, reason: &str) -> Vec<Value> {
        vec![
            serde_json::json!({"client_id": client_id, "data": {"type": REFUSAL, REFUSAL: {
            "ice_id": ice_id, "reason": reason}}}),
        ]
    }

    #[test]
    fn a_refusal_for_this_connection_carries_the_hosts_reason() {
        assert_eq!(
            refusal(&notice("controller", "ice-1", "本机未允许终端"), &info()).as_deref(),
            Some("本机未允许终端")
        );
    }

    #[test]
    fn a_refusal_for_another_controller_or_attempt_is_ignored() {
        assert_eq!(refusal(&notice("other", "ice-1", "x"), &info()), None);
        assert_eq!(refusal(&notice("controller", "ice-0", "x"), &info()), None);
        let capability = vec![serde_json::json!({"client_id": "controller",
            "data": {"type": "device_capability", "device_capability": {}}})];
        assert_eq!(refusal(&capability, &info()), None);
    }

    #[test]
    fn a_refusal_reason_is_cleaned_and_bounded() {
        let long = format!("本机\u{1b}[31m未允许{}", "终".repeat(500));
        let reason = refusal(&notice("controller", "ice-1", &long), &info()).unwrap();
        assert!(!reason.chars().any(char::is_control));
        assert_eq!(reason.chars().count(), REFUSAL_MAX_CHARS);
        assert_eq!(
            refusal(&notice("controller", "ice-1", "  "), &info()).as_deref(),
            Some("被控端拒绝了这次连接")
        );
    }

    #[test]
    fn signaling_headers_use_x_param_prefix() {
        let req = signaling_request("signal.example.com", "tok", true, Some("rk")).unwrap();
        assert_eq!(req.headers().get("x-param-auth").unwrap(), "tok");
        assert_eq!(req.headers().get("x-param-controlling").unwrap(), "1");
        assert_eq!(req.headers().get("x-param-reconn-key").unwrap(), "rk");
        assert!(req.headers().get("auth").is_none());
    }

    #[test]
    fn sender_para_info_falls_back_to_top_level_fields() {
        let session: ControlSessionInfo = serde_json::from_value(serde_json::json!({
            "code": 0,
            "client_id": "cid",
            "ice_id": "ice1"
        }))
        .unwrap();
        let args = vec![serde_json::json!({
            "client_id": "cid",
            "data": {
                "type": "sender_para_info",
                "sender_para_info": {
                    "ice_id": "ice1",
                    "capture_impl": "dxgi",
                    "encoder_impl": "nvenc"
                }
            }
        })];
        let parsed = parse_forward_setting(&args, &session).unwrap();
        match parsed {
            Some(ForwardSettingEvent::SenderParaInfo { ice_id, infos }) => {
                assert_eq!(ice_id, "ice1");
                assert_eq!(infos.len(), 1);
                assert_eq!(infos[0].capture_impl, "dxgi");
                assert_eq!(infos[0].encoder_impl, "nvenc");
            }
            _ => panic!("expected SenderParaInfo"),
        }
    }
}
