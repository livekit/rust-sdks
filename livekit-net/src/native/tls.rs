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

//! TLS for a prepared `wss` connection. A fresh connect keeps the TLS of `tokio-tungstenite`.
//!
//! Only when `rustls-tls-native-roots` is the only TLS feature of this crate, which needs no
//! dependency beyond the ones that feature already brings, and `tokio-tungstenite` did not
//! resolve native-tls. Otherwise [`ENABLED`] is `false` and a `wss` connection is not prepared.
//! See [`crate::WsPreparation::open`].

use tokio::net::TcpStream;
use tokio_tungstenite::MaybeTlsStream;

pub(super) type Stream = MaybeTlsStream<TcpStream>;

/// Whether `tokio-tungstenite` resolved native-tls. `cfg` cannot see the features of a
/// dependency, so this probes for the variant: present, `NativeTls` is a zero-sized constructor,
/// otherwise it is the `u8` below.
#[cfg(any(
    feature = "native-tls",
    feature = "native-tls-vendored",
    all(feature = "rustls-tls-native-roots", not(feature = "rustls-tls-webpki-roots"))
))]
const NATIVE_TLS: bool = {
    #[allow(non_upper_case_globals, dead_code)]
    const NativeTls: u8 = 0;
    {
        #[allow(unused_imports)]
        use tokio_tungstenite::Connector::*;
        core::mem::size_of_val(&NativeTls) == 0
    }
};

#[cfg(any(feature = "native-tls", feature = "native-tls-vendored"))]
const _: () = assert!(NATIVE_TLS, "the probe missed native-tls in tokio-tungstenite");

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

    /// `false` when `tokio-tungstenite` resolved native-tls, which its connect picks over rustls.
    pub(in super::super) const ENABLED: bool = !super::NATIVE_TLS;

    /// The crypto provider that a prepared connection was built with.
    #[derive(Debug)]
    pub(in super::super) enum Provider {
        /// The process default, compared by identity.
        Default(Arc<CryptoProvider>),
        /// ring, while the process had no default.
        Fallback,
    }

    impl Provider {
        /// Whether the process would still build the connection with this provider: a
        /// default installed since the preparation can restrict what a connect accepts.
        pub(in super::super) fn is_current(&self) -> bool {
            match (self, CryptoProvider::get_default()) {
                (Self::Default(used), Some(now)) => Arc::ptr_eq(used, now),
                (Self::Fallback, None) => true,
                _ => false,
            }
        }
    }

    /// Opens TCP and TLS to `host`, as [`url::Url::host_str`] gives it, and `port`. Builds the
    /// client configuration while TCP connects.
    pub(in super::super) async fn connect(
        host: &str,
        port: u16,
    ) -> Result<(Stream, Provider), TransportError> {
        let (socket, (config, provider)) = tokio::try_join!(connect_tcp(host, port), config())?;
        // As `tokio-tungstenite` does for rustls: the server name of an IPv6 literal has no
        // brackets.
        let domain = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
        let name = ServerName::try_from(domain.to_owned())
            .map_err(|_| TransportError::Connection(format!("invalid DNS name: {host}")))?;
        let stream = TlsConnector::from(config)
            .connect(name, socket)
            .await
            .map_err(|e| TransportError::Connection(format!("TLS error: {e}")))?;
        Ok((MaybeTlsStream::Rustls(stream), provider))
    }

    /// A client configuration for one preparation, built off the executor, as
    /// `tokio-tungstenite` builds one for each connect. Not cached: the native roots and the
    /// process provider are read at each preparation.
    async fn config() -> Result<(Arc<ClientConfig>, Provider), TransportError> {
        tokio::task::spawn_blocking(build)
            .await
            .map_err(|e| TransportError::Connection(format!("TLS setup failed: {e}")))?
    }

    /// The configuration `tokio-tungstenite` builds for `rustls-tls-native-roots`, with the
    /// provider reqwest picks: the process default when one is installed, otherwise ring. This
    /// never installs a process default, and never panics on an ambiguous provider.
    fn build() -> Result<(Arc<ClientConfig>, Provider), TransportError> {
        let (crypto, provider) = match CryptoProvider::get_default() {
            Some(default) => (Arc::clone(default), Provider::Default(Arc::clone(default))),
            None => (Arc::new(ring::default_provider()), Provider::Fallback),
        };
        let config = ClientConfig::builder_with_provider(crypto)
            .with_safe_default_protocol_versions()
            .map_err(|e| TransportError::Connection(format!("TLS setup failed: {e}")))?
            .with_root_certificates(roots()?)
            .with_no_client_auth();
        Ok((Arc::new(config), provider))
    }

    #[cfg(not(test))]
    fn roots() -> Result<RootCertStore, TransportError> {
        let native = rustls_native_certs::load_native_certs();
        if native.certs.is_empty() {
            return Err(TransportError::Connection(format!(
                "no native root CA certificates found: {:?}",
                native.errors
            )));
        }
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(native.certs);
        Ok(roots)
    }

    /// Only [`test_identity`], so the tests pass on a machine with an empty native store.
    #[cfg(test)]
    fn roots() -> Result<RootCertStore, TransportError> {
        let mut roots = RootCertStore::empty();
        roots.add(test_identity().cert.der().clone()).expect("the test certificate parses");
        Ok(roots)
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
    fn test_server_config() -> Arc<tokio_rustls::rustls::ServerConfig> {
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
        Arc::new(config)
    }

    /// The `wss` connects of the built-in transport against a loopback TLS server.
    #[cfg(test)]
    mod tests {
        use std::{
            sync::{atomic::AtomicUsize, Arc},
            time::{Duration, Instant},
        };

        use tokio::io::AsyncWriteExt;

        use tokio_rustls::TlsAcceptor;

        use super::{super::super::prepared::tests::*, test_server_config};
        use crate::TransportError;

        /// A session ticket that arrives after the handshake leaves the connection idle, so the
        /// connect takes it: one TCP connection and one upgrade.
        #[tokio::test]
        async fn a_session_ticket_leaves_the_prepared_connection_idle() {
            const { assert!(super::ENABLED, "the probe found native-tls in tokio-tungstenite") };
            let _slot = exclusive().await;
            let (listener, port) = bind("127.0.0.1").await.unwrap();
            let url = url("wss", "127.0.0.1", port);
            let accepting = async {
                TlsAcceptor::from(test_server_config()).accept(accept(&listener).await).await
            };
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

        /// A TLS handshake that the server never answers ends the prepare at its deadline.
        #[tokio::test]
        async fn a_stalled_tls_open_ends_at_the_deadline() {
            let _slot = exclusive().await;
            let (_listener, port) = bind("127.0.0.1").await.unwrap();
            let started = Instant::now();

            let result =
                prepare_for(&url("wss", "127.0.0.1", port), Duration::from_millis(100)).await;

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

    /// No prepared connection has TLS in this build.
    #[derive(Debug)]
    pub(in super::super) enum Provider {}

    impl Provider {
        pub(in super::super) fn is_current(&self) -> bool {
            match *self {}
        }
    }

    pub(in super::super) async fn connect(
        _host: &str,
        _port: u16,
    ) -> Result<(Stream, Provider), TransportError> {
        Err(TransportError::Connection("TLS is left to tokio-tungstenite in this build".into()))
    }
}

pub(super) use imp::{connect, Provider, ENABLED};
