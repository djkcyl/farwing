//! Shared business messages. The frontend chooses the current language.
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU8, Ordering};

pub mod camera;
pub mod chat;
pub mod common;
pub mod errors;
pub mod features;
pub mod session;
pub mod voice;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Language {
    #[serde(rename = "zh-CN")]
    ZhCn,
    #[serde(rename = "en")]
    En,
}

impl Language {
    pub const ALL: [Self; 2] = [Self::ZhCn, Self::En];

    /// The BCP 47 tag, as other processes receive it.
    pub fn tag(self) -> &'static str {
        match self {
            Self::ZhCn => "zh-CN",
            Self::En => "en",
        }
    }

    pub fn from_tag(tag: &str) -> Option<Self> {
        let tag = tag.trim().to_ascii_lowercase();
        if tag == "zh" || tag.starts_with("zh-") {
            Some(Self::ZhCn)
        } else if tag == "en" || tag.starts_with("en-") {
            Some(Self::En)
        } else {
            None
        }
    }

    /// The language's own name, the same in every interface language.
    pub fn name(self) -> &'static str {
        match self {
            Self::ZhCn => "简体中文",
            Self::En => "English",
        }
    }
}

static CURRENT: AtomicU8 = AtomicU8::new(0);

pub fn language() -> Language {
    match CURRENT.load(Ordering::Relaxed) {
        0 => Language::ZhCn,
        _ => Language::En,
    }
}

/// Switch the language for newly composed messages.
pub fn set(language: Language) {
    CURRENT.store(
        match language {
            Language::ZhCn => 0,
            Language::En => 1,
        },
        Ordering::Relaxed,
    );
}

pub struct Messages {
    pub camera: camera::Camera,
    pub chat: chat::Chat,
    pub voice: voice::Voice,
    pub common: common::Common,
    pub errors: errors::Errors,
    pub features: features::Features,
    pub session: session::Session,
}

static ZH_CN: Messages = Messages {
    camera: camera::ZH_CN,
    chat: chat::ZH_CN,
    voice: voice::ZH_CN,
    common: common::ZH_CN,
    errors: errors::ZH_CN,
    features: features::ZH_CN,
    session: session::ZH_CN,
};

static EN: Messages = Messages {
    camera: camera::EN,
    chat: chat::EN,
    voice: voice::EN,
    common: common::EN,
    errors: errors::EN,
    features: features::EN,
    session: session::EN,
};

/// The interface text in the current language.
pub fn t() -> &'static Messages {
    match language() {
        Language::ZhCn => &ZH_CN,
        Language::En => &EN,
    }
}

/// The interface text in a given language (tests, other processes).
pub const fn messages(language: Language) -> &'static Messages {
    match language {
        Language::ZhCn => &ZH_CN,
        Language::En => &EN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_round_trip() {
        for language in Language::ALL {
            assert_eq!(Language::from_tag(language.tag()), Some(language));
        }
        assert_eq!(Language::from_tag("zh-TW"), Some(Language::ZhCn));
        assert_eq!(Language::from_tag("en-GB"), Some(Language::En));
        assert_eq!(Language::from_tag("fr"), None);
    }

    #[test]
    fn both_languages_have_arguments_in_place() {
        for language in Language::ALL {
            let text = (messages(language).session.host_enable_failed)("x");
            assert!(text.contains('x'), "{text}");
        }
    }
}
