//! Signed release package verification, pure-Rust PE RCDATA extraction, and download cache management.
use anyhow::{Context, Result, bail, ensure};
use object::{
    LittleEndian as LE,
    read::pe::{PeFile64, ResourceDirectoryEntryData, ResourceNameOrId},
};
use openuuyc_bootstrap::release::{
    MAX_PACKAGE_BYTES, RESOURCE_MANIFEST_ID, RESOURCE_PAYLOAD_ID, ReleaseEnvelope,
    decompress_verified, official_public_key, verify_package_file,
};
use std::{
    fs::OpenOptions,
    io::{Read, Seek, SeekFrom},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use crate::platform::windows::components::files::reject_reparse;

const RT_RCDATA_ID: u16 = 10;

pub(crate) fn package_filename(version: &str) -> String {
    format!("OpenUUYC-v{version}-windows-x86_64.exe")
}

pub(crate) fn is_valid_update_filename(name: &str) -> bool {
    let Some(version) = name
        .strip_prefix("OpenUUYC-v")
        .and_then(|s| s.strip_suffix("-windows-x86_64.exe"))
    else {
        return false;
    };
    !version.is_empty()
        && version.len() <= 80
        && name.len() <= 120
        && !name.contains(['\\', '/', ':'])
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
        && semver::Version::parse(version).is_ok()
}

pub(crate) fn updates_dir() -> Result<PathBuf> {
    let base = openuuyc_bootstrap::known_folder(
        &windows::Win32::UI::Shell::FOLDERID_LocalAppData,
    )?;
    let app = base.join("OpenUUYC");
    let dir = app.join("updates");
    reject_reparse(&base)?;
    reject_reparse(&app)?;
    reject_reparse(&dir)?;
    Ok(dir)
}

pub(crate) fn cached_package_path(version: &str) -> Result<PathBuf> {
    let name = package_filename(version);
    ensure!(is_valid_update_filename(&name), "无效更新包文件名");
    Ok(updates_dir()?.join(name))
}

pub(crate) fn ensure_newer_version(candidate: &str, current: &str) -> Result<()> {
    let candidate = semver::Version::parse(candidate).context("更新包版本号格式无效")?;
    let current = semver::Version::parse(current).context("当前版本号格式无效")?;
    ensure!(
        candidate.cmp_precedence(&current) == std::cmp::Ordering::Greater,
        "更新包版本（v{candidate}）不高于当前版本（v{current}），已拒绝安装"
    );
    Ok(())
}

/// Verifies a signed single-file release package on disk (Ed25519 signature +
/// full outer launcher SHA-256 + optional anti-downgrade check).
pub(crate) fn verify_signed_package(
    path: &Path,
    min_version: Option<&str>,
) -> Result<ReleaseEnvelope> {
    let pubkey = official_public_key().context("当前构建未启用自动更新验签公钥")?;
    if let Some(parent) = path.parent() {
        reject_reparse(parent)?;
    }
    reject_reparse(path)?;
    // FILE_SHARE_READ blocks concurrent modification while hashing & verifying.
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .with_context(|| format!("无法打开更新包：{}", path.display()))?;
    let envelope = verify_package_file(&mut file, &pubkey)?;
    if let Some(current) = min_version {
        ensure_newer_version(&envelope.version, current)?;
    }
    Ok(envelope)
}

/// Used by the SYSTEM service on its own protected staging copy: verifies the
/// Ed25519 signature, anti-downgrade constraint, full launcher SHA-256, then
/// extracts `OUYC_PAYLOAD` purely as data (via `object::read::pe::PeFile64`)
/// and writes the SHA-256-verified native `OpenUUYC.exe` to `destination_exe`.
pub(crate) fn verify_and_extract_native_payload(
    package_path: &Path,
    destination_exe: &Path,
    min_version: &str,
) -> Result<ReleaseEnvelope> {
    let pubkey = official_public_key().context("当前构建未启用自动更新验签公钥")?;
    if let Some(parent) = package_path.parent() {
        reject_reparse(parent)?;
    }
    reject_reparse(package_path)?;
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(package_path)
        .with_context(|| format!("无法打开暂存更新包：{}", package_path.display()))?;
    let envelope = verify_package_file(&mut file, &pubkey)?;
    ensure_newer_version(&envelope.version, min_version)?;
    ensure!(
        envelope.launcher_bytes <= MAX_PACKAGE_BYTES,
        "更新包体积超出允许上限"
    );

    let mut launcher = vec![0u8; envelope.launcher_bytes as usize];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut launcher)?;
    drop(file);

    let manifest_bytes = read_pe_rcdata(&launcher, RESOURCE_MANIFEST_ID)?;
    let manifest: openuuyc_bootstrap::Manifest =
        serde_json::from_slice(manifest_bytes).context("解析更新包内嵌清单失败")?;
    manifest.validate()?;
    ensure!(
        manifest == envelope.payload_manifest(),
        "更新包内嵌清单与签名信封不一致"
    );

    let payload_bytes = read_pe_rcdata(&launcher, RESOURCE_PAYLOAD_ID)?;
    decompress_verified(payload_bytes, &manifest, destination_exe)?;
    Ok(envelope)
}

fn read_pe_rcdata(pe_bytes: &[u8], resource_id: u16) -> Result<&[u8]> {
    let pe = PeFile64::parse(pe_bytes).context("更新包不是有效的 64 位 PE 文件")?;
    let sections = pe.section_table();
    let dir = pe
        .data_directories()
        .resource_directory(pe_bytes, &sections)
        .context("解析更新包 PE 资源目录失败")?
        .context("更新包缺少 PE 资源目录")?;
    let root = dir.root().context("读取 PE 资源根目录失败")?;

    let type_entry = root
        .entries
        .iter()
        .find(|e| matches!(e.name_or_id(), ResourceNameOrId::Id(id) if id == RT_RCDATA_ID))
        .context("更新包缺少 RCDATA 资源段")?;
    let ResourceDirectoryEntryData::Table(name_table) =
        type_entry.data(dir).context("读取 RCDATA 目录表失败")?
    else {
        bail!("更新包 RCDATA 资源结构无效");
    };

    let name_entry = name_table
        .entries
        .iter()
        .find(|e| matches!(e.name_or_id(), ResourceNameOrId::Id(id) if id == resource_id))
        .with_context(|| format!("更新包缺少内嵌资源 {resource_id}"))?;
    let ResourceDirectoryEntryData::Table(lang_table) =
        name_entry.data(dir).context("读取资源语言表失败")?
    else {
        bail!("更新包资源语言表结构无效");
    };

    let lang_entry = lang_table
        .entries
        .first()
        .with_context(|| format!("更新包内嵌资源 {resource_id} 语言项为空"))?;
    let ResourceDirectoryEntryData::Data(data_entry) =
        lang_entry.data(dir).context("读取资源数据项失败")?
    else {
        bail!("更新包资源数据项结构无效");
    };

    let rva = data_entry.offset_to_data.get(LE);
    let size = data_entry.size.get(LE) as usize;
    ensure!(size > 0, "更新包内嵌资源 {resource_id} 为空");
    let slice = sections
        .pe_data_at(pe_bytes, rva)
        .with_context(|| format!("定位更新包内嵌资源 {resource_id} 数据失败"))?;
    ensure!(
        slice.len() >= size,
        "更新包内嵌资源 {resource_id} 数据截断"
    );
    Ok(&slice[..size])
}

/// Removes stale partial files and already-installed (<= current) update packages
/// from `%LOCALAPPDATA%\OpenUUYC\updates\`.
pub(crate) fn cleanup_old_downloads(current_version: &str) {
    let Ok(current) = semver::Version::parse(current_version) else {
        return;
    };
    let Ok(dir) = updates_dir() else {
        return;
    };
    if !dir.is_dir() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if reject_reparse(&path).is_err() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(".partial") && name.starts_with("OpenUUYC-v") {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        if is_valid_update_filename(&name)
            && let Some(ver) = name
                .strip_prefix("OpenUUYC-v")
                .and_then(|s| s.strip_suffix("-windows-x86_64.exe"))
            && let Ok(parsed) = semver::Version::parse(ver)
            && parsed.cmp_precedence(&current) != std::cmp::Ordering::Greater
        {
            let _ = std::fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filename_validation_rejects_traversal_and_invalid_versions() {
        assert!(is_valid_update_filename(
            "OpenUUYC-v1.0.2-beta.16-windows-x86_64.exe"
        ));
        assert!(is_valid_update_filename(
            "OpenUUYC-v1.0.3-windows-x86_64.exe"
        ));
        assert!(!is_valid_update_filename(
            "..\\OpenUUYC-v1.0.3-windows-x86_64.exe"
        ));
        assert!(!is_valid_update_filename(
            "OpenUUYC-v1.0.3/../evil-windows-x86_64.exe"
        ));
        assert!(!is_valid_update_filename("OpenUUYC-vnotsemver-windows-x86_64.exe"));
        assert!(!is_valid_update_filename("evil.exe"));
    }

    #[test]
    fn anti_downgrade_enforces_strictly_greater_semver() {
        assert!(ensure_newer_version("1.0.2-beta.16", "1.0.2-beta.15").is_ok());
        assert!(ensure_newer_version("1.0.2", "1.0.2-beta.15").is_ok());
        assert!(ensure_newer_version("1.0.2-beta.15", "1.0.2-beta.15").is_err());
        assert!(ensure_newer_version("1.0.2-beta.14", "1.0.2-beta.15").is_err());
    }

    #[test]
    fn verify_and_extract_real_signed_dist_package_if_present() {
        let dist_pkg = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("dist")
            .join(package_filename(env!("CARGO_PKG_VERSION")));
        if !dist_pkg.is_file() {
            return;
        }
        let temp_dir = std::env::temp_dir().join(format!(
            "openuuyc-extract-verify-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let extracted = temp_dir.join("OpenUUYC.exe");
        let envelope =
            verify_and_extract_native_payload(&dist_pkg, &extracted, "0.0.1").unwrap();
        assert_eq!(envelope.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(std::fs::metadata(&extracted).unwrap().len(), envelope.payload_bytes);
        let native_release = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("release")
            .join("OpenUUYC.exe");
        if native_release.is_file() {
            let a = crate::platform::windows::host_service::process::image_hash(&extracted)
                .unwrap();
            let b = crate::platform::windows::host_service::process::image_hash(&native_release)
                .unwrap();
            assert_eq!(a, b);
            assert_eq!(a, envelope.payload_sha256);
        }
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
