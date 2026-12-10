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

//! Its own binary: the prepare uses the built-in transport, and the mock transport of the unit
//! tests, once registered, turns it off for the whole process.
#![cfg(feature = "native")]

use std::time::Duration;

use livekit_signaling::RegionUrlProvider;
use tokio::{io::AsyncReadExt, net::TcpListener};

/// A self-hosted URL has no regions, and the prepare still opens the connection to it, which
/// the cancel closes.
#[tokio::test]
async fn cancel_prepared_closes_the_connection_to_a_self_hosted_url() {
    for name in ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy"] {
        std::env::remove_var(name);
    }
    for name in ["ALL_PROXY", "all_proxy", "NO_PROXY", "no_proxy"] {
        std::env::remove_var(name);
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());

    RegionUrlProvider::prepare(&url, "token").await.unwrap();
    let accepted = tokio::time::timeout(Duration::from_secs(5), listener.accept()).await;
    let (mut prepared, _) = accepted.expect("the prepare opened no connection").unwrap();
    RegionUrlProvider::cancel_prepared(&url);

    let mut byte = [0u8; 1];
    let read = tokio::time::timeout(Duration::from_secs(1), prepared.read(&mut byte)).await;
    assert!(matches!(read, Ok(Ok(0) | Err(_))), "the cancel left the connection open: {read:?}");
}
