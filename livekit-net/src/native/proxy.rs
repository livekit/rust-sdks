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

/// Map a tungstenite error from a WS handshake to a [`TransportError`].
///
/// When the server returns an HTTP error response during the upgrade (e.g. 404
/// on the /rtc endpoint), tungstenite surfaces it as `Error::Http(response)`.
/// We extract the status code and return `TransportError::Http { status }` so
/// callers can distinguish HTTP error codes (403, 404) from network errors.
fn map_ws_err(e: tokio_tungstenite::tungstenite::Error) -> TransportError {
    use tokio_tungstenite::tungstenite::Error;
    match e {
        Error::Http(resp) => TransportError::Http { status: resp.status().as_u16() },
        other => TransportError::Connection(other.to_string()),
    }
}

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream as TokioTcpStream,
};

use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

#[cfg(feature = "rustls-tls-native-roots")]
use std::sync::Arc;
#[cfg(feature = "rustls-tls-native-roots")]
use tokio_rustls::rustls;

use tokio::net::TcpStream;

#[cfg(feature = "rustls-tls-native-roots")]
fn rustls_config(include_bundled_roots: bool) -> Result<Arc<rustls::ClientConfig>, TransportError> {
    let mut root_store = rustls::RootCertStore::empty();
    let native_certs = rustls_native_certs::load_native_certs();
    if !native_certs.errors.is_empty() {
        log::warn!("Native root CA certificate loading errors: {:?}", native_certs.errors);
    }
    if native_certs.certs.is_empty() && !include_bundled_roots {
        return Err(TransportError::Connection(format!(
            "Could not load any native root certificates: {:?}",
            native_certs.errors
        )));
    }
    root_store.add_parsable_certificates(native_certs.certs);
    #[cfg(feature = "rustls-tls-webpki-roots")]
    if include_bundled_roots {
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }

    // Cargo can enable AWS-LC through an unrelated dependency. Pick the
    // transport's ring provider locally if the application has no default.
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()));
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| TransportError::Connection(error.to_string()))?
        .with_root_certificates(root_store)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

async fn connect_direct(
    request: http::Request<()>,
    url: &url::Url,
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, TransportError> {
    #[cfg(all(
        feature = "rustls-tls-native-roots",
        not(any(feature = "native-tls", feature = "native-tls-vendored"))
    ))]
    if url.scheme() == "wss" {
        let config = rustls_config(cfg!(feature = "rustls-tls-webpki-roots"))?;
        let connector = tokio_tungstenite::Connector::Rustls(config);
        return tokio_tungstenite::connect_async_tls_with_config(
            request,
            None,
            false,
            Some(connector),
        )
        .await
        .map(|(stream, _)| stream)
        .map_err(map_ws_err);
    }
    let _ = url;
    tokio_tungstenite::connect_async(request).await.map(|(stream, _)| stream).map_err(map_ws_err)
}

pub(super) async fn connect_ws(
    request: http::Request<()>,
    url: &url::Url,
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, TransportError> {
    // Check for HTTP_PROXY or HTTPS_PROXY environment variables
    let proxy_env = if url.scheme() == "wss" {
        env::var("HTTPS_PROXY").or_else(|_| env::var("https_proxy"))
    } else {
        env::var("HTTP_PROXY").or_else(|_| env::var("http_proxy"))
    };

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
            let proxy_addr = format!("{}:{}", proxy_host, proxy_port);

            let mut proxy_stream = TokioTcpStream::connect(proxy_addr)
                .await
                .map_err(|e| TransportError::Connection(e.to_string()))?;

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
                    use rustls::pki_types::ServerName;
                    use tokio_rustls::TlsConnector;

                    let tls_config = rustls_config(false)?;
                    let server_name = ServerName::try_from(host.to_owned()).map_err(|_| {
                        TransportError::Connection(format!("Invalid DNS name: {}", host))
                    })?;

                    let connector = TlsConnector::from(tls_config);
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
