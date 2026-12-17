//! Single-file release signing envelope (PE overlay footer) and verification.
//!
//! Layout appended to the compiled launcher PE executable:
//!   `[original launcher PE][envelope JSON][64B Ed25519 sig][u32 LE envelope_len][16B MAGIC]`
//!
//! Because the envelope commits to both the full outer launcher SHA-256 and the
//! inner native `OpenUUYC.exe` payload SHA-256, portable self-replacement and
//! zero-UAC SYSTEM service updates both authenticate every executed byte from a
//! single release `.exe` file with zero external `.sig` files.
use crate::{MAX_IMAGE, Manifest, valid_hash};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
};

pub const MAGIC: &[u8; 16] = b"OPENUUYC_SIG_V1\0";
pub const SIGNATURE_LEN: usize = 64;
pub const MAX_ENVELOPE_LEN: usize = 4096;
pub const MAX_PACKAGE_BYTES: u64 = 128 * 1024 * 1024;
pub const RESOURCE_MANIFEST_ID: u16 = 101;
pub const RESOURCE_PAYLOAD_ID: u16 = 102;
const KEY_HEADER: &str = "OPENUUYC-ED25519-PKCS8-V1";

/// Embedded 32-byte Ed25519 public key for official OpenUUYC release builds.
/// Replaced with the initialized maintainer key; forks may override at compile
/// time via `OPENUUYC_RELEASE_PUBKEY` (64 hex chars).
const EMBEDDED_PUBLIC_KEY: [u8; 32] = [
    0x09, 0x52, 0xc4, 0xcd, 0x57, 0x67, 0x82, 0x4b, 0x2c, 0x98, 0x68, 0x11, 0x82, 0x24, 0x92, 0xd8,
    0x12, 0x23, 0x05, 0xce, 0xa2, 0x6a, 0x80, 0xef, 0x2d, 0x34, 0x5c, 0xd1, 0x50, 0x19, 0x01, 0x23,
];

pub fn official_public_key() -> Option<[u8; 32]> {
    if let Some(hex) = option_env!("OPENUUYC_RELEASE_PUBKEY") {
        let parsed = decode_hex(hex.trim()).ok()?;
        let array: [u8; 32] = parsed.try_into().ok()?;
        return (array != [0u8; 32]).then_some(array);
    }
    (EMBEDDED_PUBLIC_KEY != [0u8; 32]).then_some(EMBEDDED_PUBLIC_KEY)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReleaseEnvelope {
    pub schema: u32,
    pub version: String,
    pub architecture: String,
    pub launcher_bytes: u64,
    pub launcher_sha256: String,
    pub payload_bytes: u64,
    pub payload_sha256: String,
}

impl ReleaseEnvelope {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.schema == 1 && self.architecture == "x86_64",
            "更新包签名信封格式不支持"
        );
        ensure!(
            !self.version.is_empty()
                && self.version.len() <= 80
                && !self.version.chars().any(char::is_control),
            "更新包签名版本号无效"
        );
        ensure!(
            (4096..=MAX_PACKAGE_BYTES).contains(&self.launcher_bytes),
            "更新包外层长度无效"
        );
        ensure!(valid_hash(&self.launcher_sha256), "更新包外层摘要无效");
        ensure!(
            (1024..=MAX_IMAGE).contains(&self.payload_bytes),
            "更新包核心长度无效"
        );
        ensure!(valid_hash(&self.payload_sha256), "更新包核心摘要无效");
        Ok(())
    }

    pub fn payload_manifest(&self) -> Manifest {
        Manifest {
            schema: 1,
            version: self.version.clone(),
            architecture: self.architecture.clone(),
            bytes: self.payload_bytes,
            sha256: self.payload_sha256.clone(),
        }
    }
}

pub fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn decode_hex(text: &str) -> Result<Vec<u8>> {
    let text = text.trim();
    ensure!(text.len() % 2 == 0, "十六进制编码长度无效");
    let mut out = Vec::with_capacity(text.len() / 2);
    for pair in text.as_bytes().chunks_exact(2) {
        let s = std::str::from_utf8(pair).context("十六进制编码无效")?;
        out.push(u8::from_str_radix(s, 16).context("十六进制字节无效")?);
    }
    Ok(out)
}

pub fn encode_key_file(pkcs8: &[u8]) -> String {
    format!("{KEY_HEADER}\n{}\n", encode_hex(pkcs8))
}

pub fn decode_key_file(content: &str) -> Result<Vec<u8>> {
    let mut lines = content.lines().map(str::trim).filter(|l| !l.is_empty());
    let header = lines.next().context("发布私钥文件为空")?;
    ensure!(header == KEY_HEADER, "发布私钥文件头不匹配");
    let body = lines.next().context("发布私钥内容缺失")?;
    ensure!(lines.next().is_none(), "发布私钥文件包含多余内容");
    decode_hex(body)
}

pub fn hash_prefix(file: &mut File, byte_len: u64) -> Result<String> {
    file.seek(SeekFrom::Start(0))?;
    let mut digest = Sha256::new();
    let mut remaining = byte_len;
    let mut buffer = [0u8; 65536];
    while remaining > 0 {
        let to_read = (remaining as usize).min(buffer.len());
        let read = file.read(&mut buffer[..to_read])?;
        ensure!(read > 0, "读取更新包提前结束");
        digest.update(&buffer[..read]);
        remaining -= read as u64;
    }
    Ok(format!("{:x}", digest.finalize()))
}

#[cfg(feature = "signing")]
pub fn generate_keypair_pkcs8() -> Result<(Vec<u8>, [u8; 32])> {
    use ring::{
        rand::SystemRandom,
        signature::{Ed25519KeyPair, KeyPair},
    };
    let rng = SystemRandom::new();
    let doc = Ed25519KeyPair::generate_pkcs8(&rng)
        .map_err(|_| anyhow::anyhow!("生成 Ed25519 发布密钥失败"))?;
    let pair = Ed25519KeyPair::from_pkcs8(doc.as_ref())
        .map_err(|_| anyhow::anyhow!("解析生成的 Ed25519 密钥失败"))?;
    let public: [u8; 32] = pair
        .public_key()
        .as_ref()
        .try_into()
        .context("Ed25519 公钥长度无效")?;
    Ok((doc.as_ref().to_vec(), public))
}

#[cfg(feature = "signing")]
pub fn public_key_from_pkcs8(pkcs8: &[u8]) -> Result<[u8; 32]> {
    use ring::signature::{Ed25519KeyPair, KeyPair};
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8)
        .map_err(|_| anyhow::anyhow!("无法解析 Ed25519 发布私钥"))?;
    pair.public_key()
        .as_ref()
        .try_into()
        .context("Ed25519 公钥长度无效")
}

/// Appends a signed PE overlay footer onto a freshly built unsigned launcher.
#[cfg(feature = "signing")]
pub fn sign_package(
    path: &std::path::Path,
    pkcs8: &[u8],
    manifest: &Manifest,
) -> Result<ReleaseEnvelope> {
    use ring::signature::Ed25519KeyPair;
    use std::io::Write;
    manifest.validate()?;
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8)
        .map_err(|_| anyhow::anyhow!("无法解析 Ed25519 发布私钥"))?;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("打开待签名更新包失败：{}", path.display()))?;
    let launcher_bytes = file.metadata()?.len();
    ensure!(
        (4096..=MAX_PACKAGE_BYTES).contains(&launcher_bytes),
        "待签名更新包大小超出允许范围"
    );
    // Reject double-signing an already signed package.
    if launcher_bytes >= MAGIC.len() as u64 {
        let mut tail = [0u8; 16];
        file.seek(SeekFrom::End(-(MAGIC.len() as i64)))?;
        file.read_exact(&mut tail)?;
        ensure!(&tail != MAGIC, "更新包已包含签名尾部，禁止重复签名");
    }
    let launcher_sha256 = hash_prefix(&mut file, launcher_bytes)?;
    let envelope = ReleaseEnvelope {
        schema: 1,
        version: manifest.version.clone(),
        architecture: manifest.architecture.clone(),
        launcher_bytes,
        launcher_sha256,
        payload_bytes: manifest.bytes,
        payload_sha256: manifest.sha256.clone(),
    };
    envelope.validate()?;
    let envelope_bytes = serde_json::to_vec(&envelope)?;
    ensure!(
        !envelope_bytes.is_empty() && envelope_bytes.len() <= MAX_ENVELOPE_LEN,
        "签名信封长度无效"
    );
    let signature = pair.sign(&envelope_bytes);
    let sig_bytes = signature.as_ref();
    ensure!(sig_bytes.len() == SIGNATURE_LEN, "Ed25519 签名长度无效");
    let len_le = u32::try_from(envelope_bytes.len())?.to_le_bytes();
    file.seek(SeekFrom::End(0))?;
    file.write_all(&envelope_bytes)?;
    file.write_all(sig_bytes)?;
    file.write_all(&len_le)?;
    file.write_all(MAGIC)?;
    file.sync_all()?;
    Ok(envelope)
}

/// Verifies a signed single-file release from an already-opened, read-locked
/// file handle (preventing TOCTOU swaps between verification and extraction).
#[cfg(feature = "signing")]
pub fn verify_package_file(file: &mut File, public_key: &[u8; 32]) -> Result<ReleaseEnvelope> {
    use anyhow::bail;
    use ring::signature::{ED25519, UnparsedPublicKey};
    ensure!(*public_key != [0u8; 32], "未配置发布验签公钥");
    let total_len = file.metadata()?.len();
    let min_footer = (SIGNATURE_LEN + 4 + MAGIC.len()) as u64;
    ensure!(
        total_len > min_footer && total_len <= MAX_PACKAGE_BYTES + MAX_ENVELOPE_LEN as u64 + min_footer,
        "更新包体积无效或缺少签名"
    );
    let mut trailer = [0u8; 4 + 16];
    file.seek(SeekFrom::End(-(trailer.len() as i64)))?;
    file.read_exact(&mut trailer)?;
    if &trailer[4..] != MAGIC {
        bail!("更新包未包含有效 OpenUUYC 发布签名");
    }
    let env_len = u32::from_le_bytes(trailer[..4].try_into()?) as usize;
    ensure!(
        env_len > 0 && env_len <= MAX_ENVELOPE_LEN,
        "更新包签名信封长度无效"
    );
    let footer_len = env_len as u64 + min_footer;
    ensure!(total_len > footer_len, "更新包签名尾部截断");
    let footer_start = total_len - footer_len;

    let mut signed_block = vec![0u8; env_len + SIGNATURE_LEN];
    file.seek(SeekFrom::Start(footer_start))?;
    file.read_exact(&mut signed_block)?;
    let (envelope_bytes, sig_bytes) = signed_block.split_at(env_len);

    UnparsedPublicKey::new(&ED25519, public_key)
        .verify(envelope_bytes, sig_bytes)
        .map_err(|_| anyhow::anyhow!("更新包数字签名校验失败，已拒绝安装"))?;

    let envelope: ReleaseEnvelope =
        serde_json::from_slice(envelope_bytes).context("解析更新包签名信封失败")?;
    envelope.validate()?;
    ensure!(
        envelope.launcher_bytes == footer_start,
        "更新包签名长度与文件不符"
    );
    let actual_hash = hash_prefix(file, footer_start)?;
    ensure!(
        actual_hash == envelope.launcher_sha256,
        "更新包内容哈希与签名不匹配"
    );
    Ok(envelope)
}

/// Decompresses a zstd payload stream into `destination` (created exclusively),
/// verifying exact byte length and SHA-256 against `manifest`.
#[cfg(feature = "extract")]
pub fn decompress_verified(
    payload: &[u8],
    manifest: &Manifest,
    destination: &std::path::Path,
) -> Result<()> {
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;
    manifest.validate()?;
    crate::no_reparse(destination)?;
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(destination)
        .with_context(|| format!("创建解压目标文件失败：{}", destination.display()))?;
    let result = (|| -> Result<()> {
        let mut decoder = zstd::stream::read::Decoder::new(payload)?;
        let mut digest = Sha256::new();
        let mut buf = [0u8; 65536];
        let mut written = 0u64;
        loop {
            let n = decoder.read(&mut buf)?;
            if n == 0 {
                break;
            }
            written = written.saturating_add(n as u64);
            ensure!(written <= manifest.bytes, "更新包解压长度超出签名声明");
            digest.update(&buf[..n]);
            output.write_all(&buf[..n])?;
        }
        output.sync_all()?;
        ensure!(written == manifest.bytes, "更新包解压长度与签名声明不符");
        let actual = format!("{:x}", digest.finalize());
        ensure!(actual == manifest.sha256, "更新包核心程序哈希校验失败");
        Ok(())
    })();
    drop(output);
    if result.is_err() {
        let _ = std::fs::remove_file(destination);
    }
    result
}

#[cfg(all(test, feature = "signing"))]
mod tests {
    use super::*;

    #[test]
    fn sign_verify_and_tamper_detection() {
        let dir = std::env::temp_dir().join(format!("openuuyc-sig-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pkg = dir.join("test-release.exe");
        let fake_pe = vec![0x4du8; 8192];
        std::fs::write(&pkg, &fake_pe).unwrap();

        let (pkcs8, pubkey) = generate_keypair_pkcs8().unwrap();
        assert_eq!(public_key_from_pkcs8(&pkcs8).unwrap(), pubkey);
        let key_text = encode_key_file(&pkcs8);
        assert_eq!(decode_key_file(&key_text).unwrap(), pkcs8);

        let manifest = Manifest {
            schema: 1,
            version: "1.0.2-beta.16".into(),
            architecture: "x86_64".into(),
            bytes: 4096,
            sha256: "a".repeat(64),
        };
        let env = sign_package(&pkg, &pkcs8, &manifest).unwrap();
        assert_eq!(env.launcher_bytes, fake_pe.len() as u64);

        let mut f = File::open(&pkg).unwrap();
        let verified = verify_package_file(&mut f, &pubkey).unwrap();
        assert_eq!(verified, env);

        // Wrong public key fails
        let (_, other_pub) = generate_keypair_pkcs8().unwrap();
        assert!(verify_package_file(&mut f, &other_pub).is_err());

        // Tampering a single byte in the launcher PE fails
        drop(f);
        let mut raw = std::fs::read(&pkg).unwrap();
        raw[100] ^= 0x01;
        std::fs::write(&pkg, &raw).unwrap();
        let mut f = File::open(&pkg).unwrap();
        assert!(verify_package_file(&mut f, &pubkey).is_err());

        drop(f);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
