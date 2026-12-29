use super::*;

#[test]
fn shared_history_reads_and_preserves_windows_resume_records() -> Result<()> {
    let root = std::env::temp_dir().join(format!("farwing-ft-history-{}", uuid::Uuid::new_v4()));
    let folder = root
        .join("file-transfer")
        .join("2bd806c97f0e00af1a1fc3328fa763a9269723c8db8fac4f93af71db186d6e90");
    std::fs::create_dir_all(&folder)?;
    let path = folder.join("a2b3c4d5e6f7g2h3.json");
    let saved = serde_json::json!([{
        "key": "73024ca3-8011-427a-a60d-46821b67c939",
        "direction": "Download", "source": "D:\\data.bin", "destination": "C:\\Downloads",
        "policy": 2, "state": "Paused", "error": null, "total": 100, "confirmed": 40,
        "folder": "", "initialized": true, "started": true, "local_root": "C:\\Downloads",
        "files": [{"rel_path": "data.bin", "size": 100, "modified_ns": 12300, "directory": false}],
        "partial": [{
            "info": {"rel_path": "data.bin", "size": 100, "modified_ns": 12300, "directory": false},
            "target": "data (1).bin", "done": false, "skipped": false
        }]
    }]);
    std::fs::write(&path, serde_json::to_vec(&saved)?)?;
    let store = Store::new(&root, "alice", "a2b3c4d5e6f7g2h3")?;
    let mut records = store.load()?;
    assert_eq!(serde_json::to_value(&records)?, saved);
    records[0].confirmed = 80;
    store.save(&records)?;
    let mut expected = saved;
    expected[0]["confirmed"] = 80.into();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path)?)?,
        expected
    );
    assert!(
        Store::new(&root, "bob", "a2b3c4d5e6f7g2h3")?
            .load()?
            .is_empty()
    );
    expected[0]["partial"][0]["target"] = "../outside.bin".into();
    std::fs::write(&path, serde_json::to_vec(&expected)?)?;
    assert!(store.load().is_err());
    std::fs::remove_dir_all(root)?;
    Ok(())
}
