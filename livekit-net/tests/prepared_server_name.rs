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

//! Its own binary: each case runs in a child process that alone has the `SSL_CERT_FILE` the
//! fresh path reads, so no test changes the environment of a process.
#![cfg(all(
    feature = "native",
    feature = "rustls-tls-native-roots",
    not(any(
        feature = "native-tls",
        feature = "native-tls-vendored",
        feature = "rustls-tls-webpki-roots"
    ))
))]

use std::{process::Command, sync::Arc, time::Duration};

use tokio::{io::AsyncWriteExt, net::TcpListener};
use tokio_rustls::{
    rustls::{
        crypto::ring,
        pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
        server::Acceptor,
        ServerConfig,
    },
    LazyConfigAcceptor, TlsAcceptor,
};

/// The variable that names the key file of the test certificate in the child process.
const KEY_FILE: &str = "LIVEKIT_NET_TEST_KEY_FILE";

/// The server name that a fresh and a prepared `wss` connect send, for a DNS name and for an
/// IPv6 literal, which the URL brackets and TLS must not.
#[test]
fn fresh_and_prepared_wss_send_the_same_server_name() {
    run_in_child("server_names");
}

/// A server that closes the prepared `wss` connection between two `block_on` calls of a
/// current-thread runtime, with and without session tickets before the close: the connect polls
/// the take before the I/O driver records the close, and still opens a fresh connection. Also
/// when the driver recorded the tickets before the close.
#[test]
fn a_peer_close_between_two_block_on_calls_opens_a_fresh_wss_connection() {
    run_in_child("peer_close");
}

/// Runs the ignored test `name` in a child process that trusts a self-signed certificate
/// through `SSL_CERT_FILE`, which both the fresh and the prepared path read.
fn run_in_child(name: &str) {
    let names = ["localhost", "127.0.0.1", "::1"].map(String::from).to_vec();
    let identity = rcgen::generate_simple_self_signed(names).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
    std::fs::write(&cert, identity.cert.pem()).unwrap();
    std::fs::write(&key, identity.signing_key.serialize_pem()).unwrap();

    let output = Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--ignored", "--nocapture"])
        .env("SSL_CERT_FILE", &cert)
        .env(KEY_FILE, &key)
        .env_remove("HTTP_PROXY")
        .env_remove("http_proxy")
        .env_remove("HTTPS_PROXY")
        .env_remove("https_proxy")
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}{stderr}");
    assert!(stdout.contains("1 passed"), "the child ran no test: {stdout}{stderr}");
}

/// The server configuration of the child process, from the certificate and key that
/// [`run_in_child`] passes. Panics without them, so a wrong launch cannot pass.
fn server_config() -> ServerConfig {
    let var = |name| std::env::var_os(name).unwrap_or_else(|| panic!("{name} is not set"));
    let (cert, key) = (var("SSL_CERT_FILE"), var(KEY_FILE));
    let cert = CertificateDer::from_pem_slice(&std::fs::read(cert).unwrap()).unwrap();
    let key = PrivateKeyDer::from_pem_slice(&std::fs::read(key).unwrap()).unwrap();
    ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap()
}

#[test]
#[ignore = "the child process of a_peer_close_between_two_block_on_calls_opens_a_fresh_wss_connection"]
fn peer_close() {
    let server = server_config();
    let ws = livekit_net::ws_client().unwrap();
    for (tickets, driver_runs) in [(0, false), (2, false), (0, true), (2, true)] {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let mut config = server.clone();
        config.send_tls13_tickets = tickets;
        let acceptor = TlsAcceptor::from(Arc::new(config));

        let (listener, url, tls) = runtime.block_on(async {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let url = format!("wss://localhost:{}/rtc", listener.local_addr().unwrap().port());
            let accepting = async {
                let socket = accept(&listener).await.expect("no connection within 5 s");
                acceptor.accept(socket).await
            };
            let (prepared, tls) =
                tokio::join!(livekit_net::begin_ws_preparation().open(&url), accepting);
            prepared.unwrap_or_else(|e| panic!("prepare, {tickets} tickets, {driver_runs}: {e}"));
            let mut tls = tls.unwrap();
            tls.flush().await.unwrap();
            if driver_runs {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            (listener, url, tls)
        });
        drop(tls);
        std::thread::sleep(Duration::from_millis(50));

        runtime.block_on(async {
            let server = tokio::spawn(async move {
                let socket = accept(&listener).await.expect("the connect opened no connection");
                tokio_tungstenite::accept_async(acceptor.accept(socket).await.unwrap())
                    .await
                    .unwrap();
            });
            let connected = ws.connect(url, vec![], 5000).await;
            connected.unwrap_or_else(|e| panic!("connect, {tickets} tickets, {driver_runs}: {e}"));
            server.await.unwrap();
        });
    }
}

#[tokio::test]
#[ignore = "the child process of fresh_and_prepared_wss_send_the_same_server_name"]
async fn server_names() {
    let server = Arc::new(server_config());
    let ws = livekit_net::ws_client().unwrap();

    for (ip, host, expected) in
        [("127.0.0.1", "localhost", Some("localhost")), ("::1", "[::1]", None)]
    {
        let listener = match TcpListener::bind((ip, 0)).await {
            Ok(listener) => listener,
            Err(e) if ip == "::1" => {
                eprintln!("skipped {host}: cannot listen on {ip}: {e}");
                continue;
            }
            Err(e) => panic!("cannot listen on {ip}: {e}"),
        };
        let url = format!("wss://{host}:{}/rtc", listener.local_addr().unwrap().port());
        // Reads the server name of the next ClientHello, then answers the upgrade.
        let serve = |listener: TcpListener| {
            let server = Arc::clone(&server);
            tokio::spawn(async move {
                let socket = accept(&listener).await.expect("no connection within 5 s");
                let start = LazyConfigAcceptor::new(Acceptor::default(), socket).await.unwrap();
                let name = start.client_hello().server_name().map(str::to_owned);
                let tls = start.into_stream(server).await.unwrap();
                tokio_tungstenite::accept_async(tls).await.unwrap();
                (listener, name)
            })
        };

        livekit_net::cancel_prepared_ws_connection();
        let server = serve(listener);
        ws.connect(url.clone(), vec![], 5000).await.unwrap_or_else(|e| panic!("fresh {host}: {e}"));
        let (listener, fresh) = server.await.unwrap();

        let server = serve(listener);
        let prepared = livekit_net::begin_ws_preparation().open(&url).await;
        prepared.unwrap_or_else(|e| panic!("prepare {host}: {e}"));
        ws.connect(url, vec![], 5000).await.unwrap_or_else(|e| panic!("prepared {host}: {e}"));
        let (listener, prepared) = server.await.unwrap();

        assert_eq!(fresh.as_deref(), expected, "{host}");
        assert_eq!(prepared.as_deref(), expected, "{host}");
        let other = tokio::time::timeout(Duration::from_millis(300), listener.accept()).await;
        assert!(other.is_err(), "{host}: the connect opened its own connection");
    }
}

/// The next connection to `listener`, within 5 s.
async fn accept(listener: &TcpListener) -> Option<tokio::net::TcpStream> {
    let accepted = tokio::time::timeout(Duration::from_secs(5), listener.accept()).await;
    Some(accepted.ok()?.unwrap().0)
}
