//! [`HiveMemoryApi`]: the calls memory sync makes, over HTTP or scripted for
//! tests.

use std::sync::Arc;

use hive_client::HiveSession;
use hive_client::net::{CappedReadError, Overflow, read_capped};

use super::wire::{ChangesPage, NewMemoryBody};
use crate::repositories::conversation_repository::BoxFuture;
use crate::session::hosted::{SIGN_IN_TO_HIVE, error_code, refused_body, send_to_server};

/// The most one reply is read as: a page of memories is far smaller.
const MAX_REPLY_BYTES: usize = 16 * 1024 * 1024;

/// Decode a JSON reply, reading at most `cap` bytes of it.
async fn read_json_capped<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
    cap: usize,
) -> Result<T, CappedReadError<anyhow::Error>> {
    let body = read_capped(response.bytes_stream(), cap, Overflow::Error, |_| {})
        .await
        .map_err(|error| match error {
            CappedReadError::Overflow => CappedReadError::Overflow,
            CappedReadError::Stream(error) => {
                CappedReadError::Stream(anyhow::anyhow!("reading the reply failed: {error}"))
            }
        })?;
    serde_json::from_slice(&body.bytes)
        .map_err(|error| CappedReadError::Stream(anyhow::anyhow!("unexpected reply: {error}")))
}

/// Why a call failed.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    /// 410 (`cursor_expired`): pull again from the start.
    #[error("the memory sync cursor expired; a full resync is needed")]
    CursorExpired,
    /// 401 after the session's one refresh.
    #[error("{SIGN_IN_TO_HIVE}")]
    SignedOut,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// What a `PUT /api/memory/{id}` answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PutResult {
    /// Stored; the entry is now at this version.
    Stored { version: i64 },
    /// 412: the server's copy is at this newer version.
    Stale { version: i64 },
    /// 410 (`deleted`): the entry was deleted on the server.
    Gone,
    /// 422: the server refused the entry; its reason.
    Refused(String),
}

pub trait HiveMemoryApi: Send + Sync {
    /// At most `limit` entries changed after `cursor`, oldest first.
    fn changes_since(
        &self,
        cursor: &str,
        limit: usize,
    ) -> BoxFuture<'static, Result<ChangesPage, ApiError>>;

    /// Create or replace an entry. `if_match` is the version this device
    /// last saw (`None` for a new entry).
    fn put(
        &self,
        id: &str,
        body: &NewMemoryBody,
        if_match: Option<i64>,
    ) -> BoxFuture<'static, Result<PutResult, ApiError>>;

    /// Delete an entry; a 404 counts as done.
    fn delete(&self, id: &str) -> BoxFuture<'static, Result<(), ApiError>>;
}

/// The API over HTTP, authenticated as the Hive sign-in through
/// [`send_to_server`].
#[derive(Clone)]
pub struct HttpHiveMemoryApi {
    http: reqwest::Client,
    server_url: String,
    auth: Option<Arc<HiveSession>>,
}

impl HttpHiveMemoryApi {
    pub fn new(server_url: &str, auth: Option<Arc<HiveSession>>) -> Self {
        Self {
            http: crate::services::hive_sync::hive_http_client(),
            server_url: server_url.trim_end_matches('/').to_string(),
            auth,
        }
    }

    /// The same API with short time limits, for a test.
    #[cfg(test)]
    pub(crate) fn with_timeouts(
        mut self,
        connect: std::time::Duration,
        read: std::time::Duration,
    ) -> Self {
        self.http = crate::services::hive_sync::hive_http_client_with(connect, read);
        self
    }

    fn failed(url: &str, status: reqwest::StatusCode) -> ApiError {
        anyhow::anyhow!("the server answered {status} for {url}").into()
    }
}

/// The `version` of a 412 body, `0` when it carries none.
fn body_version(body: &str) -> i64 {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("version")?.as_i64())
        .unwrap_or(0)
}

/// The server's `message` of a 422 body.
fn body_message(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("message")?.as_str().map(str::to_string))
        .unwrap_or_else(|| "the server refused this memory".to_string())
}

impl HiveMemoryApi for HttpHiveMemoryApi {
    fn changes_since(
        &self,
        cursor: &str,
        limit: usize,
    ) -> BoxFuture<'static, Result<ChangesPage, ApiError>> {
        let base = format!("{}/api/memory/changes", self.server_url);
        let limit = limit.to_string();
        let url =
            match reqwest::Url::parse_with_params(&base, [("since", cursor), ("limit", &limit)]) {
                Ok(url) => url.to_string(),
                Err(error) => {
                    let error = anyhow::anyhow!("bad server URL {base}: {error}");
                    return Box::pin(async move { Err(error.into()) });
                }
            };
        let http = self.http.clone();
        let auth = self.auth.clone();
        Box::pin(async move {
            let response = send_to_server(auth.as_deref(), &url, || http.get(&url)).await?;
            if !response.status().is_success() {
                let (status, _) = refused_body("a memory sync read", &url, response).await;
                return Err(match status {
                    reqwest::StatusCode::GONE => ApiError::CursorExpired,
                    reqwest::StatusCode::UNAUTHORIZED => ApiError::SignedOut,
                    status => Self::failed(&url, status),
                });
            }
            read_json_capped::<ChangesPage>(response, MAX_REPLY_BYTES)
                .await
                .map_err(|error| match error {
                    CappedReadError::Overflow => {
                        anyhow::anyhow!("the reply from {url} is too large").into()
                    }
                    CappedReadError::Stream(error) => anyhow::anyhow!("{url}: {error:#}").into(),
                })
        })
    }

    fn put(
        &self,
        id: &str,
        body: &NewMemoryBody,
        if_match: Option<i64>,
    ) -> BoxFuture<'static, Result<PutResult, ApiError>> {
        let http = self.http.clone();
        let auth = self.auth.clone();
        let url = format!("{}/api/memory/{id}", self.server_url);
        let body = body.clone();
        Box::pin(async move {
            let response = send_to_server(auth.as_deref(), &url, || {
                let request = http.put(&url).json(&body);
                match if_match {
                    Some(version) => request.header(reqwest::header::IF_MATCH, version.to_string()),
                    None => request,
                }
            })
            .await?;
            let status = response.status();
            if status.is_success() {
                let value: serde_json::Value = response.json().await.unwrap_or_default();
                let version = value.get("version").and_then(|v| v.as_i64()).unwrap_or(0);
                return Ok(PutResult::Stored { version });
            }
            let (status, text) = refused_body("a memory push", &url, response).await;
            match status {
                reqwest::StatusCode::PRECONDITION_FAILED => Ok(PutResult::Stale {
                    version: body_version(&text),
                }),
                reqwest::StatusCode::GONE
                    if error_code(&text).as_deref() != Some("cursor_expired") =>
                {
                    Ok(PutResult::Gone)
                }
                reqwest::StatusCode::UNPROCESSABLE_ENTITY => {
                    Ok(PutResult::Refused(body_message(&text)))
                }
                reqwest::StatusCode::UNAUTHORIZED => Err(ApiError::SignedOut),
                status => Err(Self::failed(&url, status)),
            }
        })
    }

    fn delete(&self, id: &str) -> BoxFuture<'static, Result<(), ApiError>> {
        let http = self.http.clone();
        let auth = self.auth.clone();
        let url = format!("{}/api/memory/{id}", self.server_url);
        Box::pin(async move {
            let response = send_to_server(auth.as_deref(), &url, || http.delete(&url)).await?;
            let status = response.status();
            if status.is_success() || status == reqwest::StatusCode::NOT_FOUND {
                return Ok(());
            }
            let (status, _) = refused_body("a memory delete", &url, response).await;
            Err(match status {
                reqwest::StatusCode::UNAUTHORIZED => ApiError::SignedOut,
                status => Self::failed(&url, status),
            })
        })
    }
}
