//! Linux registration metadata. The installation ID and device key come from
//! the credential store, not from a machine identifier.
use anyhow::{Context, Result, ensure};
use std::fs;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Hardware {
    pub(crate) name: String,
    pub(crate) os: String,
}

pub(crate) fn computer_name() -> Result<String> {
    let name = fs::read_to_string("/proc/sys/kernel/hostname").context("read Linux hostname")?;
    let name = name.trim();
    ensure!(!name.is_empty(), "Linux hostname is empty");
    Ok(name.to_owned())
}

impl Hardware {
    pub(crate) fn profile(&self) -> crate::platform::DeviceProfile {
        crate::platform::DeviceProfile {
            platform: crate::product::PLATFORM,
            name: self.name.clone(),
            os: self.os.clone(),
            hardware: None,
        }
    }

    pub(crate) fn read() -> Result<Self> {
        let name = computer_name()?;

        let kernel = fs::read_to_string("/proc/sys/kernel/osrelease")
            .context("read Linux kernel release")?;
        let kernel = format!("Linux {}", kernel.trim());
        let release = fs::read_to_string("/etc/os-release")
            .or_else(|_| fs::read_to_string("/usr/lib/os-release"));
        let distro = release.as_deref().ok().and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("PRETTY_NAME="))
                .map(|value| value.trim().trim_matches(['\'', '"']))
                .filter(|value| !value.is_empty() && *value != "Linux")
        });
        let os = match distro {
            Some(distro) => format!("{distro} · {kernel}"),
            None => kernel,
        };
        Ok(Self { name, os })
    }
}

#[cfg(test)]
mod tests {
    use super::Hardware;

    #[test]
    fn linux_registration_describes_a_controller_only_device() {
        let hardware = Hardware {
            name: "desk.example".to_owned(),
            os: "Test distribution · Linux 6.12".to_owned(),
        };
        // Core owns construction of the wire policy from this capability.
        assert!(!crate::product::SUPPORTS_HOST);
        let profile = hardware.profile();
        assert_eq!(profile.name, "desk.example");
        assert_eq!(profile.os, "Test distribution · Linux 6.12");
        assert_eq!(profile.platform, farwing_protocol::Platform::Linux);
        assert!(profile.hardware.is_none());
    }
}
