//! Controller-side privacy screen state machine and RPC helpers (4.51 parity).
use super::{
    OutgoingControlMessage, StreamControlHandle, StreamControlState, ensure_business_ready,
    feature_supported, lock, protocol,
    wire::{
        self, PbPayload, PbPrivateScreenSettingRequest, PbPrivateScreenSettingResponse,
        PbPrivateScreenState, PbRequestHeader, PbRpcRequest, PbRpcRequestPayload,
        PbUpdateScreenSaverRequest, PbUpdateScreenSaverResponse,
    },
};
use crate::account::feature_ability::Feature;
use anyhow::{Result, bail};
use prost::Message as _;
use std::time::{Duration, Instant};

const PRIVACY_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PrivacyScreenMode {
    #[default]
    Off,
    Normal,
    Enhanced,
}

impl PrivacyScreenMode {
    pub const fn to_wire(self) -> i32 {
        match self {
            Self::Off => 1,
            Self::Normal => 2,
            Self::Enhanced => 3,
        }
    }

    pub const fn from_wire(value: i32) -> Option<Self> {
        match value {
            1 => Some(Self::Off),
            2 => Some(Self::Normal),
            3 => Some(Self::Enhanced),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "不启用",
            Self::Normal => "隐私屏保",
            Self::Enhanced => "关闭显示屏",
        }
    }

    pub const fn is_active(self) -> bool {
        !matches!(self, Self::Off)
    }
}

#[derive(Clone, Debug, Default)]
pub struct PrivacyScreenSnapshot {
    pub mode: PrivacyScreenMode,
    pub pending: Option<PrivacyScreenMode>,
    pub normal_supported: bool,
    pub enhanced_supported: bool,
    pub enhanced_entitlement_locked: bool,
    pub screensaver_supported: bool,
    pub custom_screensaver_allowed: bool,
    pub screensaver_updating: bool,
    pub error: Option<String>,
    pub notice: Option<String>,
}

#[derive(Default)]
pub(super) struct PrivacyState {
    pub mode: PrivacyScreenMode,
    pub pending: Option<(i64, PrivacyScreenMode, Instant)>,
    pub screensaver_pending: Option<(i64, Instant)>,
    pub error: Option<String>,
    pub notice: Option<(Instant, String)>,
}

impl PrivacyState {
    pub fn disconnect(&mut self) {
        self.mode = PrivacyScreenMode::Off;
        self.notice = None;
        let had_privacy_pending = self.pending.take().is_some();
        let had_screensaver_pending = self.screensaver_pending.take().is_some();
        if had_privacy_pending {
            self.error = Some("连接已断开，隐私屏状态未确认".into());
        } else if had_screensaver_pending {
            self.error = Some("连接已断开，屏保同步未确认".into());
        }
    }

    pub fn expire_timeouts(&mut self) -> bool {
        let mut changed = false;
        if let Some((_, _, at)) = self.pending
            && at.elapsed() >= PRIVACY_REQUEST_TIMEOUT
        {
            self.pending = None;
            self.error = Some("隐私屏设置响应超时".into());
            changed = true;
        }
        if let Some((_, at)) = self.screensaver_pending
            && at.elapsed() >= PRIVACY_REQUEST_TIMEOUT
        {
            self.screensaver_pending = None;
            self.error = Some("同步屏保到被控端超时".into());
            changed = true;
        }
        changed
    }

    pub fn send_failed(&mut self, sequence: i64, error: &str) -> bool {
        if self.pending.is_some_and(|(seq, _, _)| seq == sequence) {
            self.pending = None;
            self.error = Some(format!("隐私屏请求发送失败：{error}"));
            return true;
        }
        if self
            .screensaver_pending
            .is_some_and(|(seq, _)| seq == sequence)
        {
            self.screensaver_pending = None;
            self.error = Some(format!("屏保同步请求发送失败：{error}"));
            return true;
        }
        false
    }

    pub fn apply_setting_metric(&mut self, private_screen: bool, private_screen_type: i32) {
        let resolved =
            PrivacyScreenMode::from_wire(private_screen_type).unwrap_or(if private_screen {
                PrivacyScreenMode::Normal
            } else {
                PrivacyScreenMode::Off
            });
        self.mode = resolved;
    }

    pub fn apply_state_change(&mut self, state: PbPrivateScreenState) {
        if let Some(cur) = PrivacyScreenMode::from_wire(state.cur_privacy_type) {
            self.mode = cur;
        }
        if state.error_code != 0 {
            self.error = Some(format_privacy_error(state.error_code));
        } else {
            self.error = None;
            if state.req_privacy_type == 3 && state.cur_privacy_type == 2 {
                self.notice = Some((
                    Instant::now(),
                    "关闭显示屏当前不可用，已自动回退为隐私屏保".into(),
                ));
            } else if state.req_privacy_type == 1 && state.cur_privacy_type == 1 {
                self.notice = Some((Instant::now(), "被控端隐私屏已关闭".into()));
            }
        }
    }

    pub fn apply_setting_response(
        &mut self,
        request_id: i64,
        rsp: PbPrivateScreenSettingResponse,
    ) -> bool {
        if let Some((seq, _, _)) = self.pending
            && seq != request_id
        {
            return false;
        }
        let requested = self
            .pending
            .filter(|(seq, _, _)| *seq == request_id)
            .map(|(_, mode, _)| mode);
        let matched = requested.is_some();
        let reported_mode = PrivacyScreenMode::from_wire(rsp.cur_privacy_type);
        if !matched && reported_mode.is_none() {
            // Unmatched late/timed-out legacy response with cur_privacy_type == 0:
            // do not clear timeout errors or fabricate a false mode notice.
            return false;
        }
        if matched {
            self.pending = None;
        }
        if let Some(cur) = reported_mode {
            self.mode = cur;
        } else if rsp.error_code == 0
            && let Some(req) = requested
        {
            // Legacy ff_private_screen == 1 peers leave cur_privacy_type unset (0).
            self.mode = req;
        }
        if rsp.error_code == 0 {
            self.error = None;
            if rsp.req_privacy_type == 3 && rsp.cur_privacy_type == 2 {
                self.notice = Some((
                    Instant::now(),
                    "关闭显示屏切换失败，已自动保持隐私屏保".into(),
                ));
            } else {
                self.notice = Some((
                    Instant::now(),
                    match self.mode {
                        PrivacyScreenMode::Off => "已关闭隐私屏".into(),
                        PrivacyScreenMode::Normal => "已开启隐私屏保".into(),
                        PrivacyScreenMode::Enhanced => "已开启关闭显示屏".into(),
                    },
                ));
            }
        } else {
            self.error = Some(format_privacy_error(rsp.error_code));
        }
        matched || rsp.cur_privacy_type != 0
    }

    pub fn apply_screensaver_response(
        &mut self,
        request_id: i64,
        rsp: PbUpdateScreenSaverResponse,
    ) -> bool {
        let matched = self
            .screensaver_pending
            .is_some_and(|(seq, _)| seq == request_id);
        if !matched {
            return false;
        }
        self.screensaver_pending = None;
        if rsp.error_code == 0 {
            self.error = None;
            self.notice = Some((Instant::now(), "隐私屏保已同步到被控端".into()));
        } else {
            self.error = Some(format!(
                "被控端更新隐私屏保失败（错误码 {}）",
                rsp.error_code
            ));
        }
        true
    }
}

pub(super) fn snapshot(state: &StreamControlState) -> PrivacyScreenSnapshot {
    let normal_supported = !state.assistance
        && state.pb_connected
        && state.peer_private_screen >= 1
        && feature_supported(state, Feature::PrivacyScreen);
    let enhanced_proto = normal_supported
        && state.peer_private_screen >= 2
        && feature_supported(state, Feature::PrivacyScreenEnhanced);
    let enhanced_entitlement = entitlement_allows_enhanced(state);
    let enhanced_supported = enhanced_proto && enhanced_entitlement;
    let enhanced_entitlement_locked = enhanced_proto && !enhanced_entitlement;
    let screensaver_supported = !state.assistance
        && state.screensaver_context.is_some()
        && normal_supported
        && feature_supported(state, Feature::PrivacyWallpaper);
    let custom_screensaver_allowed = entitlement_allows_custom_screensaver(state);

    PrivacyScreenSnapshot {
        mode: state.privacy.mode,
        pending: state.privacy.pending.map(|(_, mode, _)| mode),
        normal_supported,
        enhanced_supported,
        enhanced_entitlement_locked,
        screensaver_supported,
        custom_screensaver_allowed,
        screensaver_updating: state.privacy.screensaver_pending.is_some(),
        error: state.privacy.error.clone(),
        notice: state
            .privacy
            .notice
            .as_ref()
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(4))
            .map(|(_, text)| text.clone()),
    }
}

fn entitlement_allows_enhanced(state: &StreamControlState) -> bool {
    let Some(rx) = state.entitlements.as_ref() else {
        return true;
    };
    let current = rx.borrow().clone();
    current
        .as_ref()
        .is_none_or(|table| table.allows("privacy_enhanced", None))
}

fn entitlement_allows_custom_screensaver(state: &StreamControlState) -> bool {
    let Some(rx) = state.entitlements.as_ref() else {
        return true;
    };
    let current = rx.borrow().clone();
    let Some(table) = current.as_ref() else {
        return true;
    };
    if !table.enforced() {
        return true;
    }
    let Some(period) = table.snapshot.current("screensaver") else {
        return true;
    };
    period
        .limit
        .get("allow_custom")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

pub(crate) fn format_privacy_error(code: i32) -> String {
    match code {
        1 | 10001 => "被控端系统版本不支持隐私屏（需 Windows 10 2004 及以上）".into(),
        2 => "被控端未安装或未运行后台服务（缺少 UIAccess 权限），无法开启隐私屏".into(),
        401 => "被控端未检测到可用显示器，关闭显示屏切换失败".into(),
        402 => "远程协助会话不支持隐私屏".into(),
        403 => "被控端当前无活动桌面会话，无法切换隐私屏".into(),
        405 => "当前账号权益未开通关闭显示屏".into(),
        505 | 506 => "被控端切换虚拟显示拓扑失败，请确认已安装虚拟显示驱动".into(),
        507 => "被控端当前处于远程桌面（RDP）会话，不支持关闭显示屏".into(),
        508 => "第二屏模式下暂不支持隐私屏".into(),
        513 => "被控端正在切换隐私屏状态，请稍候重试".into(),
        other => format!("隐私屏设置失败（错误码 {other}）"),
    }
}

impl StreamControlHandle {
    pub fn set_privacy_mode(&self, mode: PrivacyScreenMode, setting_source: &str) -> Result<()> {
        let mut state = lock(&self.shared);
        ensure_business_ready(&state)?;
        if state.assistance {
            bail!("远程协助会话不支持隐私屏");
        }
        if state.privacy.pending.is_some() {
            bail!("隐私屏正在切换中，请稍候");
        }
        if mode != PrivacyScreenMode::Off || !state.privacy.mode.is_active() {
            if state.peer_private_screen < 1 {
                bail!("当前被控端不支持隐私屏协议");
            }
            if !feature_supported(&state, Feature::PrivacyScreen) {
                bail!("当前设备配置暂不支持隐私屏");
            }
        }
        if mode == PrivacyScreenMode::Enhanced {
            if state.peer_private_screen < 2
                || !feature_supported(&state, Feature::PrivacyScreenEnhanced)
            {
                bail!("当前被控端不支持关闭显示屏");
            }
            if !entitlement_allows_enhanced(&state) {
                bail!("当前账号权益未开通关闭显示屏");
            }
        }
        let sequence = state.next_sequence;
        state.next_sequence += 1;
        let rpc = PbRpcRequest {
            request_header: Some(PbRequestHeader {
                request_id: sequence,
            }),
            payload: Some(PbRpcRequestPayload::PrivateScreenSetting(
                PbPrivateScreenSettingRequest {
                    enable: mode.is_active(),
                    privacy_type: if state.peer_private_screen >= 2 {
                        mode.to_wire()
                    } else {
                        0
                    },
                    setting_source: setting_source.to_owned(),
                },
            )),
        };
        let payload = wire::encode_envelope(sequence, PbPayload::RpcRequest(rpc.encode_to_vec()));
        if self
            .outgoing
            .send(OutgoingControlMessage {
                annotation_generation: None,
                sequence,
                payload,
                protocol: protocol(&state),
                completion: None,
            })
            .is_err()
        {
            bail!("隐私屏发送通道已关闭");
        }
        state.privacy.pending = Some((sequence, mode, Instant::now()));
        state.privacy.error = None;
        drop(state);
        self.mouse.repaint();
        Ok(())
    }

    pub fn request_update_screensaver(&self) -> Result<()> {
        let mut state = lock(&self.shared);
        ensure_business_ready(&state)?;
        if state.assistance {
            bail!("远程协助会话不支持隐私屏保");
        }
        if state.peer_private_screen < 1 || !feature_supported(&state, Feature::PrivacyWallpaper) {
            bail!("当前被控端不支持隐私屏保同步");
        }
        let sequence = state.next_sequence;
        state.next_sequence += 1;
        let rpc = PbRpcRequest {
            request_header: Some(PbRequestHeader {
                request_id: sequence,
            }),
            payload: Some(PbRpcRequestPayload::UpdateScreenSaver(
                PbUpdateScreenSaverRequest {},
            )),
        };
        let payload = wire::encode_envelope(sequence, PbPayload::RpcRequest(rpc.encode_to_vec()));
        if self
            .outgoing
            .send(OutgoingControlMessage {
                annotation_generation: None,
                sequence,
                payload,
                protocol: protocol(&state),
                completion: None,
            })
            .is_err()
        {
            bail!("屏保同步通道已关闭");
        }
        state.privacy.screensaver_pending = Some((sequence, Instant::now()));
        state.privacy.error = None;
        drop(state);
        self.mouse.repaint();
        Ok(())
    }

    pub(crate) fn clear_privacy_error(&self) {
        lock(&self.shared).privacy.error = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn privacy_state_tracks_metrics_responses_and_fallback() {
        let mut st = PrivacyState::default();
        assert_eq!(st.mode, PrivacyScreenMode::Off);
        st.apply_setting_metric(true, 0);
        assert_eq!(st.mode, PrivacyScreenMode::Normal);
        st.apply_setting_metric(true, 3);
        assert_eq!(st.mode, PrivacyScreenMode::Enhanced);

        st.pending = Some((42, PrivacyScreenMode::Enhanced, Instant::now()));
        // Stale response with wrong request_id must be ignored
        assert!(!st.apply_setting_response(
            41,
            PbPrivateScreenSettingResponse {
                error_code: 505,
                req_privacy_type: 3,
                cur_privacy_type: 1,
            }
        ));
        assert!(st.pending.is_some());
        assert!(st.error.is_none());

        assert!(st.apply_setting_response(
            42,
            PbPrivateScreenSettingResponse {
                error_code: 0,
                req_privacy_type: 3,
                cur_privacy_type: 2,
            }
        ));
        assert_eq!(st.mode, PrivacyScreenMode::Normal);
        assert!(st.pending.is_none());
        assert!(st.notice.is_some());

        st.error = Some("stale error".into());
        st.apply_state_change(PbPrivateScreenState {
            error_code: 0,
            req_privacy_type: 1,
            cur_privacy_type: 1,
        });
        assert_eq!(st.mode, PrivacyScreenMode::Off);
        assert!(st.error.is_none());
    }

    #[test]
    fn legacy_ff_private_screen_level_1_response_updates_mode() {
        let mut st = PrivacyState::default();
        st.pending = Some((10, PrivacyScreenMode::Normal, Instant::now()));
        assert!(st.apply_setting_response(
            10,
            PbPrivateScreenSettingResponse {
                error_code: 0,
                req_privacy_type: 0,
                cur_privacy_type: 0,
            }
        ));
        assert_eq!(st.mode, PrivacyScreenMode::Normal);
        assert!(st.pending.is_none());
    }

    #[test]
    fn disconnect_clears_notice_and_surfaces_pending_screensaver_error() {
        let mut st = PrivacyState::default();
        st.notice = Some((Instant::now(), "ok".into()));
        st.screensaver_pending = Some((99, Instant::now()));
        // Stale screensaver response must be ignored
        assert!(!st.apply_screensaver_response(98, PbUpdateScreenSaverResponse { error_code: 0 }));
        st.disconnect();
        assert!(st.notice.is_none());
        assert!(st.screensaver_pending.is_none());
        assert!(st.error.is_some());
    }

    #[test]
    fn late_unmatched_legacy_response_does_not_clear_timeout_error_or_fake_notice() {
        let mut st = PrivacyState::default();
        st.error = Some("隐私屏设置响应超时".into());
        assert!(!st.apply_setting_response(
            77,
            PbPrivateScreenSettingResponse {
                error_code: 0,
                req_privacy_type: 0,
                cur_privacy_type: 0,
            }
        ));
        assert_eq!(st.error.as_deref(), Some("隐私屏设置响应超时"));
        assert!(st.notice.is_none());
    }
}
