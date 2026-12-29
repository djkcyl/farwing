//! A consuming workspace doesn't inherit patches from a path dependency.
use anyhow::{Context, Result, ensure};
use std::{fs, path::Path, process::Command};

const STACK: &[&str] = &[
    "webrtc",
    "dtls",
    "interceptor",
    "rtcp",
    "turn",
    "webrtc-ice",
    "webrtc-sctp",
    "webrtc-srtp",
    "webrtc-util",
];

#[test]
fn independent_controller_uses_the_same_rtc_sources() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let app = tempfile::tempdir()?;
    let mut manifest = String::from(
        "[workspace]\n[package]\nname = \"controller-check\"\nversion = \"0.0.0\"\nedition = \"2024\"\n[lib]\npath = \"lib.rs\"\n[dependencies]\n",
    );
    for name in ["client-core", "net", "protocol"] {
        let path = root.join("crates").join(name);
        let features = if name == "client-core" {
            ", features = [\"controller\"]"
        } else {
            ""
        };
        manifest.push_str(&format!(
            "farwing-{name} = {{ path = {}{features} }}\n",
            serde_json::to_string(&path)?,
        ));
    }
    fs::write(app.path().join("Cargo.toml"), manifest)?;
    fs::write(app.path().join("lib.rs"), "")?;
    for workspace in [
        app.path(),
        root,
        &root.join("apps/linux"),
        &root.join("server"),
        &root.join("crates/net"),
        &root.join("crates/client-core"),
        &root.join("crates/audio"),
    ] {
        let mut cargo = Command::new(env!("CARGO"));
        cargo.current_dir(workspace);
        if workspace == app.path() {
            cargo
                .arg("--config")
                .arg(root.join(".cargo/farwing-rtc.toml"));
        } else {
            cargo.arg("--locked");
        }
        let output = cargo
            .args([
                "tree",
                "--offline",
                "--edges",
                "normal,build",
                "--prefix",
                "none",
                "--format",
                "{p}",
            ])
            .output()?;
        ensure!(
            output.status.success(),
            "cargo tree in {}: {}",
            workspace.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        let tree = String::from_utf8(output.stdout)?;
        for &name in STACK {
            let path = dunce::canonicalize(root.join("vendor").join(name))?;
            let expected = format!("({})", path.display());
            let mut entries = tree
                .lines()
                .filter(|line| line.split_whitespace().next() == Some(name))
                .peekable();
            entries
                .peek()
                .with_context(|| format!("missing {name} in {}", workspace.display()))?;
            for entry in entries {
                ensure!(
                    entry.contains(&expected),
                    "{} resolved {entry}, expected {expected}",
                    workspace.display()
                );
            }
        }
    }
    Ok(())
}
