pub(crate) mod assist_pipeline;
pub(crate) mod client;
pub(crate) mod conversation;
mod event_listener;
pub(crate) mod intent_recognition;
pub(crate) mod mock;
pub(crate) mod models;
mod templates;

use anyhow::{anyhow, bail, Context, Result};

pub use client::{HAClient, HomeAssistantClient};

pub(crate) use event_listener::{spawn_event_listener, CurrentStates};

pub use models::{NotifyEvent, Room};

pub fn init(url: String, token: String) -> HAClient {
    HAClient::new(url, token, 10, 5)
}

fn websocket_url(base: &str) -> Result<String> {
    let mut url = reqwest::Url::parse(base).context("Invalid HA URL")?;
    let scheme = match url.scheme() {
        "http" | "ws" => "ws",
        "https" | "wss" => "wss",
        _ => bail!("Unsupported HA URL scheme"),
    };
    url.set_scheme(scheme)
        .map_err(|_| anyhow!("Invalid HA URL scheme"))?;
    url.set_username("")
        .map_err(|_| anyhow!("Invalid HA URL authority"))?;
    url.set_password(None)
        .map_err(|_| anyhow!("Invalid HA URL authority"))?;
    url.set_path(&format!(
        "{}/api/websocket",
        url.path().trim_end_matches('/')
    ));
    url.set_query(None);
    url.set_fragment(None);
    Ok(url.into())
}

fn sanitized_websocket_connect_error(error: tungstenite::Error) -> anyhow::Error {
    match error {
        tungstenite::Error::Io(error) => {
            anyhow!("HA WebSocket connection failed ({:?})", error.kind())
        }
        tungstenite::Error::Http(response) => {
            anyhow!("HA WebSocket handshake returned {}", response.status())
        }
        tungstenite::Error::Tls(_) => anyhow!("HA WebSocket TLS handshake failed"),
        _ => anyhow!("HA WebSocket handshake failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websocket_url_preserves_the_host_and_proxy_path() -> Result<()> {
        for (base, expected) in [
            (
                "https://http-gateway.example:8443/http%2Fcore/",
                "wss://http-gateway.example:8443/http%2Fcore/api/websocket",
            ),
            ("http://[::1]:8123", "ws://[::1]:8123/api/websocket"),
            (
                "ws://user:password@home.local/core///?secret=query#fragment",
                "ws://home.local/core/api/websocket",
            ),
            (
                "wss://home.local/core",
                "wss://home.local/core/api/websocket",
            ),
        ] {
            assert_eq!(websocket_url(base)?, expected);
        }
        assert!(websocket_url("ftp://home.local").is_err());
        Ok(())
    }

    #[test]
    fn websocket_connect_diagnostics_omit_the_underlying_error_text() {
        let error = std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "ws://user:password@home.local/private-path?secret=query",
        );
        assert_eq!(
            format!("{:#}", sanitized_websocket_connect_error(error.into())),
            "HA WebSocket connection failed (ConnectionRefused)"
        );
    }
}
