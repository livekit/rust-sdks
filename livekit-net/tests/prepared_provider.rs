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

//! Its own binary, because it installs the process default crypto provider.
#![cfg(all(
    feature = "rustls-tls-native-roots",
    not(any(
        feature = "native-tls",
        feature = "native-tls-vendored",
        feature = "rustls-tls-webpki-roots"
    ))
))]

use std::{sync::Arc, time::Duration};

use base64::{engine::general_purpose::STANDARD, Engine};
use tokio::{
    io::AsyncReadExt,
    net::{TcpListener, TcpStream},
};
use tokio_rustls::{
    rustls::{
        crypto::{ring, CryptoProvider},
        pki_types::PrivatePkcs8KeyDer,
        CipherSuite, ServerConfig,
    },
    server::TlsStream,
    TlsAcceptor,
};

/// A provider installed between the prepare and the connect, which allows one cipher suite only:
/// the connect closes the prepared connection unwritten, and runs its own TLS with that suite.
#[tokio::test]
async fn a_provider_installed_after_the_prepare_discards_the_connection() {
    for name in ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy"] {
        std::env::remove_var(name);
    }
    let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).unwrap();
    // Both TLS paths read the machine's roots from this file in place of the platform store.
    let base64 = STANDARD.encode(identity.cert.der());
    let lines: Vec<&str> =
        base64.as_bytes().chunks(64).map(|line| std::str::from_utf8(line).unwrap()).collect();
    let pem =
        format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n", lines.join("\n"));
    let path =
        std::env::temp_dir().join(format!("livekit-net-provider-{}.pem", std::process::id()));
    std::fs::write(&path, pem).unwrap();
    std::env::set_var("SSL_CERT_FILE", &path);

    let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
    let server = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![identity.cert.der().clone()], key.into())
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(server));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("wss://127.0.0.1:{}/rtc", listener.local_addr().unwrap().port());
    let suite =
        |tls: &TlsStream<TcpStream>| tls.get_ref().1.negotiated_cipher_suite().unwrap().suite();

    let preparation = livekit_net::begin_ws_preparation();
    let (prepared, mut prepared_tls) =
        tokio::join!(preparation.open(&url), tls(&listener, &acceptor));
    prepared.unwrap();
    let only = CipherSuite::TLS13_CHACHA20_POLY1305_SHA256;
    assert_ne!(suite(&prepared_tls), only, "the prepare already used the restricted suite");

    let restricted = CryptoProvider {
        cipher_suites: vec![ring::cipher_suite::TLS13_CHACHA20_POLY1305_SHA256],
        ..ring::default_provider()
    };
    restricted.install_default().unwrap();

    let ws = livekit_net::ws_client().unwrap();
    let (connected, fresh) = tokio::join!(ws.connect(url, vec![], 5000), async {
        let fresh = tls(&listener, &acceptor).await;
        let fresh_suite = suite(&fresh);
        tokio_tungstenite::accept_async(fresh).await.unwrap();
        fresh_suite
    });

    assert!(connected.is_ok(), "{:?}", connected.err());
    assert_eq!(fresh, only);
    let mut byte = [0u8; 1];
    let read = tokio::time::timeout(Duration::from_secs(1), prepared_tls.read(&mut byte)).await;
    assert!(matches!(read, Ok(Ok(0) | Err(_))), "the prepared connection was used: {read:?}");
    let _ = std::fs::remove_file(path);
}

async fn tls(listener: &TcpListener, acceptor: &TlsAcceptor) -> TlsStream<TcpStream> {
    let accepted = tokio::time::timeout(Duration::from_secs(5), listener.accept()).await;
    let (socket, _) = accepted.expect("no connection within 5 s").unwrap();
    acceptor.accept(socket).await.unwrap()
}
