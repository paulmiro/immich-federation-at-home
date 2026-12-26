//! `ProxyClient` — reads a share served through
//! [immich-public-proxy](https://github.com/alangrainger/immich-public-proxy) (IPP) instead
//! of the export instance's own API.
//!
//! IPP sits in front of an Immich instance and serves only its public share pages; there is
//! no `/api` behind it to call. What it does serve, and what this client uses:
//!
//! * `GET <base>/share/<key>` or `<base>/s/<slug>` — the gallery page. Its
//!   `<script type="application/json" id="ipp-init">` block lists every asset in the share
//!   (id, type, date, the name IPP would download it as, and its URLs).
//! * `GET <base>/share/photo/<key>/<id>/original` — an asset's original file, served from
//!   Immich's `/assets/<id>/original` when the share allows downloads. Always the share's
//!   *key*, even for a slug link: the key is read back out of the gallery's own URLs.
//! * `POST <base>/share/unlock` — the password form, which sets an encrypted session cookie
//!   that IPP accepts for an hour.
//!
//! What it does **not** serve is a checksum. Every asset listed here therefore carries an
//! opaque stand-in (`SourceAsset::opaque_checksum`) and is handled like a path-hashed
//! external-library asset: downloaded once to learn its real content hash, which the
//! content-hash cache remembers from then on. Without `CACHE_DIR`, every run downloads the
//! whole album again.
//!
//! The share key travels in the URL *path* here, not the query string, so
//! [`crate::immich::redact_url`] can't hide it: every URL this module logs or puts in an
//! error goes through [`ProxyClient::redacted`] first.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use chrono::{DateTime, NaiveDateTime, Utc};
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_TYPE, HeaderMap};
use reqwest::{Client, Method, StatusCode, redirect};
use serde::Deserialize;
use tokio::io::AsyncWrite;
use url::Url;
use uuid::Uuid;

use crate::config::Secret;
use crate::immich::export::{DownloadOutcome, ExportError, SourceAsset, stream_and_hash};
use crate::immich::{ApiError, USER_AGENT, dto, execute_once, parse_json_response};
use crate::retry::{self, RetryPolicy};
use crate::share_url::ShareRef;
use crate::{debug, error, warn};

/// IPP keeps an unlock for an hour; unlock again well before that, so a long run never has
/// a download bounce off the password page.
const UNLOCK_REFRESH_AFTER: Duration = Duration::from_secs(45 * 60);

/// Marks IPP's gallery page: the JSON block its client script starts from.
const GALLERY_DATA_MARKER: &str = "id=\"ipp-init\"";

/// Marks IPP's password page: the unlock form.
const PASSWORD_FORM_MARKER: &str = "id=\"unlock\"";

/// The part of every IPP asset URL just before the share key.
const PHOTO_PATH_MARKER: &str = "/share/photo/";

/// One gallery item, as IPP serialises it into the `ipp-init` block. Only what this tool
/// needs; IPP sends far more.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GalleryItem {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    thumbnail_url: Option<String>,
    #[serde(default)]
    download_url: Option<String>,
    #[serde(default)]
    download_filename: Option<String>,
    #[serde(default)]
    file_created_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GalleryData {
    items: Vec<GalleryItem>,
}

/// What one fetch of the share page turned out to be.
enum SharePage {
    Gallery(GalleryData),
    Password,
}

/// The unlock state shared by every request this client makes.
#[derive(Default)]
struct Unlock {
    /// Set once the share page has asked for a password: only then are downloads unlocked.
    protected: bool,
    /// When the share key (not the slug) was last unlocked.
    at: Option<Instant>,
    /// Whether the "password set but not needed" warning was already logged.
    warned_unprotected: bool,
}

/// The immich-public-proxy client. See the module doc comment.
pub struct ProxyClient {
    /// `<origin><base>`, the part of the share URL before `/share/…` or `/s/…`.
    base: Url,
    share_ref: ShareRef,
    password: Option<Secret>,
    page_client: Client,
    transfer_client: Client,
    retry_policy: RetryPolicy,
    /// The share's key as IPP's asset URLs spell it, learned from the gallery page (for a
    /// `/share/<key>` link it is the same key; for a slug link it is the only way to get it).
    link_key: Mutex<Option<String>>,
    unlock_state: Mutex<Unlock>,
}

impl ProxyClient {
    /// `api_base` is `share_url::parse_share_url`'s `<origin><base>/api`; the proxy's pages
    /// live under `<origin><base>`.
    ///
    /// Both clients share one cookie jar (the unlock cookie must ride on downloads too) and
    /// follow no redirects: IPP answers a download whose unlock has run out by redirecting to
    /// the password page, and an invalid share can be configured to redirect anywhere — both
    /// must surface as errors, never as a page hashed and uploaded as if it were a photo.
    pub fn new(
        api_base: &Url,
        share_ref: ShareRef,
        password: Option<Secret>,
        request_timeout: Duration,
        transfer_timeout: Duration,
        retry_policy: RetryPolicy,
    ) -> anyhow::Result<Self> {
        let mut base = api_base.clone();
        base.path_segments_mut()
            .map_err(|()| anyhow::anyhow!("export_album_url cannot be a base URL"))?
            .pop();
        let jar = Arc::new(reqwest::cookie::Jar::default());
        let build = |timeout: Duration| {
            Client::builder()
                .timeout(timeout)
                .user_agent(USER_AGENT)
                .cookie_provider(Arc::clone(&jar))
                .redirect(redirect::Policy::none())
                .build()
        };
        Ok(Self {
            base,
            share_ref,
            password,
            page_client: build(request_timeout)
                .context("failed to build the proxy page HTTP client")?,
            transfer_client: build(transfer_timeout)
                .context("failed to build the proxy transfer HTTP client")?,
            retry_policy,
            link_key: Mutex::new(None),
            unlock_state: Mutex::new(Unlock::default()),
        })
    }

    /// The cache namespace for this share's assets: `<origin><base>` of the proxy.
    pub fn instance(&self) -> String {
        self.base.as_str().trim_end_matches('/').to_owned()
    }

    /// `<base>/<segments…>`, each segment percent-encoded.
    fn url(&self, segments: &[&str]) -> Url {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("checked in new()")
            .pop_if_empty()
            .extend(segments);
        url
    }

    fn page_url(&self) -> Url {
        match &self.share_ref {
            ShareRef::Key(key) => self.url(&["share", key]),
            ShareRef::Slug(slug) => self.url(&["s", slug]),
        }
    }

    /// `url` with the share key and slug replaced by `REDACTED`, for logs and errors.
    fn redacted(&self, url: &Url) -> Url {
        let mut secrets: Vec<String> = vec![match &self.share_ref {
            ShareRef::Key(value) | ShareRef::Slug(value) => value.clone(),
        }];
        if let Some(key) = self.link_key.lock().unwrap().clone() {
            secrets.push(key);
        }
        let segments: Vec<String> = url
            .path_segments()
            .map(|segments| {
                segments
                    .map(|segment| {
                        let decoded = percent_decode(segment);
                        if secrets.contains(&decoded) {
                            "REDACTED".to_owned()
                        } else {
                            decoded
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut redacted = url.clone();
        if let Ok(mut path) = redacted.path_segments_mut() {
            path.clear().extend(&segments);
        }
        redacted
    }

    /// One retried request whose body is small enough to buffer: `5xx`, `429` and transport
    /// failures are retried, every other status is handed back for the caller to read.
    async fn fetch_small<F>(
        &self,
        op_name: &str,
        method: Method,
        url: &Url,
        mut request: F,
    ) -> Result<(StatusCode, HeaderMap, Vec<u8>), ApiError>
    where
        F: FnMut() -> reqwest::RequestBuilder,
    {
        let shown = self.redacted(url);
        retry::retry(&self.retry_policy, op_name, || {
            let builder = request();
            let method = method.clone();
            let shown = &shown;
            async move {
                let response = execute_once(method.clone(), shown, builder).await?;
                let status = response.status();
                if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
                    return Err(
                        parse_json_response::<serde_json::Value>(method, shown, response)
                            .await
                            .expect_err("status is not a success"),
                    );
                }
                let headers = response.headers().clone();
                let body = response
                    .bytes()
                    .await
                    .map_err(|source| ApiError::Transport {
                        method,
                        url: shown.to_string(),
                        source: source.without_url(),
                    })?;
                Ok((status, headers, body.to_vec()))
            }
        })
        .await
    }

    /// `POST <base>/share/unlock` with the configured password for `key` (a share key or a
    /// slug, per `key_type`). IPP keeps the unlock in its session cookie, which the shared
    /// cookie jar then sends with every request.
    async fn unlock(&self, key: &str, key_type: &str) -> Result<(), ExportError> {
        let Some(password) = &self.password else {
            return Err(ExportError::ProxyPasswordRequired);
        };
        let url = self.url(&["share", "unlock"]);
        let body = serde_json::json!({
            "key": key,
            "keyType": key_type,
            "password": password.expose(),
        });
        let (status, _, bytes) = self
            .fetch_small("proxy_unlock", Method::POST, &url, || {
                self.page_client.post(url.clone()).json(&body)
            })
            .await?;
        match status {
            status if status.is_success() => {
                if key_type == "key" {
                    self.unlock_state.lock().unwrap().at = Some(Instant::now());
                }
                Ok(())
            }
            StatusCode::UNAUTHORIZED => Err(ExportError::ProxyWrongPassword),
            status => Err(status_error(Method::POST, &self.redacted(&url), status, &bytes).into()),
        }
    }

    /// Fetches the share page once and works out what it is.
    async fn fetch_share_page(&self) -> Result<SharePage, ExportError> {
        let url = self.page_url();
        let (status, headers, body) = self
            .fetch_small("proxy_share_page", Method::GET, &url, || {
                self.page_client.get(url.clone())
            })
            .await?;
        let content_type = headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_owned();

        if status == StatusCode::UNAUTHORIZED {
            // IPP's answer when the session holds a password Immich no longer accepts.
            return Ok(SharePage::Password);
        }
        if status.is_redirection() || status.is_client_error() {
            return Err(ExportError::ProxyShareUnavailable { status });
        }
        if !status.is_success() {
            return Err(status_error(Method::GET, &self.redacted(&url), status, &body).into());
        }
        if content_type.starts_with("image/") || content_type.starts_with("video/") {
            return Err(ExportError::ProxySingleAsset { content_type });
        }

        let html = String::from_utf8_lossy(&body);
        if let Some(json) = gallery_json(&html) {
            let data: GalleryData = serde_json::from_str(json)
                .map_err(|source| ExportError::ProxyBadGalleryData { source })?;
            return Ok(SharePage::Gallery(data));
        }
        if html.contains(PASSWORD_FORM_MARKER) {
            return Ok(SharePage::Password);
        }
        Err(ExportError::ProxyNotAGallery {
            status,
            content_type,
        })
    }

    /// Lists every asset in the share from its gallery page, unlocking it first if it
    /// asks for a password.
    pub async fn list_assets(&self) -> Result<Vec<SourceAsset>, ExportError> {
        let mut page = self.fetch_share_page().await?;
        if matches!(page, SharePage::Password) {
            self.unlock_state.lock().unwrap().protected = true;
            let (key, key_type) = match &self.share_ref {
                ShareRef::Key(key) => (key.as_str(), "key"),
                ShareRef::Slug(slug) => (slug.as_str(), "slug"),
            };
            self.unlock(key, key_type).await?;
            page = self.fetch_share_page().await?;
            if matches!(page, SharePage::Password) {
                return Err(ExportError::ProxyWrongPassword);
            }
            // Loading a slug's gallery copies its unlock to the share key, with the same
            // expiry, so downloads (always by key) are unlocked from now on too.
            self.unlock_state.lock().unwrap().at = Some(Instant::now());
        } else if self.password.is_some() {
            let mut state = self.unlock_state.lock().unwrap();
            if !state.protected && !state.warned_unprotected {
                state.warned_unprotected = true;
                warn!(
                    "export_album_password is set, but the share link is not \
                     password-protected; continuing without it"
                );
            }
        }
        let SharePage::Gallery(data) = page else {
            unreachable!("handled above");
        };

        let link_key = data
            .items
            .iter()
            .filter_map(|item| {
                item.thumbnail_url
                    .as_deref()
                    .or(item.download_url.as_deref())
            })
            .find_map(key_from_asset_url)
            .or_else(|| match &self.share_ref {
                ShareRef::Key(key) => Some(key.clone()),
                ShareRef::Slug(_) => None,
            });
        match link_key {
            Some(key) => *self.link_key.lock().unwrap() = Some(key),
            None if data.items.is_empty() => {}
            None => return Err(ExportError::ProxyMissingKey),
        }

        let mut assets = Vec::with_capacity(data.items.len());
        for item in &data.items {
            match source_asset(item) {
                Ok(asset) => assets.push(asset),
                Err(message) => error!("skipping gallery item from immich-public-proxy: {message}"),
            }
        }
        debug!("immich-public-proxy gallery listed count={}", assets.len());
        Ok(assets)
    }

    /// Streams asset `asset_id`'s original into `writer`, hashing it on the way. Like
    /// `ExportClient::download_original`, not retried internally: a
    /// [`ExportError::ProxyUnlockExpired`] is retryable, and the retry unlocks again first.
    pub async fn download(
        &self,
        asset_id: Uuid,
        writer: &mut (impl AsyncWrite + Unpin),
    ) -> Result<DownloadOutcome, ExportError> {
        let key = self
            .link_key
            .lock()
            .unwrap()
            .clone()
            .ok_or(ExportError::ProxyMissingKey)?;
        let stale = {
            let unlock = self.unlock_state.lock().unwrap();
            unlock.protected
                && unlock
                    .at
                    .is_none_or(|at| at.elapsed() >= UNLOCK_REFRESH_AFTER)
        };
        if stale {
            self.unlock(&key, "key").await?;
        }

        let id = asset_id.to_string();
        let url = self.url(&["share", "photo", &key, &id, "original"]);
        let shown = self.redacted(&url);
        let response = execute_once(Method::GET, &shown, self.transfer_client.get(url)).await?;
        let status = response.status();

        if status.is_redirection() {
            // The share page, asking for the password again.
            self.unlock_state.lock().unwrap().at = None;
            return Err(ExportError::ProxyUnlockExpired { asset_id });
        }
        if status.is_client_error() && status != StatusCode::TOO_MANY_REQUESTS {
            return Err(ExportError::ProxyDownloadRefused { asset_id, status });
        }
        if !status.is_success() {
            return Err(
                parse_json_response::<serde_json::Value>(Method::GET, &shown, response)
                    .await
                    .expect_err("status is not a success")
                    .into(),
            );
        }
        let is_html = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/html"));
        if is_html {
            return Err(ExportError::ProxyHtmlInsteadOfFile { asset_id });
        }
        let filename = response
            .headers()
            .get(CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok())
            .and_then(filename_from_content_disposition);

        let mut outcome = stream_and_hash(response, &shown, asset_id, writer).await?;
        outcome.filename = filename;
        Ok(outcome)
    }
}

/// The non-2xx `status` as an [`ApiError`], with its body as the message.
fn status_error(method: Method, url: &Url, status: StatusCode, body: &[u8]) -> ApiError {
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    ApiError::Status {
        method,
        url: url.to_string(),
        status,
        message: if text.is_empty() || text.len() > 500 {
            status.to_string()
        } else {
            text.to_owned()
        },
        error: None,
        retry_after: None,
    }
}

/// The contents of the gallery page's `<script … id="ipp-init">…</script>` block.
fn gallery_json(html: &str) -> Option<&str> {
    let marker = html.find(GALLERY_DATA_MARKER)?;
    let open_end = marker + html[marker..].find('>')? + 1;
    let close = open_end + html[open_end..].find("</script")?;
    Some(&html[open_end..close])
}

/// The share key in one of IPP's asset URLs, `…/share/photo/<key>/<id>/<size>`.
fn key_from_asset_url(url: &str) -> Option<String> {
    let rest = &url[url.find(PHOTO_PATH_MARKER)? + PHOTO_PATH_MARKER.len()..];
    let key = rest.split('/').next()?;
    (!key.is_empty()).then(|| percent_decode(key))
}

/// A gallery item as a [`SourceAsset`], or why it can't be one.
fn source_asset(item: &GalleryItem) -> Result<SourceAsset, String> {
    let id = Uuid::parse_str(&item.id).map_err(|_| format!("invalid asset id {:?}", item.id))?;
    let r#type = match item.kind.as_str() {
        "IMAGE" => dto::AssetTypeEnum::Image,
        "VIDEO" => dto::AssetTypeEnum::Video,
        _ => dto::AssetTypeEnum::Unrecognized,
    };
    // The listing date is the one stable thing IPP gives about an asset, and doubles as the
    // `modified` the cache keys on. An asset without one falls back to a fixed date rather
    // than "now", which would make every run a cache miss.
    let created = item
        .file_created_at
        .as_deref()
        .and_then(parse_timestamp)
        .unwrap_or(DateTime::UNIX_EPOCH);
    let filename = item
        .download_filename
        .as_deref()
        .map(sanitize_filename)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| id.to_string());
    Ok(SourceAsset {
        id,
        checksum: format!("ipp:{id}"),
        filename,
        mime: None,
        created,
        modified: created,
        r#type,
        duration: None,
        original_path: None,
        is_edited: false,
        opaque_checksum: true,
    })
}

/// An RFC 3339 timestamp, or the zone-less UTC form Immich's timeline API (and so IPP's
/// album listing) uses, `2024-12-11T07:41:54`.
fn parse_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .map(|t| t.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f")
                .ok()
                .map(|t| t.and_utc())
        })
}

/// The filename in a `Content-Disposition` header: the RFC 5987 `filename*=UTF-8''…` form
/// IPP sends, or a plain `filename="…"`.
fn filename_from_content_disposition(header: &str) -> Option<String> {
    let mut plain = None;
    for part in header.split(';').map(str::trim) {
        if let Some(value) = part.strip_prefix("filename*=") {
            let encoded = value
                .split_once("''")
                .map_or(value, |(_charset, encoded)| encoded);
            let name = sanitize_filename(&percent_decode(encoded.trim_matches('"')));
            if !name.is_empty() {
                return Some(name);
            }
        } else if let Some(value) = part.strip_prefix("filename=") {
            plain = Some(sanitize_filename(value.trim_matches('"')));
        }
    }
    plain.filter(|name| !name.is_empty())
}

/// The last path component of `name`, so a server-supplied name can't point anywhere.
fn sanitize_filename(name: &str) -> String {
    name.rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim()
        .to_owned()
}

/// Decodes `%XX` escapes (UTF-8, lossily); anything else passes through.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = input
                .get(i + 1..i + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gallery_json_extracts_the_init_block() {
        let html = r#"<html><body><script type="application/json" id="ipp-init">{"items":[]}</script><script type="module" src="/x.js"></script></body></html>"#;
        assert_eq!(gallery_json(html), Some(r#"{"items":[]}"#));
    }

    #[test]
    fn gallery_json_absent_on_other_pages() {
        assert_eq!(
            gallery_json("<html><form id=\"unlock\"></form></html>"),
            None
        );
    }

    #[test]
    fn key_is_read_from_asset_urls() {
        assert_eq!(
            key_from_asset_url(
                "/share/photo/AbC-123_x/0b0e5c46-2d6f-4b8a-9a43-0d2f3c3c7c1e/thumbnail"
            ),
            Some("AbC-123_x".to_owned())
        );
        assert_eq!(
            key_from_asset_url("https://ipp.example/share/photo/k/i/original"),
            Some("k".to_owned())
        );
        assert_eq!(key_from_asset_url("/share/video/k/i"), None);
    }

    #[test]
    fn timestamps_with_and_without_zone() {
        let expected = DateTime::parse_from_rfc3339("2024-12-11T07:41:54Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(parse_timestamp("2024-12-11T07:41:54"), Some(expected));
        assert_eq!(parse_timestamp("2024-12-11T07:41:54.000Z"), Some(expected));
        assert_eq!(parse_timestamp("2024-12-11T08:41:54+01:00"), Some(expected));
        assert_eq!(parse_timestamp("yesterday"), None);
    }

    #[test]
    fn content_disposition_filenames() {
        assert_eq!(
            filename_from_content_disposition("attachment; filename*=UTF-8''IMG%20001%C3%A9.jpg"),
            Some("IMG 001é.jpg".to_owned())
        );
        assert_eq!(
            filename_from_content_disposition("attachment; filename=\"plain.mp4\""),
            Some("plain.mp4".to_owned())
        );
        assert_eq!(
            filename_from_content_disposition(
                "attachment; filename*=UTF-8''..%2F..%2Fetc%2Fpasswd"
            ),
            Some("passwd".to_owned())
        );
        assert_eq!(filename_from_content_disposition("inline"), None);
    }

    #[test]
    fn percent_decode_leaves_malformed_escapes_alone() {
        assert_eq!(percent_decode("a%2"), "a%2");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz"), "%zz");
    }
}
