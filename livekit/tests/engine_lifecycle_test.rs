// Copyright 2025 LiveKit, Inc.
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

#[cfg(feature = "__lk-e2e-test")]
use {
    anyhow::{anyhow, bail, Context, Ok, Result},
    common::{test_engine, test_engine_with_options, TestEnvironment},
    libwebrtc::{native::create_random_uuid, peer_connection_factory::IceTransportsType},
    livekit::{
        rtc_engine::{EngineEvent, EngineOptions, RtcEngine, SimulateScenario},
        DisconnectReason, Room, RoomOptions,
    },
    livekit_api::services::room::RoomClient,
    livekit_telemetry::{Span, SpanName},
    livekit_token::{AccessToken, VideoGrants},
    std::{
        sync::Arc,
        time::{Duration, Instant},
    },
    tokio::{
        sync::mpsc::UnboundedReceiver,
        time::{self, timeout},
    },
};

// The retry fixture dials through the native WebSocket client of `livekit-net`.
#[cfg(all(feature = "__lk-e2e-test", feature = "native"))]
use {
    livekit_net::{Header, TransportError, WsClient, WsConnectResult, WsConnection},
    std::sync::{
        atomic::{AtomicUsize, Ordering},
        OnceLock,
    },
};

mod common;

/// Dropping the engine without an explicit `close()` must still release its internals.
///
/// The engine task is owned by the engine (its `JoinHandle` is stored in `EngineHandle`),
/// so it must not hold a strong reference back to what owns it. If it does, the task and
/// the engine keep each other alive and nothing short of `close()` can break the cycle,
/// leaking the session, both peer connections, the signal client and its websocket.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_drop_without_close_releases_engine() -> Result<()> {
    let engine = test_engine().await?;
    let engine_dropped = engine.drop_probe();

    drop(engine);

    // Teardown unwinds across several tasks, so poll for release rather than
    // asserting immediately or sleeping for an arbitrary fixed duration.
    let released = timeout(Duration::from_secs(10), async {
        while !engine_dropped() {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok();

    assert!(released, "engine internals retained after drop");
    Ok(())
}

/// Cancelling `connect` while it waits for the peer connection must end the session.
///
/// Nothing was returned to the caller, so nothing can close it afterwards: the dropped
/// future is the only owner. If signalling outlives it, the signal task keeps answering
/// pings and the server keeps the participant in the room.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_cancelled_connect_leaves_the_room() -> Result<()> {
    let test_env = TestEnvironment::from_env_or_defaults();
    let room_name = format!("test_room_{}", create_random_uuid());
    let token = AccessToken::with_api_key(&test_env.api_key, &test_env.api_secret)
        .with_grants(VideoGrants { room_join: true, room: room_name.clone(), ..Default::default() })
        .with_identity("p0")
        .to_jwt()
        .context("Failed to generate JWT")?;

    let mut options = RoomOptions::default();
    // Relay only, and the dev server offers no TURN: ICE can never connect.
    options.rtc_config.ice_transport_type = IceTransportsType::Relay;
    options.join_retries = 0;
    let server_url = test_env.server_url.clone();
    let connect = tokio::spawn(async move { Room::connect(&server_url, &token, options).await });

    let http_url = test_env.server_url.replacen("ws", "http", 1);
    let rooms = RoomClient::with_api_key(&http_url, &test_env.api_key, &test_env.api_secret);
    timeout(Duration::from_secs(10), async {
        while rooms.list_participants(&room_name).await.unwrap_or_default().is_empty() {
            time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the participant never joined"))?;
    // The server lists the participant before the client has read the join response. Give it
    // time to, so that the cancel lands on a session that is waiting for ICE.
    time::sleep(Duration::from_millis(500)).await;
    if connect.is_finished() {
        bail!("connect finished before it could be cancelled");
    }
    connect.abort();
    assert!(connect.await.is_err_and(|err| err.is_cancelled()));

    // Well under the time the server takes to give up on a participant on its own.
    timeout(Duration::from_secs(5), async {
        while !rooms.list_participants(&room_name).await.unwrap_or_default().is_empty() {
            time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("participant left behind after the cancelled connect"))?;
    Ok(())
}

/// The checkpoints of `span`, read from its description: `lk.connect: ws_open +0.01s, ...`.
#[cfg(feature = "__lk-e2e-test")]
fn checkpoints(span: &Span) -> Vec<String> {
    let description = span.describe();
    let (_, steps) = description.split_once(": ").unwrap_or_default();
    steps.split(", ").filter_map(|step| Some(step.split_once(" +")?.0.to_owned())).collect()
}

/// No restart of these tests takes longer, the trigger included.
#[cfg(feature = "__lk-e2e-test")]
const RESTART_DEADLINE: Duration = Duration::from_secs(30);

/// Starts a full reconnect of `engine` and answers the engine at each stage of the restart, until
/// it restarted, all within [`RESTART_DEADLINE`]. The trigger runs next to the answers: it waits
/// for the reconnect lock, which a reconnect that already began holds until it got its answers.
#[cfg(feature = "__lk-e2e-test")]
async fn restart(engine: &RtcEngine, events: &mut UnboundedReceiver<EngineEvent>) -> Result<()> {
    let trigger = async {
        engine
            .simulate_scenario(SimulateScenario::FullReconnect)
            .await
            .map_err(|e| anyhow!("simulate_scenario failed: {e:?}"))
    };
    let restarted = async {
        loop {
            match events.recv().await.context("the engine stopped before it restarted")? {
                EngineEvent::Restarting(tx) | EngineEvent::SignalRestarted { tx, .. } => {
                    let _ = tx.send(());
                }
                EngineEvent::Restarted(tx) => {
                    let _ = tx.send(());
                    return Ok(());
                }
                EngineEvent::Disconnected { reason } => bail!("no restart: {reason:?}"),
                _ => {}
            }
        }
    };
    timeout(RESTART_DEADLINE, async { tokio::try_join!(trigger, restarted).map(|_| ()) })
        .await
        .map_err(|_| anyhow!("the engine did not restart within {RESTART_DEADLINE:?}"))?
}

/// A connect span that the caller of the engine sets reports the initial join through the
/// public connect. A full reconnect then opens a new signal connection, which stamps nothing
/// more on the span and holds no reference to it.
///
/// Runs with and without the `telemetry` feature: the dev-dependencies turn on the span of the
/// signal client.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_caller_connect_span_reports_only_the_initial_join() -> Result<()> {
    let span = Span::detached(SpanName::Connect);
    let mut options = EngineOptions::default();
    options.signal_options.connect_span = Some(span.clone().into());
    let (engine, mut events) =
        timeout(Duration::from_secs(30), test_engine_with_options(options)).await??;
    assert_eq!(checkpoints(&span), ["ws_open", "signal", "join_recv"]);
    assert_eq!(Arc::strong_count(&span), 1, "the engine keeps the span after the join");

    restart(&engine, &mut events).await?;
    assert_eq!(checkpoints(&span), ["ws_open", "signal", "join_recv"], "the restart stamped");
    assert_eq!(Arc::strong_count(&span), 1, "the restart keeps the span");

    timeout(Duration::from_secs(10), engine.close(DisconnectReason::ClientInitiated))
        .await
        .map_err(|_| anyhow!("the close did not return within 10 seconds"))?;
    Ok(())
}

/// A server whose first WebSocket opens and closes before the join response. The dev server
/// answers every later dial. Other URLs reach the dev server unchanged.
#[cfg(all(feature = "__lk-e2e-test", feature = "native"))]
const FLAKY: &str = "ws://first-socket-closes.invalid";

/// The WebSocket URL of `server`, as the collector tests convert it: `http` becomes `ws` and
/// `https` becomes `wss`. A `ws` or `wss` URL stays as it is.
#[cfg(all(feature = "__lk-e2e-test", feature = "native"))]
fn ws_url(server: &str) -> String {
    server.strip_prefix("http").map_or_else(|| server.to_owned(), |rest| format!("ws{rest}"))
}

/// The retry fixture dials the dev server at the WebSocket URL of `LIVEKIT_URL`, whichever
/// scheme that has.
#[cfg(all(feature = "__lk-e2e-test", feature = "native"))]
#[test]
fn test_caller_connect_span_retry_dials_the_websocket_url_of_the_server() {
    assert_eq!(ws_url("http://127.0.0.1:7880"), "ws://127.0.0.1:7880");
    assert_eq!(ws_url("https://example.livekit.cloud"), "wss://example.livekit.cloud");
    assert_eq!(ws_url("ws://127.0.0.1:7880"), "ws://127.0.0.1:7880");
    assert_eq!(ws_url("wss://example.livekit.cloud"), "wss://example.livekit.cloud");
}

/// Dials to [`FLAKY`] so far. The registry of `livekit-net` keeps the first client of the
/// process, so this one serves every test of this file.
#[cfg(all(feature = "__lk-e2e-test", feature = "native"))]
fn flaky_dials() -> &'static AtomicUsize {
    struct Servers(AtomicUsize);
    struct Closes;

    #[async_trait::async_trait]
    impl WsConnection for Closes {
        async fn send(&self, _: Vec<u8>) -> std::result::Result<(), TransportError> {
            std::result::Result::Ok(())
        }
        async fn recv(&self) -> std::result::Result<Option<Vec<u8>>, TransportError> {
            std::result::Result::Ok(None)
        }
        async fn close(&self) {}
    }

    #[async_trait::async_trait]
    impl WsClient for Servers {
        async fn connect(
            &self,
            url: String,
            headers: Vec<Header>,
            timeout_ms: u64,
        ) -> std::result::Result<WsConnectResult, TransportError> {
            let mut url = url;
            if url.starts_with(FLAKY) {
                if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                    return std::result::Result::Ok(WsConnectResult {
                        connection: Arc::new(Closes),
                    });
                }
                let server = ws_url(&TestEnvironment::from_env_or_defaults().server_url);
                url = url.replacen(FLAKY, &server, 1);
            }
            livekit_net::testing::native_ws_client().connect(url, headers, timeout_ms).await
        }
    }

    static SERVERS: OnceLock<Arc<Servers>> = OnceLock::new();
    &SERVERS
        .get_or_init(|| {
            let servers = Arc::new(Servers(AtomicUsize::new(0)));
            livekit_net::set_ws_client(servers.clone());
            servers
        })
        .0
}

/// The WebSocket of the first join attempt opens and closes before the join response, and the
/// retry joins. A connect span that the caller of the engine set reports the first attempt
/// only: one `ws_open`, and nothing of the retry.
#[cfg(all(feature = "__lk-e2e-test", feature = "native"))]
#[test_log::test(tokio::test)]
async fn test_caller_connect_span_reports_only_the_first_attempt() -> Result<()> {
    let dials = flaky_dials();
    let test_env = TestEnvironment::from_env_or_defaults();
    let room_name = format!("test_room_{}", create_random_uuid());
    let token = AccessToken::with_api_key(&test_env.api_key, &test_env.api_secret)
        .with_grants(VideoGrants { room_join: true, room: room_name, ..Default::default() })
        .with_identity("p0")
        .to_jwt()
        .context("Failed to generate JWT")?;
    let span = Span::detached(SpanName::Connect);
    let mut options = EngineOptions { join_retries: 1, ..Default::default() };
    options.signal_options.connect_span = Some(span.clone().into());

    let connect = RtcEngine::connect(FLAKY, &token, options, None, &[]);
    let (engine, ..) = timeout(Duration::from_secs(30), connect)
        .await
        .map_err(|_| anyhow!("the join did not end within 30 seconds"))?
        .context("the retry did not join")?;
    assert_eq!(dials.load(Ordering::SeqCst), 2, "one dial per attempt");
    assert_eq!(checkpoints(&span), ["ws_open"], "only the first attempt reports");
    assert_eq!(Arc::strong_count(&span), 1, "the engine keeps the span after the join");

    timeout(Duration::from_secs(10), engine.close(DisconnectReason::ClientInitiated))
        .await
        .map_err(|_| anyhow!("the close did not return within 10 seconds"))?;
    Ok(())
}

/// A full reconnect waits for the answer to `Restarting`, and holds the reconnect lock. A restart
/// that the tests start meanwhile waits for that lock in its trigger, and still ends within its
/// deadline: it answers each stage of the reconnect while its trigger waits. Once the engine is
/// closed, a restart fails at once instead of waiting for an event that never comes.
#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_a_restart_answers_the_reconnect_that_holds_its_trigger() -> Result<()> {
    let (engine, mut events) =
        timeout(Duration::from_secs(30), test_engine_with_options(EngineOptions::default()))
            .await??;
    timeout(Duration::from_secs(10), engine.simulate_scenario(SimulateScenario::FullReconnect))
        .await
        .map_err(|_| anyhow!("the first trigger did not return"))?
        .map_err(|e| anyhow!("simulate_scenario failed: {e:?}"))?;
    let held = timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await.context("the engine stopped before it restarted")? {
                EngineEvent::Restarting(tx) => return Ok(tx),
                EngineEvent::Disconnected { reason } => bail!("no restart: {reason:?}"),
                _ => {}
            }
        }
    })
    .await
    .map_err(|_| anyhow!("no Restarting within 10 seconds"))??;

    let began = Instant::now();
    let answer = async {
        // The trigger of the restart below waits for the lock that this reconnect holds.
        time::sleep(Duration::from_millis(200)).await;
        let _ = held.send(());
    };
    let (restarted, ()) = tokio::join!(restart(&engine, &mut events), answer);
    restarted?;
    assert!(began.elapsed() < RESTART_DEADLINE, "took {:?}", began.elapsed());

    timeout(Duration::from_secs(10), engine.close(DisconnectReason::ClientInitiated))
        .await
        .map_err(|_| anyhow!("the close did not return within 10 seconds"))?;
    let began = Instant::now();
    let failed = restart(&engine, &mut events).await;
    assert!(failed.is_err(), "a closed engine restarted");
    assert!(began.elapsed() < Duration::from_secs(10), "took {:?}", began.elapsed());
    Ok(())
}
