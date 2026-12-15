//! HTTPS transport to the configured Farwing Server.
//!
//! Request semantics (paths, bodies, errors) belong to `api`. This module owns
//! the TLS trust decision and the shared connection pool for one server.

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use reqwest::{Client, Method, header::HeaderMap};

use crate::account::server::ServerConfig;

#[derive(Clone)]
pub(crate) struct ServerHttp {
    client: Client,
    server: ServerConfig,
}

pub(crate) use farwing_net::http::Response;

impl ServerHttp {
    pub(crate) fn new(server: &ServerConfig) -> Result<Self> {
        // One pool per configured server. Building a client loads the system
        // roots, so reuse it while the server setting is unchanged.
        static CACHE: Mutex<Option<(ServerConfig, Client)>> = Mutex::new(None);
        let mut cache = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((cached, client)) = cache.as_ref()
            && cached == server
        {
            return Ok(Self {
                client: client.clone(),
                server: server.clone(),
            });
        }
        let tls = server.tls(true)?;
        let client = farwing_net::tls::http_client()
            .tls_backend_preconfigured((*tls).clone())
            .https_only(true)
            .http1_only()
            .redirect(reqwest::redirect::Policy::none())
            .gzip(true)
            .connect_timeout(Duration::from_secs(10))
            .user_agent(format!(
                "Farwing/{} ({}; {})",
                crate::product::version(),
                crate::product::platform().as_str(),
                crate::product::ARCH,
            ))
            .build()
            .context(crate::i18n::t().session.https_client_failed)?;
        *cache = Some((server.clone(), client.clone()));
        Ok(Self {
            client,
            server: server.clone(),
        })
    }

    pub(crate) fn server(&self) -> &ServerConfig {
        &self.server
    }

    /// Stream `path` into `dest` (a temporary file renamed when complete).
    pub(crate) async fn download(
        &self,
        path: &str,
        headers: HeaderMap,
        dest: &std::path::Path,
    ) -> Result<()> {
        let part = dest.with_extension("part");
        farwing_net::http::download(
            &self.client,
            self.server.url(path),
            headers,
            Duration::from_secs(60 * 60),
            async || {
                tokio::fs::File::create(&part)
                    .await
                    .context("download file")
            },
        )
        .await?;
        tokio::fs::rename(&part, dest)
            .await
            .context("download file")?;
        Ok(())
    }

    pub(crate) async fn send(
        &self,
        method: Method,
        path: &str,
        headers: HeaderMap,
        body: Option<(Bytes, &'static str)>,
        timeout: Duration,
    ) -> Result<Response, reqwest::Error> {
        // The server moved since this client was built.
        let moved = self
            .server
            .current()
            .and_then(|server| Self::new(&server).ok());
        let http = moved.as_ref().unwrap_or(self);
        tracing::trace!(path, %method, "sending Farwing HTTPS request");
        farwing_net::http::send(
            &http.client,
            method,
            http.server.url(path),
            headers,
            body,
            timeout,
        )
        .await
    }
}
