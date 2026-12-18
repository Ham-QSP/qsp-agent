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
use tracing::warn;
use url::Url;

#[derive(Deserialize, Debug, Default)]
pub struct AgentConfig {
    #[serde(rename = "signaling-server", default)]
    pub signaling_servers: Vec<SignalingServerEntry>,
}

#[derive(Deserialize, Debug)]
pub struct SignalingServerEntry {
    pub url: String,
}

#[derive(thiserror::Error, Debug)]
pub enum AgentConfigError {
    #[error("unexpected HTTP status {0}")]
    Status(u16),
    #[error("invalid /agent-config document: {0}")]
    InvalidJson(#[from] serde_json::Error),
    #[error("/agent-config lists no usable signaling server")]
    NoSignalingServer,
}

/// URL of `/agent-config` for a server URL (appended to the path, which may be a prefix).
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
        // An absolute URL must already be ws/wss; a relative one takes the scheme of the base
        // (https -> wss, http -> ws).
        let absolute = Url::parse(&entry.url).is_ok();
        let mut url = match base.join(&entry.url) {
            Ok(url) => url,
            Err(e) => {
                warn!("Ignoring the signaling URL '{}': {}", entry.url, e);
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
                    entry.url, other
                );
                continue;
            }
        };
        if url.set_scheme(&scheme).is_err() {
            warn!("Ignoring the signaling URL '{}'", entry.url);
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

#[cfg(test)]
mod tests {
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
}
