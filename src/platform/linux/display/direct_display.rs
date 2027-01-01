//! Linux counterpart to Windows' Tier 1 Monitor Specialization direct-display
//! takeover. Linux desktops do not expose Windows' DisplayManager / monitor
//! specialization API, so this module reports honestly unsupported and keeps
//! the shared display-journal schema identical on both platforms.
use crate::platform::privacy_screen::ScreensaverBitmaps;
use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TakeoverTier {
    None,
    #[allow(dead_code)]
    Tier1Specialization,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PhysicalTarget {
    #[allow(dead_code)]
    pub identity: String,
    #[allow(dead_code)]
    pub adapter: u64,
    #[allow(dead_code)]
    pub target: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SpecializedTargetRecord {
    pub identity: String,
    pub adapter: u64,
    pub target: u32,
}

#[derive(Clone)]
pub(crate) enum DirectContent {
    EnhancedPrivacy {
        #[allow(dead_code)]
        bitmaps: ScreensaverBitmaps,
    },
    SuperScreen,
}

impl DirectContent {
    pub(crate) fn enhanced_privacy(bitmaps: ScreensaverBitmaps) -> Self {
        Self::EnhancedPrivacy { bitmaps }
    }
}

pub(crate) struct AcquireOutcome {
    pub session: Option<DirectDisplaySession>,
    pub fallback_reason: Option<String>,
}

pub(crate) enum DirectDisplaySession {}

impl DirectDisplaySession {
    pub(crate) fn tier(&self) -> TakeoverTier {
        match *self {}
    }

    pub(crate) fn active_target_count(&self) -> usize {
        match *self {}
    }

    pub(crate) fn try_acquire<F>(
        _targets: &[PhysicalTarget],
        _initial_content: DirectContent,
        _persist_journal: F,
    ) -> AcquireOutcome
    where
        F: FnMut(&[SpecializedTargetRecord]) -> Result<()>,
    {
        AcquireOutcome {
            session: None,
            fallback_reason: None,
        }
    }

    pub(crate) fn update_content(&self, _content: DirectContent) {
        match *self {}
    }

    pub(crate) fn release(&mut self) -> Result<()> {
        match *self {}
    }
}

pub(crate) fn recover_persisted(_specialized: &[SpecializedTargetRecord]) -> Result<()> {
    Ok(())
}

pub(crate) fn tier1_supported() -> bool {
    false
}
