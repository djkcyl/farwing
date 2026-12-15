//! WebSocket requests and connection setup for the realtime and chat clients.

use anyhow::{Context, Result, anyhow};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpStream, lookup_host};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue, Request};
use tokio_tungstenite::{WebSocketStream, client_async_with_config};

pub const IO_STAGE_TIMEOUT: Duration = Duration::from_secs(5);
pub type Socket = WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>>;

pub fn realtime_request(endpoint: &str, resume: Option<&str>, ticket: &str) -> Result<Request<()>> {
    let mut request = endpoint
        .into_client_request()
        .map_err(|_| anyhow!("failed to build realtime WebSocket request"))?;
    let headers = request.headers_mut();
    headers.insert(
        HeaderName::from_static(farwing_protocol::headers::PROTOCOL),
        HeaderValue::from(farwing_protocol::PROTOCOL_VERSION),
    );
    let (name, value) = match resume {
        Some(token) => (farwing_protocol::headers::RESUME, token),
        None => (farwing_protocol::headers::TICKET, ticket),
    };
    let mut value =
        HeaderValue::from_str(value).context("realtime credential is not a valid header")?;
    value.set_sensitive(true);
    headers.insert(HeaderName::from_static(name), value);
    Ok(request)
}

pub async fn connect_socket(
    request: Request<()>,
    tls: Arc<rustls::ClientConfig>,
) -> Result<Socket> {
    let host = request
        .uri()
        .host()
        .context("realtime URL has no host")?
        .trim_matches(['[', ']'])
        .to_owned();
    let port = request.uri().port_u16().unwrap_or(443);
    let addresses = timeout(IO_STAGE_TIMEOUT, lookup_host((host.as_str(), port)))
        .await
        .context("realtime DNS timed out")??
        .collect::<Vec<_>>();
    let tcp = timeout(IO_STAGE_TIMEOUT, crate::dial::connect(&addresses))
        .await
        .context("realtime TCP connect timed out")??;
    let _ = tcp.set_nodelay(true);
    let name = rustls::pki_types::ServerName::try_from(host)
        .context("invalid realtime TLS server name")?;
    let connector = tokio_rustls::TlsConnector::from(tls);
    let tls = timeout(IO_STAGE_TIMEOUT, connector.connect(name, tcp))
        .await
        .context("realtime TLS handshake timed out")??;
    let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(farwing_protocol::limits::MAX_WS_FRAME * 2))
        .max_frame_size(Some(farwing_protocol::limits::MAX_WS_FRAME * 2));
    let (socket, _) = timeout(
        IO_STAGE_TIMEOUT,
        client_async_with_config(request, tls, Some(config)),
    )
    .await
    .context("realtime WebSocket handshake timed out")??;
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use super::realtime_request;
    use farwing_protocol::{PROTOCOL_VERSION, headers};

    #[test]
    fn realtime_headers_use_resume_instead_of_ticket_when_available() {
        let endpoint = "wss://example.com/realtime";
        let initial = realtime_request(endpoint, None, "ticket").unwrap();
        let resumed = realtime_request(endpoint, Some("token"), "ticket").unwrap();

        for request in [&initial, &resumed] {
            assert_eq!(
                request.headers()[headers::PROTOCOL],
                PROTOCOL_VERSION.to_string()
            );
        }
        assert_eq!(initial.headers()[headers::TICKET], "ticket");
        assert!(initial.headers()[headers::TICKET].is_sensitive());
        assert!(!initial.headers().contains_key(headers::RESUME));
        assert_eq!(resumed.headers()[headers::RESUME], "token");
        assert!(resumed.headers()[headers::RESUME].is_sensitive());
        assert!(!resumed.headers().contains_key(headers::TICKET));
    }
}
