//! Cloud privacy screensaver configuration, custom image upload, and review status APIs (4.51 parity).
use super::*;

const DETAIL: Contract = Contract {
    path: "/api/v1/device/{id}/screensaver/detail",
    ..DEVICE_LIST
};

const SAVE_SELECTION: Contract = Contract {
    retry: RetryPolicy::ConnectOnly,
    method: Method::Put,
    path: "/api/v1/device/{id}/screensaver",
    identity: IdentityScope::AccountDevice,
    timeout: REQUEST_TIMEOUT,
    json_content_type: true,
};

const BIND_CUSTOM: Contract = Contract {
    retry: RetryPolicy::ConnectOnly,
    method: Method::Post,
    path: "/api/v1/device/{id}/screensaver/custom",
    identity: IdentityScope::AccountDevice,
    timeout: REQUEST_TIMEOUT,
    json_content_type: true,
};

pub(super) fn is_sensitive(contract: Contract) -> bool {
    contract == DETAIL || contract == SAVE_SELECTION || contract == BIND_CUSTOM
}

/// Maximum custom privacy screensaver image size enforced by official 4.51 (`0x200000`).
pub(crate) const MAX_CUSTOM_SCREENSAVER_BYTES: usize = 2 * 1024 * 1024;
/// Minimum custom privacy screensaver resolution enforced by official 4.51.
pub(crate) const MIN_CUSTOM_SCREENSAVER_WIDTH: u32 = 1920;
pub(crate) const MIN_CUSTOM_SCREENSAVER_HEIGHT: u32 = 1080;
/// Maximum downloaded screensaver image size (for display or preview).
pub(crate) const MAX_DOWNLOAD_SCREENSAVER_BYTES: usize = 10 * 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ScreensaverPreset {
    pub preset_id: String,
    pub image_url: String,
    pub vertical_url: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ScreensaverDetail {
    pub selected_type: String,
    pub selected_preset_id: String,
    pub selected_index: i32,
    pub selected_image_url: String,
    pub custom_image: String,
    pub presets: Vec<ScreensaverPreset>,
}

impl ScreensaverDetail {
    /// Parses official `GET /api/v1/device/{device_id}/screensaver/detail` `data` object.
    pub(crate) fn from_value(value: &serde_json::Value) -> Result<Self> {
        let obj = value
            .as_object()
            .context("screensaver detail payload is not a JSON object")?;
        let selected_type = obj
            .get("selected_type")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned();
        let selected_preset_id = obj
            .get("selected_preset_id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned();
        let selected_index = obj
            .get("selected_index")
            .and_then(|v| v.as_i64())
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(0);
        let selected_image_url = obj
            .get("selected_image_url")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned();
        let custom_image = obj
            .get("custom_image")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned();

        let mut presets = Vec::new();
        if let Some(items) = obj.get("preset_config").and_then(|v| v.as_array()) {
            for item in items {
                let Some(item_obj) = item.as_object() else {
                    continue;
                };
                let preset_id = item_obj
                    .get("preset_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
                if preset_id.is_empty() {
                    continue;
                }
                let default_locale = item_obj
                    .get("locales")
                    .and_then(|v| v.get("default"));
                let image_url = default_locale
                    .and_then(|v| v.get("image"))
                    .and_then(|v| v.get("url"))
                    .and_then(|v| v.as_str())
                    .or_else(|| item_obj.get("url").and_then(|v| v.as_str()))
                    .unwrap_or_default()
                    .to_owned();
                let vertical_url = default_locale
                    .and_then(|v| v.get("vertical"))
                    .and_then(|v| v.get("url"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
                presets.push(ScreensaverPreset {
                    preset_id,
                    image_url,
                    vertical_url,
                });
            }
        }

        Ok(Self {
            selected_type,
            selected_preset_id,
            selected_index,
            selected_image_url,
            custom_image,
            presets,
        })
    }

    /// Resolves `(landscape_url, portrait_url)` according to `selected_type` and entitlement.
    /// Returns `(None, None)` when pure black should be rendered.
    pub(crate) fn resolved_urls(&self, allow_custom: bool) -> (Option<String>, Option<String>) {
        if self.selected_type == "black" {
            return (None, None);
        }
        if self.selected_type == "custom" {
            if allow_custom {
                let url = if !self.custom_image.is_empty() {
                    self.custom_image.clone()
                } else {
                    self.selected_image_url.clone()
                };
                if !url.is_empty() {
                    return (Some(url), None);
                }
            }
            // Entitlement degraded or missing custom URL: fallback to default preset, else black.
            return self.first_preset_urls();
        }
        if self.selected_type == "preset" || !self.selected_preset_id.is_empty() {
            if let Some(preset) = self
                .presets
                .iter()
                .find(|p| p.preset_id == self.selected_preset_id)
            {
                let primary = (!preset.image_url.is_empty())
                    .then(|| preset.image_url.clone())
                    .or_else(|| {
                        (!self.selected_image_url.is_empty())
                            .then(|| self.selected_image_url.clone())
                    });
                let vertical = (!preset.vertical_url.is_empty()).then(|| preset.vertical_url.clone());
                return (primary, vertical);
            }
            if !self.selected_image_url.is_empty() {
                return (Some(self.selected_image_url.clone()), None);
            }
            return self.first_preset_urls();
        }
        if !self.selected_image_url.is_empty() {
            return (Some(self.selected_image_url.clone()), None);
        }
        (None, None)
    }

    fn first_preset_urls(&self) -> (Option<String>, Option<String>) {
        let Some(first) = self.presets.first() else {
            return (None, None);
        };
        let primary = (!first.image_url.is_empty()).then(|| first.image_url.clone());
        let vertical = (!first.vertical_url.is_empty()).then(|| first.vertical_url.clone());
        (primary, vertical)
    }
}

/// Official `review_status` integer from `<filepicker_base>/review_status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReviewStatus {
    /// `0`: Reviewing / pending.
    Reviewing,
    /// `1`: Approved / passed.
    Approved,
    /// `2`: Rejected / violation.
    Rejected,
    /// `3` or other: Unavailable / unknown.
    Other(i32),
}

impl ReviewStatus {
    pub(crate) fn from_code(code: i32) -> Self {
        match code {
            0 => Self::Reviewing,
            1 => Self::Approved,
            2 => Self::Rejected,
            other => Self::Other(other),
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Reviewing => "审核中",
            Self::Approved => "审核通过",
            Self::Rejected => "审核未通过",
            Self::Other(_) => "状态未知",
        }
    }
}

impl NrdApi {
    pub(crate) async fn screensaver_detail(&self, device_id: &str) -> Result<ScreensaverDetail> {
        validate_device_id(device_id)?;
        let path = format!("/api/v1/device/{device_id}/screensaver/detail");
        let value = self
            .send::<serde_json::Value>(DETAIL, &path, Vec::new())
            .await?
            .into_data()?;
        ScreensaverDetail::from_value(&value)
    }

    pub(crate) async fn save_screensaver_selection(
        &self,
        device_id: &str,
        selected_type: &str,
        selected_preset_id: Option<&str>,
    ) -> Result<()> {
        validate_device_id(device_id)?;
        let path = format!("/api/v1/device/{device_id}/screensaver");
        let mut body = serde_json::Map::new();
        body.insert(
            "selected_type".into(),
            serde_json::Value::String(selected_type.to_owned()),
        );
        if let Some(preset_id) = selected_preset_id.filter(|id| !id.is_empty()) {
            body.insert(
                "selected_preset_id".into(),
                serde_json::Value::String(preset_id.to_owned()),
            );
        }
        let response = self
            .post_json::<_, serde_json::Value>(SAVE_SELECTION, &path, &body)
            .await?;
        if response.code != 0 {
            return Err(ApiFailure {
                code: response.code,
                message: response.msg,
            }
            .into());
        }
        Ok(())
    }

    pub(crate) async fn bind_custom_screensaver(
        &self,
        device_id: &str,
        image_url: &str,
    ) -> Result<()> {
        validate_device_id(device_id)?;
        let validated = validate_netease_media_url(image_url)?;
        let path = format!("/api/v1/device/{device_id}/screensaver/custom");
        let response = self
            .post_json::<_, serde_json::Value>(
                BIND_CUSTOM,
                &path,
                &serde_json::json!({ "image_url": validated.as_str() }),
            )
            .await?;
        if response.code != 0 {
            return Err(ApiFailure {
                code: response.code,
                message: response.msg,
            }
            .into());
        }
        Ok(())
    }
}

/// Uploads raw custom screensaver image bytes to NetEase FilePicker (`fp.ps.netease.com`).
pub(crate) async fn upload_screensaver_image(
    grant: wallpaper::WallpaperGrant,
    image: bytes::Bytes,
) -> Result<wallpaper::UploadedWallpaper> {
    if image.is_empty() || image.len() > MAX_CUSTOM_SCREENSAVER_BYTES {
        bail!("自定义屏保图片大小不能超过 2 MB");
    }
    let url = reqwest::Url::parse(&grant.req_url)
        .map_err(|_| anyhow::anyhow!("invalid screensaver upload URL"))?;
    if url.scheme() != "https"
        || url.host_str() != Some("fp.ps.netease.com")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        bail!("screensaver upload requires an HTTPS FilePicker URL without credentials");
    }
    if grant.ttl == 0 || grant.token.is_empty() {
        bail!("screensaver upload grant is empty or expired");
    }
    if grant.max_size > 0 && image.len() as u64 > grant.max_size {
        bail!("自定义屏保图片超出服务端上传大小限制");
    }
    let mut authorization = HeaderValue::from_str(&grant.token)
        .map_err(|_| anyhow::anyhow!("invalid screensaver upload token"))?;
    authorization.set_sensitive(true);
    let client = crate::transport::http_client()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30).min(Duration::from_secs(grant.ttl)))
        .build()?;
    let mut response = crate::transport::http::send(
        crate::transport::http::Operation::ScreensaverUpload,
        client
            .post(url)
            .header(AUTHORIZATION, authorization)
            .body(image),
    )
    .await
    .map_err(|_| anyhow::anyhow!("自定义屏保图片上传网络失败"))?;
    if response.status() != reqwest::StatusCode::OK {
        bail!("自定义屏保图片上传失败 (HTTP {})", response.status().as_u16());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("自定义屏保上传响应中断"))?
    {
        if bytes.len() + chunk.len() > 64 * 1024 {
            bail!("screensaver upload response too large");
        }
        bytes.extend_from_slice(&chunk);
    }
    let mut uploaded: wallpaper::UploadedWallpaper = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("无法解析自定义屏保上传响应"))?;
    let parsed = validate_netease_media_url(&uploaded.url)
        .map_err(|_| anyhow::anyhow!("invalid uploaded screensaver URL"))?;
    uploaded.url = parsed.into();
    Ok(uploaded)
}

/// Validates that a screensaver / FilePicker / CDN URL targets an allowlisted
/// NetEase public domain over standard HTTP/HTTPS without credentials or IP literals,
/// upgrades `http` -> `https`, and clears any explicit `:80` / `:443` port.
fn validate_netease_media_url(raw_url: &str) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(raw_url)
        .map_err(|_| anyhow::anyhow!("invalid screensaver URL"))?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        bail!("screensaver URL requires HTTP/HTTPS without credentials");
    }
    if let Some(port) = url.port()
        && !matches!((url.scheme(), port), ("http", 80) | ("https", 443))
    {
        bail!("screensaver URL uses a non-standard port");
    }
    let Some(host_raw) = url.host_str() else {
        bail!("screensaver URL must specify a host");
    };
    if host_raw.starts_with('[') || host_raw.parse::<std::net::IpAddr>().is_ok() {
        bail!("screensaver URL must use an allowlisted domain name, not an IP address");
    }
    let host = host_raw.to_ascii_lowercase();
    const ALLOWED_SUFFIXES: [&str; 5] = [
        "netease.com",
        "126.net",
        "127.net",
        "163.com",
        "163yun.com",
    ];
    let allowed = ALLOWED_SUFFIXES
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")));
    if !allowed {
        bail!("screensaver URL host is not an allowlisted NetEase media domain");
    }
    let _ = url.set_scheme("https");
    let _ = url.set_port(None);
    Ok(url)
}

/// Builds the official FilePicker review status URL by stripping query/fragment,
/// trailing `/`, and image extension (`.png`/`.jpg`/`.jpeg`), then appending `/review_status`.
pub(crate) fn build_review_status_url(image_url: &str) -> Result<reqwest::Url> {
    let mut url = validate_netease_media_url(image_url)
        .map_err(|_| anyhow::anyhow!("invalid screensaver review URL"))?;
    url.set_query(None);
    url.set_fragment(None);
    let mut path = url.path().trim_end_matches('/').to_owned();
    let lower = path.to_ascii_lowercase();
    for ext in [".jpeg", ".jpg", ".png"] {
        if lower.ends_with(ext) {
            path.truncate(path.len() - ext.len());
            break;
        }
    }
    let last_segment = path.rsplit('/').next().unwrap_or_default();
    if last_segment.is_empty() || last_segment == "." || last_segment == ".." {
        bail!("invalid screensaver review path");
    }
    path.push_str("/review_status");
    url.set_path(&path);
    Ok(url)
}

/// Queries NetEase FilePicker review status for a custom uploaded screensaver URL.
pub(crate) async fn query_screensaver_review_status(image_url: &str) -> Result<ReviewStatus> {
    let url = build_review_status_url(image_url)?;
    let client = crate::transport::http_client()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()?;
    let mut response = crate::transport::http::send(
        crate::transport::http::Operation::ScreensaverReview,
        client.get(url),
    )
    .await
    .map_err(|_| anyhow::anyhow!("查询屏保图片审核状态失败"))?;
    if response.status() != reqwest::StatusCode::OK {
        bail!("查询审核状态失败 (HTTP {})", response.status().as_u16());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("读取审核状态响应中断"))?
    {
        if bytes.len() + chunk.len() > 16 * 1024 {
            bail!("review_status response too large");
        }
        bytes.extend_from_slice(&chunk);
    }
    #[derive(Deserialize)]
    struct ReviewBody {
        review_status: i32,
    }
    let body: ReviewBody = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("无法解析审核状态响应"))?;
    Ok(ReviewStatus::from_code(body.review_status))
}

/// Downloads a preset or custom screensaver image over HTTPS with strict host, redirect, and size bounds.
pub(crate) async fn download_screensaver_image(raw_url: &str) -> Result<bytes::Bytes> {
    let url = validate_netease_media_url(raw_url)?;
    let redirect = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 3 {
            return attempt.error("too many screensaver redirects");
        }
        if attempt.url().scheme() != "https"
            || validate_netease_media_url(attempt.url().as_str()).is_err()
        {
            return attempt.error("blocked redirect to non-allowlisted screensaver host");
        }
        attempt.follow()
    });
    let client = crate::transport::http_client()
        .https_only(true)
        .redirect(redirect)
        .timeout(Duration::from_secs(20))
        .build()?;
    let mut response = crate::transport::http::send(
        crate::transport::http::Operation::ScreensaverDownload,
        client.get(url),
    )
    .await
    .map_err(|_| anyhow::anyhow!("屏保图片下载失败"))?;
    if response.status() != reqwest::StatusCode::OK {
        bail!("屏保图片下载失败 (HTTP {})", response.status().as_u16());
    }
    if let Some(len) = response.content_length()
        && len > MAX_DOWNLOAD_SCREENSAVER_BYTES as u64
    {
        bail!("屏保图片超过最大尺寸限制");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("屏保图片下载中断"))?
    {
        if bytes.len() + chunk.len() > MAX_DOWNLOAD_SCREENSAVER_BYTES {
            bail!("屏保图片超过最大尺寸限制");
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() {
        bail!("屏保图片内容为空");
    }
    Ok(bytes::Bytes::from(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_official_screensaver_detail_and_review_url() {
        let json = serde_json::json!({
            "selected_type": "preset",
            "selected_preset_id": "preset_2",
            "selected_index": 1,
            "selected_image_url": "https://cdn.example.com/fallback.png",
            "custom_image": "https://fp.ps.netease.com/abc/file.png?foo=1",
            "preset_config": [
                {
                    "preset_id": "preset_1",
                    "locales": {
                        "default": {
                            "image": { "url": "https://cdn.example.com/p1_land.png" },
                            "vertical": { "url": "https://cdn.example.com/p1_port.png" }
                        }
                    }
                },
                {
                    "preset_id": "preset_2",
                    "locales": {
                        "default": {
                            "image": { "url": "https://cdn.example.com/p2_land.jpg" },
                            "vertical": { "url": "https://cdn.example.com/p2_port.jpg" }
                        }
                    }
                }
            ]
        });
        let detail = ScreensaverDetail::from_value(&json).unwrap();
        assert_eq!(detail.selected_type, "preset");
        assert_eq!(detail.selected_preset_id, "preset_2");
        assert_eq!(detail.presets.len(), 2);
        assert_eq!(
            detail.resolved_urls(true),
            (
                Some("https://cdn.example.com/p2_land.jpg".into()),
                Some("https://cdn.example.com/p2_port.jpg".into())
            )
        );

        let review_url =
            build_review_status_url("http://fp.ps.netease.com/bucket/item123.PNG?sign=xyz#frag")
                .unwrap();
        assert_eq!(
            review_url.as_str(),
            "https://fp.ps.netease.com/bucket/item123/review_status"
        );
    }

    #[test]
    fn screensaver_url_validation_blocks_ssrf_and_dot_segment_traversal() {
        assert!(validate_netease_media_url("https://fp.ps.netease.com/a/b.png").is_ok());
        assert!(validate_netease_media_url("http://nos-eastchina1.126.net:80/a/b.jpg").is_ok());
        assert!(validate_netease_media_url("https://127.0.0.1/secret.png").is_err());
        assert!(validate_netease_media_url("https://[::1]/secret.png").is_err());
        assert!(validate_netease_media_url("https://169.254.169.254/latest").is_err());
        assert!(validate_netease_media_url("https://evil.example.com/a.png").is_err());
        assert!(validate_netease_media_url("https://fp.ps.netease.com:8443/a.png").is_err());
        assert!(build_review_status_url("https://fp.ps.netease.com/bucket/...png").is_err());
        assert!(build_review_status_url("https://fp.ps.netease.com/").is_err());
    }
}
