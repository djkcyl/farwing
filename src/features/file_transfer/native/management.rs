//! Local management and selection of a controller's download destination.
use super::super::{storage, wire};
use super::{canonical_dir, parents, safe_relative};
use crate::i18n::t;
use anyhow::{Context, Result, ensure};
use farwing_client_core::features::file_transfer::storage::{Change, resume_child};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

pub(in crate::features::file_transfer) fn manage(
    path: &str,
    action: Change,
    stop: &CancellationToken,
) -> Result<()> {
    action.validate_wire(path)?;
    let p = Path::new(path);
    let (parent, relative) = match &action {
        Change::Create(name) => (p, PathBuf::from(name)),
        _ => (
            p.parent()
                .context(t().features.transfer_cannot_use_drive_root)?,
            safe_relative(
                p.file_name()
                    .and_then(|n| n.to_str())
                    .context(t().features.transfer_file_name_invalid)?,
            )?,
        ),
    };
    let parent = canonical_dir(parent)?;
    let _locks = parents(&parent, &relative, false)?;
    let target = parent.join(relative);
    match action {
        Change::Create(_) => std::fs::create_dir(target)?,
        Change::Rename(name) => {
            ensure!(
                !parent.join(&name).exists(),
                "{}",
                t().features.transfer_name_exists
            );
            std::fs::rename(target, parent.join(name))?;
        }
        Change::Delete { recursive: false } => std::fs::remove_file(target)?,
        Change::Delete { recursive: true } => {
            let _ = storage::scan(&target, stop)?;
            ensure!(!stop.is_cancelled(), "{}", t().features.transfer_cancelled);
            std::fs::remove_dir_all(target)?;
        }
    }
    Ok(())
}

pub(in crate::features::file_transfer) fn destination_key(path: &str) -> String {
    path.to_lowercase()
}

pub(in crate::features::file_transfer) fn download_target(
    dest: &Path,
    folder: &str,
    policy: i32,
) -> Result<PathBuf> {
    let root = canonical_dir(dest)?;
    if folder.is_empty() {
        return Ok(root);
    }
    let relative = safe_relative(folder)?;
    ensure!(
        relative.components().count() == 1,
        "{}",
        t().features.transfer_remote_folder_has_path
    );
    let _locks = parents(&root, &relative, false)?;
    let mut path = root.join(&relative);
    if policy == wire::conflict::RENAME {
        for i in 0..10000 {
            if i > 0 {
                path = root.join(format!("{folder} ({i})"));
            }
            match std::fs::create_dir(&path) {
                Ok(()) => return canonical_dir(&path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        anyhow::bail!("{}", t().features.transfer_receive_folder_unavailable)
    }
    if !path.exists() {
        std::fs::create_dir(&path)?;
    }
    canonical_dir(&path)
}

pub(in crate::features::file_transfer) fn resume_target(
    dest: &Path,
    selected: &Path,
) -> Result<Option<PathBuf>> {
    let Some(root) = storage::if_present(canonical_dir(dest))? else {
        return Ok(None);
    };
    match resume_child(&root, selected)? {
        None => Ok(Some(root)),
        Some(name) => storage::if_present(canonical_dir(&root.join(name))),
    }
}
