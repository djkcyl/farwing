//! Real FILE engine and ordinary-directory storage, with no process or IPC.
use super::*;
use wire::Body;

#[test]
fn revocation_replaces_the_engine_and_flushes_the_previous_manifest() -> Result<()> {
    let root = std::env::temp_dir().join(format!("farwing-file-worker-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root)?;
    let root = dunce::canonicalize(root)?;
    let file = root.join("sample.bin");
    std::fs::write(&file, b"sample")?;
    let scope = root.join("records").to_string_lossy().into_owned();
    let (wake, ready) = std::sync::mpsc::channel();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let mut local = Local::new(
        scope.clone(),
        |scope| Ok(filesystem::Store::at(scope.into())),
        runtime,
        Arc::new(move || {
            let _ = wake.send(());
        }),
    );
    let download = || {
        wire::request(
            1,
            Body::Download(wire::Download {
                transfer: 7,
                paths: vec![file.to_string_lossy().into_owned()],
                key: "read-only".into(),
            }),
        )
    };

    assert!(local.exchange("other", 1, true, false, download()).is_err());
    for revision in [1, 3] {
        local.exchange(&scope, revision, true, false, download())?;
        // Wait for the manifest to be queued, leaving the task awaiting DownloadStart.
        ready.recv_timeout(Duration::from_secs(5))?;
        let close = revision == 3;
        let (packets, notices) = local.exchange(&scope, revision + 1, false, close, Vec::new())?;
        assert!(notices.iter().any(|n| n.state == notices::INTERRUPTED));
        if close {
            assert!(packets.is_empty());
        } else {
            assert_eq!(packets.len(), 1);
            let expected =
                wire::item_done(wire::ItemDone::new(7, wire::WHOLE_TRANSFER, code::DENIED));
            assert_eq!(packets[0].data, expected);
            assert!(!packets[0].bulk);
        }
    }
    assert!(local.close().is_empty());
    std::fs::remove_file(file)?;
    std::fs::remove_dir(root)?;
    Ok(())
}
