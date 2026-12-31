use std::{os::windows::process::CommandExt, path::PathBuf};
fn main() {
    assert_eq!(
        std::env::var("CARGO_CFG_TARGET_ARCH").as_deref(),
        Ok("x86_64")
    );
    println!("cargo:rerun-if-env-changed=OPENUUYC_PAYLOAD");
    let image = PathBuf::from(
        std::env::var_os("OPENUUYC_PAYLOAD")
            .expect("Set OPENUUYC_PAYLOAD to the native release OpenUUYC.exe"),
    );
    let image = std::fs::canonicalize(image).expect("native payload path");
    println!("cargo:rerun-if-changed={}", image.display());
    println!("cargo:rerun-if-changed=../assets/icon.ico");
    println!("cargo:rerun-if-changed=../assets/windows.manifest");
    let bytes = std::fs::read(&image).expect("read native payload");
    assert!(
        bytes.starts_with(b"MZ"),
        "payload must be a Windows executable"
    );
    let protocol = std::process::Command::new(&image)
        .arg("--bootstrap-version")
        .creation_flags(0x08000000)
        .output()
        .expect("read bootstrap protocol");
    assert!(
        protocol.status.success() && protocol.stdout == b"1\n",
        "Native payload must support bootstrap protocol 1; rebuild the main application first"
    );
    let version = std::process::Command::new(&image)
        .arg("--version")
        .creation_flags(0x08000000)
        .output()
        .expect("read payload version");
    assert!(version.status.success(), "native version command failed");
    let version = String::from_utf8(version.stdout).expect("UTF-8 version");
    let version = version
        .trim()
        .strip_prefix("OpenUUYC ")
        .expect("OpenUUYC payload");
    let mut hasher = openuuyc_bootstrap::FastSha256::new().expect("init sha256");
    hasher.update(&bytes);
    let manifest = openuuyc_bootstrap::Manifest {
        schema: 1,
        version: version.into(),
        architecture: "x86_64".into(),
        bytes: bytes.len() as u64,
        sha256: openuuyc_bootstrap::release::encode_hex(&hasher.finalize().expect("sha256")),
    };
    manifest.validate().unwrap();
    let packed = {
        let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 22)
            .expect("create zstd encoder");
        encoder
            .set_pledged_src_size(Some(bytes.len() as u64))
            .expect("set pledged src size");
        // Keep window_log <= 26 (64 MiB) so older installed OpenUUYC versions using
        // default zstd::stream::read::Decoder (max 128 MiB window) stay 100% compatible.
        let _ = encoder.window_log(26);
        let _ = encoder.long_distance_matching(true);
        std::io::Write::write_all(&mut encoder, bytes.as_slice()).expect("compress payload");
        encoder.finish().expect("finish zstd payload")
    };
    assert_eq!(zstd::stream::decode_all(packed.as_slice()).unwrap(), bytes);
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("payload.zst"), packed).unwrap();
    std::fs::write(out.join("manifest.json"), manifest.to_json_vec()).unwrap();
    let manifest_rc = out
        .join("manifest.json")
        .to_string_lossy()
        .replace('\\', "/");
    let payload_rc = out
        .join("payload.zst")
        .to_string_lossy()
        .replace('\\', "/");
    let icon = std::fs::canonicalize("../assets/icon.ico")
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/");
    let rc = out.join("launcher.rc");
    let application = std::fs::canonicalize("../assets/windows.manifest")
        .expect("shared Windows application manifest");
    let application = application.to_string_lossy().replace('\\', "/");
    std::fs::write(
        &rc,
        format!(
            "1 ICON \"{icon}\"\n\
             1 24 \"{application}\"\n\
             {} RCDATA \"{manifest_rc}\"\n\
             {} RCDATA \"{payload_rc}\"\n",
            openuuyc_bootstrap::release::RESOURCE_MANIFEST_ID,
            openuuyc_bootstrap::release::RESOURCE_PAYLOAD_ID,
        ),
    )
    .unwrap();
    embed_resource::compile(&rc, embed_resource::NONE)
        .manifest_required()
        .unwrap();
}
