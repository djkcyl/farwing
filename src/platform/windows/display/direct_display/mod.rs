//! Native physical-display takeover engine shared by Privacy Screen (关闭显示屏)
//! and Super Screen (超级屏).
//!
//! Architecture:
//! - **Tier 1 (OS-Native, Zero Registry Mutation)**: Windows Monitor Specialization
//!   (`DISPLAYCONFIG_DEVICE_INFO_SET_MONITOR_SPECIALIZATION`) + `DisplayManager` D3D11 Direct Scanout.
//!   Activated automatically when Windows reports `isSpecializationAvailableForSystem == 1`
//!   (Windows 10/11 Enterprise, LTSC, IoT Enterprise, and Pro for Workstations).
//! - **Tier 3 (Default Fallback)**: Standard CCD disconnect (physical monitor remains off
//!   without being part of the Windows desktop). Zero risk and 100% compatibility on Home/Pro.
pub(crate) mod render;
pub(crate) mod scanout;
pub(crate) mod specialization;

use crate::platform::windows::display::topology::Topology;
use anyhow::{Result, bail};
pub(crate) use render::DirectContent;
use scanout::{ScanoutHandle, TargetSelector};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TakeoverTier {
    None,
    Tier1Specialization,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PhysicalTarget {
    pub identity: String,
    pub adapter: u64,
    pub target: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SpecializedTargetRecord {
    pub identity: String,
    pub adapter: u64,
    pub target: u32,
}

/// Outcome of attempting Tier 1 OS-native physical-display takeover.
pub(crate) struct AcquireOutcome {
    pub session: Option<DirectDisplaySession>,
    pub fallback_reason: Option<String>,
}

/// Active physical-display takeover session held by `displays::State`.
pub(crate) struct DirectDisplaySession {
    tier: TakeoverTier,
    specialized: Vec<SpecializedTargetRecord>,
    scanout: Option<ScanoutHandle>,
}

impl DirectDisplaySession {
    pub(crate) fn tier(&self) -> TakeoverTier {
        self.tier
    }

    pub(crate) fn active_target_count(&self) -> usize {
        self.scanout.as_ref().map_or(0, ScanoutHandle::target_count)
    }

    /// Attempts to take over the given detached physical monitor targets using Tier 1
    /// Windows Monitor Specialization. Falls back cleanly to Tier 3 (CCD disconnect) on
    /// Windows SKUs without system specialization support (Home / standard Pro).
    ///
    /// `persist_journal` is ALWAYS called BEFORE enabling OS specialization so crash/power-loss
    /// recovery has an authoritative record on disk.
    pub(crate) fn try_acquire<F>(
        targets: &[PhysicalTarget],
        initial_content: DirectContent,
        mut persist_journal: F,
    ) -> AcquireOutcome
    where
        F: FnMut(&[SpecializedTargetRecord]) -> Result<()>,
    {
        if targets.is_empty() {
            return AcquireOutcome {
                session: None,
                fallback_reason: None,
            };
        }

        match Self::try_tier1(targets, initial_content, &mut persist_journal) {
            Ok(Some(session)) => AcquireOutcome {
                session: Some(session),
                fallback_reason: None,
            },
            Ok(None) => AcquireOutcome {
                session: None,
                fallback_reason: None,
            },
            Err(error) => AcquireOutcome {
                session: None,
                fallback_reason: Some(format!("系统原生专用化接管失败，已回退至黑屏断开：{error}")),
            },
        }
    }

    fn try_tier1<F>(
        targets: &[PhysicalTarget],
        initial_content: DirectContent,
        persist_journal: &mut F,
    ) -> Result<Option<Self>>
    where
        F: FnMut(&[SpecializedTargetRecord]) -> Result<()>,
    {
        let mut eligible = Vec::with_capacity(targets.len());
        for t in targets {
            let status = match specialization::probe_target(t.adapter, t.target) {
                Ok(s) => s,
                Err(_) => return Ok(None),
            };
            if !status.available_for_system || !status.available_for_monitor {
                return Ok(None);
            }
            eligible.push(SpecializedTargetRecord {
                identity: t.identity.clone(),
                adapter: t.adapter,
                target: t.target,
            });
        }

        if let Err(error) = persist_journal(&eligible) {
            tracing::warn!(%error, "failed to persist Tier 1 specialization intent; skipping");
            return Err(error);
        }

        let mut enabled_records: Vec<SpecializedTargetRecord> = Vec::with_capacity(eligible.len());
        for rec in &eligible {
            if let Err(error) = specialization::set_specialization(rec.adapter, rec.target, true) {
                tracing::warn!(%error, identity = %rec.identity, "Tier 1 monitor specialization failed; rolling back");
                for prev in &enabled_records {
                    let _ = specialization::disable_by_identity(
                        &prev.identity,
                        prev.adapter,
                        prev.target,
                    );
                }
                let _ = persist_journal(&[]);
                return Err(error);
            }
            enabled_records.push(rec.clone());
        }

        let selectors: Vec<TargetSelector> = targets
            .iter()
            .map(|t| TargetSelector {
                identity: t.identity.clone(),
                adapter: t.adapter,
                target: t.target,
            })
            .collect();

        match ScanoutHandle::start(selectors, initial_content, Duration::from_millis(2500)) {
            Ok(scanout) => {
                tracing::info!(
                    targets = scanout.target_count(),
                    "Tier 1 direct display takeover active (Monitor Specialization)"
                );
                Ok(Some(Self {
                    tier: TakeoverTier::Tier1Specialization,
                    specialized: enabled_records,
                    scanout: Some(scanout),
                }))
            }
            Err(error) => {
                tracing::warn!(%error, "Tier 1 direct display scanout failed; rolling back specialization");
                for prev in &enabled_records {
                    let _ = specialization::disable_by_identity(
                        &prev.identity,
                        prev.adapter,
                        prev.target,
                    );
                }
                let _ = persist_journal(&[]);
                Err(error)
            }
        }
    }

    pub(crate) fn update_content(&self, content: DirectContent) {
        if let Some(scanout) = &self.scanout {
            scanout.update_content(content);
        }
    }

    /// Stops D3D11 direct scanout, releases `DisplayManager`, and clears Tier 1
    /// specialization so physical monitors rejoin the Windows desktop before CCD restores them.
    pub(crate) fn release(&mut self) -> Result<()> {
        if let Some(mut scanout) = self.scanout.take() {
            scanout.stop();
        }
        let res = recover_persisted(&self.specialized);
        self.specialized.clear();
        self.tier = TakeoverTier::None;
        res
    }
}

impl Drop for DirectDisplaySession {
    fn drop(&mut self) {
        if self.scanout.is_some() || !self.specialized.is_empty() {
            if let Err(error) = self.release() {
                tracing::error!(%error, "DirectDisplaySession drop cleanup failed");
            }
        }
    }
}

/// Crash-safe / boot-safe recovery entry point called by `displays::State::cleanup()` and
/// `displays::recovery::recover_abandoned()` BEFORE CCD restores the desktop layout.
pub(crate) fn recover_persisted(specialized: &[SpecializedTargetRecord]) -> Result<()> {
    let mut first_err: Option<anyhow::Error> = None;
    let mut wait_identities: Vec<String> = Vec::new();

    for rec in specialized {
        match specialization::disable_by_identity(&rec.identity, rec.adapter, rec.target) {
            Ok(changed) => {
                if changed {
                    wait_identities.push(rec.identity.to_ascii_lowercase());
                }
            }
            Err(error) => {
                tracing::error!(%error, identity = %rec.identity, "failed to clear persisted monitor specialization");
                if first_err.is_none() {
                    first_err = Some(error);
                }
            }
        }
    }

    if !wait_identities.is_empty() {
        wait_for_targets_available(&wait_identities, Duration::from_millis(2500));
    }

    if let Some(error) = first_err {
        bail!(error);
    }
    Ok(())
}

fn wait_for_targets_available(identities: &[String], timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(targets) = Topology::query(false).and_then(|t| t.metadata()) {
            let all_back = identities
                .iter()
                .all(|id| targets.iter().any(|t| t.available && t.identity == *id));
            if all_back {
                std::thread::sleep(Duration::from_millis(150));
                return;
            }
        }
        if Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(60));
    }
}

/// Returns whether the current OS natively supports Tier 1 Monitor Specialization.
pub(crate) fn tier1_supported() -> bool {
    specialization::probe_system_support()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readonly_display_manager_and_specialization_probe_succeeds() {
        let tier1 = specialization::probe_system_support();
        let targets = scanout::enumerate_targets_readonly().unwrap();
        assert!(
            targets.len() <= 4096,
            "DisplayManager 返回了异常数量的目标：{}",
            targets.len()
        );
        let _ = tier1;
        for t in &targets {
            assert!(t.usage_kind >= 0);
        }
    }
}
