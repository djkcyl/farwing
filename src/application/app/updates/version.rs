use anyhow::{Context, Result};
use std::cmp::Ordering;

/// Linux's optional `-linux.<n>` counter belongs to Linux-only package rebuilds,
/// not the base version's prerelease channel: `v1.0.3-linux.2` is still a stable
/// release, and a unified all-platform `v1.0.3` release with Linux assets uses
/// `linux_build = 0` so `v1.0.3` < `v1.0.3-linux.1` < `v1.0.4`.
pub(super) struct ReleaseVersion {
    pub base: semver::Version,
    linux_build: u64,
}

impl ReleaseVersion {
    pub fn parse(tag: &str, linux: bool) -> Result<Self> {
        Self::parse_for_platform(tag, linux, false)
    }

    pub fn parse_for_platform(tag: &str, linux: bool, has_linux_assets: bool) -> Result<Self> {
        let tag = tag.strip_prefix('v').unwrap_or(tag);
        let (base, linux_build) = if linux {
            if let Some((base, build)) = tag.rsplit_once("-linux.") {
                let build: u64 = build.parse().context("Linux 发布构建号无效")?;
                anyhow::ensure!(build > 0, "Linux 发布构建号必须大于 0");
                (base, build)
            } else if has_linux_assets {
                (tag, 0)
            } else {
                anyhow::bail!("缺少 Linux 发布构建号或 Linux 安装包");
            }
        } else {
            // Linux hotfix packages share the repository; to Windows their tags
            // would read as prereleases newer than the Windows release they follow.
            anyhow::ensure!(!tag.contains("-linux."), "Linux 发布不适用于本平台");
            (tag, 0)
        };
        Ok(Self {
            base: semver::Version::parse(base)?,
            linux_build,
        })
    }

    pub fn current(tag: &str, linux: bool) -> Result<Self> {
        let tag = tag.strip_prefix('v').unwrap_or(tag);
        if linux && !tag.contains("-linux.") {
            // Unified all-platform releases (v<ver>) and untagged developer builds
            // have no -linux.<n> suffix (linux_build = 0).
            Ok(Self {
                base: semver::Version::parse(tag)?,
                linux_build: 0,
            })
        } else {
            Self::parse(tag, linux)
        }
    }

    pub fn cmp_precedence(&self, other: &Self) -> Ordering {
        self.base
            .cmp_precedence(&other.base)
            .then_with(|| self.linux_build.cmp(&other.linux_build))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_builds_sort_numerically_and_same_build_is_current() {
        let nine = ReleaseVersion::parse("v1.0.2-beta.5-linux.9", true).unwrap();
        let ten = ReleaseVersion::parse("v1.0.2-beta.5-linux.10", true).unwrap();
        let installed = ReleaseVersion::current("1.0.2-beta.5-linux.10", true).unwrap();
        assert_eq!(ten.cmp_precedence(&nine), Ordering::Greater);
        assert_eq!(ten.cmp_precedence(&installed), Ordering::Equal);
        assert!(!ten.base.pre.is_empty());
    }

    #[test]
    fn stable_linux_release_is_not_a_prerelease() {
        let stable = ReleaseVersion::parse("v1.0.3-linux.1", true).unwrap();
        assert!(stable.base.pre.is_empty());
    }

    #[test]
    fn unified_release_with_linux_assets_sorts_between_previous_and_hotfix() {
        let prev_hotfix = ReleaseVersion::parse("v1.0.2-beta.26-linux.2", true).unwrap();
        let unified = ReleaseVersion::parse_for_platform("v1.0.2-beta.27", true, true).unwrap();
        let next_hotfix = ReleaseVersion::parse("v1.0.2-beta.27-linux.1", true).unwrap();
        let installed_unified = ReleaseVersion::current("1.0.2-beta.27", true).unwrap();
        assert_eq!(unified.cmp_precedence(&prev_hotfix), Ordering::Greater);
        assert_eq!(unified.cmp_precedence(&installed_unified), Ordering::Equal);
        assert_eq!(next_hotfix.cmp_precedence(&unified), Ordering::Greater);
        assert!(ReleaseVersion::parse_for_platform("v1.0.2-beta.27", true, false).is_err());
    }

    #[test]
    fn base_version_takes_precedence_over_linux_build() {
        let older = ReleaseVersion::parse("v1.0.2-beta.5-linux.99", true).unwrap();
        let newer = ReleaseVersion::parse("v1.0.2-beta.6-linux.1", true).unwrap();
        assert_eq!(newer.cmp_precedence(&older), Ordering::Greater);
    }

    #[test]
    fn linux_candidates_require_a_valid_linux_build_when_no_assets() {
        for tag in [
            "v1.0.3",
            "v1.0.3-linux.0",
            "v1.0.3-linux.bad",
            "v1.0.3-linux.",
            "bad-linux.1",
        ] {
            assert!(ReleaseVersion::parse(tag, true).is_err(), "{tag}");
        }
    }

    #[test]
    fn untagged_developer_builds_have_no_release_counter() {
        let current = ReleaseVersion::current("1.0.2-beta.5", true).unwrap();
        let published = ReleaseVersion::parse("v1.0.2-beta.5-linux.1", true).unwrap();
        assert_eq!(published.cmp_precedence(&current), Ordering::Greater);
    }

    #[test]
    fn windows_skips_linux_releases() {
        assert!(ReleaseVersion::parse("v1.0.2-beta.12-linux.2", false).is_err());
    }

    #[test]
    fn windows_versions_keep_standard_semver_ordering() {
        let beta = ReleaseVersion::parse("v1.0.3-beta.1", false).unwrap();
        let stable = ReleaseVersion::parse("v1.0.3", false).unwrap();
        assert_eq!(stable.cmp_precedence(&beta), Ordering::Greater);
        assert!(stable.base.pre.is_empty());
    }
}
