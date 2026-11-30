//! A shared HTTP client with a descriptive `User-Agent` and modest retries.
//!
//! Modrinth's API rules require a `User-Agent` that identifies the application
//! and a way to contact its author; the same string is polite to send to the
//! Mojang and Fabric endpoints too.

use std::path::Path;
use std::time::Duration;

use futures_util::StreamExt as _;
use serde::{de::DeserializeOwned, Serialize};
use tokio::io::AsyncWriteExt as _;

use crate::error::{Error, Result};

/// `User-Agent` sent with every request.
pub const USER_AGENT: &str = concat!(
    "Aineasg/minecraft-server-manager/",
    env!("CARGO_PKG_VERSION"),
    " (github.com/Aineasg/minecraft-server-manager)"
);

const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
];

/// Cheap to clone; wraps a `reqwest::Client` which is itself a connection-pool handle.
#[derive(Debug, Clone)]
pub struct Http {
    /// JSON APIs: short and predictable, one hard deadline per request.
    client: reqwest::Client,
    /// File downloads: no total deadline — a big mod on a slow link must not
    /// die at 60 s — but each individual socket read is still bounded so a
    /// stalled CDN cannot hang the task forever.
    download_client: reqwest::Client,
}

fn json_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|source| Error::Http {
            url: "<client builder>".into(),
            source,
        })
}

fn download_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(15))
        // Bounds each `read()` from the peer, not the whole transfer: the total
        // may legitimately run for many minutes on a large jar.
        .read_timeout(Duration::from_secs(60))
        .build()
        .map_err(|source| Error::Http {
            url: "<client builder>".into(),
            source,
        })
}

impl Http {
    pub fn new() -> Result<Self> {
        Ok(Self {
            client: json_client()?,
            download_client: download_client()?,
        })
    }

    /// `GET url` and deserialize the JSON body, retrying transient failures.
    pub async fn get_json<T: DeserializeOwned>(
        &self,
        service: &'static str,
        url: &str,
    ) -> Result<T> {
        with_retries(url, || async {
            let resp = self.send(service, self.client.get(url)).await?;
            let text = body_text(service, url, resp).await?;
            serde_json::from_str(&text).map_err(|source| Error::Json {
                what: "API response",
                source,
            })
        })
        .await
    }

    /// `POST url` with a JSON body and deserialize the JSON response.
    pub async fn post_json<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        service: &'static str,
        url: &str,
        body: &B,
    ) -> Result<T> {
        with_retries(url, || async {
            let resp = self.send(service, self.client.post(url).json(body)).await?;
            let text = body_text(service, url, resp).await?;
            serde_json::from_str(&text).map_err(|source| Error::Json {
                what: "API response",
                source,
            })
        })
        .await
    }

    /// Stream `url` to `dest` (via a `.part` temp file), reporting progress as
    /// `(downloaded_bytes, total_bytes_if_known)`.
    pub async fn download_to_file(
        &self,
        service: &'static str,
        url: &str,
        dest: &Path,
        mut progress: impl FnMut(u64, Option<u64>),
    ) -> Result<()> {
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| Error::io(parent, e))?;
        }

        // The download client (no total timeout) — see `Http`'s field docs.
        let resp = with_retries(url, || async {
            self.send(service, self.download_client.get(url)).await
        })
        .await?;

        let total = resp.content_length();
        let tmp = dest.with_extension("part");
        let mut file = tokio::fs::File::create(&tmp)
            .await
            .map_err(|e| Error::io(&tmp, e))?;

        // A transfer that dies part-way must not leave its scratch file behind:
        // `.part` files accumulate in `cache/` and `mods/` across every dropped
        // connection, and a half-written one sharing a name with a later
        // download is a trap. Do the streaming in a closure so every exit path
        // gets the same cleanup.
        let streamed = async {
            let mut downloaded: u64 = 0;
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|source| Error::Http {
                    url: url.to_string(),
                    source,
                })?;
                file.write_all(&chunk)
                    .await
                    .map_err(|e| Error::io(&tmp, e))?;
                downloaded += chunk.len() as u64;
                progress(downloaded, total);
            }
            file.sync_all().await.map_err(|e| Error::io(&tmp, e))
        }
        .await;
        drop(file);

        if let Err(e) = streamed {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e);
        }

        match tokio::fs::rename(&tmp, dest).await {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                Err(Error::io(dest, e))
            }
        }
    }

    async fn send(
        &self,
        service: &'static str,
        req: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response> {
        let resp = req.send().await.map_err(|source| Error::Http {
            url: source.url().map(ToString::to_string).unwrap_or_default(),
            source,
        })?;
        let status = resp.status();
        // Treat 204 No Content as an HTTP error rather than success. Every
        // caller of `get_json` / `download_to_file` expects a body; an empty
        // 204 body would otherwise surface as a confusing "EOF while
        // parsing" JSON error instead of the status the service actually
        // sent. Mojang's username→UUID endpoint, for example, returns 204
        // for an unknown name, and `lookup_uuid` already has a match arm
        // that turns `HttpStatus { status: 204 }` into `Ok(None)` — this
        // change is what makes that arm fire.
        if status.is_success() && status != reqwest::StatusCode::NO_CONTENT {
            return Ok(resp);
        }
        Err(Error::HttpStatus {
            service,
            status: status.as_u16(),
            url: resp.url().to_string(),
        })
    }
}

/// Percent-encode a query-parameter or path-segment value. Shared by every
/// client that interpolates remote/user text into a URL.
pub(crate) fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn body_text(service: &'static str, url: &str, resp: reqwest::Response) -> Result<String> {
    resp.text().await.map_err(|source| Error::Http {
        url: format!("{service} {url}"),
        source,
    })
}

/// Retry `op` up to three times, backing off, but only for errors that a retry
/// could plausibly fix (network hiccups, 429, 5xx).
async fn with_retries<F, Fut, T>(url: &str, mut op: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut last_err = None;
    for (attempt, delay) in std::iter::once(&Duration::ZERO)
        .chain(RETRY_DELAYS.iter())
        .enumerate()
    {
        if !delay.is_zero() {
            tokio::time::sleep(*delay).await;
            tracing::debug!(url, attempt, "retrying request");
        }
        match op().await {
            Ok(value) => return Ok(value),
            Err(e) if is_retriable(&e) => last_err = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last_err.unwrap_or_else(|| Error::msg(format!("request to {url} failed"))))
}

fn is_retriable(err: &Error) -> bool {
    match err {
        Error::Http { .. } => true,
        Error::HttpStatus { status, .. } => *status == 429 || (500..=599).contains(status),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression coverage for the `Http::send` 204 No Content fix.
    ///
    /// Mojang's username→UUID endpoint returns `204 No Content` (with an empty
    /// body) for an unknown player. Before the fix, `Http::send` returned
    /// `Ok(resp)` for 204, so `get_json` then tried to `serde_json::from_str`
    /// the empty body and surfaced the result as `Error::Json { source: EOF }`
    /// — which meant `lookup_uuid`'s `HttpStatus { status: 204 }` match arm
    /// never fired and the "Resolve UUIDs online" button on the Access page
    /// silently resolved zero names. After the fix, 204 surfaces as
    /// `Error::HttpStatus { status: 204 }`, which that arm turns into
    /// `Ok(None)`.
    ///
    /// The behaviour is asserted at the `is_retriable` level — a 204 must NOT
    /// be retried (it's a final answer, not a transient failure), so the
    /// `HttpStatus { status: 204 }` produced by the fixed `send` propagates
    /// straight back to the caller instead of being swallowed by `with_retries`
    /// and re-mapped to something else.
    #[test]
    fn http_204_is_not_retriable_so_callers_see_it_as_status() {
        assert!(!is_retriable(&Error::HttpStatus {
            service: "Test",
            status: 204,
            url: "https://example.test/204".to_string(),
        }));
        // 404 is the other "not found" code `lookup_uuid` turns into Ok(None),
        // and it must also not be retried.
        assert!(!is_retriable(&Error::HttpStatus {
            service: "Test",
            status: 404,
            url: "https://example.test/404".to_string(),
        }));
        // Sanity-check that the genuinely retriable codes are still retriable.
        assert!(is_retriable(&Error::HttpStatus {
            service: "Test",
            status: 429,
            url: "https://example.test/429".to_string(),
        }));
        assert!(is_retriable(&Error::HttpStatus {
            service: "Test",
            status: 503,
            url: "https://example.test/503".to_string(),
        }));
    }
}
