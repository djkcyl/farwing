#![cfg(feature = "controller")]

use super::{Clipboard, FileItem, MemoryClipboard, shutdown, system, transfer, wire::Format};
use anyhow::{Result, ensure};
use std::time::Duration;

struct Shutdown;

impl Drop for Shutdown {
    fn drop(&mut self) {
        shutdown();
    }
}

fn connection() -> Result<(MemoryClipboard, Clipboard)> {
    let host = MemoryClipboard::new(transfer::kind::CLIPBOARD);
    host.host_role();
    let controller = Clipboard::new();
    for (from, to) in [(&*host, &*controller), (&*controller, &*host)] {
        let peer = to.clone();
        tokio::spawn(from.sender(move |_, frame| {
            let result = peer.receive(&frame);
            async move { result.map(drop) }
        }));
    }
    controller.set_enabled(true)?;
    controller.policy(true, true, true);
    ensure!(controller.snapshot().active, "OLE backend failed to start");
    Ok((host, controller))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "replaces the Windows clipboard with a generated screenshot"]
async fn windows_relays_mixed_offers_only_between_authorized_automatic_sessions() -> Result<()> {
    let _shutdown = Shutdown;
    let (b, from_b) = connection()?;
    let (c, to_c) = connection()?;

    // A 128x128 DIB and its BMP file both exceed the inline data limit.
    let image = Format {
        id: 8,
        name: String::new(),
    };
    let mut dib = vec![0u8; 40];
    dib[0] = 40;
    dib[4] = 128;
    dib[8] = 128;
    dib[12] = 1;
    dib[14] = 32;
    dib.extend_from_slice(&[0x20, 0x40, 0x7f, 0xff].repeat(128 * 128));
    let bmp = system::bitmap_file(&dib);
    let file = FileItem {
        path: "relay.bmp".into(),
        attributes: 0x20,
        mtime: 133_700_000_000_000_000,
        size: bmp.len() as u64,
    };
    let publish = || {
        b.memory_offer(
            vec![(image.clone(), dib.clone())],
            vec![(file.clone(), bmp.clone())],
        )
    };
    let quiet = |last| {
        c.memory_wait_offer(last, Duration::from_millis(500))
            .is_err()
    };
    let timeout = Duration::from_secs(5);

    publish()?;
    let (first, formats) = c.memory_wait_offer(0, timeout)?;
    // Only the generated memory offer uses zero for the registered file IDs.
    // Do not read a local copy if someone uses the desktop during this test.
    ensure!(
        formats.contains(&image)
            && ["FileGroupDescriptorW", "FileContents"]
                .iter()
                .all(|name| { formats.iter().any(|f| f.id == 0 && f.name == *name) }),
        "expected the generated mixed offer at C"
    );
    ensure!(c.memory_fetch(first, &image)? == dib, "DIB mismatch");
    // Simulate a clipboard manager rewriting the rendered image without its
    // marker. The original file must remain available to the other host.
    system::set(vec![(8, dib.clone())], Vec::new())?;
    assert!(quiet(first), "echoed a rendered image");
    ensure!(c.memory_list(first)? == [file.clone()], "manifest mismatch");
    ensure!(c.memory_read(first, 0, file.size)? == bmp, "BMP mismatch");
    c.memory_release(first);
    ensure!(c.memory_fetch(first, &image)? == dib, "release dropped DIB");

    to_c.set_enabled(false)?;
    assert!(c.memory_fetch(first, &image).is_err());
    publish()?;
    assert!(quiet(first), "forwarded with destination sync off");
    to_c.set_enabled(true)?;
    to_c.policy(true, true, false);
    publish()?;
    let (second, formats) = c.memory_wait_offer(first, timeout)?;
    ensure!(
        formats == [image.clone()],
        "expected only DIB without files"
    );
    assert!(c.memory_list(second).is_err());

    from_b.policy(false, false, false);
    assert!(c.memory_fetch(second, &image).is_err());
    publish()?;
    assert!(quiet(second), "forwarded after source authorization ended");
    from_b.set_enabled(false)?;
    from_b.policy(true, true, true);
    publish()?;
    assert!(quiet(second), "forwarded with source sync off");
    from_b.set_enabled(true)?;
    // A manual Pull must stay local even when both sessions are automatic.
    assert_eq!(from_b.pull()?, 3);
    assert!(quiet(second), "forwarded a manual Pull");
    publish()?;
    let (third, _) = c.memory_wait_offer(second, timeout)?;
    to_c.policy(false, false, false);
    assert!(c.memory_fetch(third, &image).is_err());
    publish()?;
    assert!(
        quiet(third),
        "forwarded after destination authorization ended"
    );
    assert!(
        b.memory_wait_offer(0, Duration::from_millis(100)).is_err(),
        "echoed back to B"
    );
    Ok(())
}
