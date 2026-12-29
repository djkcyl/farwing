//! Profile entry point for the shared controller file service.
use super::local::NativeFiles;
use crate::account::client::AuthenticatedClient;
use farwing_client_core::features::file_transfer::service;
pub(crate) use service::{
    Command, Direction, Handle, Listing, Record, Snapshot, TaskState, is_transferring, shutdown_all,
};
use std::sync::Arc;

pub(crate) fn start(
    client: Arc<AuthenticatedClient>,
    device: crate::account::api::DeviceInfo,
    options: crate::media::ConnectionMediaOptions,
) -> Handle {
    service::start::<_, NativeFiles>(client, device, options)
}

#[cfg(test)]
mod tests {
    use super::super::model::entry;
    use super::NativeFiles;
    use farwing_client_core::features::file_transfer::storage::{Change, LocalFiles};
    use tokio_util::sync::CancellationToken;

    #[test]
    fn local_browser_manages_posix_names_without_following_a_link() {
        use std::{fs, os::unix::fs::symlink};

        let roots = NativeFiles::list(":/").unwrap();
        assert!(roots.iter().any(|e| e.entry_type == entry::DRIVE && e.full_path == "/"));
        NativeFiles::list("/").unwrap();

        let base = std::env::temp_dir().canonicalize().unwrap()
            .join(format!("farwing-local-browser-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&base).unwrap();
        let directory = base.join("dir");
        let outside = base.join("outside");
        fs::create_dir(&directory).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), b"keep").unwrap();

        let stop = CancellationToken::new();
        let name = ". path\\with:spaces. ";
        let directory_text = directory.to_str().unwrap().to_owned();
        assert!(NativeFiles::change(&directory_text, Change::Create("../escape".into()), &stop).is_err());
        NativeFiles::change(&directory_text, Change::Create(name.into()), &stop).unwrap();
        let listing = NativeFiles::list(&directory_text).unwrap();
        let shown = listing.iter().find(|e| e.name == name).unwrap();
        assert_eq!(shown.full_path, directory.join(name).to_str().unwrap());
        assert!(shown.hidden);
        let renamed = "renamed\\child: ";
        NativeFiles::change(&shown.full_path, Change::Rename(renamed.into()), &stop).unwrap();
        let moved = directory.join(renamed);
        symlink(&outside, moved.join("escape")).unwrap();
        NativeFiles::change(moved.to_str().unwrap(), Change::Delete { recursive: true }, &stop).unwrap();
        assert!(!moved.exists());
        assert_eq!(fs::read(outside.join("keep")).unwrap(), b"keep");
        fs::remove_dir_all(base).unwrap();
    }
}
