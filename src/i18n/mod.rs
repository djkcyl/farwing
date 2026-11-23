//! Interface text in 简体中文 and English (`docs/i18n.md`).
//!
//! Each area module holds one struct with a field per text and the two
//! translations side by side (`ZH_CN`, `EN`), so the compiler checks that
//! both languages have every text with the same arguments. Read the current
//! language's text with `t().area.field`; texts with arguments are functions:
//! `(t().area.field)(name, count)`. Logs and command-line output stay as
//! they are; only what people see in a window is translated.
use serde::{Deserialize, Serialize};
pub(crate) use farwing_client_core::i18n::{Language, language, set};

pub(crate) mod app;
pub(crate) mod center;
pub(crate) mod controls;
pub(crate) mod notices;
pub(crate) mod records;
pub(crate) mod settings;
pub(crate) mod system;
pub(crate) mod viewer;

/// Display label of a session capability.
pub(crate) fn cap_label(cap: &str) -> &'static str {
    use farwing_protocol::caps;
    let text = &t().app;
    match cap {
        caps::VIEW => text.cap_view,
        caps::CONTROL => text.cap_control,
        caps::CLIPBOARD => text.cap_clipboard,
        caps::FILES => text.cap_files,
        caps::PORTS => text.cap_ports,
        caps::POWER => text.cap_power,
        caps::AUDIO => text.cap_audio,
        caps::MICROPHONE => text.cap_microphone,
        caps::DISPLAY => text.cap_display,
        caps::DIAGNOSTICS => text.cap_diagnostics,
        caps::ANNOTATION => text.cap_annotation,
        caps::CAMERA => text.cap_camera,
        caps::LISTEN => text.cap_listen,
        _ => text.cap_unknown,
    }
}

/// What the user chose in Settings; `System` follows Windows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Choice {
    #[default]
    System,
    #[serde(rename = "zh-CN")]
    ZhCn,
    #[serde(rename = "en")]
    En,
}

impl Choice {
    pub(crate) fn language(self) -> Language {
        match self {
            Self::System => system_language(),
            Self::ZhCn => Language::ZhCn,
            Self::En => Language::En,
        }
    }
}

/// Windows' display language: Chinese reads 简体中文, anything else English.
#[cfg(windows)]
pub(crate) fn system_language() -> Language {
    // SAFETY: no arguments; returns the user's UI language ID.
    let id = unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() };
    const LANG_CHINESE: u16 = 0x04;
    if id & 0x3ff == LANG_CHINESE {
        Language::ZhCn
    } else {
        Language::En
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn system_language() -> Language {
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

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    choice: Choice,
}

fn saved_path() -> Option<std::path::PathBuf> {
    crate::product::local_data_dir()
        .ok()
        .map(|dir| dir.join("language.json"))
}

/// The language chosen in Settings.
pub(crate) fn choice() -> Choice {
    saved_path()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<Saved>(&bytes).ok())
        .unwrap_or_default()
        .choice
}

/// Save the choice and switch to it.
pub(crate) fn choose(choice: Choice) -> anyhow::Result<()> {
    let path = saved_path().ok_or_else(|| anyhow::anyhow!("no settings directory"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, serde_json::to_vec(&Saved { choice })?)?;
    set(choice.language());
    Ok(())
}

/// Display label of a session capability.
pub(crate) fn cap_label(cap: &str) -> &'static str {
    use farwing_protocol::caps;
    let text = &t().app;
    match cap {
        caps::VIEW => text.cap_view,
        caps::CONTROL => text.cap_control,
        caps::CLIPBOARD => text.cap_clipboard,
        caps::FILES => text.cap_files,
        caps::PORTS => text.cap_ports,
        caps::POWER => text.cap_power,
        caps::AUDIO => text.cap_audio,
        caps::MICROPHONE => text.cap_microphone,
        caps::DISPLAY => text.cap_display,
        caps::DIAGNOSTICS => text.cap_diagnostics,
        caps::ANNOTATION => text.cap_annotation,
        caps::CAMERA => text.cap_camera,
        caps::LISTEN => text.cap_listen,
        _ => text.cap_unknown,
    }
}

/// At process start: the saved choice, or Windows' language.
pub fn init() {
    set(choice().language());
}

pub(crate) struct Messages {
    core: &'static farwing_client_core::i18n::Messages,
    pub app: app::App,
    pub center: center::Center,
    pub controls: controls::Controls,
    pub records: records::Records,
    pub notices: notices::Notices,
    pub settings: settings::Settings,
    pub system: system::System,
    pub viewer: viewer::Viewer,
}

impl std::ops::Deref for Messages {
    type Target = farwing_client_core::i18n::Messages;

    fn deref(&self) -> &Self::Target {
        self.core
    }
}

static ZH_CN: Messages = Messages {
    core: farwing_client_core::i18n::messages(Language::ZhCn),
    app: app::ZH_CN,
    center: center::ZH_CN,
    controls: controls::ZH_CN,
    records: records::ZH_CN,
    notices: notices::ZH_CN,
    settings: settings::ZH_CN,
    system: system::ZH_CN,
    viewer: viewer::ZH_CN,
};

static EN: Messages = Messages {
    core: farwing_client_core::i18n::messages(Language::En),
    app: app::EN,
    center: center::EN,
    controls: controls::EN,
    records: records::EN,
    notices: notices::EN,
    settings: settings::EN,
    system: system::EN,
    viewer: viewer::EN,
};

/// The interface text in the current language.
pub(crate) fn t() -> &'static Messages {
    messages(language())
}

/// The interface text in a given language (tests, other processes).
pub(crate) fn messages(language: Language) -> &'static Messages {
    match language {
        Language::ZhCn => &ZH_CN,
        Language::En => &EN,
    }
}
