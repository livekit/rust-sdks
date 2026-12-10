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

//! TLS for a direct `wss` connect that the SDK runs itself, so that a fresh connection and one
//! opened ahead of time get the same backend, roots and server name from one place.
//!
//! Only when `rustls-tls-native-roots` is the TLS feature, which needs no dependency beyond the
//! ones that feature already brings. With any other TLS feature, [`ENABLED`] is `false`: a fresh
//! connect leaves TLS to `tokio-tungstenite` as before, and a `wss` connection is not prepared.

use tokio::net::TcpStream;
use tokio_tungstenite::MaybeTlsStream;

pub(super) type Stream = MaybeTlsStream<TcpStream>;

#[cfg(all(
    feature = "rustls-tls-native-roots",
    not(any(
        feature = "native-tls",
        feature = "native-tls-vendored",
        feature = "rustls-tls-webpki-roots"
    ))
))]
mod imp {
    use std::sync::Arc;
    #[cfg(test)]
    use std::sync::OnceLock;

    use tokio_rustls::{
        rustls::{
            crypto::{ring, CryptoProvider},
            pki_types::ServerName,
            ClientConfig, RootCertStore,
        },
        TlsConnector,
    };
    use tokio_tungstenite::MaybeTlsStream;

    use super::{super::direct::connect_tcp, Stream};
    use crate::TransportError;

    pub(in super::super) const ENABLED: bool = true;

    /// Opens TCP and TLS to `host`, as [`url::Url::host_str`] gives it, and `port`. Loads the
    /// root store while TCP connects, on the first call only.
    pub(in super::super) async fn connect(host: &str, port: u16) -> Result<Stream, TransportError> {
        let (socket, config) = tokio::try_join!(connect_tcp(host, port), config())?;
        // As `tokio-tungstenite` does for rustls: the server name of an IPv6 literal has no
        // brackets.
        let domain = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
        let name = ServerName::try_from(domain.to_owned())
            .map_err(|_| TransportError::Connection(format!("invalid DNS name: {host}")))?;
        let stream = TlsConnector::from(config)
            .connect(name, socket)
            .await
            .map_err(|e| TransportError::Connection(format!("TLS error: {e}")))?;
        Ok(MaybeTlsStream::Rustls(stream))
    }

    /// The client configuration, built once per process.
    // ponytail: a root added to the system store later is not seen until the process restarts,
    // as with the reqwest client. Rebuild on a schedule if that matters.
    async fn config() -> Result<Arc<ClientConfig>, TransportError> {
        static CONFIG: tokio::sync::OnceCell<Arc<ClientConfig>> =
            tokio::sync::OnceCell::const_new();
        let built = || async {
            tokio::task::spawn_blocking(build)
                .await
                .map_err(|e| TransportError::Connection(format!("TLS setup failed: {e}")))?
        };
        CONFIG.get_or_try_init(built).await.cloned()
    }

    /// The configuration `tokio-tungstenite` builds for `rustls-tls-native-roots`, with the
    /// provider reqwest picks: the process default when one is installed, otherwise ring. This
    /// never installs a process default, and never panics on an ambiguous provider.
    fn build() -> Result<Arc<ClientConfig>, TransportError> {
        let native = rustls_native_certs::load_native_certs();
        if native.certs.is_empty() {
            return Err(TransportError::Connection(format!(
                "no native root CA certificates found: {:?}",
                native.errors
            )));
        }
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(native.certs);
        #[cfg(test)]
        roots.add(test_identity().cert.der().clone()).expect("the test certificate parses");

        let provider = CryptoProvider::get_default()
            .cloned()
            .unwrap_or_else(|| Arc::new(ring::default_provider()));
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| TransportError::Connection(format!("TLS setup failed: {e}")))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Arc::new(config))
    }

    /// A self-signed certificate for `localhost`, `127.0.0.1` and `::1`. The client of a test
    /// build trusts it.
    #[cfg(test)]
    fn test_identity() -> &'static rcgen::CertifiedKey<rcgen::KeyPair> {
        static IDENTITY: OnceLock<rcgen::CertifiedKey<rcgen::KeyPair>> = OnceLock::new();
        IDENTITY.get_or_init(|| {
            let names = ["localhost", "127.0.0.1", "::1"].map(String::from);
            rcgen::generate_simple_self_signed(names).expect("a test certificate")
        })
    }

    /// A TLS server with [`test_identity`]. As any rustls server, it sends two TLS 1.3 session
    /// tickets after the handshake.
    #[cfg(test)]
    fn test_acceptor() -> tokio_rustls::TlsAcceptor {
        use tokio_rustls::rustls::{pki_types::PrivatePkcs8KeyDer, ServerConfig};

        let identity = test_identity();
        let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
        let config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
            .with_safe_default_protocol_versions()
            .and_then(|builder| {
                builder
                    .with_no_client_auth()
                    .with_single_cert(vec![identity.cert.der().clone()], key.into())
            })
            .expect("a test server configuration");
        Arc::new(config).into()
    }

    /// The `wss` connects of the built-in transport against a loopback TLS server.
    #[cfg(test)]
    mod tests {
        use std::{
            sync::{atomic::AtomicUsize, Arc},
            time::{Duration, Instant},
        };

        use tokio::{io::AsyncWriteExt, net::TcpListener};

        use super::{super::super::prepared::tests::*, test_acceptor};
        use crate::TransportError;

        /// A session ticket that arrives after the handshake leaves the connection idle, so the
        /// connect takes it: one TCP connection and one upgrade.
        #[tokio::test]
        async fn a_session_ticket_leaves_the_prepared_connection_idle() {
            let _slot = exclusive().await;
            let (listener, port) = bind("127.0.0.1").await.unwrap();
            let url = url("wss", "127.0.0.1", port);
            let accepting = async { test_acceptor().accept(listener.accept().await?.0).await };
            let (prepared, tls) = tokio::join!(prepare(&url), accepting);
            prepared.unwrap();
            let mut tls = tls.unwrap();
            tls.flush().await.unwrap();
            tokio::time::sleep(PATIENCE / 3).await;

            let upgrades = Arc::new(AtomicUsize::new(0));
            let server = tokio::spawn(answer(tls, Arc::clone(&upgrades)));
            connect(&url, 5000).await.unwrap();
            server.await.unwrap();

            assert!(no_other_connection(&listener).await, "the connect opened its own connection");
            assert_eq!(upgrades.load(std::sync::atomic::Ordering::SeqCst), 1);
        }

        /// The server name that a fresh and a prepared `wss` connect send, for a DNS name and for
        /// an IPv6 literal, which the URL brackets and TLS must not.
        #[tokio::test]
        async fn fresh_and_prepared_wss_send_the_same_server_name() {
            let _slot = exclusive().await;
            for (ip, host, expected) in
                [("127.0.0.1", "localhost", Some("localhost")), ("::1", "[::1]", None)]
            {
                let Ok((listener, port)) = bind(ip).await else {
                    eprintln!("skipped {host}: cannot listen on {ip}");
                    continue;
                };
                let url = url("wss", host, port);
                let server_name = |listener: TcpListener| async move {
                    let socket = listener.accept().await.unwrap().0;
                    let tls = test_acceptor().accept(socket).await.unwrap();
                    let name = tls.get_ref().1.server_name().map(str::to_owned);
                    (listener, tls, name)
                };

                crate::cancel_prepared_ws_connection();
                let fresh = tokio::spawn(async move {
                    let (listener, tls, name) = server_name(listener).await;
                    answer(tls, Arc::default()).await;
                    (listener, name)
                });
                connect(&url, 5000).await.unwrap_or_else(|e| panic!("fresh {host}: {e}"));
                let (listener, fresh) = fresh.await.unwrap();

                let (result, (listener, tls, prepared)) =
                    tokio::join!(prepare(&url), server_name(listener));
                result.unwrap_or_else(|e| panic!("prepare {host}: {e}"));
                let server = tokio::spawn(answer(tls, Arc::default()));
                connect(&url, 5000).await.unwrap_or_else(|e| panic!("prepared {host}: {e}"));
                server.await.unwrap();

                assert_eq!(fresh.as_deref(), expected, "{host}");
                assert_eq!(prepared.as_deref(), expected, "{host}");
                assert!(no_other_connection(&listener).await, "{host}");
            }
        }

        /// A TLS handshake that the server never answers ends the prepare at its deadline.
        #[tokio::test]
        async fn a_stalled_tls_open_ends_at_the_deadline() {
            let _slot = exclusive().await;
            let (_listener, port) = bind("127.0.0.1").await.unwrap();
            let started = Instant::now();

            let result = crate::native::prepared::SLOT
                .prepare(&url("wss", "127.0.0.1", port), Duration::from_millis(100))
                .await;

            assert!(matches!(result, Err(TransportError::Timeout)), "{result:?}");
            assert!(started.elapsed() < Duration::from_secs(2));
        }
    }
}

#[cfg(not(all(
    feature = "rustls-tls-native-roots",
    not(any(
        feature = "native-tls",
        feature = "native-tls-vendored",
        feature = "rustls-tls-webpki-roots"
    ))
)))]
mod imp {
    use super::Stream;
    use crate::TransportError;

    pub(in super::super) const ENABLED: bool = false;

    pub(in super::super) async fn connect(
        _host: &str,
        _port: u16,
    ) -> Result<Stream, TransportError> {
        Err(TransportError::Connection("TLS is left to tokio-tungstenite in this build".into()))
    }
}

pub(super) use imp::{connect, ENABLED};
