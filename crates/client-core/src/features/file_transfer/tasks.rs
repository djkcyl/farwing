//! Controller side of FILE v2: management requests and the upload/download
//! state machines of one persisted task record.
use super::{
    controller::{Inbound, Registration, Transport},
    model::{FileEntry, FileInfo, PartialFile, entry},
    plan, service,
    service::{Direction, Record, Repository, TaskState},
    storage::LocalFiles,
    wire::{self, Body, code, conflict},
};
use crate::i18n::t;
use crate::transport::transfer::{CHUNK, Chunk, kind};
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

/// The remote browser's name for the drive and common-location list.
const ROOTS: &str = ":/";

fn extension(name: &str) -> String {
    std::path::Path::new(name)
        .extension()
        .filter(|v| !v.is_empty())
        .map(|v| format!(".{}", v.to_string_lossy()))
        .unwrap_or_default()
}

pub(super) async fn directory(
    wire: Arc<Transport>,
    path: String,
    stop: CancellationToken,
) -> Result<Vec<FileEntry>> {
    let roots = path.is_empty() || path == ROOTS;
    let request = wire::List {
        path: if roots { String::new() } else { path.clone() },
    };
    let Body::Listing(listing) = wire.request(Body::List(request), &stop).await? else {
        anyhow::bail!("{}", t().features.transfer_unexpected_listing_reply);
    };
    ensure!(
        listing.entries.len() <= plan::MAX_FILES,
        "{}",
        t().features.transfer_remote_too_many_entries
    );
    let base = if listing.path.is_empty() {
        path
    } else {
        listing.path
    };
    let mut entries = listing
        .entries
        .into_iter()
        .map(|e| -> Result<FileEntry> {
            ensure!(
                !e.name.is_empty()
                    && e.name.len() < 65536
                    && e.path.len() < 65536
                    && !e.name.contains('\0')
                    && !e.path.contains('\0'),
                "{}",
                t().features.transfer_remote_path_invalid
            );
            let full_path = if roots {
                ensure!(
                    !e.path.is_empty(),
                    "{}",
                    t().features.transfer_remote_path_invalid
                );
                e.path
            } else {
                ensure!(
                    !e.name.contains(['\\', '/']),
                    "{}",
                    t().features.transfer_remote_path_invalid
                );
                service::join_remote(&base, &e.name)
            };
            let entry_type = match e.kind {
                wire::kind::DIR => entry::DIRECTORY,
                wire::kind::DRIVE => entry::DRIVE,
                wire::kind::FILE => entry::FILE,
                _ => entry::FILE_LINK,
            };
            let icon_type = if !e.icon.is_empty() {
                e.icon
            } else if entry_type == entry::FILE {
                extension(&e.name)
            } else {
                String::new()
            };
            Ok(FileEntry {
                entry_type,
                name: e.name,
                size: e.size,
                modified_ns: e.mtime_ns,
                full_path,
                icon_type,
                hidden: e.hidden,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    entries.sort_by(|a, b| {
        (a.entry_type >= entry::FILE, a.name.to_lowercase())
            .cmp(&(b.entry_type >= entry::FILE, b.name.to_lowercase()))
    });
    Ok(entries)
}

pub(super) async fn make_dir(
    wire: Arc<Transport>,
    parent: String,
    name: String,
    stop: CancellationToken,
) -> Result<String> {
    match wire
        .request(Body::MakeDir(wire::MakeDir { parent, name }), &stop)
        .await?
    {
        Body::Done(done) => Ok(done.path),
        _ => anyhow::bail!("{}", t().features.transfer_unexpected_operation_reply),
    }
}

pub(super) async fn rename(
    wire: Arc<Transport>,
    path: String,
    name: String,
    stop: CancellationToken,
) -> Result<String> {
    match wire
        .request(Body::Rename(wire::Rename { path, name }), &stop)
        .await?
    {
        Body::Done(done) => Ok(done.path),
        _ => anyhow::bail!("{}", t().features.transfer_unexpected_operation_reply),
    }
}

pub(super) async fn remove(
    wire: Arc<Transport>,
    path: String,
    recursive: bool,
    stop: CancellationToken,
) -> Result<()> {
    match wire
        .request(Body::Remove(wire::Remove { path, recursive }), &stop)
        .await?
    {
        Body::Done(_) => Ok(()),
        _ => anyhow::bail!("{}", t().features.transfer_unexpected_operation_reply),
    }
}

/// Delete the host's partial files of a cancelled upload.
pub(super) async fn discard(
    wire: Arc<Transport>,
    key: String,
    stop: CancellationToken,
) -> Result<()> {
    let cancel = wire::Cancel {
        transfer: 0,
        key,
        discard: true,
    };
    match wire.request(Body::Cancel(cancel), &stop).await? {
        Body::Done(_) => Ok(()),
        _ => anyhow::bail!("{}", t().features.transfer_unexpected_operation_reply),
    }
}

async fn exists(
    wire: &Transport,
    dir: String,
    name: String,
    stop: &CancellationToken,
) -> Result<(bool, bool)> {
    let request = wire::Exists {
        dir,
        names: vec![name.clone()],
    };
    match wire.request(Body::Exists(request), stop).await? {
        Body::Existing(v) => Ok((v.present.contains(&name), v.writing.contains(&name))),
        _ => anyhow::bail!("{}", t().features.transfer_unexpected_exists_reply),
    }
}

/// Stop the host side of `transfer`; it keeps its partial files. Waiting for
/// the answer keeps a quick resume from racing the stopping transfer.
async fn stop_remote(wire: &Transport, transfer: u32) {
    let cancel = wire::Cancel {
        transfer,
        ..Default::default()
    };
    let _ = tokio::time::timeout(
        Duration::from_secs(5),
        wire.request(Body::Cancel(cancel), &CancellationToken::new()),
    )
    .await;
}

pub(super) async fn run<F: LocalFiles>(
    wire: Arc<Transport>,
    mut record: Record,
    repo: Arc<Repository>,
    stop: CancellationToken,
) {
    let outcome = async {
        record.state = TaskState::Running;
        record.error = None;
        repo.save(&record)?;
        match record.direction {
            Direction::Upload => upload::<F>(&wire, &stop, &mut record, &repo).await,
            Direction::Download => download::<F>(&wire, &stop, &mut record, &repo).await,
        }
    }
    .await;
    record.state = if outcome.is_ok() {
        if record.state == TaskState::Skipped {
            TaskState::Skipped
        } else {
            TaskState::Done
        }
    } else if stop.is_cancelled() {
        TaskState::Paused
    } else {
        TaskState::Failed
    };
    record.error = if stop.is_cancelled() && wire.supported() && wire.allowed() {
        None
    } else {
        outcome.err().map(|e| format!("{e:#}"))
    };
    record.confirmed = record
        .confirmed
        .max(repo.transferred(&record.key))
        .max(record.completed_bytes());
    if let Err(e) = repo.save(&record) {
        repo.report((t().features.transfer_resume_save_failed)(&format!(
            "{e:#}"
        )));
    }
    tracing::info!(
        key = %record.key,
        state = record.state.label(),
        total = record.total,
        error = record.error.as_deref().unwrap_or(""),
        "file transfer task ended"
    );
    repo.progress(&record.key, record.confirmed, true);
}

fn finished(r: &Record, f: &FileInfo) -> bool {
    r.partial
        .iter()
        .any(|p| p.info.rel_path == f.rel_path && (p.done || p.skipped))
}

fn upsert(r: &mut Record, p: PartialFile) {
    if let Some(old) = r
        .partial
        .iter_mut()
        .find(|o| o.info.rel_path == p.info.rel_path)
    {
        *old = p;
    } else {
        r.partial.push(p);
    }
}

/// Saves per-item progress at most once a second; the task saves at its end.
struct Saver(Instant);
impl Saver {
    fn new() -> Self {
        Self(Instant::now())
    }
    fn save(&mut self, repo: &Repository, r: &Record) -> Result<()> {
        if self.0.elapsed() >= Duration::from_secs(1) {
            repo.save(r)?;
            self.0 = Instant::now();
        }
        Ok(())
    }
}

/// A failed `ItemDone` as an error naming the item.
fn item_failure(done: &wire::ItemDone, items: &[FileInfo]) -> anyhow::Error {
    let failure = done
        .failure()
        .unwrap_or_else(|| wire::Failure::new(code::PROTOCOL, ""));
    match items.get(done.entry as usize) {
        Some(item) => {
            anyhow::Error::new(failure).context((t().features.transfer_item_failed)(&item.rel_path))
        }
        None => failure.into(),
    }
}

async fn upload<F: LocalFiles>(
    wire: &Arc<Transport>,
    stop: &CancellationToken,
    r: &mut Record,
    repo: &Repository,
) -> Result<()> {
    if !r.initialized {
        let source = PathBuf::from(&r.source);
        let scan_stop = stop.clone();
        let (root, folder, files, total) = tokio::task::spawn_blocking(move || -> Result<_> {
            let (root, folder, files) = F::scan(&source, &scan_stop)?;
            let total = plan::validate_manifest(&files)?;
            Ok((root, folder, files, total))
        })
        .await??;
        r.local_root = Some(root);
        r.folder = folder;
        r.files = files;
        r.initialized = true;
        r.total = total;
        repo.save(r)?;
    }
    let root = r
        .local_root
        .clone()
        .context(t().features.transfer_local_source_invalid)?;
    if !r.started {
        let name = if r.folder.is_empty() {
            r.files
                .first()
                .context(t().features.transfer_nothing_to_send)?
                .rel_path
                .clone()
        } else {
            r.folder.clone()
        };
        let (present, writing) = exists(wire, r.destination.clone(), name, stop).await?;
        ensure!(!writing, "{}", t().features.transfer_name_being_written);
        if present && r.policy == conflict::SKIP {
            r.state = TaskState::Skipped;
            return Ok(());
        }
    }
    let pending = r
        .files
        .iter()
        .filter(|f| !finished(r, f))
        .cloned()
        .collect::<Vec<_>>();
    if r.started && pending.is_empty() {
        return Ok(());
    }
    let mut transfer = wire.register(stop.clone())?;
    let request = wire::Upload {
        transfer: transfer.id,
        dir: r.destination.clone(),
        folder: r.folder.clone(),
        items: pending.iter().map(wire::Item::from).collect(),
        conflict: r.policy,
        key: r.key.clone(),
    };
    let Body::Plan(plan) = wire.request(Body::Upload(request), stop).await? else {
        anyhow::bail!("{}", t().features.transfer_unexpected_plan_reply);
    };
    r.started = true;
    repo.save(r)?;
    let result = send_items::<F>(wire, stop, &mut transfer, r, repo, &root, &pending, plan).await;
    if result.is_err() {
        stop_remote(wire, transfer.id).await;
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn send_items<F: LocalFiles>(
    wire: &Arc<Transport>,
    stop: &CancellationToken,
    transfer: &mut Registration,
    r: &mut Record,
    repo: &Repository,
    root: &std::path::Path,
    pending: &[FileInfo],
    plan: wire::Plan,
) -> Result<()> {
    ensure!(
        plan.transfer == transfer.id && plan.items.len() == pending.len(),
        "{}",
        t().features.transfer_upload_plan_mismatch
    );
    // The host's partial files count only when their tails match ours.
    let offsets = {
        let (root, items, plans) = (root.to_owned(), pending.to_vec(), plan.items.clone());
        tokio::task::spawn_blocking(move || {
            items
                .iter()
                .zip(&plans)
                .map(|(item, plan)| plan::confirm(item, plan, || F::open_source(&root, item)))
                .collect::<Result<Vec<_>>>()
        })
        .await??
    };
    for (item, plan) in pending.iter().zip(&plan.items) {
        if plan.skip {
            upsert(
                r,
                PartialFile {
                    target: item.rel_path.clone(),
                    info: item.clone(),
                    done: false,
                    skipped: true,
                },
            );
        }
    }
    repo.save(r)?;
    tracing::info!(
        transfer = transfer.id,
        items = pending.len(),
        skipped = plan.items.iter().filter(|p| p.skip).count(),
        offered = plan.items.iter().map(|p| p.offset).sum::<u64>(),
        resumed = offsets.iter().sum::<u64>(),
        "file upload starting"
    );
    let start = wire::UploadStart {
        transfer: transfer.id,
        offsets: offsets.clone(),
    };
    let Body::Done(_) = wire.request(Body::UploadStart(start), stop).await? else {
        anyhow::bail!("{}", t().features.transfer_unexpected_upload_start_reply);
    };
    let mut saver = Saver::new();
    let mut sent = r.completed_bytes();
    let mut unconfirmed = 0usize;
    let confirm = |message: Inbound, r: &mut Record, unconfirmed: &mut usize| -> Result<()> {
        let Inbound::ItemDone(done) = message else {
            anyhow::bail!("{}", t().features.transfer_upload_unexpected_data);
        };
        if !done.error.is_empty() {
            return Err(item_failure(&done, pending));
        }
        let item = pending
            .get(done.entry as usize)
            .context(t().features.transfer_host_confirmed_unknown)?;
        upsert(
            r,
            PartialFile {
                target: item.rel_path.clone(),
                info: item.clone(),
                done: true,
                skipped: false,
            },
        );
        *unconfirmed = unconfirmed
            .checked_sub(1)
            .context(t().features.transfer_host_confirmed_twice)?;
        Ok(())
    };
    for (index, item) in pending.iter().enumerate() {
        if plan.items[index].skip {
            continue;
        }
        let entry = index as u32;
        let offset = offsets[index];
        let mut file = if item.directory {
            None
        } else {
            let (root, item) = (root.to_owned(), item.clone());
            let file = tokio::task::spawn_blocking(move || F::open_source(&root, &item)).await??;
            let mut file = tokio::fs::File::from_std(file);
            file.seek(std::io::SeekFrom::Start(offset)).await?;
            Some(file)
        };
        let mut position = offset;
        sent += offset;
        loop {
            while let Ok(message) = transfer.inbound.try_recv() {
                confirm(message, r, &mut unconfirmed)?;
                saver.save(repo, r)?;
            }
            let remaining = item.size - position;
            let len = if remaining == 0 {
                0
            } else {
                wire.credit(transfer)
                    .await?
                    .min(remaining)
                    .min(CHUNK as u64) as usize
            };
            let mut data = vec![0; len];
            if let Some(file) = &mut file {
                tokio::select! {
                    biased;
                    _ = transfer.cancelled() => anyhow::bail!(transfer.failure()),
                    read = file.read_exact(&mut data) => { read.context(t().features.transfer_source_read_failed)?; }
                }
            }
            let last = position + len as u64 == item.size;
            let chunk = Chunk {
                stream: transfer.id,
                kind: kind::FILE,
                offset: position,
                data: Bytes::from(data),
                last,
                entry,
            };
            wire.send_chunk(transfer, chunk).await?;
            position += len as u64;
            sent += len as u64;
            repo.progress(&r.key, sent, false);
            if last {
                break;
            }
        }
        unconfirmed += 1;
    }
    // Every byte is out; the host confirms each saved item.
    while unconfirmed > 0 {
        let message = transfer
            .next()
            .await
            .context(t().features.transfer_waiting_host_save)?;
        confirm(message, r, &mut unconfirmed)?;
        saver.save(repo, r)?;
    }
    Ok(())
}

async fn download<F: LocalFiles>(
    wire: &Arc<Transport>,
    stop: &CancellationToken,
    r: &mut Record,
    repo: &Repository,
) -> Result<()> {
    if !r.started {
        let name = r
            .source
            .trim_end_matches(['\\', '/'])
            .rsplit(['\\', '/'])
            .next()
            .context(t().features.transfer_remote_source_invalid)?;
        let relative = plan::safe_relative(name)?;
        if r.policy == conflict::SKIP {
            let dest = PathBuf::from(&r.destination);
            if tokio::task::spawn_blocking(move || F::download_exists(&dest, &relative)).await?? {
                r.state = TaskState::Skipped;
                return Ok(());
            }
        }
    }
    let mut transfer = wire.register(stop.clone())?;
    let request = wire::Download {
        transfer: transfer.id,
        paths: vec![r.source.clone()],
        key: r.key.clone(),
    };
    let Body::Manifest(manifest) = wire.request(Body::Download(request), stop).await? else {
        anyhow::bail!("{}", t().features.transfer_unexpected_manifest_reply);
    };
    let result = receive_items::<F>(wire, stop, &mut transfer, r, repo, manifest).await;
    if result.is_err() {
        stop_remote(wire, transfer.id).await;
    }
    result
}

async fn receive_items<F: LocalFiles>(
    wire: &Arc<Transport>,
    stop: &CancellationToken,
    transfer: &mut Registration,
    r: &mut Record,
    repo: &Repository,
    manifest: wire::Manifest,
) -> Result<()> {
    ensure!(
        manifest.transfer == transfer.id,
        "{}",
        t().features.transfer_manifest_task_mismatch
    );
    let files = manifest
        .items
        .iter()
        .map(FileInfo::from)
        .collect::<Vec<_>>();
    let total = plan::validate_manifest(&files)?;
    if r.initialized {
        ensure!(
            r.folder == manifest.folder
                && r.files.len() == files.len()
                && r.files.iter().zip(&files).all(|(a, b)| a.same(b)),
            wire::Failure::new(code::CHANGED, t().features.transfer_source_changed)
        );
    } else {
        r.files = files;
        r.folder = manifest.folder;
        r.total = total;
        r.initialized = true;
    }
    let dest = PathBuf::from(&r.destination);
    let root = if let Some(selected) = r.local_root.clone() {
        tokio::task::spawn_blocking(move || F::resume_root(&dest, &selected))
            .await??
            .context(t().features.transfer_download_folder_invalid)?
    } else {
        let folder = r.folder.clone();
        let policy = r.policy;
        let root = tokio::task::spawn_blocking(move || F::download_root(&dest, &folder, policy)).await??;
        r.local_root = Some(root.as_ref().to_owned());
        root
    };
    r.started = true;
    repo.save(r)?;
    // Offer what is already here: partial files with their tail digests.
    let holdings = {
        let (root, key, policy) = (root.clone(), r.key.clone(), r.policy);
        let (files, partial) = (r.files.clone(), r.partial.clone());
        tokio::task::spawn_blocking(move || {
            files
                .iter()
                .map(|item| {
                    let old = partial.iter().find(|p| p.info.rel_path == item.rel_path);
                    F::plan(&root, &key, item, policy, old)
                })
                .collect::<Result<Vec<_>>>()
        })
        .await??
    };
    for holding in &holdings {
        upsert(r, holding.partial.clone());
    }
    repo.save(r)?;
    let start = wire::DownloadStart {
        transfer: transfer.id,
        items: holdings.iter().map(|h| h.plan.clone()).collect(),
    };
    let Body::Accepted(accepted) = wire.request(Body::DownloadStart(start), stop).await? else {
        anyhow::bail!("{}", t().features.transfer_unexpected_download_start_reply);
    };
    ensure!(
        accepted.offsets.len() == holdings.len()
            && holdings
                .iter()
                .zip(&accepted.offsets)
                .all(|(h, &offset)| h.plan.skip || offset == 0 || offset == h.plan.offset),
        "{}",
        t().features.transfer_host_resume_offset_invalid
    );
    let expected = (0..holdings.len())
        .filter(|&i| !holdings[i].plan.skip)
        .collect::<Vec<_>>();
    tracing::info!(
        transfer = transfer.id,
        items = holdings.len(),
        skipped = holdings.len() - expected.len(),
        offered = holdings.iter().map(|h| h.plan.offset).sum::<u64>(),
        resumed = expected.iter().map(|&i| accepted.offsets[i]).sum::<u64>(),
        "file download starting"
    );
    let mut received =
        r.completed_bytes() + expected.iter().map(|&i| accepted.offsets[i]).sum::<u64>();
    repo.progress(&r.key, received, false);
    let mut saver = Saver::new();
    let mut open: Option<F::Receiving> = None;
    let mut next_item = 0;
    while next_item < expected.len() {
        let chunk = match transfer.next().await? {
            Inbound::Chunk(chunk) => chunk,
            Inbound::ItemDone(done) => {
                ensure!(
                    !done.error.is_empty(),
                    "{}",
                    t().features.transfer_download_unexpected_confirmation
                );
                return Err(item_failure(&done, &r.files));
            }
        };
        let index = expected[next_item];
        ensure!(
            chunk.entry as usize == index,
            "{}",
            t().features.transfer_host_entry_order
        );
        let item = r.files[index].clone();
        if item.directory {
            ensure!(
                chunk.data.is_empty() && chunk.last,
                "{}",
                t().features.transfer_host_sent_directory_data
            );
            let (root, directory) = (root.clone(), item.clone());
            tokio::task::spawn_blocking(move || F::make_directory(&root, &directory)).await??;
            upsert(
                r,
                PartialFile {
                    target: item.rel_path.clone(),
                    info: item,
                    done: true,
                    skipped: false,
                },
            );
            saver.save(repo, r)?;
            next_item += 1;
            continue;
        }
        if open.is_none() {
            let partial = holdings[index].partial.clone();
            let (root, key, offset) = (root.clone(), r.key.clone(), accepted.offsets[index]);
            open = Some(
                tokio::task::spawn_blocking(move || F::open(&root, &key, &partial, offset))
                    .await??,
            );
        }
        let (file, position) = F::output(open.as_mut().expect("opened above"));
        ensure!(
            chunk.offset == *position,
            "{}",
            t().features.transfer_host_data_not_contiguous
        );
        let len = chunk.data.len();
        let end = position
            .checked_add(len as u64)
            .filter(|end| *end <= item.size)
            .context(t().features.transfer_chunk_exceeds_size)?;
        file.write_all(&chunk.data)
            .await
            .context(t().features.transfer_local_write_failed)?;
        *position = end;
        wire.delivered(transfer, len).await?;
        received += len as u64;
        repo.progress(&r.key, received, false);
        if chunk.last {
            let receiving = open.take().expect("opened above");
            receiving_done::<F>(r, repo, &root, receiving, &mut saver).await?;
            next_item += 1;
        }
    }
    Ok(())
}

async fn receiving_done<F: LocalFiles>(
    r: &mut Record,
    repo: &Repository,
    root: &F::DownloadRoot,
    mut receiving: F::Receiving,
    saver: &mut Saver,
) -> Result<()> {
    F::output(&mut receiving).0.flush().await?;
    let partial = F::finish(receiving, root, &r.key, r.policy).await?;
    upsert(r, partial);
    saver.save(repo, r)
}
