//! The local page that catches the browser's answer to an MCP OAuth sign-in.
//!
//! The listener keeps waiting until one request on `/callback` carries either
//! `error` or `code` and `state`. Stray connections (an empty connection a
//! browser opens ahead, `/favicon.ico`, a half-sent request) neither end the
//! sign-in nor hold it. A code, a state or a token is never logged.

use anyhow::{Context, Result};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinSet;
use tracing::{debug, info};

/// What the sign-in came back with: `code`, `state` and the optional RFC 9207
/// `iss`.
pub type CallbackParams = (String, String, Option<String>);

/// The limits of one wait.
#[derive(Debug, Clone, Copy)]
pub struct CallbackLimits {
    /// For the whole wait, however many connections come.
    pub total: Duration,
    /// For reading one request from one connection.
    pub per_connection: Duration,
}

impl Default for CallbackLimits {
    fn default() -> Self {
        Self {
            total: Duration::from_secs(300),
            per_connection: Duration::from_secs(10),
        }
    }
}

/// Most bytes (headers and body) read from one connection.
const MAX_REQUEST_BYTES: usize = 64 * 1024;

/// Longest server text (`error`, `error_description`) put in an error message.
const MAX_ERROR_TEXT_CHARS: usize = 300;

/// What one connection came to.
enum Outcome {
    /// Nothing usable: the wait goes on.
    Ignored,
    /// The sign-in is over, with these parameters or this error.
    Finished(Result<CallbackParams>),
}

/// Wait for the browser's answer on `listener`, for at most five minutes.
///
/// Supports both `GET /callback?code=X&state=Y` (standard query mode) and
/// `POST /callback` with a URL-encoded form body (`response_mode=form_post`,
/// used by servers like Homey).
pub async fn wait_for_oauth_callback(listener: tokio::net::TcpListener) -> Result<CallbackParams> {
    wait_for_oauth_callback_with(listener, CallbackLimits::default()).await
}

pub async fn wait_for_oauth_callback_with(
    listener: tokio::net::TcpListener,
    limits: CallbackLimits,
) -> Result<CallbackParams> {
    info!("Waiting for OAuth callback…");
    // Dropping the set when the wait ends cancels connections still open.
    let mut connections: JoinSet<Outcome> = JoinSet::new();
    let wait = async {
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (stream, _) = accepted
                        .context("Failed to accept OAuth callback connection")?;
                    let per_connection = limits.per_connection;
                    connections.spawn(async move { handle_connection(stream, per_connection).await });
                }
                Some(done) = connections.join_next(), if !connections.is_empty() => {
                    if let Ok(Outcome::Finished(result)) = done {
                        return result;
                    }
                }
            }
        }
    };
    match tokio::time::timeout(limits.total, wait).await {
        Ok(result) => result,
        Err(_) => anyhow::bail!(
            "Timed out waiting for OAuth callback ({} s)",
            limits.total.as_secs()
        ),
    }
}

/// Read one request and answer it.
async fn handle_connection(mut stream: tokio::net::TcpStream, limit: Duration) -> Outcome {
    let request = match tokio::time::timeout(limit, read_request(&mut stream)).await {
        Ok(Some(request)) => request,
        // Empty, broken, too large or too slow: drop it, keep waiting.
        _ => {
            debug!("Dropped an OAuth callback connection without a usable request");
            return Outcome::Ignored;
        }
    };

    let (path, query) = match request.target.split_once('?') {
        Some((path, query)) => (path, query),
        None => (request.target.as_str(), ""),
    };
    if path != "/callback" {
        respond(&mut stream, 404, "Not Found", "<h2>Not found</h2>").await;
        return Outcome::Ignored;
    }
    let form = if request.method.eq_ignore_ascii_case("POST") {
        String::from_utf8_lossy(&request.body).into_owned()
    } else if request.method.eq_ignore_ascii_case("GET") {
        query.to_string()
    } else {
        respond(
            &mut stream,
            405,
            "Method Not Allowed",
            "<h2>Method not allowed</h2>",
        )
        .await;
        return Outcome::Ignored;
    };
    let params = parse_params(&form);
    let get = |key: &str| {
        params
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    };

    if let Some(error) = get("error") {
        let description = get("error_description");
        let page = format!(
            "<h2>Sign-in was not completed</h2><p>The server answered: {}{}</p>\
             <p>You can close this tab and try again from Chatty.</p>",
            escape_html(&error),
            description
                .as_deref()
                .map(|d| format!(" ({})", escape_html(d)))
                .unwrap_or_default()
        );
        respond(&mut stream, 400, "Bad Request", &page).await;
        let mut message = format!("OAuth sign-in was not completed: error={}", shorten(&error));
        if let Some(description) = description {
            message.push_str(&format!(", error_description={}", shorten(&description)));
        }
        return Outcome::Finished(Err(anyhow::anyhow!(message)));
    }

    match (get("code"), get("state")) {
        (Some(code), Some(state)) => {
            respond(
                &mut stream,
                200,
                "OK",
                "<h2>✓ Authorization successful</h2>\
                 <p>You can close this tab and return to Chatty.</p>",
            )
            .await;
            // RFC 9207 `iss`: servers such as Linear advertise it as required,
            // and the token exchange rejects the response if we drop it.
            let issuer = get("iss");
            info!(method = %request.method, "OAuth callback received successfully");
            Outcome::Finished(Ok((code, state, issuer)))
        }
        _ => {
            respond(
                &mut stream,
                400,
                "Bad Request",
                "<h2>Incomplete sign-in answer</h2>",
            )
            .await;
            Outcome::Ignored
        }
    }
}

/// Key and value pairs of a URL-encoded query or form body, decoded as UTF-8
/// by the `url` crate.
fn parse_params(input: &str) -> Vec<(String, String)> {
    let Ok(mut url) = reqwest::Url::parse("http://localhost/") else {
        return Vec::new();
    };
    url.set_query(Some(input));
    url.query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn shorten(text: &str) -> String {
    let mut short: String = text.chars().take(MAX_ERROR_TEXT_CHARS).collect();
    if text.chars().count() > MAX_ERROR_TEXT_CHARS {
        short.push('…');
    }
    short
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

async fn respond(stream: &mut tokio::net::TcpStream, status: u16, reason: &str, body: &str) {
    let page = format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"></head><body>{body}</body></html>"
    );
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {page}",
        page.len()
    );
    stream.write_all(response.as_bytes()).await.ok();
    stream.shutdown().await.ok();
}

struct Request {
    method: String,
    target: String,
    body: Vec<u8>,
}

/// Read a request until its headers are complete and, for a POST, until
/// `Content-Length` bytes of body are there. `None` for an empty, broken or
/// larger-than-[`MAX_REQUEST_BYTES`] request.
async fn read_request(stream: &mut tokio::net::TcpStream) -> Option<Request> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos;
        }
        if buf.len() >= MAX_REQUEST_BYTES {
            return None;
        }
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split_whitespace();
    let method = request_line.next()?.to_string();
    let target = request_line.next()?.to_string();

    let mut content_length = 0usize;
    if method.eq_ignore_ascii_case("POST") {
        for line in lines {
            if let Some((name, value)) = line.split_once(':')
                && name.trim().eq_ignore_ascii_case("content-length")
            {
                content_length = value.trim().parse().ok()?;
            }
        }
    }
    let body_start = header_end + 4;
    if body_start.saturating_add(content_length) > MAX_REQUEST_BYTES {
        return None;
    }
    while buf.len() < body_start + content_length {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Some(Request {
        method,
        target,
        body: buf[body_start..body_start + content_length].to_vec(),
    })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpStream;

    fn short() -> CallbackLimits {
        CallbackLimits {
            total: Duration::from_secs(5),
            per_connection: Duration::from_millis(300),
        }
    }

    async fn bind() -> (tokio::net::TcpListener, u16) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    async fn send(port: u16, request: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.ok();
        answer
    }

    fn get(path: &str) -> String {
        format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n")
    }

    #[tokio::test]
    async fn an_empty_connection_first_does_not_end_the_sign_in() {
        let (listener, port) = bind().await;
        let wait = tokio::spawn(wait_for_oauth_callback_with(listener, short()));
        drop(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
        let answer = send(
            port,
            &get("/callback?code=c1&state=s1&iss=https%3A%2F%2Fi.example"),
        )
        .await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        let (code, state, iss) = wait.await.unwrap().unwrap();
        assert_eq!((code.as_str(), state.as_str()), ("c1", "s1"));
        assert_eq!(iss.as_deref(), Some("https://i.example"));
    }

    #[tokio::test]
    async fn a_favicon_request_first_gets_a_404_and_the_wait_goes_on() {
        let (listener, port) = bind().await;
        let wait = tokio::spawn(wait_for_oauth_callback_with(listener, short()));
        let answer = send(port, &get("/favicon.ico")).await;
        assert!(answer.starts_with("HTTP/1.1 404"), "{answer}");
        send(port, &get("/callback?code=c2&state=s2")).await;
        let (code, state, iss) = wait.await.unwrap().unwrap();
        assert_eq!((code.as_str(), state.as_str(), iss), ("c2", "s2", None));
    }

    #[tokio::test]
    async fn a_post_body_that_arrives_after_its_headers_is_read() {
        let (listener, port) = bind().await;
        let wait = tokio::spawn(wait_for_oauth_callback_with(listener, short()));
        let body = "code=c3&state=s3";
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let headers = format!(
            "POST /callback HTTP/1.1\r\nHost: localhost\r\n\
             Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        stream.write_all(headers.as_bytes()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        stream.write_all(body.as_bytes()).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.ok();
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        let (code, state, _) = wait.await.unwrap().unwrap();
        assert_eq!((code.as_str(), state.as_str()), ("c3", "s3"));
    }

    #[tokio::test]
    async fn a_denied_sign_in_ends_with_the_servers_error_and_an_escaped_page() {
        let (listener, port) = bind().await;
        let wait = tokio::spawn(wait_for_oauth_callback_with(listener, short()));
        let answer = send(
            port,
            &get(
                "/callback?error=access_denied&error_description=No%20%3Cb%3Ethanks%3C%2Fb%3E&state=s",
            ),
        )
        .await;
        assert!(answer.contains("not completed"), "{answer}");
        assert!(answer.contains("&lt;b&gt;thanks&lt;/b&gt;"), "{answer}");
        assert!(!answer.contains("<b>"), "{answer}");
        let error = format!("{:#}", wait.await.unwrap().unwrap_err());
        assert!(error.contains("error=access_denied"), "{error}");
        assert!(
            error.contains("error_description=No <b>thanks</b>"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_silent_connection_does_not_hold_back_a_good_one() {
        let (listener, port) = bind().await;
        let wait = tokio::spawn(wait_for_oauth_callback_with(listener, short()));
        let _silent = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        // Half a request line, never finished.
        let mut half = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        half.write_all(b"GET /callback?code=x").await.unwrap();
        send(port, &get("/callback?code=c4&state=s4")).await;
        let (code, _, _) = wait.await.unwrap().unwrap();
        assert_eq!(code, "c4");
    }

    #[tokio::test]
    async fn a_silent_connection_alone_ends_at_the_total_limit() {
        let (listener, port) = bind().await;
        let limits = CallbackLimits {
            total: Duration::from_millis(400),
            per_connection: Duration::from_secs(10),
        };
        let wait = tokio::spawn(wait_for_oauth_callback_with(listener, limits));
        let _silent = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let error = wait.await.unwrap().unwrap_err();
        assert!(error.to_string().contains("Timed out"), "{error}");
    }

    #[tokio::test]
    async fn a_callback_without_state_goes_on_waiting() {
        let (listener, port) = bind().await;
        let wait = tokio::spawn(wait_for_oauth_callback_with(listener, short()));
        let answer = send(port, &get("/callback?code=only")).await;
        assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
        send(port, &get("/callback?code=c5&state=s5")).await;
        assert_eq!(wait.await.unwrap().unwrap().0, "c5");
    }

    #[test]
    fn parameters_are_decoded_as_utf8_with_plus_as_space() {
        let params = parse_params("a=caf%C3%A9&b=x+y%2Bz&c=&d");
        let value = |k: &str| params.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(value("a"), Some("café"));
        assert_eq!(value("b"), Some("x y+z"));
        assert_eq!(value("c"), Some(""));
        assert_eq!(value("d"), Some(""));
        assert!(parse_params("").is_empty());
    }

    #[test]
    fn html_is_escaped() {
        assert_eq!(
            escape_html("<b>\"a\" & 'b'</b>"),
            "&lt;b&gt;&quot;a&quot; &amp; &#39;b&#39;&lt;/b&gt;"
        );
    }
}
