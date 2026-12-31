mod linux;

pub(crate) use farwing_client_core::account::DeviceProfile;
pub(crate) use linux::{credentials, device_profile, display, network, notifications};

pub(crate) fn system_language() -> crate::i18n::Language {
    use crate::i18n::Language;
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(|key| std::env::var(key).ok())
        .find(|value| !value.is_empty());
    if locale.as_deref().is_some_and(|value| value.starts_with("zh")) {
        Language::ZhCn
    } else {
        Language::En
    }
}
