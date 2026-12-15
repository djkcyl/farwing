//! Whether a server and this build can work together, asked when a server
//! address is entered and before it is saved.
//!
//! `GET /api/v2/server` answers a client of any protocol version, so only
//! what cannot change between versions is required of the answer: the
//! protocol's name and the versions spoken. The rest is read when present.

use std::{fmt, time::Duration};

use farwing_protocol::{Compatibility, ErrorCode, server_capability};
use serde_json::Value;

use super::api::{ApiFailure, ReleaseInfo, ServerApi};
use super::server::ServerConfig;
use crate::i18n::{session::Session, t};

/// A slow answer must not hold up the step that asked.
const TIMEOUT: Duration = Duration::from_secs(10);
/// The longest name or version shown from a server's answer.
const MAX_SHOWN: usize = 64;

/// The optional offers of a server this client uses
/// ([`server_capability`]), each with its name in the interface.
const USED: [(&str, fn(&Session) -> &'static str); 3] = [
    (server_capability::RELAY, |text| text.server_relay),
    (server_capability::FORWARDING, |text| text.server_forwarding),
    (server_capability::GUESTS, |text| text.server_guests),
];

/// What a server said of itself.
#[derive(Clone, Debug)]
pub struct ServerCheck {
    /// The protocol versions it speaks.
    pub min: u32,
    pub max: u32,
    /// Its software, version and instance; empty when it does not say.
    pub name: String,
    pub version: String,
    pub instance_name: String,
    /// What this client uses and a compatible server does not offer
    /// ([`server_capability`]); empty when it does not say what it offers.
    pub missing: Vec<&'static str>,
    /// The newest client it announces, asked when this one is too old.
    pub newer_client: Option<ReleaseInfo>,
}

impl ServerCheck {
    pub fn compatibility(&self) -> Compatibility {
        farwing_protocol::compatibility(self.min, self.max)
    }

    /// Why this build cannot use the server, when it cannot.
    pub fn problem(&self) -> Option<&'static str> {
        t().errors.outdated(self.min, self.max)
    }

    /// What will not work on this server while the rest does.
    pub fn warning(&self) -> Option<String> {
        let text = &t().session;
        let names: Vec<&str> = USED
            .iter()
            .filter(|(name, _)| self.missing.contains(name))
            .map(|(_, label)| label(text))
            .collect();
        (!names.is_empty()).then(|| (text.server_lacks)(&names))
    }
}

/// Why a server said nothing of itself.
#[derive(Clone, Debug)]
pub enum CheckError {
    /// The address answered, but not as a Farwing server.
    NotFarwing,
    /// No answer, or a refusal that tells nothing more.
    Failed(ApiFailure),
}

impl CheckError {
    /// Nothing was learned: the server may well work once it answers.
    pub fn out_of_reach(&self) -> bool {
        match self {
            Self::NotFarwing => false,
            Self::Failed(failure) => failure.code != ErrorCode::ProtocolUnsupported,
        }
    }
}

impl fmt::Display for CheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFarwing => f.write_str(t().errors.not_farwing_server),
            Self::Failed(failure) => fmt::Display::fmt(failure, f),
        }
    }
}

impl std::error::Error for CheckError {}

/// Whether a checked server is taken. `Err` says why this build cannot use
/// it. `Ok` may carry what the user should know of a server that is taken:
/// what it lacks, or that it did not answer and so is not known.
pub fn admit(check: &Result<ServerCheck, CheckError>) -> Result<Option<String>, String> {
    match check {
        Ok(check) => match check.problem() {
            Some(problem) => Err(problem.to_owned()),
            None => Ok(check.warning()),
        },
        Err(error) if error.out_of_reach() => Ok(Some(error.to_string())),
        Err(error) => Err(error.to_string()),
    }
}

/// Ask `server` what it speaks and offers.
pub async fn check(server: &ServerConfig) -> Result<ServerCheck, CheckError> {
    let api = ServerApi::new(server).map_err(|error| {
        CheckError::Failed(ApiFailure::new(ErrorCode::Network, format!("{error:#}")))
    })?;
    let mut check = match api.describe(TIMEOUT).await {
        Ok(answer) => read(&answer).ok_or(CheckError::NotFarwing)?,
        Err(error) => refused(&error)?,
    };
    if check.compatibility() == Compatibility::Newer {
        check.newer_client = tokio::time::timeout(TIMEOUT, api.latest_release("stable"))
            .await
            .ok()
            .and_then(Result::ok)
            .flatten()
            .filter(|release| !release.version.is_empty())
            .map(|release| ReleaseInfo {
                version: shown(&release.version),
                url: release.url.chars().filter(|c| !c.is_control()).collect(),
                ..release
            });
    }
    Ok(check)
}

/// A server's description of itself; `None` when it is not one.
fn read(answer: &Value) -> Option<ServerCheck> {
    let protocol = answer.get("protocol")?;
    if protocol.get("name")?.as_str()? != farwing_protocol::PROTOCOL_NAME {
        return None;
    }
    let (min, max) = range(protocol)?;
    let said = |name: &str| {
        answer
            .get("server")
            .and_then(|server| server.get(name))
            .and_then(Value::as_str)
            .map(shown)
            .unwrap_or_default()
    };
    let offered = answer
        .get("features")
        .and_then(|features| features.get("capabilities"))
        .and_then(Value::as_array)
        .filter(|_| farwing_protocol::compatibility(min, max) == Compatibility::Compatible);
    let missing = offered.map_or_else(Vec::new, |offered| {
        USED.iter()
            .map(|(name, _)| *name)
            .filter(|name| !offered.iter().any(|offer| offer.as_str() == Some(*name)))
            .collect()
    });
    Some(ServerCheck {
        min,
        max,
        name: said("name"),
        version: said("version"),
        instance_name: said("instance_name"),
        missing,
        newer_client: None,
    })
}

/// What a failed request still tells: a server that refuses this build's
/// version names the versions it speaks.
fn refused(error: &anyhow::Error) -> Result<ServerCheck, CheckError> {
    // An answer no Farwing server gives.
    let Some(failure) = error.downcast_ref::<ApiFailure>() else {
        return Err(CheckError::NotFarwing);
    };
    if failure.code == ErrorCode::ProtocolUnsupported
        && let Some((min, max)) = range(&failure.details)
    {
        return Ok(ServerCheck {
            min,
            max,
            name: String::new(),
            version: String::new(),
            instance_name: String::new(),
            missing: Vec::new(),
            newer_client: None,
        });
    }
    // A refusal of this version without the versions spoken, or no answer
    // to the question at all; any other answer is some other site's.
    let unanswered = failure.status == 0
        || failure.status >= 500
        || matches!(failure.code, ErrorCode::RateLimited | ErrorCode::Timeout);
    Err(if failure.code == ErrorCode::ProtocolUnsupported || unanswered {
        CheckError::Failed(failure.clone())
    } else {
        CheckError::NotFarwing
    })
}

/// `min` and `max` of a protocol range.
fn range(value: &Value) -> Option<(u32, u32)> {
    let version = |name: &str| u32::try_from(value.get(name)?.as_u64()?).ok();
    Some((version("min")?, version("max")?))
}

/// A server's own words, safe to show.
fn shown(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(MAX_SHOWN)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use farwing_protocol::{MIN_PROTOCOL_VERSION, PROTOCOL_VERSION};
    use serde_json::json;

    fn described(min: u32, max: u32, features: Value) -> Value {
        json!({
            "protocol": { "name": "farwing", "min": min, "max": max },
            "server": { "name": "Farwing Server", "version": "9.9.9" },
            "features": features,
            "time_ms": 1,
        })
    }

    #[test]
    fn a_compatible_server_says_what_it_lacks() {
        let answer = described(
            MIN_PROTOCOL_VERSION,
            PROTOCOL_VERSION,
            json!({ "capabilities": ["relay", "from_a_newer_server"] }),
        );
        let check = read(&answer).unwrap();
        assert_eq!(check.compatibility(), Compatibility::Compatible);
        assert_eq!(check.problem(), None);
        assert_eq!(check.version, "9.9.9");
        assert_eq!(
            check.missing,
            [server_capability::FORWARDING, server_capability::GUESTS]
        );
        let text = &t().session;
        assert_eq!(
            check.warning(),
            Some((text.server_lacks)(&[text.server_forwarding, text.server_guests]))
        );
    }

    #[test]
    fn a_server_that_does_not_say_lacks_nothing() {
        let check = read(&described(MIN_PROTOCOL_VERSION, PROTOCOL_VERSION, json!({}))).unwrap();
        assert!(check.missing.is_empty());
        assert_eq!(check.warning(), None);
    }

    #[test]
    fn another_version_is_read_for_its_range_alone() {
        // A newer server: unknown fields, and known ones of another shape.
        let answer = json!({
            "protocol": { "name": "farwing", "min": PROTOCOL_VERSION + 1, "max": PROTOCOL_VERSION + 3 },
            "server": "renamed",
            "features": { "capabilities": { "relay": true } },
            "later": [1, 2, 3],
        });
        let check = read(&answer).unwrap();
        assert_eq!(check.compatibility(), Compatibility::Newer);
        assert_eq!(check.problem(), Some(t().errors.client_outdated));
        assert!(check.name.is_empty() && check.missing.is_empty());

        let older = read(&described(1, MIN_PROTOCOL_VERSION - 1, json!({ "capabilities": [] }))).unwrap();
        assert_eq!(older.compatibility(), Compatibility::Older);
        assert_eq!(older.problem(), Some(t().errors.server_outdated));
        // What an unusable server lacks is beside the point.
        assert!(older.missing.is_empty());
    }

    #[test]
    fn other_answers_are_not_a_farwing_server() {
        for answer in [
            json!({}),
            json!({ "protocol": { "name": "other", "min": 1, "max": 9 } }),
            json!({ "protocol": { "name": "farwing", "min": "3" } }),
            json!([1, 2]),
        ] {
            assert!(read(&answer).is_none(), "{answer}");
        }
    }

    #[test]
    fn a_server_is_taken_unless_it_cannot_be_used() {
        let all = json!({ "capabilities": ["relay", "forwarding", "guests"] });
        let whole = read(&described(MIN_PROTOCOL_VERSION, PROTOCOL_VERSION, all)).unwrap();
        assert_eq!(admit(&Ok(whole)), Ok(None));
        let partial = read(&described(
            MIN_PROTOCOL_VERSION,
            PROTOCOL_VERSION,
            json!({ "capabilities": ["forwarding", "guests"] }),
        ))
        .unwrap();
        let text = &t().session;
        assert_eq!(
            admit(&Ok(partial)),
            Ok(Some((text.server_lacks)(&[text.server_relay])))
        );
        let newer = read(&described(PROTOCOL_VERSION + 1, PROTOCOL_VERSION + 1, json!({}))).unwrap();
        assert_eq!(admit(&Ok(newer)), Err(t().errors.client_outdated.to_owned()));
        assert_eq!(
            admit(&Err(CheckError::NotFarwing)),
            Err(t().errors.not_farwing_server.to_owned())
        );
        // A server that did not answer is taken as it was before the check.
        let unanswered = CheckError::Failed(ApiFailure {
            status: 0,
            ..ApiFailure::new(ErrorCode::Network, "")
        });
        assert_eq!(admit(&Err(unanswered)), Ok(Some(t().errors.network.to_owned())));
    }

    #[test]
    fn a_refusal_is_read_for_what_it_tells() {
        let failure = |code: ErrorCode, status: u16, details: Value| {
            anyhow::Error::new(ApiFailure {
                status,
                details,
                ..ApiFailure::new(code, "")
            })
        };
        // A server that refuses this version before describing itself.
        let check = refused(&failure(
            ErrorCode::ProtocolUnsupported,
            426,
            json!({ "min": PROTOCOL_VERSION + 1, "max": PROTOCOL_VERSION + 1 }),
        ))
        .unwrap();
        assert_eq!(check.compatibility(), Compatibility::Newer);
        // A refusal without a range still stops the server being used.
        let error = refused(&failure(ErrorCode::ProtocolUnsupported, 426, Value::Null)).unwrap_err();
        assert!(matches!(error, CheckError::Failed(_)) && !error.out_of_reach());
        // No answer: nothing is known.
        for unanswered in [
            failure(ErrorCode::Network, 0, Value::Null),
            failure(ErrorCode::Unavailable, 503, Value::Null),
            failure(ErrorCode::Internal, 500, Value::Null),
        ] {
            assert!(refused(&unanswered).unwrap_err().out_of_reach());
        }
        // Some other site at the address.
        for other in [
            failure(ErrorCode::NotFound, 404, Value::Null),
            anyhow::anyhow!("failed to decode"),
        ] {
            assert!(matches!(refused(&other), Err(CheckError::NotFarwing)));
        }
    }
}
