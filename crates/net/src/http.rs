//! HTTP execution for a caller-configured client. The caller owns trust and API semantics.
use anyhow::{Context, Result};
use bytes::Bytes;
use reqwest::{Client, Method, StatusCode, header::HeaderMap};
use std::time::Duration;
use tokio::io::{AsyncWrite, AsyncWriteExt};

pub struct Response {
    pub status: StatusCode,
    pub body: Bytes,
}

pub async fn send(
    client: &Client,
    method: Method,
    url: String,
    headers: HeaderMap,
    body: Option<(Bytes, &'static str)>,
    timeout: Duration,
) -> Result<Response, reqwest::Error> {
    let mut request = client
        .request(method, url)
        .headers(headers)
        .timeout(timeout);
    if let Some((bytes, content_type)) = body {
        request = request
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(bytes);
    }
    let response = request.send().await?;
    let status = response.status();
    let body = response.bytes().await?;
    Ok(Response { status, body })
}

pub async fn download<W: AsyncWrite + Unpin>(
    client: &Client,
    url: String,
    headers: HeaderMap,
    timeout: Duration,
    open: impl AsyncFnOnce() -> Result<W>,
) -> Result<()> {
    let mut response = client
        .get(url)
        .headers(headers)
        .timeout(timeout)
        .send()
        .await
        .context("download")?;
    anyhow::ensure!(
        response.status().is_success(),
        "HTTP {}",
        response.status().as_u16()
    );
    // Open the destination only after a successful response.
    let mut out = open().await?;
    while let Some(chunk) = response.chunk().await.context("download")? {
        out.write_all(&chunk).await.context("download file")?;
    }
    out.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn status_and_body_reach_the_caller_and_failed_downloads_do_not_open_files() -> Result<()>
    {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/test", listener.local_addr()?);
        let server = tokio::spawn(async move {
            for status in ["409 Conflict", "404 Not Found", "200 OK"] {
                let (mut socket, _) = listener.accept().await?;
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(socket.read_u8().await?);
                }
                socket.write_all(format!(
                    "HTTP/1.1 {status}\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata"
                ).as_bytes()).await?;
            }
            Ok::<_, std::io::Error>(())
        });
        let client = crate::tls::http_client().no_proxy().build()?;
        let timeout = Duration::from_secs(5);
        let result = send(
            &client,
            Method::GET,
            url.clone(),
            HeaderMap::new(),
            None,
            timeout,
        )
        .await?;
        assert_eq!(result.status, StatusCode::CONFLICT);
        assert_eq!(result.body, b"data"[..]);
        let mut opened = false;
        let result = download(
            &client,
            url.clone(),
            HeaderMap::new(),
            timeout,
            async || {
                opened = true;
                Ok(Vec::new())
            },
        )
        .await;
        assert!(result.is_err());
        assert!(!opened);
        let mut bytes = Vec::new();
        let out = &mut bytes;
        download(&client, url, HeaderMap::new(), timeout, async move || {
            Ok(&mut *out)
        })
        .await?;
        assert_eq!(bytes, b"data");
        server.await??;
        Ok(())
    }
}
