//! FILE v2 resume negotiation. The platform opens files and keeps directory
//! leases while reading, and commits the chosen destination on success.
use super::model::{FileInfo, PartialFile};
use super::wire::{self, ItemPlan, conflict};
use crate::i18n::t;
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub const MAX_FILES: usize = 100_000;
const TAIL: u64 = 1024 * 1024;

/// FILE v2 relative names must be safe on either endpoint. Native browser
/// operations can have different rules (e.g. a literal backslash on Linux).
pub fn safe_relative(name: &str) -> Result<PathBuf> {
    ensure!(
        !name.is_empty() && name.encode_utf16().count() < 30_000,
        "{}",
        t().features.transfer_name_empty_or_long
    );
    let mut result = PathBuf::new();
    for part in name.split(['\\', '/']) {
        ensure!(
            !part.is_empty()
                && !matches!(part, "." | "..")
                && !part.ends_with(['.', ' '])
                && !part.chars().any(|c| c < ' ' || ":<>\"|?*".contains(c)),
            "{}",
            t().features.transfer_unsafe_path
        );
        let stem = part.split('.').next().unwrap_or("").to_uppercase();
        ensure!(
            !matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$" | "CONIN$" | "CONOUT$"
            ) && !(stem.starts_with("COM") || stem.starts_with("LPT"))
                .then(|| &stem[3..])
                .is_some_and(|n| matches!(
                    n,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )),
            "{}",
            t().features.transfer_reserved_name
        );
        result.push(part);
    }
    Ok(result)
}

pub fn validate_manifest(files: &[FileInfo]) -> Result<u64> {
    ensure!(
        files.len() <= MAX_FILES,
        "{}",
        t().features.transfer_manifest_too_large
    );
    let mut names = std::collections::HashSet::new();
    let mut total = 0u64;
    for f in files {
        safe_relative(&f.rel_path)?;
        ensure!(
            names.insert(f.rel_path.replace('/', "\\").to_lowercase()),
            "{}",
            t().features.transfer_manifest_duplicate
        );
        ensure!(
            !f.directory || f.size == 0,
            "{}",
            t().features.transfer_manifest_directory_data
        );
        total = total
            .checked_add(f.size)
            .context(t().features.transfer_size_overflow)?;
        ensure!(
            f.size <= i64::MAX as u64,
            "{}",
            t().features.transfer_size_out_of_range
        );
    }
    Ok(total)
}

/// SHA-256 of the at most [`TAIL`] bytes of `file` before `offset`; empty at 0.
fn tail_sha256(file: &mut (impl Read + Seek), offset: u64) -> Result<Vec<u8>> {
    if offset == 0 {
        return Ok(Vec::new());
    }
    let start = offset - offset.min(TAIL);
    file.seek(SeekFrom::Start(start))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    let mut remaining = offset - start;
    while remaining > 0 {
        let n = remaining.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..n])?;
        hasher.update(&buffer[..n]);
        remaining -= n as u64;
    }
    Ok(hasher.finalize().to_vec())
}
/// The start a sender can confirm for `plan` of its source `item`: the
/// receiver's offset when its tail matches the same bytes here, else 0.
pub fn confirm<R: Read + Seek>(
    item: &FileInfo,
    plan: &wire::ItemPlan,
    open_source: impl FnOnce() -> Result<R>,
) -> Result<u64> {
    if plan.skip || plan.offset == 0 || item.directory {
        return Ok(0);
    }
    ensure!(
        plan.offset <= item.size,
        "{}",
        t().features.transfer_resume_offset_beyond_source
    );
    let mut file = open_source()?;
    Ok(
        if tail_sha256(&mut file, plan.offset)? == plan.tail_sha256 {
            plan.offset
        } else {
            0
        },
    )
}

/// What remains on disk for an unfinished record.
pub enum Existing {
    Missing,
    Partial(ItemPlan),
    Saved { size: u64, modified_ns: u64 },
}

impl Existing {
    pub fn partial(file: &mut (impl Read + Seek), offset: u64, size: u64) -> Result<Self> {
        if offset > size {
            return Ok(Self::Missing);
        }
        Ok(Self::Partial(ItemPlan {
            offset,
            tail_sha256: tail_sha256(file, offset)?,
            skip: false,
        }))
    }
}

/// What a receiver offers for one manifest item, and the record entry it keeps.
pub struct Holding {
    pub plan: ItemPlan,
    pub partial: PartialFile,
}

pub fn plan(
    item: &FileInfo,
    policy: i32,
    old: Option<&PartialFile>,
    exists: impl FnOnce() -> Result<bool>,
    inspect: impl FnOnce(&str) -> Result<Existing>,
) -> Result<Holding> {
    let mut plan = ItemPlan::default();
    let partial = if let Some(old) = old {
        ensure!(
            old.info.same(item),
            wire::Failure::new(wire::code::CHANGED, t().features.transfer_source_changed)
        );
        let mut partial = old.clone();
        if !old.done && !old.skipped && !item.directory {
            match inspect(&old.target)? {
                Existing::Partial(resume) => plan = resume,
                // The file may have been saved just before the record was updated.
                Existing::Saved { size, modified_ns } => {
                    partial.done = size == item.size && item.same_time(modified_ns);
                }
                Existing::Missing => {}
            }
        }
        partial
    } else {
        PartialFile {
            info: item.clone(),
            target: item.rel_path.clone(),
            done: false,
            skipped: !item.directory && policy == conflict::SKIP && exists()?,
        }
    };
    plan.skip = partial.skipped || partial.done;
    Ok(Holding { plan, partial })
}

#[derive(Debug, PartialEq, Eq)]
pub enum Conflict {
    Overwrite,
    Skip,
    Rename(PathBuf),
}

/// Called only when the destination name is already taken.
pub fn on_conflict(
    relative: &Path,
    policy: i32,
    exists: impl Fn(&Path) -> bool,
) -> Result<Conflict> {
    match policy {
        conflict::OVERWRITE => return Ok(Conflict::Overwrite),
        conflict::SKIP => return Ok(Conflict::Skip),
        _ => {}
    }
    let mut target = relative.to_path_buf();
    for name in numbered_names(relative)? {
        target.set_file_name(name);
        if !exists(&target) {
            return Ok(Conflict::Rename(target));
        }
    }
    anyhow::bail!("{}", t().features.transfer_unique_name_unavailable)
}

/// Linux tries each candidate with an atomic no-replace rename.
pub fn numbered_names(relative: &Path) -> Result<impl Iterator<Item = String> + '_> {
    let stem = relative
        .file_stem()
        .and_then(|s| s.to_str())
        .context(t().features.transfer_file_name_invalid)?;
    let ext = relative
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{s}"))
        .unwrap_or_default();
    Ok((1..10000).map(move |n| format!("{stem} ({n}){ext}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn transfer_names_use_portable_paths_and_case_insensitive_duplicate_checks() {
        assert!(safe_relative("a/b/c.txt").is_ok());
        for bad in [
            "",
            "/absolute",
            "a\0b",
            "../x",
            "a/../b",
            "a//b",
            "con",
            "LPT1.txt",
            "a/nul.txt",
            "x:y",
            "dot.",
        ] {
            assert!(safe_relative(bad).is_err(), "{bad}");
        }
        assert!(
            validate_manifest(&[
                FileInfo::directory("a/b".into()),
                FileInfo::file("A\\B".into(), 1, 0),
            ])
            .is_err()
        );
    }

    #[test]
    fn resume_confirms_a_matching_tail_or_restarts() -> Result<()> {
        let item = FileInfo::file("clip".into(), 8, 100);
        let first = plan(
            &item,
            conflict::RENAME,
            None,
            || unreachable!(),
            |_| unreachable!(),
        )?;
        let resumed = plan(
            &item,
            conflict::RENAME,
            Some(&first.partial),
            || unreachable!(),
            |_| Existing::partial(&mut Cursor::new(b"abcd"), 4, item.size),
        )?;
        assert_eq!(
            confirm(&item, &resumed.plan, || Ok(Cursor::new(b"abcdefgh")))?,
            4
        );
        assert_eq!(
            confirm(&item, &resumed.plan, || Ok(Cursor::new(b"abXdefgh")))?,
            0
        );
        let oversized = plan(
            &item,
            conflict::RENAME,
            Some(&first.partial),
            || unreachable!(),
            |_| Existing::partial(&mut Cursor::new(b""), 9, item.size),
        )?;
        assert_eq!(oversized.plan, ItemPlan::default());
        Ok(())
    }

    #[test]
    fn a_saved_file_needs_both_the_original_size_and_time() -> Result<()> {
        let item = FileInfo::file("clip".into(), 8, 100);
        let first = plan(
            &item,
            conflict::RENAME,
            None,
            || unreachable!(),
            |_| unreachable!(),
        )?;
        for (size, modified_ns, done) in [(8, 100, true), (7, 100, false), (8, 99, false)] {
            let resumed = plan(
                &item,
                conflict::RENAME,
                Some(&first.partial),
                || unreachable!(),
                |_| Ok(Existing::Saved { size, modified_ns }),
            )?;
            assert_eq!(resumed.plan.skip, done);
            assert_eq!(resumed.partial.done, done);
        }
        Ok(())
    }

    #[test]
    fn decision_when_a_name_was_taken_during_transfer() -> Result<()> {
        let target = Path::new("a.tar.gz");
        assert_eq!(
            on_conflict(target, conflict::OVERWRITE, |_| unreachable!())?,
            Conflict::Overwrite
        );
        assert_eq!(
            on_conflict(target, conflict::SKIP, |_| unreachable!())?,
            Conflict::Skip
        );
        assert_eq!(
            on_conflict(target, conflict::RENAME, |name| name
                == Path::new("a.tar (1).gz"))?,
            Conflict::Rename(PathBuf::from("a.tar (2).gz"))
        );
        Ok(())
    }
}
