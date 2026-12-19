/*
This program is free software: you can redistribute it and/or modify
it under the terms of the GNU General Public License as published by
the Free Software Foundation, either version 3 of the License,
or (at your option) any later version.

This program is distributed in the hope that it will be useful, but
WITHOUT ANY WARRANTY; without even the implied warranty of
MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU
General Public License for more details.

You should have received a copy of the GNU General Public License
along with this program. If not, see <https://www.gnu.org/licenses/>
 */

//! Decoding of the `/agent-config` document served by a QSP server, and resolution of the
//! signaling URLs it lists.

use serde::Deserialize;
use std::time::Duration;
use tracing::warn;
use url::Url;

#[derive(Deserialize, Debug, Default)]
pub struct AgentConfig {
    #[serde(rename = "signaling-server", default)]
    pub signaling_servers: Vec<SignalingServerEntry>,
}

#[derive(Deserialize, Debug)]
pub struct SignalingServerEntry {
    /// An entry without `url` is skipped (a value of another type is a decoding error).
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(thiserror::Error, Debug)]
pub enum AgentConfigError {
    #[error("unexpected HTTP status {0}")]
    Status(u16),
    #[error("cannot fetch /agent-config")]
    Http(#[from] reqwest::Error),
    #[error("invalid /agent-config document")]
    InvalidJson(#[from] serde_json::Error),
    #[error("the /agent-config document is larger than 64 KiB")]
    TooLarge,
    #[error("the /agent-config request was redirected from https to {0}: refusing to send the agent secret in clear")]
    InsecureRedirect(String),
    #[error("/agent-config lists no usable signaling server")]
    NoSignalingServer,
}

/// URL of `/agent-config` for a server URL (appended to the path, which may be a prefix).
/// `server_url` must be an `http` or `https` URL, which `load_config` checks: a URL that cannot be a base
/// (`mailto:`...) would make the `join` fail.
pub fn agent_config_url(server_url: &Url) -> Url {
    let mut url = server_url.clone();
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    url.join("agent-config").expect("a constant relative path")
}

/// Resolves the signaling URLs of `config` against `base`, the final URL of `/agent-config`.
/// Only `ws`/`wss` URLs remain (`http`/`https` are converted); duplicates are merged.
pub fn resolve_signaling_urls(
    config: &AgentConfig,
    base: &Url,
) -> Result<Vec<Url>, AgentConfigError> {
    let mut urls: Vec<Url> = Vec::new();
    for entry in &config.signaling_servers {
        let Some(entry_url) = entry.url.as_deref() else {
            warn!("Ignoring a signaling server entry without 'url'");
            continue;
        };
        // An absolute URL must already be ws/wss; a relative one takes the scheme of the base
        // (https -> wss, http -> ws).
        let absolute = Url::parse(entry_url).is_ok();
        let mut url = match base.join(entry_url) {
            Ok(url) => url,
            Err(e) => {
                warn!("Ignoring the signaling URL '{}': {}", entry_url, e);
                continue;
            }
        };
        let scheme = match (absolute, url.scheme()) {
            (_, "ws") | (_, "wss") => url.scheme().to_string(),
            (false, "https") => "wss".to_string(),
            (false, "http") => "ws".to_string(),
            (_, other) => {
                warn!(
                    "Ignoring the signaling URL '{}': scheme '{}'",
                    entry_url, other
                );
                continue;
            }
        };
        if url.set_scheme(&scheme).is_err() {
            warn!("Ignoring the signaling URL '{}'", entry_url);
            continue;
        }
        if urls.contains(&url) {
            warn!("Ignoring the duplicate signaling URL '{}'", url);
            continue;
        }
        urls.push(url);
    }
    if urls.is_empty() {
        return Err(AgentConfigError::NoSignalingServer);
    }
    Ok(urls)
}

/// Largest accepted `/agent-config` document.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// Whether a request for `original` that ended at `final_url` went from https to something else.
fn is_downgrade(original: &Url, final_url: &Url) -> bool {
    original.scheme() == "https" && final_url.scheme() != "https"
}

/// Timeout of each HTTP request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// HTTP client for `/agent-config`: rustls with the certificates of the system, redirections followed.
/// Building it fails when the host has no usable CA certificates (the platform verifier is created here).
pub fn http_client() -> Result<reqwest::Client, AgentConfigError> {
    // ring is the only crypto provider of the dependency graph on purpose: tokio-tungstenite relies on
    // rustls installing it by itself, and enabling aws-lc-rs as well would make that panic.
    // reqwest (rustls-no-provider) needs a process-wide provider; an error means that one is
    // already installed
    let _ = rustls::crypto::ring::default_provider().install_default();
    Ok(reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()?)
}

/// An error and its causes, `a: b: c` (the `Display` of some errors, reqwest's for instance, hides the
/// cause, a TLS failure for example).
pub fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

/// Downloads `/agent-config` from `server_url` and returns the signaling URLs it lists.
pub async fn fetch_signaling_urls(
    client: &reqwest::Client,
    server_url: &Url,
) -> Result<Vec<Url>, AgentConfigError> {
    let response = client.get(agent_config_url(server_url)).send().await?;
    if is_downgrade(server_url, response.url()) {
        return Err(AgentConfigError::InsecureRedirect(
            response.url().to_string(),
        ));
    }
    let status = response.status();
    if !status.is_success() {
        return Err(AgentConfigError::Status(status.as_u16()));
    }
    // The final URL, after the redirections, is the base of the relative URLs
    let base = response.url().clone();
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
    {
        return Err(AgentConfigError::TooLarge);
    }
    let mut response = response;
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(AgentConfigError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    let config: AgentConfig = serde_json::from_slice(&body)?;
    resolve_signaling_urls(&config, &base)
}

/// A minimal HTTP server for the tests (here and in the modules which fetch `/agent-config`).
#[cfg(test)]
pub(crate) mod test_http {
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use url::Url;

    const NOT_FOUND: &str =
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

    /// Starts a server on `127.0.0.1` (random port) and returns its base URL. Each route maps a
    /// request path to a raw, complete HTTP response; any other path gets a 404. Every connection
    /// serves one request, any number of them.
    pub(crate) async fn start_http(routes: Vec<(&'static str, String)>) -> Url {
        start_http_with(move |path| {
            routes
                .iter()
                .find(|(route, _)| *route == path)
                .map_or(NOT_FOUND.to_string(), |(_, response)| response.clone())
        })
        .await
    }

    /// Like [start_http], with the raw HTTP response computed from the request path at each request.
    pub(crate) async fn start_http_with(
        respond: impl Fn(&str) -> String + Send + Sync + 'static,
    ) -> Url {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let respond = Arc::new(respond);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let respond = respond.clone();
                tokio::spawn(async move {
                    let _ = serve(stream, respond.as_ref()).await;
                });
            }
        });
        url
    }

    async fn serve(
        mut stream: TcpStream,
        respond: &(impl Fn(&str) -> String + ?Sized),
    ) -> std::io::Result<()> {
        let mut request = Vec::new();
        let mut buf = [0u8; 1024];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                return Ok(());
            }
            request.extend_from_slice(&buf[..n]);
        }
        let request = String::from_utf8_lossy(&request);
        let path = request.split_whitespace().nth(1).unwrap_or("");
        let response = respond(path);
        stream.write_all(response.as_bytes()).await?;
        stream.shutdown().await
    }
}

#[cfg(test)]
mod tests {
    use super::test_http::start_http;
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn config(json: &str) -> AgentConfig {
        serde_json::from_str(json).unwrap()
    }

    fn resolve(json: &str, base: &str) -> Result<Vec<String>, AgentConfigError> {
        resolve_signaling_urls(&config(json), &url(base))
            .map(|urls| urls.iter().map(|u| u.to_string()).collect())
    }

    #[test]
    fn agent_config_url_appends_to_the_path() {
        for (input, expected) in [
            ("https://qspradio.top", "https://qspradio.top/agent-config"),
            ("https://qspradio.top/", "https://qspradio.top/agent-config"),
            (
                "https://exemple.org/qsp",
                "https://exemple.org/qsp/agent-config",
            ),
            (
                "https://exemple.org/qsp/",
                "https://exemple.org/qsp/agent-config",
            ),
        ] {
            assert_eq!(agent_config_url(&url(input)).as_str(), expected);
        }
    }

    #[test]
    fn a_relative_url_takes_the_scheme_host_and_port_of_the_server() {
        let json = r#"{"signaling-server": [{"url": "/signaling/server/session"}]}"#;
        assert_eq!(
            resolve(json, "https://qspradio.top/agent-config").unwrap(),
            vec!["wss://qspradio.top/signaling/server/session"]
        );
        assert_eq!(
            resolve(json, "http://host:8080/agent-config").unwrap(),
            vec!["ws://host:8080/signaling/server/session"]
        );
    }

    #[test]
    fn an_absolute_websocket_url_is_kept() {
        let json = r#"{"signaling-server": [{"url": "wss://other.example/s"},
            {"url": "ws://10.0.0.1:7080/server/session"}]}"#;
        assert_eq!(
            resolve(json, "https://qspradio.top/agent-config").unwrap(),
            vec!["wss://other.example/s", "ws://10.0.0.1:7080/server/session"]
        );
    }

    #[test]
    fn an_entry_with_another_scheme_is_dropped() {
        let json = r#"{"signaling-server": [{"url": "https://x/s"},
            {"url": "/signaling/server/session"}]}"#;
        assert_eq!(
            resolve(json, "https://qspradio.top/agent-config").unwrap(),
            vec!["wss://qspradio.top/signaling/server/session"]
        );
    }

    #[test]
    fn duplicates_are_merged() {
        let json = r#"{"signaling-server": [{"url": "/signaling/server/session"},
            {"url": "wss://other.example/s"},
            {"url": "wss://qspradio.top/signaling/server/session"}]}"#;
        assert_eq!(
            resolve(json, "https://qspradio.top/agent-config").unwrap(),
            vec![
                "wss://qspradio.top/signaling/server/session",
                "wss://other.example/s"
            ]
        );
    }

    #[test]
    fn no_usable_entry_is_an_error() {
        for json in [
            r#"{"signaling-server": []}"#,
            r#"{}"#,
            r#"{"signaling-server": [{"url": "https://x/s"}]}"#,
        ] {
            assert!(matches!(
                resolve(json, "https://qspradio.top/agent-config"),
                Err(AgentConfigError::NoSignalingServer)
            ));
        }
    }

    #[test]
    fn unknown_keys_are_ignored() {
        let config = config(r#"{"future": 1, "signaling-server": [{"url": "/s", "weight": 2}]}"#);
        assert_eq!(config.signaling_servers.len(), 1);
    }

    #[test]
    fn the_cause_of_an_invalid_document_is_logged_once() {
        let cause = serde_json::from_str::<AgentConfig>("nope").unwrap_err();
        let text = error_chain(&AgentConfigError::from(cause));
        assert!(
            text.starts_with("invalid /agent-config document: "),
            "{text}"
        );
        assert_eq!(text.matches("expected").count(), 1, "{text}");
    }

    #[test]
    fn the_error_chain_lists_the_causes() {
        #[derive(thiserror::Error, Debug)]
        #[error("outer")]
        struct Outer(#[source] Inner);
        #[derive(thiserror::Error, Debug)]
        #[error("inner")]
        struct Inner;
        assert_eq!(error_chain(&Outer(Inner)), "outer: inner");
    }

    fn ok_json(content_type: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            content_type,
            body.len(),
            body
        )
    }

    const CONFIG: &str = r#"{"signaling-server":[{"url":"/signaling/server/session"}]}"#;

    #[tokio::test]
    async fn the_urls_listed_by_the_server_are_returned() {
        let server = start_http(vec![("/agent-config", ok_json("application/json", CONFIG))]).await;
        let urls = fetch_signaling_urls(&http_client().unwrap(), &server)
            .await
            .unwrap();
        let expected = format!(
            "ws://127.0.0.1:{}/signaling/server/session",
            server.port().unwrap()
        );
        assert_eq!(urls, vec![url(&expected)]);
    }

    #[tokio::test]
    async fn a_redirect_is_followed_and_relative_urls_use_the_final_address() {
        let b = start_http(vec![("/agent-config", ok_json("application/json", CONFIG))]).await;
        let redirect = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{}/agent-config\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            b.port().unwrap()
        );
        let a = start_http(vec![("/agent-config", redirect)]).await;
        let urls = fetch_signaling_urls(&http_client().unwrap(), &a)
            .await
            .unwrap();
        let expected = format!(
            "ws://127.0.0.1:{}/signaling/server/session",
            b.port().unwrap()
        );
        assert_eq!(urls, vec![url(&expected)]);
    }

    #[tokio::test]
    async fn an_http_error_is_reported() {
        let server = start_http(vec![]).await;
        let result = fetch_signaling_urls(&http_client().unwrap(), &server).await;
        assert!(matches!(result, Err(AgentConfigError::Status(404))));
    }

    #[tokio::test]
    async fn an_html_page_is_invalid_json() {
        let html = "<!doctype html><html><body>Hello</body></html>";
        let server = start_http(vec![("/agent-config", ok_json("text/html", html))]).await;
        let result = fetch_signaling_urls(&http_client().unwrap(), &server).await;
        assert!(matches!(result, Err(AgentConfigError::InvalidJson(_))));
    }

    #[tokio::test]
    async fn the_content_type_is_not_checked() {
        let server = start_http(vec![(
            "/agent-config",
            ok_json("application/octet-stream", CONFIG),
        )])
        .await;
        assert!(fetch_signaling_urls(&http_client().unwrap(), &server)
            .await
            .is_ok());
    }

    fn raw(headers: &str, body: &str) -> String {
        format!("HTTP/1.1 200 OK\r\n{headers}Connection: close\r\n\r\n{body}")
    }

    fn padded(len: usize) -> String {
        // valid JSON of exactly `len` bytes
        let head = r#"{"signaling-server":[{"url":"/s"}],"pad":""#;
        let tail = r#""}"#;
        format!("{head}{}{tail}", "a".repeat(len - head.len() - tail.len()))
    }

    #[tokio::test]
    async fn a_document_just_under_the_limit_is_accepted() {
        let body = padded(MAX_RESPONSE_BYTES);
        let with_length = start_http(vec![(
            "/agent-config",
            raw(&format!("Content-Length: {}\r\n", body.len()), &body),
        )])
        .await;
        assert!(fetch_signaling_urls(&http_client().unwrap(), &with_length)
            .await
            .is_ok());
        let without_length = start_http(vec![("/agent-config", raw("", &body))]).await;
        assert!(
            fetch_signaling_urls(&http_client().unwrap(), &without_length)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn a_document_over_the_limit_is_refused() {
        let body = padded(MAX_RESPONSE_BYTES + 1);
        let with_length = start_http(vec![(
            "/agent-config",
            raw(&format!("Content-Length: {}\r\n", body.len()), &body),
        )])
        .await;
        let result = fetch_signaling_urls(&http_client().unwrap(), &with_length).await;
        assert!(matches!(result, Err(AgentConfigError::TooLarge)));
        let without_length = start_http(vec![("/agent-config", raw("", &body))]).await;
        let result = fetch_signaling_urls(&http_client().unwrap(), &without_length).await;
        assert!(matches!(result, Err(AgentConfigError::TooLarge)));
    }

    #[test]
    fn only_an_https_to_non_https_redirect_is_a_downgrade() {
        let d = |a, b| is_downgrade(&url(a), &url(b));
        assert!(d("https://a/x", "http://b/x"));
        assert!(!d("https://a/x", "https://b/x"));
        assert!(!d("http://a/x", "http://b/x"));
        assert!(!d("http://a/x", "https://b/x"));
    }

    #[test]
    fn an_entry_without_url_is_skipped() {
        assert_eq!(
            resolve(
                r#"{"signaling-server": [{"weight":2},{"url":"/signaling/server/session"}]}"#,
                "https://qspradio.top/agent-config"
            )
            .unwrap(),
            vec!["wss://qspradio.top/signaling/server/session"]
        );
        assert!(matches!(
            resolve(
                r#"{"signaling-server": [{"weight":2}]}"#,
                "https://qspradio.top/agent-config"
            ),
            Err(AgentConfigError::NoSignalingServer)
        ));
    }
}
