use super::super::{
    model::FileInfo,
    storage::{cleanup, finish, make_directory, modified_ns, open, open_source, plan, scan, temp_path},
    wire,
};
use super::*;
use farwing_client_core::features::file_transfer::plan as resume;
use sha2::{Digest, Sha256};
use wire::conflict;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("farwing-ft-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

#[test]
fn posix_paths_preserve_literal_names_but_do_not_rewrite_them_on_the_wire() {
    assert_eq!(local_path("/").unwrap(), PathBuf::from("/"));
    assert_eq!(local_path("/tmp/ a:\\b. ").unwrap(), PathBuf::from("/tmp/ a:\\b. "));
    for bad in ["/tmp/../x", "/tmp/./x", "C:\\Windows", "relative/path"] {
        assert!(local_path(bad).is_err(), "{bad}");
    }
    let root = scratch("posix-paths");
    let path = root.join("name\\literal.txt");
    std::fs::write(&path, b"literal").unwrap();
    assert!(scan(&path, &CancellationToken::new()).is_err());
    std::fs::remove_file(path).unwrap();
    let path = root.join("directory\\name");
    std::fs::create_dir(&path).unwrap();
    assert!(scan(&path, &CancellationToken::new()).is_err());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn scan_lists_files_and_empty_directories() {
    let root = scratch("scan");
    let source = root.join("tree");
    std::fs::create_dir_all(source.join("sub/empty")).unwrap();
    std::fs::create_dir_all(source.join("blank")).unwrap();
    std::fs::write(source.join("sub/a.txt"), b"abc").unwrap();
    File::open(source.join("sub/a.txt"))
        .unwrap()
        .set_modified(UNIX_EPOCH + std::time::Duration::from_nanos(1_600_000_000_123_456_789))
        .unwrap();
    std::fs::write(source.join("zero.bin"), b"").unwrap();
    let (base, folder, files) = scan(&source, &CancellationToken::new()).unwrap();
    assert_eq!(base, source);
    assert_eq!(folder, "tree");
    let names = files
        .iter()
        .map(|f| (f.rel_path.as_str(), f.directory, f.size))
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            ("blank", true, 0),
            ("sub/a.txt", false, 3),
            ("sub/empty", true, 0),
            ("zero.bin", false, 0)
        ]
    );
    assert!(files[1].modified_ns > 0);
    assert_eq!(files[1].modified_ns, 1_600_000_000_123_456_700);
    let (_, folder, files) = scan(&source.join("blank"), &CancellationToken::new()).unwrap();
    assert_eq!(folder, "blank");
    assert!(files.is_empty());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn plan_resumes_from_the_partial_and_finish_applies_the_policy() {
    let root = scratch("plan");
    let destination = &ReceiveRoot::open(&root).unwrap();
    let key = uuid::Uuid::new_v4().to_string();
    let item = FileInfo::file("d/f.bin".into(), 6, 1_600_000_000_123_456_700);
    // Nothing received yet: start at zero.
    let fresh = plan(destination, &key, &item, conflict::RENAME, None).unwrap();
    assert_eq!(fresh.plan, wire::ItemPlan::default());
    let mut receiving = open(destination, &key, &fresh.partial, 0).unwrap();
    let temp = temp_path(&root, Path::new("d/f.bin"), &key);
    assert!(temp.is_file());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        use tokio::io::AsyncWriteExt;
        receiving.file.write_all(b"abcd").await.unwrap();
        receiving.file.flush().await.unwrap();
    });
    drop(receiving);
    // A resume offers the partial length and the digest of its tail.
    let resumed = plan(destination, &key, &item, conflict::RENAME, Some(&fresh.partial)).unwrap();
    assert_eq!(resumed.plan.offset, 4);
    assert_eq!(resumed.plan.tail_sha256, Sha256::digest(b"abcd").to_vec());
    // The sender confirms the offset only when its own bytes match.
    let source = scratch("source");
    let mut same = FileInfo::file("d/f.bin".into(), 6, 0);
    std::fs::create_dir_all(source.join("d")).unwrap();
    std::fs::write(source.join("d/f.bin"), b"abcdef").unwrap();
    same.modified_ns = wire_modified_ns(&std::fs::metadata(source.join("d/f.bin")).unwrap());
    assert_eq!(
        resume::confirm(&same, &resumed.plan, || open_source(&source, &same)).unwrap(),
        4
    );
    std::fs::write(source.join("d/f.bin"), b"abXdef").unwrap();
    same.modified_ns = wire_modified_ns(&std::fs::metadata(source.join("d/f.bin")).unwrap());
    assert_eq!(
        resume::confirm(&same, &resumed.plan, || open_source(&source, &same)).unwrap(),
        0
    );
    // An existing target is kept under the rename policy.
    std::fs::write(root.join("d/f.bin"), b"old").unwrap();
    let mut receiving = open(destination, &key, &resumed.partial, 4).unwrap();
    runtime.block_on(async {
        use tokio::io::AsyncWriteExt;
        receiving.file.write_all(b"ef").await.unwrap();
        receiving.position = 6;
        let done = finish(receiving, destination, &key, conflict::RENAME).await.unwrap();
        assert!(done.done);
        assert_eq!(done.target, "d/f (1).bin");
    });
    assert_eq!(std::fs::read(root.join("d/f (1).bin")).unwrap(), b"abcdef");
    assert_eq!(std::fs::read(root.join("d/f.bin")).unwrap(), b"old");
    let saved = std::fs::metadata(root.join("d/f (1).bin")).unwrap();
    assert_eq!(modified_ns(&saved), 1_600_000_000_123_456_700);
    assert!(!temp.exists());
    // The skip policy skips an existing target up front.
    let skipped = plan(destination, &key, &item, conflict::SKIP, None).unwrap();
    assert!(skipped.plan.skip && skipped.partial.skipped);
    // Overwrite an existing target, then recover a save made just before
    // the record update using its size and mtime.
    let replace = plan(destination, &key, &item, conflict::OVERWRITE, None).unwrap();
    let mut receiving = open(destination, &key, &replace.partial, 0).unwrap();
    runtime.block_on(async {
        use tokio::io::AsyncWriteExt;
        receiving.file.write_all(b"uvwxyz").await.unwrap();
        receiving.position = 6;
        let done = finish(receiving, destination, &key, conflict::OVERWRITE).await.unwrap();
        assert!(done.done);
        assert_eq!(done.target, "d/f.bin");
    });
    assert_eq!(std::fs::read(root.join("d/f.bin")).unwrap(), b"uvwxyz");
    let recovered = plan(destination, &key, &item, conflict::OVERWRITE, Some(&replace.partial)).unwrap();
    assert!(recovered.plan.skip && recovered.partial.done);

    // A collision after planning is also skipped, and its partial is dropped.
    let late = FileInfo::file("d/late.bin".into(), 0, 0);
    let late = plan(destination, &key, &late, conflict::SKIP, None).unwrap();
    assert!(!late.plan.skip);
    let receiving = open(destination, &key, &late.partial, 0).unwrap();
    std::fs::write(root.join("d/late.bin"), b"new").unwrap();
    let done = runtime.block_on(finish(receiving, destination, &key, conflict::SKIP)).unwrap();
    assert!(done.skipped);
    assert_eq!(std::fs::read(root.join("d/late.bin")).unwrap(), b"new");
    assert!(!temp_path(&root, Path::new("d/late.bin"), &key).exists());

    let abandoned = FileInfo::file("d/abandoned.bin".into(), 1, 0);
    let abandoned = plan(destination, &key, &abandoned, conflict::OVERWRITE, None).unwrap();
    drop(open(destination, &key, &abandoned.partial, 0).unwrap());
    let temp = temp_path(&root, Path::new(&abandoned.partial.target), &key);
    assert!(temp.exists());
    cleanup(destination, &key, &[abandoned.partial]).unwrap();
    assert!(!temp.exists());
    make_directory(destination, &FileInfo::directory("nested/empty".into())).unwrap();
    assert!(root.join("nested/empty").is_dir());
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(source);
}

#[test]
fn download_cannot_follow_links_outside_the_selected_directory() {
    use std::fs;
    use std::os::unix::fs::symlink;
    use super::super::local::NativeFiles;
    use farwing_client_core::features::file_transfer::storage::LocalFiles;

    let local = scratch("download-links");
    let outside = scratch("download-outside");
    let root = NativeFiles::download_root(&local, "", conflict::OVERWRITE).unwrap();
    assert!(NativeFiles::resume_root(&local, &outside).is_err());
    assert!(NativeFiles::resume_root(&local, &local.join("missing")).unwrap().is_none());
    let key = uuid::Uuid::new_v4().to_string();
    let item = FileInfo::file("other/f.bin".into(), 0, 0);
    let partial = plan(&root, &key, &item, conflict::OVERWRITE, None).unwrap().partial;
    let outside_partial = temp_path(&outside, Path::new("f.bin"), &key);
    fs::write(&outside_partial, b"untouched").unwrap();
    symlink(&outside, local.join("other")).unwrap();
    assert!(NativeFiles::download_exists(&local, Path::new("other/f.bin")).is_err());
    assert!(NativeFiles::plan(&root, &key, &item, conflict::SKIP, None).is_err());

    assert!(open(&root, &key, &partial, 0).is_err());
    assert!(plan(&root, &key, &item, conflict::OVERWRITE, Some(&partial)).is_err());
    assert!(cleanup(&root, &key, std::slice::from_ref(&partial)).is_err());
    assert!(make_directory(&root, &FileInfo::directory("other/empty".into())).is_err());
    assert!(NativeFiles::download_root(&local, "other", conflict::OVERWRITE).is_err());
    assert!(NativeFiles::resume_root(&local, &local.join("other")).is_err());
    assert_eq!(fs::read(&outside_partial).unwrap(), b"untouched");
    assert!(!outside.join("empty").exists());

    let renamed = NativeFiles::download_root(&local, "other", conflict::RENAME).unwrap();
    assert_eq!(renamed.as_ref(), local.join("other (1)"));
    let resumed = NativeFiles::resume_root(&local, renamed.as_ref()).unwrap().unwrap();
    fs::rename(renamed.as_ref(), local.join("moved")).unwrap();
    fs::create_dir(renamed.as_ref()).unwrap();
    NativeFiles::make_directory(&resumed, &FileInfo::directory("child".into())).unwrap();
    assert!(local.join("moved/child").is_dir());
    assert!(!renamed.as_ref().join("child").exists());
    let item = FileInfo::file("child/saved.bin".into(), 0, 0);
    let fresh = NativeFiles::plan(&resumed, &key, &item, conflict::OVERWRITE, None).unwrap();
    let file = NativeFiles::open(&resumed, &key, &fresh.partial, 0).unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(NativeFiles::finish(file, &resumed, &key, conflict::OVERWRITE))
        .unwrap();
    assert!(local.join("moved/child/saved.bin").is_file());
    assert!(!renamed.as_ref().join("child").exists());

    // A substituted partial can be a link even when all its parents are real.
    fs::remove_file(local.join("other")).unwrap();
    fs::create_dir(local.join("other")).unwrap();
    let local_partial = temp_path(&local, Path::new(&partial.target), &key);
    symlink(&outside_partial, &local_partial).unwrap();
    assert!(open(&root, &key, &partial, 0).is_err());
    assert!(cleanup(&root, &key, std::slice::from_ref(&partial)).is_err());
    fs::remove_file(&local_partial).unwrap();
    // O_NOFOLLOW cannot detect hard links; an existing partial must have one name.
    fs::hard_link(&outside_partial, &local_partial).unwrap();
    assert!(open(&root, &key, &partial, 0).is_err());
    assert!(cleanup(&root, &key, &[partial]).is_err());
    assert_eq!(fs::read(outside_partial).unwrap(), b"untouched");
    fs::remove_dir_all(local).unwrap();
    fs::remove_dir_all(outside).unwrap();
}

#[test]
fn long_final_name_survives_a_resumed_download() {
    use tokio::io::AsyncWriteExt;

    let local = scratch("download-long-name");
    let root = ReceiveRoot::open(&local).unwrap();
    let key = uuid::Uuid::new_v4().to_string();
    let item = FileInfo::file(format!("{}.bin", "x".repeat(240)), 2, 0);
    let fresh = plan(&root, &key, &item, conflict::OVERWRITE, None).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let mut receiving = open(&root, &key, &fresh.partial, 0).unwrap();
        receiving.file.write_all(b"a").await.unwrap();
        receiving.file.flush().await.unwrap();
        drop(receiving);
        let resume = plan(&root, &key, &item, conflict::OVERWRITE, Some(&fresh.partial)).unwrap();
        assert_eq!(resume.plan.offset, 1);
        let mut receiving = open(&root, &key, &resume.partial, 1).unwrap();
        receiving.file.write_all(b"b").await.unwrap();
        receiving.position = 2;
        let done = finish(receiving, &root, &key, conflict::OVERWRITE).await.unwrap();
        assert_eq!(done.target, item.rel_path);
    });
    assert_eq!(std::fs::read(local.join(&item.rel_path)).unwrap(), b"ab");
    assert_eq!(std::fs::read_dir(&local).unwrap().count(), 1);
    std::fs::remove_dir_all(local).unwrap();
}
