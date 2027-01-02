// Copyright 2026 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::TransportError;

use std::env;
use std::net::IpAddr;

/// Map a tungstenite error from a WS handshake to a [`TransportError`].
///
/// When the server returns an HTTP error response during the upgrade (e.g. 404
/// on the /rtc endpoint), tungstenite surfaces it as `Error::Http(response)`.
/// We extract the status code and return `TransportError::Http { status }` so
/// callers can distinguish HTTP error codes (403, 404) from network errors.
pub(super) fn map_ws_err(e: tokio_tungstenite::tungstenite::Error) -> TransportError {
    use tokio_tungstenite::tungstenite::Error;
    match e {
        Error::Http(resp) => TransportError::Http { status: resp.status().as_u16() },
        other => TransportError::Connection(other.to_string()),
    }
}

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::direct::{connect_direct, connect_tcp};

use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use tokio::net::TcpStream;

/// The proxy for `url` from `HTTPS_PROXY` or `HTTP_PROXY`, unless `NO_PROXY` lists its host. An
/// empty value means no proxy.
pub(super) fn proxy_env(url: &url::Url) -> Result<String, env::VarError> {
    // ponytail: the unit tests stay on the direct route without changing the environment of
    // their shared process; tests/prepared_proxy.rs covers the variables.
    if cfg!(test) {
        return Err(env::VarError::NotPresent);
    }
    // Hosts listed in NO_PROXY connect directly, as reqwest already does for HTTP.
    if bypasses_proxy(url) {
        return Err(env::VarError::NotPresent);
    }
    // Check for HTTP_PROXY or HTTPS_PROXY environment variables
    if url.scheme() == "wss" {
        env::var("HTTPS_PROXY").or_else(|_| env::var("https_proxy"))
    } else {
        env::var("HTTP_PROXY").or_else(|_| env::var("http_proxy"))
    }
}

/// Connects through the proxy in `proxy_env`, which [`proxy_env`] read for this connect, or
/// directly when there is none.
pub(super) async fn connect_ws(
    request: http::Request<()>,
    url: &url::Url,
    proxy_env: Result<String, env::VarError>,
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, TransportError> {
    // Connect directly or through proxy
    let ws_stream = if let Ok(proxy_url) = proxy_env {
        if !proxy_url.is_empty() {
            let proxy_url = url::Url::parse(&proxy_url)
                .map_err(|e| TransportError::Connection(format!("Invalid proxy URL: {}", e)))?;
            log::info!("Using proxy: {}", crate::redact_url(&proxy_url));

            let host = url
                .host_str()
                .ok_or_else(|| TransportError::Connection("Target URL has no host".into()))?;

            let port = url.port_or_known_default().ok_or_else(|| {
                TransportError::Connection(
                    "Target URL has no port and no default for scheme".into(),
                )
            })?;

            let proxy_host = proxy_url
                .host_str()
                .ok_or_else(|| TransportError::Connection("Proxy URL has no host".into()))?;

            let proxy_port = proxy_url.port_or_known_default().unwrap_or(80);

            let mut proxy_stream = connect_tcp(proxy_host, proxy_port).await?;

            let mut proxy_auth_header = None;
            if let Some(password) = proxy_url.password() {
                use base64::Engine as _;
                let auth = format!("{}:{}", proxy_url.username(), password);
                let auth =
                    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(auth));
                proxy_auth_header = Some(auth);
            }

            // Send CONNECT request
            let target = format!("{}:{}", host, port);
            let mut connect_req = format!("CONNECT {} HTTP/1.1\r\nHost: {}\r\n", target, target);

            // Add proxy authorization if needed
            if let Some(auth) = proxy_auth_header {
                connect_req.push_str(&format!("Proxy-Authorization: {}\r\n", auth));
            }

            // Finalize request
            connect_req.push_str("\r\n");

            log::debug!("Sending CONNECT request to proxy");
            proxy_stream
                .write_all(connect_req.as_bytes())
                .await
                .map_err(|e| TransportError::Connection(e.to_string()))?;

            // Read and parse response
            let mut response = Vec::new();
            let mut buf = [0u8; 4096];
            let mut headers_complete = false;

            while !headers_complete {
                let n = proxy_stream
                    .read(&mut buf)
                    .await
                    .map_err(|e| TransportError::Connection(e.to_string()))?;
                if n == 0 {
                    return Err(TransportError::Connection(
                        "Proxy connection closed while reading response".into(),
                    ));
                }

                response.extend_from_slice(&buf[..n]);

                // Check if we've received the end of headers (double CRLF)
                if response.windows(4).any(|w| w == b"\r\n\r\n") {
                    headers_complete = true;
                }
            }

            // Parse status line
            let response_str = String::from_utf8_lossy(&response);
            let status_line = response_str
                .lines()
                .next()
                .ok_or_else(|| TransportError::Connection("Invalid proxy response".into()))?;

            // Check status code
            if !status_line.contains("200") {
                return Err(TransportError::Connection(format!(
                    "Proxy connection failed: {}",
                    status_line
                )));
            }

            log::debug!("Proxy connection established to {}", target);

            // Create MaybeTlsStream based on original URL scheme
            let stream = if url.scheme() == "wss" {
                // Only enable proxy TLS support when rustls-tls-native-roots is enabled
                #[cfg(feature = "rustls-tls-native-roots")]
                {
                    // For WSS, we need to establish TLS over the proxy connection
                    use std::sync::Arc;
                    use tokio_rustls::{
                        rustls::{self, pki_types::ServerName},
                        TlsConnector,
                    };

                    // Load native root certificates
                    let mut root_store = rustls::RootCertStore::empty();
                    let cert_result = rustls_native_certs::load_native_certs();
                    if !cert_result.errors.is_empty() {
                        log::warn!(
                            "Native root CA certificate loading errors: {:?}",
                            cert_result.errors
                        );
                    }
                    if cert_result.certs.is_empty() {
                        return Err(TransportError::Connection(format!(
                            "Could not load any native root certificates: {:?}",
                            cert_result.errors
                        )));
                    }
                    let total = cert_result.certs.len();
                    let (added, ignored) = root_store.add_parsable_certificates(cert_result.certs);
                    log::debug!(
                        "Added {added}/{total} native root certificates ({ignored} ignored)"
                    );

                    let tls_config = rustls::ClientConfig::builder()
                        .with_root_certificates(root_store)
                        .with_no_client_auth();

                    let server_name = ServerName::try_from(host.to_owned()).map_err(|_| {
                        TransportError::Connection(format!("Invalid DNS name: {}", host))
                    })?;

                    let connector = TlsConnector::from(Arc::new(tls_config));
                    let tls_stream =
                        connector.connect(server_name, proxy_stream).await.map_err(|e| {
                            TransportError::Connection(format!("TLS connection error: {}", e))
                        })?;

                    MaybeTlsStream::Rustls(tls_stream)
                }

                #[cfg(not(feature = "rustls-tls-native-roots"))]
                {
                    // For non-rustls-tls-native-roots builds, don't support proxy for WSS
                    return Err(TransportError::Connection(
                        "WSS over proxy requires rustls-tls-native-roots feature".into(),
                    ));
                }
            } else {
                // For plain WS, just use the proxy stream directly
                MaybeTlsStream::Plain(proxy_stream)
            };

            // Now perform WebSocket handshake over the established connection
            let (ws_stream, _) = tokio_tungstenite::client_async_with_config(request, stream, None)
                .await
                .map_err(map_ws_err)?;
            ws_stream
        } else {
            // Proxy var is empty, connect directly
            connect_direct(request, url).await?
        }
    } else {
        // No proxy env var set, connect directly
        connect_direct(request, url).await?
    };

    Ok(ws_stream)
}

fn bypasses_proxy(url: &url::Url) -> bool {
    env::var("NO_PROXY").or_else(|_| env::var("no_proxy")).is_ok_and(|v| no_proxy_matches(&v, url))
}

/// Matches `url` against a NO_PROXY list: `*`, IP addresses, exact hosts and domain suffixes
/// (`example.com`, `.example.com`, `*.example.com`), each with an optional `:port`.
fn no_proxy_matches(no_proxy: &str, url: &url::Url) -> bool {
    let Some(host) = url.host_str() else { return false };
    let host = host.trim_start_matches('[').trim_end_matches(']').trim_end_matches('.');
    let host_ip = host.parse::<IpAddr>().ok();
    no_proxy.split(',').map(str::trim).filter(|e| !e.is_empty()).any(|entry| {
        let (name, port) = match entry.rsplit_once(':') {
            Some((name, port)) if !name.contains(':') || name.ends_with(']') => {
                // An entry with an invalid port must not match every port.
                let Ok(port) = port.parse::<u16>() else { return false };
                (name, Some(port))
            }
            _ => (entry, None),
        };
        if port.is_some_and(|p| url.port_or_known_default() != Some(p)) {
            return false;
        }
        if name == "*" {
            return true;
        }
        let name = name.trim_start_matches('[').trim_end_matches(']').trim_end_matches('.');
        // IPv6 has several spellings of one address, so compare parsed addresses.
        if let (Some(host_ip), Ok(ip)) = (host_ip, name.parse::<IpAddr>()) {
            return host_ip == ip;
        }
        let name = name.trim_start_matches("*.").trim_start_matches('.');
        host.eq_ignore_ascii_case(name)
            || host.len() > name.len()
                && host.as_bytes()[host.len() - name.len() - 1] == b'.'
                && host[host.len() - name.len()..].eq_ignore_ascii_case(name)
    })
}

#[cfg(test)]
mod tests {
    use super::no_proxy_matches;

    fn matches(no_proxy: &str, url: &str) -> bool {
        no_proxy_matches(no_proxy, &url::Url::parse(url).unwrap())
    }

    #[test]
    fn no_proxy_matching() {
        let url = "ws://livekit.default.svc:7880";
        assert!(matches(".svc,.cluster.local", url));
        assert!(matches("svc", url));
        assert!(matches("*.svc", url));
        assert!(matches("livekit.default.svc:7880", url));
        assert!(matches("*", url));
        assert!(!matches("livekit.default.svc:443", url));
        assert!(!matches("default", url));
        assert!(!matches("", url));
        assert!(!matches("example.com", "wss://notexample.com"));
        assert!(matches("example.com", "wss://EXAMPLE.com"));
        assert!(matches("127.0.0.1", "ws://127.0.0.1:7880"));
        assert!(matches("[::1]:7880", "ws://[::1]:7880"));
        assert!(matches("::1", "ws://[::1]:7880"));
        assert!(matches("0:0:0:0:0:0:0:1", "ws://[::1]:7880"));
        assert!(matches("*:443", "wss://example.com"));
        assert!(!matches("*:443", "ws://example.com"));
        assert!(!matches("*:65536", "wss://example.com"));
        assert!(!matches("example.com:65536", "wss://example.com"));
        assert!(matches(".cluster.local", "ws://livekit.cluster.local.:7880"));
    }
}
