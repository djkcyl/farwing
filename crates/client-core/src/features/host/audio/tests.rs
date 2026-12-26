use super::*;
use crate::media::audio::encoder::Quality;
use crate::protocol::audio_control::{self, Body, reason};
use farwing_net::send;

struct Memory;

impl AudioOwner for Memory {
    fn requested(&self) -> bool {
        true
    }
    fn granted(&self) -> bool {
        true
    }
    fn audio_quality(&self) -> Quality {
        Quality::default()
    }
    fn audio_selection_changes(&self) -> tokio::sync::watch::Receiver<Selection> {
        tokio::sync::watch::channel(Selection::default()).1
    }
    fn audio_status(&self, _: Status) {}
    fn exclude_calls(&self) -> bool {
        false
    }
}

impl Backend for Memory {
    type Transmitter = ();
    type Devices = ();
    type Endpoint = &'static str;
    type Capture = Samples;
    type Route = ();
    const INCLUDE_ALL: () = ();

    fn sent(_: &()) -> u64 {
        0
    }
    fn devices() -> Result<()> {
        Ok(())
    }
    fn changes(_: &(), _: Option<&str>) -> Changes {
        Changes::default()
    }
    fn endpoint(_: &(), _: Option<&str>) -> Result<Option<Self::Endpoint>> {
        Ok(Some("test"))
    }
    fn id(endpoint: &Self::Endpoint) -> &str {
        endpoint
    }
    fn source_name(endpoint: &Self::Endpoint, _: &Self::Route) -> String {
        endpoint.to_string()
    }
    fn route(_: &Selection, _: bool) -> Result<()> {
        Ok(())
    }
    fn subscribe(_: &Self::Endpoint, _: (), samples: Samples) -> Result<Samples> {
        Ok(samples)
    }
    fn poll(_: &mut Samples) -> Result<bool> {
        Ok(true)
    }
}

fn audio() -> Result<Audio<Memory>> {
    let stop = CancellationToken::new();
    let transport = send::Transport::for_owner(
        Arc::new(|| true),
        stop.clone(),
        send::Bounds {
            reservation: 250_000,
            maximum: 4_000_000,
            initial: 1_000_000,
            probe: 4_000_000,
        },
        send::Config {
            network_floor: 250_000,
            startup_ceiling: 1_500_000,
            probe_timer: None,
        },
    );
    let audio = Audio::new(
        Arc::new(Memory),
        stop,
        Arc::new(AtomicBool::new(true)),
        transport,
    );
    audio.configure(Some(Config::negotiated(
        "maxaveragebitrate=160000",
        Some(20),
    )?));
    Ok(audio)
}

#[test]
fn desktop_rate_requires_a_negotiated_track_and_respects_the_decoder_limit() -> Result<()> {
    let audio = audio()?;
    let request = |kbps| -> Result<audio_control::Received> {
        let response = audio
            .quality_request(&audio_control::request(17, kbps))?
            .unwrap();
        Ok(audio_control::decode(&response)?.unwrap())
    };
    assert_eq!(
        request(192)?.body.unwrap_err().reason,
        reason::NOT_NEGOTIATED.1
    );
    audio.enable_quality_control(false);
    let initial = audio.quality_state().unwrap();
    assert_eq!(
        request(129)?.body.unwrap_err().reason,
        reason::INVALID_QUALITY.1
    );
    assert_eq!(audio.quality_state().unwrap(), initial);
    let response = request(192)?;
    assert!(response.response && response.request_id == 17);
    let Some(Body::State(state)) = response.body.unwrap().body else {
        unreachable!()
    };
    assert_eq!((state.kbps, state.effective_bps), (192, 160_000));
    audio.set_media_allowed(false);
    assert_eq!(request(64)?.body.unwrap_err().reason, reason::NOT_ALLOWED.1);
    assert_eq!(audio.quality_state(), Some(audio_control::push(state)));
    Ok(())
}

#[test]
fn forwarding_and_reconnect_close_the_old_capture_generation() -> Result<()> {
    let audio = audio()?;
    let flags = Arc::new(super::super::forwarding::Flags::default());
    audio.follow_forwarding(flags.clone());
    let origin = Instant::now();
    let generation = audio.0.generation.load(Ordering::Acquire);
    let capture = audio.open(&"test", &(), generation, origin)?;
    let block = [0.25; BLOCK * 2];
    capture(block, origin);
    capture(block, origin + Duration::from_millis(12));
    assert_eq!(audio.frames().pop().unwrap().timestamp, 0);
    assert_eq!(audio.frames().pop().unwrap().timestamp, 480);
    capture(block, origin + Duration::from_millis(100));
    assert_eq!(audio.frames().pop().unwrap().timestamp, 4800);

    flags.receiving.store(true, Ordering::Release);
    capture(block, origin);
    assert!(audio.frames().is_empty());
    flags.receiving.store(false, Ordering::Release);
    capture(block, origin);
    assert_eq!(audio.frames().len(), 1);
    audio.transport_lost();
    capture(block, origin);
    assert!(audio.frames().is_empty());
    Ok(())
}
