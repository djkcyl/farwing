//! Resolve the save directory in the file executor; the session owns control permission.
use super::*;
use prost::Message as _;

#[derive(prost::Message)]
struct Message {
    #[prost(int64, tag = "1")]
    sequence: i64,
    #[prost(int64, tag = "2")]
    timestamp: i64,
    #[prost(message, optional, tag = "13")]
    metrics: Option<Metrics>,
}
#[derive(prost::Message)]
struct Metrics {
    #[prost(int32, repeated, tag = "1")]
    requested: Vec<i32>,
    #[prost(message, optional, tag = "3")]
    general: Option<General>,
    #[prost(message, optional, tag = "4")]
    setting: Option<Setting>,
}
#[derive(prost::Message)]
struct General {
    #[prost(bool, tag = "1")]
    support_touch: bool,
    #[prost(int32, tag = "2")]
    system_sound_support: i32,
    #[prost(int32, tag = "3")]
    win_os_ver: i32,
}
#[derive(prost::Message)]
struct Setting {
    #[prost(bool, tag = "1")]
    keep_mute: bool,
    #[prost(bool, tag = "2")]
    mute_permanent: bool,
    #[prost(bool, tag = "3")]
    auto_lock: bool,
    #[prost(bool, tag = "4")]
    private_screen: bool,
    #[prost(string, tag = "5")]
    directory: String,
    #[prost(int32, tag = "7")]
    private_screen_type: i32,
    #[prost(int32, tag = "8")]
    capture_permission: i32,
    #[prost(int32, tag = "9")]
    operation_permission: i32,
    #[prost(int32, tag = "10")]
    control_allowed: i32,
}

fn message(bytes: &[u8]) -> Result<Option<Message>> {
    ensure!(bytes.len() < WIRE, "文件设置消息过大");
    if bytes.first() == Some(&b'{') {
        return Ok(None);
    }
    // Inspect only field keys/lengths: this also runs on FILE blocks, whose
    // contents must not be copied or decoded again just to test for settings.
    let mut fields = bytes;
    let mut payload = None;
    while !fields.is_empty() {
        let (tag, wire) = prost::encoding::decode_key(&mut fields)?;
        if (3..=28).contains(&tag) {
            payload = Some(tag);
        }
        prost::encoding::skip_field(wire, tag, &mut fields, Default::default())?;
    }
    // Honor the envelope oneof, including when another payload follows tag 13.
    if payload != Some(13) {
        return Ok(None);
    }
    Ok(Some(Message::decode(bytes)?))
}
pub(super) fn requested(bytes: &[u8]) -> Result<bool> {
    Ok(message(bytes)?.and_then(|m| m.metrics).is_some_and(|m| {
        m.setting.is_none()
            && m.general.is_none()
            && (m.requested.contains(&1) || m.requested.contains(&2))
    }))
}
pub(super) fn reply(bytes: &[u8], allowed: bool) -> Result<Option<Packet>> {
    let Some(mut message) = message(bytes)? else {
        return Ok(None);
    };
    let (want_general, want_setting) = match message.metrics.as_ref() {
        Some(m) if m.setting.is_none() && m.general.is_none() => {
            (m.requested.contains(&1), m.requested.contains(&2))
        }
        _ => return Ok(None),
    };
    if !want_general && !want_setting {
        return Ok(None);
    }
    let mut answered = Vec::new();
    let general = if want_general {
        answered.push(1);
        Some(General {
            support_touch: true,
            system_sound_support: 2,
            win_os_ver: crate::features::stream_control::publisher::windows_os_version_code(),
        })
    } else {
        None
    };
    let setting = if want_setting {
        answered.push(2);
        let directory = if allowed {
            match filesystem::directory(":/Default") {
                Ok(path) => path.to_string_lossy().into_owned(),
                Err(error) => {
                    // An unavailable user directory must not suppress the global
                    // control report or masquerade as a session permission denial.
                    tracing::warn!(%error, "host file save directory unavailable");
                    String::new()
                }
            }
        } else {
            String::new()
        };
        tracing::debug!(
            file_allowed = allowed,
            directory_available = !directory.is_empty(),
            "host settings directory prepared"
        );
        Some(Setting {
            keep_mute: false,
            mute_permanent: false,
            auto_lock: false,
            private_screen: false,
            directory,
            private_screen_type: 1,
            // This is the whole-session permission, not a file-access flag.
            // Only the network owner can fill it from the live session lease.
            control_allowed: 0,
            capture_permission: 0,
            operation_permission: 0,
        })
    } else {
        None
    };
    message.metrics = Some(Metrics {
        // The official producer lists which metrics are present in its reply.
        requested: answered,
        general,
        setting,
    });
    message.sequence = 0;
    message.timestamp = 0;
    Ok(Some(Packet {
        data: message.encode_to_vec(),
        file: false,
    }))
}
pub(crate) struct Settings(Message);
impl Settings {
    pub(crate) fn decode(bytes: &[u8]) -> Result<Option<Self>> {
        Ok(message(bytes)?
            .filter(|m| {
                m.metrics
                    .as_ref()
                    .is_some_and(|v| v.setting.is_some() || v.general.is_some())
            })
            .map(Self))
    }

    // Called only after the network owner checks that its session lease is current.
    pub(crate) fn authorized(
        mut self,
        file_allowed: bool,
        audio_allowed: bool,
        controls: crate::features::host::system_controls::MetricSnapshot,
    ) -> Packet {
        let metrics = self.0.metrics.as_mut().unwrap();
        if let Some(general) = metrics.general.as_mut() {
            general.support_touch = true;
            general.system_sound_support = if audio_allowed { 2 } else { 1 };
            general.win_os_ver =
                crate::features::stream_control::publisher::windows_os_version_code();
        }
        if let Some(setting) = metrics.setting.as_mut() {
            setting.keep_mute = controls.keep_mute;
            setting.mute_permanent = controls.mute_permanent;
            setting.auto_lock = controls.auto_lock;
            setting.private_screen =
                controls.private_screen_type != 1 && controls.private_screen_type != 0;
            setting.private_screen_type = if controls.private_screen_type == 0 {
                1
            } else {
                controls.private_screen_type
            };
            setting.control_allowed = 2;
            // Windows grants these operations through the current host lease;
            // these are authorization states, not capture/HID readiness reports.
            setting.capture_permission = 2;
            setting.operation_permission = 2;
            if !file_allowed {
                setting.directory.clear();
            }
        }
        Packet {
            data: self.0.encode_to_vec(),
            file: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_general_and_setting_preserves_controls_and_general() {
        let query = Message {
            sequence: 7,
            timestamp: 123,
            metrics: Some(Metrics {
                requested: vec![1, 2],
                general: None,
                setting: None,
            }),
        }
        .encode_to_vec();
        assert!(requested(&query).unwrap());
        let raw = reply(&query, false).unwrap().expect("metrics reply");
        let settings = Settings::decode(&raw.data)
            .unwrap()
            .expect("decoded settings");
        let out = settings.authorized(
            false,
            true,
            crate::features::host::system_controls::MetricSnapshot {
                keep_mute: true,
                mute_permanent: true,
                auto_lock: true,
                private_screen_type: 2,
            },
        );
        let decoded = Message::decode(out.data.as_slice()).unwrap();
        let metrics = decoded.metrics.expect("metrics payload");
        assert_eq!(metrics.requested, vec![1, 2]);
        let general = metrics.general.expect("general preserved");
        assert!(general.support_touch);
        assert_eq!(general.system_sound_support, 2);
        let setting = metrics.setting.expect("setting preserved");
        assert!(setting.keep_mute);
        assert!(setting.mute_permanent);
        assert!(setting.auto_lock);
        assert!(setting.private_screen);
        assert_eq!(setting.private_screen_type, 2);
        assert_eq!(setting.control_allowed, 2);
        assert!(setting.directory.is_empty());
    }
}
