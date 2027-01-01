fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let windows = target_os == "windows";
    assert!(
        windows || target_os == "linux",
        "OpenUUYC supports Windows and Linux; {target_os} has no platform backend"
    );
    println!("cargo:rerun-if-env-changed=OPENUUYC_BUILD_TS");
    let build_ts = std::env::var("OPENUUYC_BUILD_TS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0);
    println!("cargo:rustc-env=OPENUUYC_BUILD_TS={build_ts}");
    let build_code = encode_build_code(build_ts).unwrap_or_default();
    println!("cargo:rustc-env=OPENUUYC_BUILD_CODE={build_code}");
    if windows {
        println!("cargo:rerun-if-changed=assets/windows.rc");
        println!("cargo:rerun-if-changed=assets/windows.manifest");
        println!("cargo:rerun-if-changed=assets/icon.ico");
        compile_windows_resources(build_ts);
    }
    build_neteq(windows);
    // Driver packages and virtual camera DLLs are Windows-only.
    if windows {
        bundle_audio_driver();
        bundle_display_and_input_drivers();
        bundle_vcam_dlls();
    }
    bundle_text_assets();
}

fn encode_build_code(unix_secs: u64) -> Option<String> {
    const BUILD_EPOCH_UNIX: u64 = 1_767_225_600;
    const ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut delta = unix_secs.checked_sub(BUILD_EPOCH_UNIX)?;
    let mut buf = [0u8; 16];
    let mut pos = buf.len();
    loop {
        pos -= 1;
        buf[pos] = ALPHABET[(delta % 36) as usize];
        delta /= 36;
        if delta == 0 {
            break;
        }
    }
    std::str::from_utf8(&buf[pos..]).ok().map(str::to_owned)
}

fn compile_windows_resources(build_ts: u64) {
    use std::path::PathBuf;
    let output = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let mut info = [0u8; 16];
    info[..8].copy_from_slice(b"OUYCBT01");
    info[8..16].copy_from_slice(&build_ts.to_le_bytes());
    let info_path = output.join("build_info.bin");
    std::fs::write(&info_path, info).expect("write build_info.bin");
    let icon = std::fs::canonicalize("assets/icon.ico")
        .expect("resolve assets/icon.ico")
        .to_string_lossy()
        .replace('\\', "/");
    let manifest = std::fs::canonicalize("assets/windows.manifest")
        .expect("resolve assets/windows.manifest")
        .to_string_lossy()
        .replace('\\', "/");
    let info_rc = info_path.to_string_lossy().replace('\\', "/");
    let rc_path = output.join("openuuyc.rc");
    std::fs::write(
        &rc_path,
        format!(
            "1 ICON \"{icon}\"\n\
             1 24 \"{manifest}\"\n\
             103 RCDATA \"{info_rc}\"\n"
        ),
    )
    .expect("write generated openuuyc.rc");
    embed_resource::compile_for(&rc_path, ["OpenUUYC"], embed_resource::NONE)
        .manifest_required()
        .expect("compile Windows application resources");
}

fn zstd_compress(bytes: &[u8]) -> Vec<u8> {
    let mut compressor = zstd::bulk::Compressor::new(22).expect("create zstd compressor");
    let _ = compressor.long_distance_matching(true);
    compressor
        .compress(bytes)
        .expect("zstd-22 compress bundled asset")
}

fn bundle_vcam_dlls() {
    use sha2::{Digest, Sha256};
    use std::path::PathBuf;
    let output = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let dir = PathBuf::from("assets/vcam");
    let mut hasher = Sha256::new();
    let mut solid = Vec::new();
    for name in ["openuuyc_vcam_x64.dll", "openuuyc_vcam_x86.dll"] {
        let path = dir.join(name);
        println!("cargo:rerun-if-changed={}", path.display());
        let bytes = std::fs::read(&path)
            .unwrap_or_else(|e| panic!("read bundled virtual camera DLL {}: {e}", path.display()));
        assert!(
            !bytes.is_empty(),
            "bundled virtual camera DLL is empty: {name}"
        );
        hasher.update(&bytes);
        solid.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        solid.extend_from_slice(&bytes);
    }
    let compressed = zstd_compress(&solid);
    std::fs::write(output.join("vcam_dlls.zst"), &compressed).unwrap();
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02X}")).collect();
    let generated = format!(
        "pub(super) const BUNDLE_SHA256: &str = \"{hex}\";\n\
         const VCAM_DLLS_ZST: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/vcam_dlls.zst\"));\n\
         pub(super) fn vcam_dlls() -> (Vec<u8>, Vec<u8>) {{\n\
             let solid = zstd::stream::decode_all(VCAM_DLLS_ZST).expect(\"invalid bundled vcam archive\");\n\
             let x64_len = u32::from_le_bytes(solid[0..4].try_into().unwrap()) as usize;\n\
             let x64 = solid[4..4 + x64_len].to_vec();\n\
             let off = 4 + x64_len;\n\
             let x86_len = u32::from_le_bytes(solid[off..off + 4].try_into().unwrap()) as usize;\n\
             let x86 = solid[off + 4..off + 4 + x86_len].to_vec();\n\
             (x64, x86)\n\
         }}\n"
    );
    std::fs::write(output.join("vcam_bundle.rs"), generated).unwrap();
}

fn bundle_display_and_input_drivers() {
    use std::path::PathBuf;
    let output = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    for (src, dst) in [
        (
            "assets/drivers/display/OpenUUYCDisplay.dll",
            "OpenUUYCDisplay.dll.zst",
        ),
        (
            "assets/drivers/input/OpenUUYCInput.dll",
            "OpenUUYCInput.dll.zst",
        ),
    ] {
        println!("cargo:rerun-if-changed={src}");
        let bytes = std::fs::read(src).unwrap_or_else(|e| panic!("read {src}: {e}"));
        assert!(!bytes.is_empty(), "empty driver binary: {src}");
        std::fs::write(output.join(dst), zstd_compress(&bytes)).unwrap();
    }
}

fn bundle_audio_driver() {
    use std::path::PathBuf;
    println!("cargo:rerun-if-env-changed=OPENUUYC_AUDIO_DRIVER_DIR");
    println!("cargo:rerun-if-changed=drivers/audio/OpenUUYCAudio.inf");
    let output = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let directory = std::env::var_os("OPENUUYC_AUDIO_DRIVER_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("assets/drivers/audio"));
    // Match build.ps1's localized UTF-16LE package, including its BOM.
    let inf_source = std::fs::read_to_string("drivers/audio/OpenUUYCAudio.inf").unwrap();
    let inf: Vec<u8> = std::iter::once(0xfeffu16)
        .chain(inf_source.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    let mut generated = String::from(
        "use crate::platform::windows::components::driver::Payload;\n\
         pub(super) const FILES: &[(&str, Payload)] = &[\n",
    );
    for extension in ["inf", "sys", "cat"] {
        let name = format!("OpenUUYCAudio.{extension}");
        let path = directory.join(&name);
        println!("cargo:rerun-if-changed={}", path.display());
        let bytes = std::fs::read(&path).expect("read bundled audio driver package");
        assert!(
            !bytes.is_empty(),
            "audio driver package contains an empty file"
        );
        if extension == "inf" {
            assert_eq!(bytes, inf, "audio driver INF differs from source");
        }
        if extension == "sys" {
            let zst = format!("{name}.zst");
            std::fs::write(output.join(&zst), zstd_compress(&bytes)).unwrap();
            generated.push_str(&format!(
                "(\"{name}\", Payload::Zstd(include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{zst}\")))),\n"
            ));
        } else {
            std::fs::write(output.join(&name), bytes).unwrap();
            generated.push_str(&format!(
                "(\"{name}\", Payload::Raw(include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{name}\")))),\n"
            ));
        }
    }
    generated.push_str("];\n");
    std::fs::write(output.join("audio_driver.rs"), generated).unwrap();
}

fn bundle_text_assets() {
    use std::path::PathBuf;
    let output = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    // Compress MCP tool schema catalog (52 KB raw -> ~7 KB zst).
    println!("cargo:rerun-if-changed=src/mcp/tools/schemas.json");
    let schemas = std::fs::read("src/mcp/tools/schemas.json").expect("read schemas.json");
    std::fs::write(output.join("mcp_schemas.zst"), zstd_compress(&schemas)).unwrap();

    // Compress concatenated third-party legal notices (~80 KB raw -> ~16 KB zst).
    let parts: &[(&str, &str)] = &[
        ("", "THIRD_PARTY_NOTICES"),
        (
            "\n\nAppendix: SpeexDSP BSD license (Rust resampler adaptation)\n\n",
            "src/media/audio/COPYING.SpeexDSP",
        ),
        (
            "\n\nAppendix: GNU LGPL 2.1 (covered components are licensed LGPL-2.1-or-later)\n\n",
            "src/media/decoder/COPYING.FFmpeg",
        ),
        (
            "\n\nAppendix: OpenUUYC Display attribution and Microsoft Public License\n\n",
            "drivers/display/UPSTREAM.md",
        ),
        ("\n\n", "drivers/display/LICENSE"),
        (
            "\n\nAppendix: OpenUUYC Audio attribution\n\n",
            "drivers/audio/UPSTREAM.md",
        ),
        (
            "\n\nAppendix: OxideAV MIT license (retained AVC/HEVC syntax primitives)\n\n",
            "crates/codec/kernels/h264/COPYING.OxideAV",
        ),
        (
            "\n\nAppendix: AV1 syntax (ChromiumOS adaptation, BSD-3-Clause)\n\n",
            "crates/codec/kernels/av1/licenses/COPYING.ChromiumOS",
        ),
        (
            "\n\nAppendix: AV1 syntax validation (dav1d adaptation)\n\n",
            "crates/codec/kernels/av1/licenses/COPYING.dav1d",
        ),
        ("\n\n", "crates/codec/kernels/av1/licenses/COPYING.rav1d"),
        (
            "\n\nAppendix: AV1 Rust decoder API (MIT)\n\n",
            "crates/codec/kernels/av1/licenses/COPYING.rust-api",
        ),
        (
            "\n\nAppendix: AV1 decoder SIMD contributions\n\n",
            "crates/codec/kernels/av1/licenses/COPYING.rav1e",
        ),
        ("\n\n", "crates/codec/kernels/av1/licenses/PATENTS.rav1e"),
    ];
    let mut combined = String::new();
    for (header, path) in parts {
        println!("cargo:rerun-if-changed={path}");
        combined.push_str(header);
        combined.push_str(
            &std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}")),
        );
    }
    std::fs::write(
        output.join("third_party_notices.zst"),
        zstd_compress(combined.as_bytes()),
    )
    .unwrap();
}

fn build_neteq(windows: bool) {
    let root = std::path::Path::new("vendor/webrtc_neteq");
    println!("cargo:rerun-if-changed=vendor/webrtc_neteq");
    println!("cargo:rerun-if-changed=src/media/audio/neteq_bridge.cc");
    let sources = std::fs::read_to_string(root.join("sources.txt")).expect("NetEq source manifest");
    let mut cpp = cc::Build::new();
    let mut c = cc::Build::new();
    // NetEq C++ control plane runs at 100 Hz (per 10 ms frame) -> optimize for size;
    // keep the C DSP math kernels (`openuuyc_neteq_dsp`) at full -O3.
    cpp.opt_level_str("s");
    c.opt_level(3);
    for build in [&mut cpp, &mut c] {
        build
            .include(root)
            .define("NDEBUG", None)
            .define("RTC_DISABLE_LOGGING", None)
            .define("RTC_DISABLE_TRACE_EVENTS", None)
            .define("WEBRTC_APM_DEBUG_DUMP", "0")
            .define("WEBRTC_OPUS_SUPPORT_120MS_PTIME", "1")
            .flag_if_supported("/Gy")
            .flag_if_supported("/Gw")
            .warnings(false);
        if windows {
            build
                .define("WEBRTC_WIN", None)
                .define("NOMINMAX", None)
                .define("WIN32_LEAN_AND_MEAN", None);
        } else {
            build
                .define("WEBRTC_POSIX", None)
                .define("WEBRTC_LINUX", None);
        }
    }
    cpp.cpp(true).std("c++17");
    if windows {
        cpp.define("_HAS_EXCEPTIONS", "0")
            .flag_if_supported("/EHs-c-")
            .flag_if_supported("/Zc:__cplusplus");
    }
    cpp.file("src/media/audio/neteq_bridge.cc");
    for source in sources
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        if source.ends_with(".cc") {
            cpp.file(root.join(source));
        } else if source.ends_with(".c") {
            c.file(root.join(source));
        }
    }
    cpp.compile("openuuyc_neteq");
    c.compile("openuuyc_neteq_dsp");
    if windows {
        println!("cargo:rustc-link-lib=winmm");
        println!("cargo:rustc-link-lib=ws2_32");
    } else {
        println!("cargo:rustc-link-lib=stdc++");
    }
}
