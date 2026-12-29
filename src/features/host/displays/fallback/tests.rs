use super::*;

#[test]
#[ignore = "reads the current Windows display topology and the installed Farwing driver"]
fn inspect_fallback_inventory() -> Result<()> {
    let driver = Driver::open()?;
    let (own, users) = driver.fallback_state()?;
    let targets = Topology::query(true)?.metadata()?;
    let id = own.map(output_identity).transpose()?.flatten();
    let replacement = plan::replacement(outputs(&targets), id.as_deref(), &[], None);
    println!(
        "driver_present={} users={users} mapped={} on_desktop={} saved={} replacement={} remote={}",
        own.is_some(),
        id.is_some(),
        screen(&driver)?.is_some(),
        path()?.exists(),
        replacement.is_some(),
        crate::platform::windows::desktop_state::remote_session()
    );
    let screens = capture::screens()?;
    for target in targets {
        let seen = screens
            .iter()
            .any(|s| s.identity.as_ref() == Some(&target.identity));
        println!(
            "provider={:?} active={} available={} captured={seen} own={}",
            target.virtual_provider,
            target.active,
            target.available,
            id.as_ref() == Some(&target.identity)
        );
    }
    Ok(())
}

fn with_temporary_fallback(
    check: impl FnOnce(&Driver, Driver, &Target, Output) -> Result<()>,
) -> Result<()> {
    // Keep the resident maintainer out of this test. Its tick re-enters
    // DisplayMutation on the same thread.
    let _serial = display::recovery::Serial::acquire()?;
    let driver = Driver::open()?;
    let (own, users) = driver.fallback_state()?;
    ensure!(
        own.is_none() && users == 0,
        "fallback present={}, pins={users}",
        own.is_some()
    );
    ensure!(!path()?.exists(), "existing fallback record");
    let before = Topology::query(true)?.metadata()?;
    ensure!(
        before.iter().all(|t| t.virtual_provider.is_none()),
        "existing virtual output"
    );
    let physical = before
        .iter()
        .find(|t| t.available && t.active)
        .context("need an active physical screen")?;
    let still_active = || -> Result<bool> {
        Ok(Topology::query(true)?
            .metadata()?
            .iter()
            .any(|t| t.active && t.available && t.identity == physical.identity))
    };
    let session = pin()?.context("display driver unavailable")?;
    let added = driver.add_fallback(1280, 720, 60)?;
    let result = (|| -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let targets = loop {
            let targets = Topology::query(true)?.metadata()?;
            if let Some(id) = output_identity(added)?
                && targets
                    .iter()
                    .any(|t| t.identity == id && t.active && t.available)
            {
                break targets;
            }
            ensure!(
                Instant::now() < deadline,
                "fallback did not join the desktop"
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        println!(
            "after arrival: active={}, physical={}",
            targets.len(),
            still_active()?
        );
        ensure!(still_active()?, "physical screen is no longer active");
        let mut owner = Maintainer::default();
        owner.tick()?;
        ensure!(driver.fallback()? == Some(added), "removed while pinned");
        check(&driver, session, physical, added)
    })();
    if driver.fallback()? == Some(added) && still_active()? {
        driver.remove(FALLBACK_ID)?;
    }
    result?;
    ensure!(
        still_active()? && !path()?.exists(),
        "physical display or recovery record changed"
    );
    Ok(())
}

#[test]
#[ignore = "temporarily adds a Farwing fallback while a physical monitor remains active"]
fn physical_monitor_reclaims_the_temporary_fallback_after_unpin() -> Result<()> {
    with_temporary_fallback(|driver, session, _, _| {
        drop(session);
        let mut owner = Maintainer::default();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(6) && driver.fallback()?.is_some() {
            owner.tick()?;
            std::thread::sleep(Duration::from_millis(100));
        }
        println!(
            "after unpin: elapsed={:?}, state={:?}",
            start.elapsed(),
            driver.fallback_state()?
        );
        ensure!(driver.fallback()?.is_none(), "fallback was not retired");
        ensure!(
            start.elapsed() >= Duration::from_secs(2),
            "retired before stabilization"
        );
        Ok(())
    })
}

#[test]
#[ignore = "temporarily adds a fallback and probes one physical frame without saving or transmitting it"]
fn physical_frame_allows_only_the_last_pinned_owner_to_retire() -> Result<()> {
    with_temporary_fallback(|driver, session, physical, added| {
        let second = pin()?.context("second display owner unavailable")?;
        ensure!(
            !retire(&session, Some(&physical.identity))?,
            "second owner was ignored"
        );
        ensure!(
            driver.fallback()? == Some(added),
            "fallback lost while in use"
        );
        drop(second);
        let panel = capture::screens()?
            .into_iter()
            .find(|s| s.identity.as_ref() == Some(&physical.identity))
            .context("physical display missing from the capture catalog")?;
        ensure!(
            crate::platform::windows::capture::display_matches(
                &panel.device_name,
                &physical.identity
            ),
            "physical display missing from the GDI source"
        );
        let frame = probe(&panel, Duration::from_secs(2), || true)?;
        ensure!(frame.identity == panel.identity, "capture switched monitor");
        ensure!(
            retire(&session, frame.identity.as_deref())?,
            "physical frame did not allow retirement"
        );
        ensure!(driver.fallback()?.is_none(), "driver kept the fallback");
        Ok(())
    })
}
