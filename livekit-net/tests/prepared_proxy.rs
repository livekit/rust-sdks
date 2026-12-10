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

//! Its own binary, because it sets `HTTP_PROXY`, which every connect of the process reads.
#![cfg(feature = "native")]

use std::time::Duration;

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

/// A proxy set between the prepare and the connect: the connect goes through the proxy and
/// leaves the prepared direct connection unused.
#[tokio::test]
async fn a_proxy_set_after_the_prepare_takes_the_proxy_route() {
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_addr = target.local_addr().unwrap();
    let url = format!("ws://{target_addr}/rtc");

    for name in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy", "NO_PROXY", "no_proxy"] {
        std::env::remove_var(name);
    }
    livekit_net::begin_ws_preparation().open(&url).await.unwrap();
    let accepted = tokio::time::timeout(Duration::from_secs(5), target.accept()).await;
    let (mut prepared, _) = accepted.expect("the prepare opened no connection").unwrap();
    // The only test of this binary, and the prepare's address lookup is done.
    std::env::set_var("HTTP_PROXY", format!("http://{}", proxy.local_addr().unwrap()));

    let server = tokio::spawn(async move {
        let accepted = tokio::time::timeout(Duration::from_secs(5), proxy.accept()).await;
        let (mut socket, _) = accepted.expect("the connect did not reach the proxy").unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(socket.read_u8().await.unwrap());
        }
        socket.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await.unwrap();
        // The proxy answers the upgrade itself, in place of the target.
        tokio_tungstenite::accept_async(socket).await.unwrap();
        String::from_utf8(request).unwrap()
    });
    let ws = livekit_net::ws_client().unwrap();
    let connected = ws.connect(url, vec![], 5000).await;
    let request = server.await.unwrap();

    assert!(connected.is_ok());
    assert!(request.starts_with(&format!("CONNECT {target_addr} ")), "{request}");
    let mut byte = [0u8; 1];
    let read = tokio::time::timeout(Duration::from_millis(300), prepared.read(&mut byte)).await;
    assert!(read.is_err(), "the prepared connection was written or closed: {read:?}");
    assert!(tokio::time::timeout(Duration::from_millis(300), target.accept()).await.is_err());
}
