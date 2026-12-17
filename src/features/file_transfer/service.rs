//! Profile entry point for the shared controller file service.
use super::local::NativeFiles;
use crate::account::client::AuthenticatedClient;
use farwing_client_core::features::file_transfer::service;
pub(crate) use service::{Command, Direction, Handle, Record, Snapshot, TaskState, shutdown_all};
#[cfg(feature = "desktop")]
pub(crate) use service::{Listing, is_transferring};
use std::sync::Arc;

pub(crate) fn start(
    client: Arc<AuthenticatedClient>,
    device: crate::account::api::DeviceInfo,
    options: crate::media::ConnectionMediaOptions,
) -> Handle {
    service::start::<_, NativeFiles>(client, device, options)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use super::super::{model::entry, storage::local_list};

    #[test]
    fn local_browser_manages_posix_names_without_following_a_link() {
        use std::{fs, os::unix::fs::symlink};

        let roots = local_list(":/").unwrap();
        assert!(roots.iter().any(|e| e.entry_type == entry::DRIVE && e.full_path == "/"));
        local_list("/").unwrap();

        let base = std::env::temp_dir().canonicalize().unwrap()
            .join(format!("farwing-local-browser-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&base).unwrap();
        let directory = base.join("dir");
        let outside = base.join("outside");
        fs::create_dir(&directory).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), b"keep").unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let command = |c| runtime.block_on(manage(c, None, CancellationToken::new()));
        let name = ". path\\with:spaces. ";
        let directory_text = directory.to_str().unwrap().to_owned();
        command(Command::Create(false, directory_text.clone(), name.into())).unwrap();
        let listing = local_list(&directory_text).unwrap();
        let shown = listing.iter().find(|e| e.name == name).unwrap();
        assert_eq!(shown.full_path, directory.join(name).to_str().unwrap());
        assert!(shown.hidden);
        let renamed = "renamed\\child: ";
        command(Command::Rename(false, shown.full_path.clone(), renamed.into())).unwrap();
        let moved = directory.join(renamed);
        symlink(&outside, moved.join("escape")).unwrap();
        command(Command::Delete(false, moved.to_str().unwrap().into(), true)).unwrap();
        assert!(!moved.exists());
        assert_eq!(fs::read(outside.join("keep")).unwrap(), b"keep");
        fs::remove_dir_all(base).unwrap();
    }
}
