//! Signed release package verification, pure-Rust PE RCDATA extraction, and download cache management.
use anyhow::{Context, Result, bail, ensure};
use openuuyc_bootstrap::release::{
    MAX_PACKAGE_BYTES, RESOURCE_BUILD_INFO_ID, RESOURCE_MANIFEST_ID, RESOURCE_PAYLOAD_ID,
    ReleaseEnvelope, decompress_verified, format_version_display, official_public_key,
    parse_build_info_rcdata, verify_package_file,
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

pub(crate) fn current_build_ts() -> u64 {
    option_env!("OPENUUYC_BUILD_TS")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
}

pub(crate) fn current_version_display() -> String {
    format_version_display(env!("CARGO_PKG_VERSION"), current_build_ts())
}

/// Reads the embedded `OUYCBT01` build timestamp from a native `OpenUUYC.exe`
/// PE `RCDATA` resource purely as data (zero execution). Returns `0` for older
/// binaries that predate embedded build timestamps.
pub(crate) fn read_pe_build_ts(path: &Path) -> Result<u64> {
    if let Some(parent) = path.parent() {
        reject_reparse(parent)?;
    }
    reject_reparse(path)?;
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .with_context(|| format!("无法打开程序文件读取构建号：{}", path.display()))?;
    let len = file.metadata()?.len();
    ensure!(
        len >= 64 && len <= MAX_PACKAGE_BYTES,
        "程序文件大小超出有效范围"
    );
    let mut bytes = Vec::with_capacity(len as usize);
    file.read_to_end(&mut bytes)?;
    Ok(read_pe_rcdata(&bytes, RESOURCE_BUILD_INFO_ID)
        .ok()
        .and_then(parse_build_info_rcdata)
        .unwrap_or(0))
}

/// Compares `(semver, build_ts)` lexicographically.
/// Higher semver always wins; within the same semver, a higher embedded build
/// timestamp wins (allowing zero-UAC same-version rebuild upgrades while still
/// strictly rejecting older rebuilds as downgrades).
pub(crate) fn compare_version_and_build(
    candidate_ver: &str,
    candidate_ts: u64,
    current_ver: &str,
    current_ts: u64,
) -> Result<std::cmp::Ordering> {
    let cand = semver::Version::parse(candidate_ver).context("更新包版本号格式无效")?;
    let cur = semver::Version::parse(current_ver).context("当前版本号格式无效")?;
    Ok(cand
        .cmp_precedence(&cur)
        .then_with(|| candidate_ts.cmp(&current_ts)))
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

pub(crate) fn ensure_not_older_semver(candidate: &str, current: &str) -> Result<()> {
    let candidate = semver::Version::parse(candidate).context("更新包版本号格式无效")?;
    let current = semver::Version::parse(current).context("当前版本号格式无效")?;
    ensure!(
        candidate.cmp_precedence(&current) != std::cmp::Ordering::Less,
        "更新包版本（v{candidate}）低于当前版本（v{current}），已拒绝免提权安装"
    );
    Ok(())
}

/// Verifies a signed single-file release package on disk (Ed25519 signature +
/// full outer launcher SHA-256 + optional anti-downgrade check).
pub(crate) fn verify_signed_package(
    path: &Path,
    min_version: Option<&str>,
) -> Result<ReleaseEnvelope> {
    verify_signed_package_mode(path, min_version, false)
}

/// Verifies a signed single-file release package allowing same-semver candidates
/// (exact `(semver, build_ts) > current` is enforced on the verified native payload).
pub(crate) fn verify_signed_package_allow_same_semver(
    path: &Path,
    min_version: &str,
) -> Result<ReleaseEnvelope> {
    verify_signed_package_mode(path, Some(min_version), true)
}

fn verify_signed_package_mode(
    path: &Path,
    min_version: Option<&str>,
    allow_same_semver: bool,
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
        if allow_same_semver {
            ensure_not_older_semver(&envelope.version, current)?;
        } else {
            ensure_newer_version(&envelope.version, current)?;
        }
    }
    Ok(envelope)
}

/// Used by the SYSTEM service on its own protected staging copy: verifies the
/// Ed25519 signature, anti-downgrade constraint `(semver, build_ts) > current`,
/// full launcher SHA-256, then extracts `OUYC_PAYLOAD` purely as data and writes
/// the SHA-256-verified native `OpenUUYC.exe` to `destination_exe`.
pub(crate) fn verify_and_extract_native_payload(
    package_path: &Path,
    destination_exe: &Path,
    min_version: &str,
    min_build_ts: u64,
) -> Result<(ReleaseEnvelope, u64)> {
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
    ensure_not_older_semver(&envelope.version, min_version)?;
    ensure!(
        envelope.launcher_bytes <= MAX_PACKAGE_BYTES,
        "更新包体积超出允许上限"
    );

    let mut launcher = vec![0u8; envelope.launcher_bytes as usize];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut launcher)?;
    drop(file);

    let manifest_bytes = read_pe_rcdata(&launcher, RESOURCE_MANIFEST_ID)?;
    let manifest = openuuyc_bootstrap::Manifest::from_json_slice(manifest_bytes)
        .context("解析更新包内嵌清单失败")?;
    manifest.validate()?;
    ensure!(
        manifest == envelope.payload_manifest(),
        "更新包内嵌清单与签名信封不一致"
    );

    let payload_bytes = read_pe_rcdata(&launcher, RESOURCE_PAYLOAD_ID)?;
    decompress_verified(payload_bytes, &manifest, destination_exe)?;
    let cand_ts = match read_pe_build_ts(destination_exe) {
        Ok(ts) => ts,
        Err(error) => {
            let _ = std::fs::remove_file(destination_exe);
            return Err(error);
        }
    };
    let ordering = compare_version_and_build(&envelope.version, cand_ts, min_version, min_build_ts);
    match ordering {
        Ok(std::cmp::Ordering::Greater) => Ok((envelope, cand_ts)),
        Ok(_) => {
            let _ = std::fs::remove_file(destination_exe);
            bail!(
                "更新包版本（{}）不高于当前已安装构建（{}），已拒绝免提权安装",
                format_version_display(&envelope.version, cand_ts),
                format_version_display(min_version, min_build_ts),
            );
        }
        Err(error) => {
            let _ = std::fs::remove_file(destination_exe);
            Err(error)
        }
    }
}

fn read_pe_rcdata(pe_bytes: &[u8], resource_id: u16) -> Result<&[u8]> {
    let u16_at = |off: usize| -> Result<u16> {
        let s = pe_bytes
            .get(off..off + 2)
            .context("更新包 PE 数据截断")?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    };
    let u32_at = |off: usize| -> Result<u32> {
        let s = pe_bytes
            .get(off..off + 4)
            .context("更新包 PE 数据截断")?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    };
    ensure!(
        pe_bytes.len() >= 64 && &pe_bytes[0..2] == b"MZ",
        "更新包不是有效的 64 位 PE 文件"
    );
    let pe_off = u32_at(60)? as usize;
    ensure!(
        pe_bytes.get(pe_off..pe_off + 4) == Some(b"PE\0\0"),
        "更新包不是有效的 64 位 PE 文件"
    );
    let section_count = usize::from(u16_at(pe_off + 6)?);
    let opt_size = usize::from(u16_at(pe_off + 20)?);
    let opt_off = pe_off + 24;
    ensure!(
        opt_size >= 136 && u16_at(opt_off)? == 0x20B, // PE32+ (64-bit)
        "更新包不是有效的 64 位 PE 文件"
    );
    let num_dirs = u32_at(opt_off + 108)?;
    ensure!(num_dirs > 2, "更新包缺少 PE 资源目录");
    // DataDirectory[2] = IMAGE_DIRECTORY_ENTRY_RESOURCE (at opt_off + 112 + 2*8).
    let rsrc_rva = u32_at(opt_off + 128)?;
    let rsrc_size = u32_at(opt_off + 132)? as usize;
    ensure!(rsrc_rva != 0 && rsrc_size >= 16, "更新包缺少 PE 资源目录");

    let sec_table_off = opt_off + opt_size;
    let rva_to_slice = |rva: u32, len: usize| -> Result<&[u8]> {
        for i in 0..section_count {
            let sh = sec_table_off + i * 40;
            let vsize = u32_at(sh + 8)?;
            let vaddr = u32_at(sh + 12)?;
            let rsize = u32_at(sh + 16)?;
            let rptr = u32_at(sh + 20)?;
            let span = vsize.max(rsize);
            if rva >= vaddr && rva - vaddr < span {
                let delta = (rva - vaddr) as usize;
                let file_off = (rptr as usize)
                    .checked_add(delta)
                    .context("PE RVA 偏移溢出")?;
                let file_end = file_off.checked_add(len).context("PE RVA 长度溢出")?;
                ensure!(
                    delta.saturating_add(len) <= rsize as usize && file_end <= pe_bytes.len(),
                    "更新包 PE 资源数据截断"
                );
                return Ok(&pe_bytes[file_off..file_end]);
            }
        }
        bail!("定位更新包内嵌资源 RVA 失败");
    };

    let rsrc = rva_to_slice(rsrc_rva, rsrc_size).context("解析更新包 PE 资源目录失败")?;
    let find_id_entry = |dir_off: usize, target_id: Option<u16>| -> Result<u32> {
        let dir = rsrc
            .get(dir_off..dir_off + 16)
            .context("读取 PE 资源目录失败")?;
        let named = usize::from(u16::from_le_bytes([dir[12], dir[13]]));
        let id_cnt = usize::from(u16::from_le_bytes([dir[14], dir[15]]));
        let entries_off = dir_off + 16;
        let total = named + id_cnt;
        ensure!(
            entries_off + total * 8 <= rsrc.len(),
            "PE 资源目录项越界"
        );
        match target_id {
            Some(want) => {
                for i in named..total {
                    let e = &rsrc[entries_off + i * 8..entries_off + (i + 1) * 8];
                    let id = u32::from_le_bytes([e[0], e[1], e[2], e[3]]);
                    let val = u32::from_le_bytes([e[4], e[5], e[6], e[7]]);
                    if id == u32::from(want) {
                        return Ok(val);
                    }
                }
                bail!("更新包缺少内嵌资源 {want}");
            }
            None => {
                ensure!(total > 0, "更新包资源语言表为空");
                let e = &rsrc[entries_off..entries_off + 8];
                Ok(u32::from_le_bytes([e[4], e[5], e[6], e[7]]))
            }
        }
    };

    let type_val = find_id_entry(0, Some(RT_RCDATA_ID)).context("更新包缺少 RCDATA 资源段")?;
    ensure!(type_val & 0x8000_0000 != 0, "更新包 RCDATA 资源结构无效");
    let name_val = find_id_entry((type_val & 0x7FFF_FFFF) as usize, Some(resource_id))?;
    ensure!(name_val & 0x8000_0000 != 0, "更新包资源语言表结构无效");
    let data_off = find_id_entry((name_val & 0x7FFF_FFFF) as usize, None)?;
    ensure!(data_off & 0x8000_0000 == 0, "更新包资源数据项结构无效");
    let data_entry = rsrc
        .get(data_off as usize..data_off as usize + 16)
        .context("读取资源数据项失败")?;
    let rva = u32::from_le_bytes([data_entry[0], data_entry[1], data_entry[2], data_entry[3]]);
    let size = u32::from_le_bytes([data_entry[4], data_entry[5], data_entry[6], data_entry[7]]) as usize;
    ensure!(size > 0, "更新包内嵌资源 {resource_id} 为空");
    rva_to_slice(rva, size).with_context(|| format!("定位更新包内嵌资源 {resource_id} 数据失败"))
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
