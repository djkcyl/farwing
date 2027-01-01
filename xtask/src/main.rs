use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[derive(Default)]
struct Options {
    build_directory: Option<PathBuf>,
    native: bool,
    init_key: bool,
    require_signature: bool,
}

fn main() -> Result<()> {
    let mut options = Options::default();
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--native") => options.native = true,
            Some("--init-key") => options.init_key = true,
            Some("--require-signature") => options.require_signature = true,
            Some("--build-directory") => {
                options.build_directory = Some(
                    args.next()
                        .context("--build-directory needs a path")?
                        .into(),
                );
            }
            Some("--help" | "-h") => {
                println!(
                    "cargo dist [--build-directory PATH] [--native] [--require-signature] [--init-key]\n\
                    Builds and verifies a single-file self-extracting Windows release in target/dist.\n\
                    --native writes only the native executable to target/dist/native.\n\
                    --init-key generates an Ed25519 release signing key in %USERPROFILE%\\.openuuyc\\release-signing.key.\n\
                    --require-signature fails if no release signing key is available."
                );
                return Ok(());
            }
            _ => bail!("unknown release option: {}", arg.to_string_lossy()),
        }
    }
    ensure!(
        cfg!(windows),
        "native release packaging is currently implemented for Windows only"
    );
    if options.init_key {
        return init_signing_key();
    }
    let root = dunce::canonicalize(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .context("xtask must be inside the project")?,
    )?;
    let build_ts = match std::env::var("OPENUUYC_BUILD_TS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&ts| ts > 0)
    {
        Some(ts) => ts,
        None => std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .context("system clock before UNIX_EPOCH")?
            .as_secs(),
    };
    let (source, version) = build(&root, options.build_directory, build_ts)?;
    ensure!(
        source.is_file()
            && source
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe")),
        "expected a Windows executable"
    );
    let original_hash = file_hash(&source)?;
    let original_bytes = source.metadata()?.len();
    let architecture = pe_architecture(&source)?;
    let file_name = format!("OpenUUYC-v{version}-windows-{architecture}.exe");
    check_manifest(&source, &root)?;
    check_startup(&source, &root, &version)?;

    let target = root.join("target");
    fs::create_dir_all(&target)?;
    let stage = tempfile::Builder::new()
        .prefix(".dist-")
        .tempdir_in(&target)?;
    ensure!(
        stage
            .path()
            .canonicalize()?
            .starts_with(target.canonicalize()?),
        "invalid staging directory"
    );
    let candidate = stage.path().join(&file_name);
    if options.native {
        fs::copy(&source, &candidate)?;
    } else {
        ensure!(
            architecture == "x86_64",
            "the launcher currently supports Windows x86_64 only"
        );
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
        let rustflags = release_encoded_rustflags(&root);
        ensure!(
            command(cargo)
                .current_dir(&root)
                .args(["build", "--release", "--locked", "--manifest-path"])
                .arg(root.join("packaging/Cargo.toml"))
                .arg("--target-dir")
                .arg(target.join("launcher"))
                .env("OPENUUYC_PAYLOAD", &source)
                .env("CARGO_ENCODED_RUSTFLAGS", &rustflags)
                .status()?
                .success(),
            "launcher build failed; native image retained"
        );
        fs::copy(
            target.join("launcher/release/OpenUUYC-launcher.exe"),
            &candidate,
        )?;
        let manifest = openuuyc_bootstrap::Manifest {
            schema: 1,
            version: version.clone(),
            architecture: architecture.to_owned(),
            bytes: original_bytes,
            sha256: openuuyc_bootstrap::release::encode_hex(&original_hash),
        };
        sign_candidate_if_available(&candidate, &manifest, options.require_signature)?;
    }
    check_manifest(&candidate, &root)?;
    check_startup(&candidate, &root, &version)?;
    ensure!(
        file_hash(&source)? == original_hash,
        "original build changed during packaging"
    );

    let destination = if !options.native {
        target.join("dist")
    } else {
        target.join("dist").join("native")
    };
    fs::create_dir_all(&destination)?;
    let published = destination.join(file_name);
    fs::copy(&candidate, &published).context("publish executable (close it first if in use)")?;

    let build_code = openuuyc_bootstrap::release::encode_build_code(build_ts)
        .unwrap_or_else(|| build_ts.to_string());
    println!(
        "EXE: {:.2} -> {:.2} MiB; build: {} ({}); output: {}",
        original_bytes as f64 / 1048576.0,
        candidate.metadata()?.len() as f64 / 1048576.0,
        build_code,
        build_ts,
        published.display()
    );
    // Only this freshly created directory is removed; build and published files remain.
    stage.close()?;
    Ok(())
}

// Verify the PE resource, not just the source XML or a successful RC build.
// A missing native manifest makes maintenance look like a legacy installer.
#[cfg(windows)]
fn check_manifest(image: &Path, root: &Path) -> Result<()> {
    use std::{ffi::c_void, os::windows::ffi::OsStrExt};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(path: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn FindResourceW(module: *mut c_void, name: *const u16, kind: *const u16) -> *mut c_void;
        fn LoadResource(module: *mut c_void, resource: *mut c_void) -> *mut c_void;
        fn SizeofResource(module: *mut c_void, resource: *mut c_void) -> u32;
        fn LockResource(resource: *mut c_void) -> *const c_void;
        fn FreeLibrary(module: *mut c_void) -> i32;
    }
    struct Module(*mut c_void);
    impl Drop for Module {
        fn drop(&mut self) {
            unsafe {
                FreeLibrary(self.0);
            }
        }
    }
    let path: Vec<u16> = image.as_os_str().encode_wide().chain(Some(0)).collect();
    // DATAFILE | IMAGE_RESOURCE maps resources without executing the image.
    let module = Module(unsafe { LoadLibraryExW(path.as_ptr(), std::ptr::null_mut(), 0x22) });
    ensure!(
        !module.0.is_null(),
        "cannot inspect manifest: {}",
        image.display()
    );
    let resource = unsafe { FindResourceW(module.0, 1usize as *const u16, 24usize as *const u16) };
    ensure!(
        !resource.is_null(),
        "application manifest missing: {}",
        image.display()
    );
    let size = unsafe { SizeofResource(module.0, resource) } as usize;
    ensure!(
        size > 0 && size < 65536,
        "invalid application manifest size"
    );
    let loaded = unsafe { LoadResource(module.0, resource) };
    ensure!(!loaded.is_null(), "cannot load application manifest");
    let bytes = unsafe { LockResource(loaded) }.cast::<u8>();
    ensure!(!bytes.is_null(), "cannot read application manifest");
    let expected = fs::read(root.join("assets/windows.manifest"))?;
    ensure!(
        unsafe { std::slice::from_raw_parts(bytes, size) } == expected,
        "embedded application manifest differs from shared source: {}",
        image.display()
    );
    Ok(())
}

#[cfg(not(windows))]
fn check_manifest(_: &Path, _: &Path) -> Result<()> {
    bail!("Windows manifest verification requires Windows")
}

fn command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);

    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW for build/check helpers.
    }
    command
}

fn release_encoded_rustflags(root: &Path) -> OsString {
    let mut flags: Vec<OsString> = vec![
        OsString::from("-C"),
        OsString::from("link-arg=/OPT:REF"),
        OsString::from("-C"),
        OsString::from("link-arg=/OPT:ICF=10"),
    ];
    if std::env::var_os("OPENUUYC_LINK_MAP").is_some_and(|v| !v.is_empty()) {
        flags.push(OsString::from("-C"));
        flags.push(OsString::from("link-arg=/MAP"));
    }
    let mut add_remap = |from: PathBuf, to: &str| {
        if let Ok(canon) = dunce::canonicalize(&from) {
            let mut arg = OsString::from("--remap-path-prefix=");
            arg.push(canon.as_os_str());
            arg.push("=");
            arg.push(to);
            flags.push(arg);
        } else if from.exists() {
            let mut arg = OsString::from("--remap-path-prefix=");
            arg.push(from.as_os_str());
            arg.push("=");
            arg.push(to);
            flags.push(arg);
        }
    };
    if let Some(cargo_home) = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(|u| PathBuf::from(u).join(".cargo")))
    {
        add_remap(cargo_home.join("registry").join("src"), "r");
        add_remap(cargo_home.join("git").join("checkouts"), "g");
        add_remap(cargo_home, "c");
    }
    if let Some(rustup_home) = std::env::var_os("RUSTUP_HOME") {
        add_remap(PathBuf::from(rustup_home), "u");
    }
    add_remap(root.to_path_buf(), ".");
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        add_remap(PathBuf::from(profile), "~");
    }
    let mut encoded = OsString::new();
    for (i, flag) in flags.into_iter().enumerate() {
        if i > 0 {
            encoded.push("\x1f");
        }
        encoded.push(flag);
    }
    encoded
}

fn build(root: &Path, directory: Option<PathBuf>, build_ts: u64) -> Result<(PathBuf, String)> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let rustflags = release_encoded_rustflags(root);
    let output = command(&cargo)
        .current_dir(root)
        .args([
            "build",
            "--release",
            "--locked",
            "--bin",
            "OpenUUYC",
            "--message-format=json",
        ])
        .arg("--target-dir")
        .arg(root.join(directory.unwrap_or_else(|| "target/build-release".into())))
        .env("CARGO_ENCODED_RUSTFLAGS", &rustflags)
        .env("OPENUUYC_BUILD_TS", build_ts.to_string())
        .stderr(Stdio::inherit())
        .output()
        .context("build release executable")?;
    let mut executables = Vec::new();
    for line in output
        .stdout
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let message: serde_json::Value =
            serde_json::from_slice(line).context("read Cargo build message")?;
        if message["reason"] == "compiler-message" {
            if let Some(rendered) = message["message"]["rendered"].as_str() {
                eprint!("{rendered}");
            }
        } else if message["reason"] == "compiler-artifact"
            && message["target"]["name"] == "OpenUUYC"
            && let Some(path) = message["executable"].as_str()
        {
            executables.push((
                PathBuf::from(path),
                message["package_id"]
                    .as_str()
                    .context("artifact package ID missing")?
                    .to_owned(),
            ));
        }
    }
    ensure!(output.status.success(), "Cargo release build failed");
    ensure!(
        executables.len() == 1,
        "Cargo did not identify one OpenUUYC executable"
    );
    let (path, package_id) = executables.pop().unwrap();
    let metadata = command(cargo)
        .current_dir(root)
        .args(["metadata", "--locked", "--no-deps", "--format-version=1"])
        .stderr(Stdio::inherit())
        .output()
        .context("read built package version")?;
    ensure!(metadata.status.success(), "Cargo metadata failed");
    let metadata: serde_json::Value = serde_json::from_slice(&metadata.stdout)?;
    let package = metadata["packages"]
        .as_array()
        .context("missing Cargo packages")?
        .iter()
        .find(|package| package["id"] == package_id)
        .context("built package no longer matches Cargo metadata")?;
    let version = package["version"]
        .as_str()
        .context("missing package version")?
        .to_owned();
    ensure!(
        version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+')),
        "package version is not a valid filename component"
    );
    // Keep artifact paths usable by the Windows packaging toolchain.
    Ok((
        dunce::canonicalize(path).context("resolve built executable")?,
        version,
    ))
}

fn pe_architecture(path: &Path) -> Result<&'static str> {
    let mut file = File::open(path)?;
    let mut dos = [0; 64];
    file.read_exact(&mut dos)
        .context("read executable DOS header")?;
    ensure!(&dos[..2] == b"MZ", "executable is not a PE image");
    let offset = u32::from_le_bytes(dos[60..64].try_into()?);
    file.seek(SeekFrom::Start(u64::from(offset)))?;
    let mut pe = [0; 6];
    file.read_exact(&mut pe)
        .context("read executable PE header")?;
    ensure!(&pe[..4] == b"PE\0\0", "invalid PE signature");
    // Read the built image, not the host running this task, to label cross builds correctly.
    match u16::from_le_bytes([pe[4], pe[5]]) {
        0x8664 => Ok("x86_64"),
        0x014c => Ok("i686"),
        0xaa64 => Ok("aarch64"),
        machine => bail!("unsupported Windows architecture: {machine:#x}"),
    }
}

fn file_hash(path: &Path) -> Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    Ok(hash.finalize().to_vec())
}

fn check_startup(executable: &Path, root: &Path, version: &str) -> Result<()> {
    // This unattended probe must report the actual loader exit code rather than
    // wait behind a Windows application-error dialog until our timeout expires.
    #[cfg(windows)]
    let previous_error_mode = unsafe { SetErrorMode(GetErrorMode() | 0x0001 | 0x0002) };
    let spawned = command(executable)
        .arg("--version")
        .current_dir(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    #[cfg(windows)]
    unsafe {
        SetErrorMode(previous_error_mode);
    }
    let mut child = spawned.context("start release check")?;
    let mut stdout = child.stdout.take().context("missing check output pipe")?;
    let mut stderr = child.stderr.take().context("missing check error pipe")?;
    let output = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).map(|_| bytes)
    });
    let errors = thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).map(|_| bytes)
    });
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() >= Duration::from_secs(15) {
            // This child was created here with --version and has no GUI session.
            let _ = child.kill();
            let _ = child.wait();
            let _ = output.join();
            let _ = errors.join();
            bail!("release startup check timed out");
        }
        thread::sleep(Duration::from_millis(10));
    };
    let output = output
        .join()
        .map_err(|_| anyhow::anyhow!("check output reader failed"))??;
    let errors = errors
        .join()
        .map_err(|_| anyhow::anyhow!("check error reader failed"))??;
    ensure!(
        status.success()
            && String::from_utf8_lossy(&output).trim() == format!("OpenUUYC {version}"),
        "release startup check failed ({status}): stdout={} stderr={}",
        String::from_utf8_lossy(&output),
        String::from_utf8_lossy(&errors)
    );
    Ok(())
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetErrorMode() -> u32;
    fn SetErrorMode(mode: u32) -> u32;
}

fn default_signing_key_path() -> Result<PathBuf> {
    if let Some(custom) = std::env::var_os("OPENUUYC_RELEASE_KEY")
        && !custom.is_empty()
    {
        return Ok(PathBuf::from(custom));
    }
    let profile = std::env::var_os("USERPROFILE").context("USERPROFILE unavailable")?;
    Ok(PathBuf::from(profile)
        .join(".openuuyc")
        .join("release-signing.key"))
}

fn init_signing_key() -> Result<()> {
    let path = default_signing_key_path()?;
    if path.exists() {
        let pkcs8 = openuuyc_bootstrap::release::decode_key_file(&fs::read_to_string(&path)?)?;
        let public = openuuyc_bootstrap::release::public_key_from_pkcs8(&pkcs8)?;
        println!("Signing key already exists: {}", path.display());
        print_public_key(&public);
        return Ok(());
    }
    let parent = path.parent().context("invalid signing key path")?;
    fs::create_dir_all(parent)?;
    let (pkcs8, public) = openuuyc_bootstrap::release::generate_keypair_pkcs8()?;
    let encoded = openuuyc_bootstrap::release::encode_key_file(&pkcs8);
    {
        use std::io::Write;
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)?;
        file.write_all(encoded.as_bytes())?;
        file.sync_all()?;
    }
    restrict_key_acl(&path)?;
    println!("Generated Ed25519 release signing key: {}", path.display());
    println!("IMPORTANT: Back up this key securely offline. Never commit it to Git.");
    print_public_key(&public);
    Ok(())
}

fn print_public_key(public: &[u8; 32]) {
    println!(
        "Public key hex: {}",
        openuuyc_bootstrap::release::encode_hex(public)
    );
    let bytes: Vec<String> = public.iter().map(|b| format!("0x{b:02x}")).collect();
    println!("Rust array: [{}]", bytes.join(", "));
}

fn sign_candidate_if_available(
    candidate: &Path,
    manifest: &openuuyc_bootstrap::Manifest,
    require_signature: bool,
) -> Result<()> {
    let key_path = default_signing_key_path()?;
    if !key_path.is_file() {
        if require_signature {
            bail!(
                "release signing key not found at {}; run `cargo dist --init-key` or set OPENUUYC_RELEASE_KEY",
                key_path.display()
            );
        }
        println!(
            "NOTE: signing key not found at {}; built unsigned package (manual install/update works; zero-UAC auto-update disabled).",
            key_path.display()
        );
        return Ok(());
    }
    let pkcs8 = openuuyc_bootstrap::release::decode_key_file(
        &fs::read_to_string(&key_path)
            .with_context(|| format!("read signing key {}", key_path.display()))?,
    )?;
    let pubkey = openuuyc_bootstrap::release::public_key_from_pkcs8(&pkcs8)?;
    let envelope = openuuyc_bootstrap::release::sign_package(candidate, &pkcs8, manifest)?;
    let mut verify_file = File::open(candidate)?;
    let verified = openuuyc_bootstrap::release::verify_package_file(&mut verify_file, &pubkey)?;
    ensure!(verified == envelope, "signed package self-verification mismatch");
    if let Some(embedded) = openuuyc_bootstrap::release::official_public_key() {
        if embedded != pubkey {
            bail!(
                "signing key public key does not match EMBEDDED_PUBLIC_KEY in crates/bootstrap/src/release.rs"
            );
        }
        println!(
            "Signed release package with Ed25519 (pubkey={}..., verified against embedded key).",
            &openuuyc_bootstrap::release::encode_hex(&pubkey)[..16]
        );
    } else {
        println!(
            "Signed release package with Ed25519 (pubkey={}...; embedded public key not yet configured).",
            &openuuyc_bootstrap::release::encode_hex(&pubkey)[..16]
        );
    }
    Ok(())
}

#[cfg(windows)]
fn restrict_key_acl(path: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::{
            Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree},
            Security::{
                Authorization::{
                    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                    SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
                },
                DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetTokenInformation,
                PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, TOKEN_QUERY,
                TOKEN_USER,
            },
            System::Threading::{GetCurrentProcess, OpenProcessToken},
        },
        core::{PCWSTR, PWSTR},
    };
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let mut needed = 0u32;
        let _ = GetTokenInformation(token, windows::Win32::Security::TokenUser, None, 0, &mut needed);
        ensure!(needed > 0 && needed < 65536, "unexpected TokenUser size");
        let mut buf = vec![0usize; (needed as usize).div_ceil(size_of::<usize>())];
        let res = GetTokenInformation(
            token,
            windows::Win32::Security::TokenUser,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        );
        let _ = CloseHandle(token);
        res?;
        let user = &*buf.as_ptr().cast::<TOKEN_USER>();
        let mut sid_pwstr = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut sid_pwstr)?;
        let sid = sid_pwstr.to_string();
        LocalFree(Some(HLOCAL(sid_pwstr.0.cast())));
        let sid = sid?;
        let sddl: Vec<u16> = format!("D:P(A;;FA;;;{sid})(A;;FA;;;SY)")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let mut desc = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut desc,
            None,
        )?;
        let mut present = windows::core::BOOL::default();
        let mut defaulted = windows::core::BOOL::default();
        let mut dacl = std::ptr::null_mut();
        let apply = GetSecurityDescriptorDacl(desc, &mut present, &mut dacl, &mut defaulted)
            .and_then(|_| {
                let wide_path: Vec<u16> =
                    path.as_os_str().encode_wide().chain(Some(0)).collect();
                SetNamedSecurityInfoW(
                    PCWSTR(wide_path.as_ptr()),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    None,
                    None,
                    Some(dacl),
                    None,
                )
                .ok()
            });
        LocalFree(Some(HLOCAL(desc.0)));
        apply?;
    }
    Ok(())
}
