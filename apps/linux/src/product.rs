//! Linux profile names isolate data directories and Secret Service entries.
use anyhow::{Context, Result, bail, ensure};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::OnceLock;
pub const PRODUCT_NAME: &str = "Farwing";

pub(crate) fn icon_pixels() -> &'static image::RgbaImage {
    static ICON: OnceLock<image::RgbaImage> = OnceLock::new();
    ICON.get_or_init(|| {
        image::load_from_memory_with_format(
            include_bytes!("../../../assets/icon-256.png"),
            image::ImageFormat::Png,
        )
        .expect("embedded application icon")
        .into_rgba8()
    })
}

/// Full client name for descriptive text.
pub const CLIENT_NAME: &str = "Farwing Client";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub(crate) const ARCH: &str = std::env::consts::ARCH;
pub(crate) const PLATFORM: farwing_protocol::Platform = farwing_protocol::Platform::Linux;
pub(crate) const SUPPORTS_HOST: bool = false;
pub const PRODUCT_PREFIX: &str = "farwing";
pub const PROFILE_ENV: &str = "FARWING_PROFILE";
/// Global command-line option selecting the profile.
pub const PROFILE_ARG: &str = "--profile";
pub const DEFAULT_PROFILE: &str = "default";

static PROFILE: OnceLock<String> = OnceLock::new();

/// Profile names match `^[a-z0-9][a-z0-9-]{0,31}$`; they become parts of
/// paths, object names and pipe names, so the alphabet is deliberately small.
pub fn valid_profile(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=32).contains(&bytes.len())
        && matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9')
        && bytes
            .iter()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

fn validated(name: &str, source: &str) -> Result<String> {
    ensure!(
        valid_profile(name),
        "配置档名称无效（来自 {source}）：{name:?}；只能包含小写字母、数字和 '-'，以字母或数字开头，最长 32 个字符"
    );
    Ok(name.to_owned())
}

fn resolve(cli_value: Option<&str>) -> Result<String> {
    if let Some(value) = cli_value {
        return validated(value, PROFILE_ARG);
    }
    match std::env::var(PROFILE_ENV) {
        Ok(value) if value.is_empty() => Ok(DEFAULT_PROFILE.to_owned()),
        Ok(value) => validated(&value, PROFILE_ENV),
        Err(std::env::VarError::NotPresent) => Ok(DEFAULT_PROFILE.to_owned()),
        Err(std::env::VarError::NotUnicode(_)) => bail!("{PROFILE_ENV} 不是有效的 Unicode 文本"),
    }
}

/// Extracts `--profile <NAME>` / `--profile=<NAME>` from raw process arguments
/// (without the executable path). Used before clap runs, because the profile
/// must be known before bootstrap, logging or any data directory is touched.
/// Scanning stops at `--`.
pub fn profile_arg<I>(args: I) -> Result<Option<String>>
where
    I: IntoIterator<Item = OsString>,
{
    let mut args = args.into_iter();
    let mut found: Option<String> = None;
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        let value = if arg == PROFILE_ARG {
            args.next().context("--profile 需要一个配置档名称")?
        } else if let Some(value) = arg
            .to_str()
            .and_then(|text| text.strip_prefix(PROFILE_ARG))
            .and_then(|rest| rest.strip_prefix('='))
        {
            OsString::from(value)
        } else {
            continue;
        };
        let value = value
            .into_string()
            .map_err(|_| anyhow::anyhow!("--profile 不是有效的 Unicode 文本"))?;
        if let Some(previous) = &found {
            ensure!(*previous == value, "--profile 只能指定一次");
        }
        found = Some(value);
    }
    Ok(found)
}

/// Resolves the process profile: CLI `--profile`, then `FARWING_PROFILE`, else
/// `default`. The result is pinned for the process lifetime and exported as
/// `FARWING_PROFILE` so every child process inherits it.
///
/// Call at the very beginning of `main`, before any other thread exists.
pub fn init_profile(cli_value: Option<&str>) -> Result<()> {
    let resolved = resolve(cli_value)?;
    farwing_client_core::product::set_version(VERSION);
    let current = PROFILE.get_or_init(|| resolved.clone());
    ensure!(
        *current == resolved,
        "配置档已确定为 {current:?}，不能再切换为 {resolved:?}"
    );
    // SAFETY: called from `main` before any thread is spawned, like the
    // bootstrap environment handling that follows it.
    unsafe {
        std::env::set_var(PROFILE_ENV, current);
    }
    Ok(())
}

/// The active profile. Falls back to the inherited environment (or `default`)
/// when `init_profile` was not called, e.g. in unit tests.
pub fn profile() -> &'static str {
    PROFILE
        .get_or_init(|| resolve(None).unwrap_or_else(|_| DEFAULT_PROFILE.to_owned()))
        .as_str()
}

pub fn is_default_profile() -> bool {
    profile() == DEFAULT_PROFILE
}

/// Product name for user-visible places that must tell profiles apart, such as
/// the notification-area tooltip: `Farwing` or `Farwing (<profile>)`.
pub fn display_name() -> String {
    if is_default_profile() {
        PRODUCT_NAME.to_owned()
    } else {
        format!("{PRODUCT_NAME} ({})", profile())
    }
}

pub fn local_app_data() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return Ok(path);
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(|home| home.join(".local/share"))
        .context(crate::i18n::t().system.local_app_data_unknown)
}

fn profile_scope() -> Option<String> {
    if is_default_profile() {
        None
    } else {
        Some(profile().to_owned())
    }
}

/// The default installation keeps its original data root. All other
/// identities have a separate directory below `profiles`.
pub fn local_data_dir() -> Result<PathBuf> {
    let base = local_app_data()?.join(PRODUCT_NAME);
    Ok(match profile_scope() {
        Some(scope) => base.join("profiles").join(scope),
        None => base,
    })
}

/// Credential-store namespace for the current installation identity.
pub fn keyring_service(suffix: &str) -> String {
    match profile_scope() {
        Some(scope) => format!("{PRODUCT_PREFIX}.{scope}.{suffix}"),
        None => format!("{PRODUCT_PREFIX}.{suffix}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_hello_uses_the_application_version() {
        farwing_client_core::product::set_version(VERSION);
        assert_eq!(crate::protocol::peer::hello(&[]).client_version, VERSION);
        assert_eq!(farwing_client_core::product::platform(), PLATFORM);
    }

    #[test]
    fn profile_names() {
        let (longest, too_long) = ("a".repeat(32), "a".repeat(33));
        for name in ["default", "dev", "a", "0", "dev-2", "a-", longest.as_str()] {
            assert!(valid_profile(name), "{name}");
        }
        for name in [
            "",
            "-dev",
            "Dev",
            "dev_2",
            "dev.2",
            "dev 2",
            "é",
            too_long.as_str(),
        ] {
            assert!(!valid_profile(name), "{name}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_keeps_the_original_profile_and_credential_namespace() {
        let (directory, service) = match profile() {
            "default" => (PathBuf::from("Farwing"), "farwing.session".to_owned()),
            name => (
                PathBuf::from("Farwing/profiles").join(name),
                format!("farwing.{name}.session"),
            ),
        };
        assert_eq!(
            local_data_dir().unwrap(),
            local_app_data().unwrap().join(directory)
        );
        assert_eq!(keyring_service("session"), service);
    }

    #[test]
    fn profile_arguments() {
        let parse = |args: &[&str]| profile_arg(args.iter().map(OsString::from));
        assert_eq!(parse(&["gui"]).unwrap(), None);
        assert_eq!(
            parse(&["--profile", "dev", "gui"]).unwrap().as_deref(),
            Some("dev")
        );
        assert_eq!(
            parse(&["gui", "--profile=dev"]).unwrap().as_deref(),
            Some("dev")
        );
        assert_eq!(parse(&["--", "--profile", "dev"]).unwrap(), None);
        assert!(parse(&["--profile"]).is_err());
        assert!(parse(&["--profile", "a", "--profile", "b"]).is_err());
        assert_eq!(parse(&["--profiles", "x"]).unwrap(), None);
    }
}
