//! Linux profile names isolate data directories and Secret Service entries.
use anyhow::{Context, Result};
use std::path::PathBuf;

#[path = "../../desktop/product.rs"]
mod desktop;
pub use desktop::*;

pub(crate) const PLATFORM: farwing_protocol::Platform = farwing_protocol::Platform::Linux;
pub(crate) const SUPPORTS_HOST: bool = false;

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
