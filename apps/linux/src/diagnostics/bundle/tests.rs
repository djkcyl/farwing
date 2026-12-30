use super::{Input, export};
use crate::diagnostics::logging::Snapshot;
use farwing_client_core::diagnostics::bundle::Progress;
use serde_json::json;
use std::{
    fs::{self, File},
    io::Read,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    sync::{Mutex, atomic::AtomicBool},
};

fn snapshot(base: &Path) -> Snapshot {
    let directory = base.join("logs");
    let session = "00112233445566778899aabbccddeeff".to_owned();
    Snapshot {
        file: directory.join(format!("farwing-20260512T092700Z-123-{session}.0000.log")),
        directory,
        session,
        config: base.join("logging.json"),
        settings: Default::default(),
        override_filter: Some("PRIVATE_FILTER".into()),
        error: None,
        dropped: 3,
        managed: true,
    }
}

#[test]
fn local_export_packs_only_redacted_managed_logs() {
    let base = std::env::temp_dir().join(format!("farwing-diagnostics-{}", uuid::Uuid::new_v4()));
    let logs = snapshot(&base);
    fs::create_dir_all(logs.directory.join("other")).unwrap();
    let body = format!(
        "session={} pid=123 INFO farwing::media::decoder: frame-ready codec=H264 device_id=PRIVATE_DEVICE PRIVATE_ALIAS 10.23.45.67\n\
         pid=123 WARN access_token=PRIVATE_TOKEN\n\
         pid=123 WARN access_code=PRIVATE_CODE\n\
         pid=123 WARN failed /home/PRIVATE_USER/notes\n\
         PRIVATE_RAW_DUMP\n",
        logs.session
    );
    fs::write(&logs.file, &body).unwrap();
    let outside = base.join("identity.json");
    for path in [
        &outside,
        &logs.config,
        &logs.directory.join("farwing-credentials.log"),
        &logs
            .directory
            .join("other")
            .join(logs.file.file_name().unwrap()),
    ] {
        fs::write(path, "pid=123 PRIVATE_FILE\n").unwrap();
    }
    let segment = |n| {
        logs.directory.join(format!(
            "farwing-20260512T092700Z-123-{}.{n:04}.log",
            logs.session
        ))
    };
    symlink(&logs.config, segment(1)).unwrap();
    fs::hard_link(&outside, segment(2)).unwrap();
    let input = Input {
        private_values: vec!["PRIVATE_ALIAS".into()],
        summary: json!({"local_display": {"width": 1920}}),
    };
    let file_path = logs.file.clone();
    let session = logs.session.clone();
    let result = export::export(
        input,
        logs,
        &AtomicBool::new(false),
        &Mutex::new(Progress::default()),
        false,
    )
    .unwrap();
    assert_eq!(result.logs, 1);
    assert_eq!(result.path.parent().unwrap(), base.join("diagnostics"));
    assert_eq!(fs::read_to_string(&file_path).unwrap(), body);
    let file = File::open(&result.path).unwrap();
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    let mut archive = zip::ZipArchive::new(file).unwrap();
    assert_eq!(archive.len(), 4);
    for name in [
        "summary.json",
        "manifest.json",
        "README.txt",
        "logs/0001/00000000000000000000.log",
    ] {
        let mut data = String::new();
        archive
            .by_name(name)
            .unwrap()
            .read_to_string(&mut data)
            .unwrap();
        assert!(
            !data.contains("PRIVATE_") && !data.contains(&session) && !data.contains("10.23.45.67"),
            "{name}"
        );
        if name.ends_with(".log") {
            assert!(data.contains("frame-ready codec=H264"));
        } else if name == "summary.json" {
            let summary: serde_json::Value = serde_json::from_str(&data).unwrap();
            assert_eq!(summary["application"]["dropped_logs"], 3);
            assert_eq!(summary["local_display"]["width"], 1920);
        } else if name == "manifest.json" {
            let manifest: serde_json::Value = serde_json::from_str(&data).unwrap();
            assert_eq!(manifest["sources"].as_array().unwrap().len(), 1);
            assert_eq!(manifest["sources"][0]["complete"], true);
        }
    }
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn local_export_rejects_a_redirected_destination() {
    let base = std::env::temp_dir().join(format!("farwing-diagnostics-{}", uuid::Uuid::new_v4()));
    let logs = snapshot(&base);
    fs::create_dir_all(&logs.directory).unwrap();
    let outside = base.join("other");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, base.join("diagnostics")).unwrap();
    let result = export::export(
        Input {
            private_values: Vec::new(),
            summary: json!({}),
        },
        logs,
        &AtomicBool::new(false),
        &Mutex::new(Progress::default()),
        false,
    );
    assert!(result.is_err());
    assert!(fs::read_dir(&outside).unwrap().next().is_none());
    fs::remove_dir_all(base).unwrap();
}
