//! Resident IPC protocol and its foreground client.
use super::{pipe::Pipe, vault};
use crate::{
    account::auth::NativeIdentity,
    features::host,
    i18n::t,
    session::presence::resident::Snapshot,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    time::Duration,
};

#[cfg(feature = "desktop")]
mod runtime;
#[cfg(feature = "desktop")]
pub(crate) use runtime::{paused, run, supervise};

static CONTROL: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| crate::product::pipe_name("Resident.Control.v1"));
static OWNER: AtomicBool = AtomicBool::new(false);
pub(crate) fn is_owner() -> bool {
    OWNER.load(Ordering::Acquire)
}
/// The service that started this resident (0: not a resident).
static SERVICE: AtomicU32 = AtomicU32::new(0);
pub(crate) fn service_pid() -> Option<u32> {
    Some(SERVICE.load(Ordering::Acquire)).filter(|pid| *pid != 0)
}
/// The background service hosts this profile. Machine-wide components
/// belong to the default profile; other profiles always run portable.
pub(crate) fn managed() -> bool {
    crate::product::is_default_profile() && !is_owner() && vault::applies().unwrap_or(false)
}

#[derive(Serialize, Deserialize)]
pub(crate) enum Request {
    Resume,
    Pause,
    Quiescent,
    PrepareUpdate,
    CancelUpdate,
    Snapshot {
        ui: bool,
        #[serde(default)]
        device_cursor: Option<crate::account::device_change::relay::Cursor>,
        /// The device centre's interface language: texts this process
        /// composes for it (status, errors) use it too.
        #[serde(default)]
        language: Option<String>,
        /// The revision the device centre has: answered once the state
        /// differs from it, or after [`WATCH`] (the centre's presence and
        /// language are looked at again then).
        #[serde(default)]
        seen: Option<u64>,
    },
    Assist {
        account: String,
        action: host::assist::Action,
    },
    RefreshPublication,
    RefreshWol,
    WolSetup {
        account: String,
        action: host::wol::setup::Action,
    },
    Initialize {
        force: bool,
    },
    Policy(crate::account::api::DevicePolicy),
    Name {
        device: String,
        value: String,
    },
    Settings {
        account: String,
        settings: host::HostSettings,
        assistance: host::assist::Settings,
    },
    Disconnect {
        account: String,
        session: String,
    },
    BlockControl {
        account: String,
        session: String,
        blocked: bool,
    },
    /// Host-side direct connection state (`crate::transport::direct::managed`).
    DirectState,
    /// Change host-side direct state: pairing code, paired controllers,
    /// network switches. Validated here, not trusted from the client.
    Direct {
        account: String,
        action: crate::transport::direct::managed::Action,
    },
    Retry {
        account: String,
    },
    /// Try the server again now instead of waiting.
    Reconnect,
    Retire {
        account: String,
    },
}
#[derive(Serialize, Deserialize)]
pub(crate) enum Reply {
    Done,
    Snapshot(Box<Snapshot>),
    Identity(Box<NativeIdentity>),
    DirectState {
        account: String,
        state: Box<crate::transport::direct::managed::HostDirect>,
    },
    Error(String),
    ApiError {
        code: crate::account::api::ErrorCode,
        message: String,
        #[serde(default)]
        reason: Option<String>,
        #[serde(default)]
        details: serde_json::Value,
    },
}
impl Reply {
    #[cfg(feature = "desktop")]
    fn from_error(error: anyhow::Error) -> Self {
        match error.downcast::<crate::account::api::ApiFailure>() {
            Ok(error) => Self::ApiError {
                code: error.code,
                message: error.message,
                reason: error.reason,
                details: error.details,
            },
            Err(error) => Self::Error(format!("{error:#}")),
        }
    }
    pub fn checked(self) -> Result<Self> {
        match self {
            Self::Error(e) => anyhow::bail!(e),
            Self::ApiError {
                code,
                message,
                reason,
                details,
            } => {
                let mut failure = crate::account::api::ApiFailure::new(code, message);
                failure.reason = reason;
                failure.details = details;
                Err(failure.into())
            }
            other => Ok(other),
        }
    }
}
/// How long a request-serving connection waits for its next message before
/// it looks at shutdown again: such connections stay open while idle.
pub(super) const IDLE_WAIT: u32 = 100;
/// The longest a snapshot watch waits for a change.
pub(crate) const WATCH: Duration = Duration::from_secs(5);

pub(crate) fn call(request: Request) -> Result<Reply> {
    static CONTROL_CONNECTION: std::sync::Mutex<Option<Pipe>> = std::sync::Mutex::new(None);
    static INITIALIZER_CONNECTION: std::sync::Mutex<Option<Pipe>> = std::sync::Mutex::new(None);
    static WATCH_CONNECTION: std::sync::Mutex<Option<Pipe>> = std::sync::Mutex::new(None);
    // Registration can wait on the network, and a watch on a change. Neither
    // may block permission revocation, disconnect or explicit exit on the
    // management connection.
    let slot = match &request {
        Request::Initialize { .. } | Request::Policy(_) | Request::Name { .. } => &INITIALIZER_CONNECTION,
        Request::Snapshot { seen: Some(_), .. } => &WATCH_CONNECTION,
        _ => &CONTROL_CONNECTION,
    };
    let mut connection = slot.lock().unwrap_or_else(|e| e.into_inner());
    if connection
        .as_ref()
        .is_some_and(|pipe| pipe.queued_bytes().is_err())
    {
        connection.take();
    }
    if connection.is_none() {
        let started = std::time::Instant::now();
        let pipe = loop {
            match Pipe::client(&CONTROL) {
                Ok(Some(pipe)) => break pipe,
                Ok(None) if started.elapsed() < Duration::from_secs(5) => (),
                Err(error)
                    if started.elapsed() < Duration::from_secs(5)
                        && error
                            .downcast_ref::<windows::core::Error>()
                            .is_some_and(|e| {
                                e.code() == windows::Win32::Foundation::ERROR_PIPE_BUSY.to_hresult()
                            }) =>
                {
                    ()
                }
                Ok(None) => anyhow::bail!("{}", t().system.service_resident_not_started),
                Err(error) => return Err(error),
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        super::install::verify_resident(pipe.peer_pid(false)?)?;
        *connection = Some(pipe);
    }
    let pipe = connection.as_ref().unwrap();
    let result = pipe
        .send(&request, || true)
        // Includes the bounded session-start wait before a request is forwarded.
        .and_then(|_| pipe.receive_timeout::<Reply>(Duration::from_secs(45), || true));
    if result.is_err() {
        connection.take();
    }
    result?.checked()
}
pub(crate) async fn request(request: Request) -> Result<Reply> {
    tokio::task::spawn_blocking(move || call(request))
        .await
        .context(t().system.service_resident_request_interrupted)?
}

/// A missing pipe is not proof that the host has stopped. Check SCM before
/// skipping retirement, including when the service stops during the request.
#[cfg(feature = "desktop")]
pub(crate) async fn pause_for_exit() -> Result<()> {
    tokio::task::spawn_blocking(|| {
        if !super::install::running()? {
            return Ok(());
        }
        match call(Request::Pause) {
            Ok(Reply::Done) => Ok(()),
            Ok(_) => anyhow::bail!("{}", t().system.service_resident_invalid_exit_reply),
            Err(error) => match super::install::running() {
                Ok(false) => Ok(()),
                _ => Err(error),
            },
        }
    })
    .await
    .context(t().system.service_resident_exit_interrupted)?
}

