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

//! A fresh `wss` connect of this build runs native-tls, so a prepare must not open a socket.
#![cfg(test)]

use std::time::Duration;

use tokio::net::TcpListener;

#[tokio::test]
async fn a_wss_prepare_opens_no_socket() {
    // Compiles only when this build resolved native-tls in tokio-tungstenite.
    let _ = tokio_tungstenite::Connector::NativeTls;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("wss://127.0.0.1:{}/rtc", listener.local_addr().unwrap().port());

    let (prepared, accepted) = tokio::join!(
        livekit_net::begin_ws_preparation().open(&url),
        tokio::time::timeout(Duration::from_secs(1), listener.accept()),
    );

    assert!(accepted.is_err(), "the wss prepare opened a socket");
    prepared.unwrap();
}
