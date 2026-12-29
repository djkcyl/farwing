//! Windows filesystem and user-session executor for the shared FILE v2 engine.
pub(crate) mod agent;
mod filesystem;

use super::{model::FileInfo, storage, wire::{Failure, code}};
#[cfg(test)]
use super::wire;
use crate::i18n::t;
use anyhow::{Context, Result, ensure};
use farwing_client_core::features::file_transfer::host as shared;
pub(crate) use shared::{Capabilities, notices};
use shared::{Packet, reject};
use std::{collections::HashMap,sync::{Arc, Mutex}};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
type Engine = shared::Engine<filesystem::Store>;

/// The failure code of `error` for the controller.
pub(super) fn failure(error: &anyhow::Error) -> Failure {
    let message = format!("{error:#}");
    if let Some(failure) = error.downcast_ref::<Failure>() {
        return failure.clone();
    }
    let code = match error
        .chain()
        .find_map(|e| e.downcast_ref::<std::io::Error>())
    {
        Some(e) => match e.raw_os_error() {
            Some(2 | 3) => code::NOT_FOUND,
            Some(5 | 32 | 33) => code::DENIED,
            Some(39 | 112) => code::NO_SPACE,
            Some(80 | 183) => code::EXISTS,
            _ => match e.kind() {
                std::io::ErrorKind::NotFound => code::NOT_FOUND,
                std::io::ErrorKind::PermissionDenied => code::DENIED,
                std::io::ErrorKind::AlreadyExists => code::EXISTS,
                _ => code::IO,
            },
        },
        None => code::DENIED,
    };
    Failure::new(code, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::transfer::{CHUNK, Chunk, Credit, INITIAL_WINDOW, Window, kind};
    use wire::{Frame, Body};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    /// The controller's view of the engine's output.
    enum Out {
        Response(u32, std::result::Result<Body, Failure>),
        Push(Body),
        Chunk(Chunk),
        Flow(u64),
    }

    struct Controller {
        engine: Engine,
        output: mpsc::Receiver<Packet>,
        fragments: wire::Reassembly,
        requests: u32,
    }

    impl Controller {
        fn new(base: &Path) -> Self {
            let (tx, output) = mpsc::channel(64);
            Self {
                engine: Engine::new(
                    filesystem::Store::at(base.join("records")),
                    tx,
                    notices::Journal::default(),
                ),
                output,
                fragments: Default::default(),
                requests: 0,
            }
        }

        async fn send(&mut self, frame: &[u8]) {
            self.engine.receive(frame).await.unwrap();
        }
        async fn request(&mut self, body: Body) -> u32 {
            self.requests += 1;
            for frame in wire::request(self.requests, body) {
                self.send(&frame).await;
            }
            self.requests
        }
        async fn next(&mut self) -> Out {
            loop {
                let packet = tokio::time::timeout(Duration::from_secs(10), self.output.recv())
                    .await
                    .expect("engine output")
                    .expect("engine open");
                match wire::classify(&packet.data).unwrap().expect("file frame") {
                    Frame::Chunk(chunk) => {
                        assert!(packet.bulk);
                        return Out::Chunk(chunk);
                    }
                    Frame::Flow(flow) => {
                        assert!(packet.bulk);
                        return Out::Flow(flow.credit);
                    }
                    Frame::File(header, body) => {
                        assert!(!packet.bulk);
                        if let Some(m) = self.fragments.push(&header, body).unwrap() {
                            return if m.response {
                                Out::Response(m.request_id, m.body)
                            } else {
                                Out::Push(m.body.expect("a push"))
                            };
                        }
                    }
                }
            }
        }
        async fn answer(&mut self, id: u32) -> Body {
            self.result(id).await.expect("an answer, not a refusal")
        }
        async fn result(&mut self, id: u32) -> std::result::Result<Body, Failure> {
            match self.next().await {
                Out::Response(rid, body) if rid == id => body,
                _ => panic!("expected the response to {id}"),
            }
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("farwing-engine-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dunce::canonicalize(dir).unwrap()
    }

    fn pattern(len: usize, seed: u8) -> Vec<u8> {
        (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
    }

    #[tokio::test]
    async fn upload_resume_keeps_the_renamed_root_and_rejects_a_missing_one() -> Result<()> {
        let base = scratch("resume");
        let dest = base.join("dst");
        std::fs::create_dir_all(dest.join("docs"))?;
        let selected = dest.join("docs (1)");
        let upload = wire::Upload {
            transfer: 1,
            dir: dest.to_string_lossy().into_owned(),
            folder: "docs".into(),
            items: vec![wire::Item::from(&FileInfo::file("file.txt".into(), 10, 0))],
            conflict: wire::conflict::RENAME,
            key: uuid::Uuid::new_v4().to_string(),
        };
        for _ in 0..2 {
            let mut c = Controller::new(&base);
            let id = c.request(Body::Upload(upload.clone())).await;
            assert!(matches!(c.answer(id).await, Body::Plan(_)));
            c.engine.close().await;
            assert!(selected.is_dir());
            assert!(!dest.join("docs (2)").exists());
        }
        std::fs::remove_dir(&selected)?;
        let mut c = Controller::new(&base);
        let id = c.request(Body::Upload(upload)).await;
        assert_eq!(c.result(id).await.unwrap_err().code, code::CHANGED);
        c.engine.close().await;
        assert!(!selected.exists());
        std::fs::remove_dir_all(base)?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn upload_then_download_within_credit() {
        let base = scratch("round");
        let source = base.join("src/tree");
        std::fs::create_dir_all(source.join("sub/empty")).unwrap();
        std::fs::write(source.join("sub/small.txt"), b"hello").unwrap();
        std::fs::write(source.join("zero.bin"), b"").unwrap();
        let big = pattern(5 * 1024 * 1024 + 123, 7);
        std::fs::write(source.join("big.bin"), &big).unwrap();
        let destination = base.join("dst");
        std::fs::create_dir_all(&destination).unwrap();
        let mut c = Controller::new(&base);

        // ----------------------------------------------------- upload
        let (_, folder, items) =
            storage::scan(&source, &CancellationToken::new()).unwrap();
        let key = uuid::Uuid::new_v4().to_string();
        let id = c
            .request(Body::Upload(wire::Upload {
                transfer: 1,
                dir: destination.to_string_lossy().into_owned(),
                folder: folder.clone(),
                items: items.iter().map(wire::Item::from).collect(),
                conflict: wire::conflict::RENAME,
                key: key.clone(),
            }))
            .await;
        let Body::Plan(plan) = c.answer(id).await else {
            panic!("plan expected")
        };
        assert_eq!(plan.items.len(), items.len());
        assert!(plan.items.iter().all(|p| p.offset == 0 && !p.skip));
        let id = c
            .request(Body::UploadStart(wire::UploadStart {
                transfer: 1,
                offsets: vec![0; items.len()],
            }))
            .await;
        assert!(matches!(c.answer(id).await, Body::Done(_)));
        let mut credit = Credit::new(INITIAL_WINDOW);
        let mut saved = 0;
        for (entry, item) in items.iter().enumerate() {
            let data = if item.directory {
                Vec::new()
            } else {
                std::fs::read(source.join(&item.rel_path)).unwrap()
            };
            let mut position = 0;
            loop {
                while credit.available() == 0 {
                    match c.next().await {
                        Out::Flow(granted) => {
                            credit.grant(granted);
                        }
                        Out::Push(Body::ItemDone(done)) => {
                            assert_eq!(done.error, "");
                            saved += 1;
                        }
                        _ => panic!("unexpected output while waiting for credit"),
                    }
                }
                let len = (data.len() - position)
                    .min(CHUNK)
                    .min(credit.available() as usize);
                credit.spend(len).unwrap();
                let last = position + len == data.len();
                c.send(&wire::chunk(&Chunk {
                    stream: 1,
                    kind: kind::FILE,
                    offset: position as u64,
                    data: bytes::Bytes::copy_from_slice(&data[position..position + len]),
                    last,
                    entry: entry as u32,
                }))
                .await;
                position += len;
                if last {
                    break;
                }
            }
        }
        assert!(credit.sent() > INITIAL_WINDOW, "the host granted more credit");
        while saved < items.len() {
            match c.next().await {
                Out::Push(Body::ItemDone(done)) => {
                    assert_eq!(done.error, "");
                    saved += 1;
                }
                Out::Flow(_) => {}
                _ => panic!("unexpected output after upload"),
            }
        }
        let received = destination.join(&folder);
        assert_eq!(std::fs::read(received.join("big.bin")).unwrap(), big);
        assert_eq!(std::fs::read(received.join("sub/small.txt")).unwrap(), b"hello");
        assert_eq!(std::fs::metadata(received.join("zero.bin")).unwrap().len(), 0);
        assert!(received.join("sub/empty").is_dir());
        let mtime = |p: &Path| storage::modified_ns(&std::fs::metadata(p).unwrap());
        assert_eq!(mtime(&received.join("big.bin")), mtime(&source.join("big.bin")));
        // A completed upload leaves no partial files behind.
        let leftovers = std::fs::read_dir(&received)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".downloading")
            })
            .count();
        assert_eq!(leftovers, 0);

        // ----------------------------------------------------- download
        let id = c
            .request(Body::Download(wire::Download {
                transfer: 2,
                paths: vec![received.to_string_lossy().into_owned()],
                key: uuid::Uuid::new_v4().to_string(),
            }))
            .await;
        let Body::Manifest(manifest) = c.answer(id).await else {
            panic!("manifest expected")
        };
        assert_eq!(manifest.folder, "tree");
        assert_eq!(manifest.items.len(), items.len());
        let id = c
            .request(Body::DownloadStart(wire::DownloadStart {
                transfer: 2,
                items: vec![Default::default(); manifest.items.len()],
            }))
            .await;
        let Body::Accepted(accepted) = c.answer(id).await else {
            panic!("accepted expected")
        };
        assert!(accepted.offsets.iter().all(|o| *o == 0));
        let mut files: Vec<Vec<u8>> = vec![Vec::new(); manifest.items.len()];
        let mut window = Window::new();
        let mut done = 0;
        // Deliver nothing until the host stalls at its initial credit.
        let mut withheld = true;
        while done < manifest.items.len() {
            let chunk = match tokio::time::timeout(Duration::from_millis(500), c.next()).await {
                Ok(Out::Chunk(chunk)) => chunk,
                Ok(_) => panic!("unexpected output during download"),
                Err(_) => {
                    // The host stopped at its credit; deliver what arrived.
                    assert!(withheld && window.received() == INITIAL_WINDOW);
                    withheld = false;
                    let credit = window.deliver(INITIAL_WINDOW as usize).expect("a grant");
                    c.send(&wire::flow(2, credit)).await;
                    continue;
                }
            };
            let received = window.received();
            window.receive(received, chunk.data.len()).expect("within credit");
            if !withheld && let Some(credit) = window.deliver(chunk.data.len()) {
                c.send(&wire::flow(2, credit)).await;
            }
            let entry = chunk.entry as usize;
            assert_eq!(chunk.offset as usize, files[entry].len());
            files[entry].extend_from_slice(&chunk.data);
            if chunk.last {
                done += 1;
            }
        }
        assert!(!withheld, "the host waited for FLOW");
        let big_entry = manifest.items.iter().position(|i| i.path == "big.bin").unwrap();
        assert_eq!(files[big_entry], big);
        let empty = manifest.items.iter().position(|i| i.path == "sub/empty").unwrap();
        assert!(manifest.items[empty].dir && files[empty].is_empty());

        // ----------------------------------------- management and errors
        let id = c
            .request(Body::MakeDir(wire::MakeDir {
                parent: received.to_string_lossy().into_owned(),
                name: "sub".into(),
            }))
            .await;
        assert!(matches!(c.result(id).await, Err(f) if f.code == wire::code::EXISTS));
        let id = c
            .request(Body::List(wire::List {
                path: received.to_string_lossy().into_owned(),
            }))
            .await;
        let Body::Listing(listing) = c.answer(id).await else {
            panic!("listing expected")
        };
        assert_eq!(listing.entries.len(), 3);
        assert!(listing.entries.iter().any(|e| e.name == "sub" && e.kind == wire::kind::DIR));
        // A start for a transfer that is not running fails that request.
        let frame = wire::request(
            99,
            Body::UploadStart(wire::UploadStart {
                transfer: 9,
                offsets: vec![],
            }),
        )
        .remove(0);
        let failed = failure(&c.engine.receive(&frame).await.unwrap_err());
        assert_eq!(failed.code, wire::code::CANCELLED);
        assert_eq!(reject(&frame, &failed).len(), 1);
        assert!(c.engine.receive(b"not a frame").await.is_ok());
        c.engine.close().await;
        let _ = std::fs::remove_dir_all(base);
    }
}
