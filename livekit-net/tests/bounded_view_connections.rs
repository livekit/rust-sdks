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

//! Its own binary: it trusts a self-signed certificate through `SSL_CERT_FILE`, which the native
//! client reads when it loads its roots, before any other test of the process builds one.
#![cfg(all(
    feature = "native",
    feature = "rustls-tls-native-roots",
    not(any(
        feature = "native-tls",
        feature = "native-tls-vendored",
        feature = "rustls-tls-webpki-roots"
    ))
))]

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use livekit_net::HttpMethod;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};
use tokio_rustls::{
    rustls::{crypto::ring, pki_types::PrivatePkcs8KeyDer, ServerConfig},
    TlsAcceptor,
};

/// Each request line that the server answered, with the number of its connection.
type Requests = Arc<Mutex<Vec<(usize, String)>>>;

/// A runtime looked up its region over HTTPS through [`livekit_net::http_client`], and then
/// stopped. Hyper runs a connection on the runtime that opened it, and the pool keeps that idle
/// connection. A request of the bounded view to the same origin, from another runtime, goes out
/// on a TLS connection of its own, and does not wait for the stopped runtime.
#[test]
fn the_bounded_view_never_waits_for_a_connection_of_a_stopped_runtime() {
    for name in ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy"] {
        std::env::remove_var(name);
    }
    let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).unwrap();
    let roots = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(roots.path(), identity.cert.pem()).unwrap();
    // The native client reads its roots from this file in place of the platform store.
    std::env::set_var("SSL_CERT_FILE", roots.path());
    let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
    let config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![identity.cert.der().clone()], key.into())
        .unwrap();

    // The server runs on a runtime that the test owns and drives throughout. Its drop, also at
    // a panic, ends its tasks and closes their connections.
    let server =
        tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let listener = server.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let origin = format!("https://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let requests = Requests::default();
    server.spawn(serve(listener, TlsAcceptor::from(Arc::new(config)), requests.clone()));

    let stopped = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    stopped.block_on(async {
        let client = livekit_net::http_client().unwrap();
        let url = format!("{origin}/settings/regions");
        let lookup = client.request(HttpMethod::Get, url, Vec::new(), None).await;
        assert_eq!(lookup.unwrap().status, 200);
        // The application drives its runtime a little longer, and then stops.
        tokio::time::sleep(Duration::from_millis(50)).await;
    });

    let uploading = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let upload = uploading.block_on(async {
        let client = livekit_net::http_client_with_response_limit(1024).unwrap();
        let url = format!("{origin}/v1/logs");
        let request = client.request(HttpMethod::Post, url, Vec::new(), Some(b"batch".to_vec()));
        tokio::time::timeout(Duration::from_secs(5), request).await
    });
    let upload = upload.expect("the upload waited for the connection of the stopped runtime");
    assert_eq!(upload.unwrap().status, 200);
    let requests = requests.lock().unwrap().clone();
    let [(lookup, get), (upload, post)] = requests.as_slice() else {
        panic!("one lookup and one upload: {requests:?}");
    };
    assert!(get.starts_with("GET ") && post.starts_with("POST "), "{requests:?}");
    assert_ne!(lookup, upload, "the upload used the connection of the lookup: {requests:?}");

    drop((stopped, uploading));
    server.shutdown_timeout(Duration::from_secs(1));
}

/// Accepts TLS connections on `listener`, and answers each request on each of them with an
/// empty `200`, until the client closes it.
async fn serve(listener: TcpListener, acceptor: TlsAcceptor, requests: Requests) {
    for connection in 0.. {
        let Ok((socket, _)) = listener.accept().await else { return };
        let (acceptor, requests) = (acceptor.clone(), requests.clone());
        tokio::spawn(async move {
            let Ok(tls) = acceptor.accept(socket).await else { return };
            let (read, mut write) = tokio::io::split(tls);
            let mut reader = BufReader::new(read);
            loop {
                let mut request = String::new();
                if reader.read_line(&mut request).await.unwrap_or(0) == 0 {
                    return;
                }
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let header = header.trim_end();
                    if header.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = header.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).await.is_err() {
                    return;
                }
                requests.lock().unwrap().push((connection, request.trim_end().to_owned()));
                let answer = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";
                if write.write_all(answer).await.is_err() || write.flush().await.is_err() {
                    return;
                }
            }
        });
    }
}
