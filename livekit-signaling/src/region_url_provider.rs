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

use std::{
    collections::HashMap,
    error::Error as StdError,
    sync::{Arc, OnceLock},
    time::Duration,
};

use parking_lot::Mutex;
use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle};

use livekit_region::{is_cloud_host, parse_max_age, Cached, RegionCache, RegionsResponse};

use super::{proto, SignalError, SignalResult, REGION_FETCH_TIMEOUT};
use livekit_net::HttpClientExt;

/// Process-wide region cache for the signaling path. Persisting it here (rather
/// than on a per-connection object) means it survives across reconnect attempts
/// — each of which rebuilds the SignalClient — so the reconnect loop does not
/// re-pay the region fetch on every attempt. The caching logic lives in
/// [`RegionCache`]; this owns the signaling instance (which stores `wss://` URLs).
fn region_cache() -> &'static RegionCache {
    static CACHE: OnceLock<RegionCache> = OnceLock::new();
    CACHE.get_or_init(|| RegionCache::new(RegionCache::DEFAULT_TTL))
}

/// Returns the per-host fetch lock, creating it on first use. Held across the
/// network request so only one fetch per host runs at a time — concurrent cache
/// misses for the same host collapse into a single request (single-flight) —
/// after which the waiters pick up the result from the cache.
fn fetch_lock(host: &str) -> Arc<AsyncMutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<AsyncMutex<()>>>>> = OnceLock::new();
    LOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .entry(host.to_string())
        .or_insert_with(|| Arc::new(AsyncMutex::new(())))
        .clone()
}

/// Whether a signal URL connects over TLS: `wss`, or `https`, which the connect turns into `wss`.
fn uses_tls(url: &str) -> bool {
    url.starts_with("wss://") || url.starts_with("https://")
}

/// The region refresh that [`RegionUrlProvider::prepare`] started, keyed by host. It runs until
/// the next connect to the host takes it, a later `prepare` replaces it, or the server
/// rejects the token, which happens once the token expires.
fn prepared_refreshes() -> &'static Mutex<HashMap<String, JoinHandle<()>>> {
    static PREPARED: OnceLock<Mutex<HashMap<String, JoinHandle<()>>>> = OnceLock::new();
    PREPARED.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The first region cached for `host`, fresh or stale.
fn first_cached_region(host: &str) -> Option<String> {
    match region_cache().get(host) {
        Cached::Fresh(urls) | Cached::Stale(urls) => urls.into_iter().next(),
        Cached::Miss => None,
    }
}

/// The `ws` or `wss` URL that the next connect to `url` dials first: the region that
/// [`RegionUrlProvider::prepare`] picked, or `url`, with the scheme the connect converts it to.
fn first_signal_url(url: &str) -> Option<String> {
    let host = region_host(url).ok()?;
    let region =
        prepared_refreshes().lock().contains_key(&host).then(|| first_cached_region(&host));
    let mut first = url::Url::parse(region.flatten().as_deref().unwrap_or(url)).ok()?;
    let scheme = match first.scheme() {
        "https" => "wss",
        "http" => "ws",
        _ => return Some(first.into()),
    };
    first.set_scheme(scheme).ok()?;
    Some(first.into())
}

fn region_host(url: &str) -> SignalResult<String> {
    let parsed = url::Url::parse(url).map_err(|err| SignalError::UrlParse(err.to_string()))?;
    parsed
        .host_str()
        .map(|h| h.to_string())
        .ok_or_else(|| SignalError::UrlParse("invalid hostname".into()))
}

/// Converts an error into a string that includes the full error chain.
/// This is important for debugging TLS errors, where the root cause
/// (e.g., "invalid peer certificate: UnknownIssuer") is often buried
/// in the source chain.
fn error_with_chain(err: &dyn StdError) -> String {
    let mut source = err.source();

    std::iter::once(err.to_string())
        .chain(std::iter::from_fn(move || {
            let err = source?;
            source = err.source();
            Some(err.to_string())
        }))
        .collect::<Vec<_>>()
        .join(": ")
}

pub struct RegionUrlProvider;

impl RegionUrlProvider {
    /// Fetch the ordered list of region signalling URLs for a LiveKit Cloud
    /// host. Non-cloud (direct / self-hosted) URLs have no regions, so this
    /// returns an empty list. Successful results are cached per host for the
    /// server's `Cache-Control: max-age` (or [`RegionCache::DEFAULT_TTL`] when
    /// absent); failures are never cached. Once an entry goes stale a re-fetch
    /// is attempted, but if it fails the stale entry is returned as a fallback
    /// rather than surfacing the error. A 401 is the exception: the token is
    /// rejected in every region, so it is returned. Concurrent calls for the
    /// same host are de-duplicated: only one fetch runs at a time and the rest
    /// reuse its result.
    pub async fn fetch_region_urls(url: &str, token: &str) -> SignalResult<Vec<String>> {
        let host = region_host(url)?;
        // Non-cloud (direct / self-hosted) hosts have no regions.
        if !is_cloud_host(&host) {
            return Ok(vec![]);
        }

        let cache = region_cache();

        // Fast path: a fresh entry needs neither a fetch nor the fetch lock.
        let stale = match cache.get(&host) {
            Cached::Fresh(urls) => return Ok(urls),
            Cached::Stale(urls) => Some(urls),
            Cached::Miss => None,
        };

        // Single-flight: serialise concurrent fetches for the same host so they
        // collapse into one network request.
        let host_lock = fetch_lock(&host);
        let _guard = host_lock.lock().await;

        // Another caller may have refreshed the entry while we waited on the lock.
        if let Cached::Fresh(urls) = cache.get(&host) {
            return Ok(urls);
        }

        let endpoint = region_endpoint(url)?;
        match fetch_from_endpoint(&endpoint, token).await {
            Ok((urls, max_age)) => {
                cache.insert(host, urls.clone(), max_age);
                Ok(urls)
            }
            Err(err @ SignalError::Client(http::StatusCode::UNAUTHORIZED, _)) => Err(err),
            // The fresh fetch failed; fall back to the stale entry if we have
            // one rather than failing outright.
            Err(err) => match stale {
                Some(urls) => {
                    log::warn!(
                        "region fetch failed ({err}); using stale cached regions for {host}"
                    );
                    Ok(urls)
                }
                None => Err(err),
            },
        }
    }

    /// Prepares the next [`SignalClient::connect`](crate::SignalClient::connect) to `url`.
    ///
    /// For a LiveKit Cloud `url`, fetches the region list and keeps it fresh, so that the
    /// connect dials the best region directly instead of the project URL. The refresh runs
    /// until that connect takes it over, a later `prepare` for the same host replaces it, or
    /// the server rejects `token`, for example once it expires.
    ///
    /// For any `url`, then opens the connection that the connect's WebSocket uses, to the
    /// region it dials or to `url`, with [`livekit_net::begin_ws_preparation`]. The
    /// preparation begins before the region lookup, so a later `prepare` or a cancel during
    /// the lookup outdates it. That part is best effort, and its failure is only logged.
    pub async fn prepare(url: &str, token: &str) -> SignalResult<()> {
        let preparation = livekit_net::begin_ws_preparation();
        let regions = Self::prepare_regions(url, token).await;
        if let Some(first_url) = first_signal_url(url) {
            if let Err(err) = preparation.open(&first_url).await {
                log::debug!("could not open the signal connection ahead of the connect: {err}");
            }
        }
        regions
    }

    async fn prepare_regions(url: &str, token: &str) -> SignalResult<()> {
        if Self::fetch_region_urls(url, token).await?.is_empty() {
            return Ok(());
        }
        let host = region_host(url)?;
        let (url, token) = (url.to_owned(), token.to_owned());
        let refresh = tokio::spawn(async move { Self::keep_fresh(&url, || token.clone()).await });
        if let Some(replaced) = prepared_refreshes().lock().insert(host, refresh) {
            replaced.abort();
        }
        Ok(())
    }

    /// Undoes [`Self::prepare`] for `url`'s host: stops its refresh, so the next connect starts
    /// at `url`. Also keeps a socket from being parked, for any `url`, with
    /// [`livekit_net::cancel_prepared_ws_connection`]. A region lookup in flight still starts
    /// its refresh when it ends, as before.
    pub fn cancel_prepared(url: &str) {
        livekit_net::cancel_prepared_ws_connection();
        let Ok(host) = region_host(url) else { return };
        if let Some(refresh) = prepared_refreshes().lock().remove(&host) {
            refresh.abort();
        }
    }

    /// Stops the refresh that [`Self::prepare`] started for `url`'s host, and returns the first
    /// cached region, which the connect dials first. `None` when `url` was not prepared.
    pub(crate) fn take_prepared(url: &str) -> Option<String> {
        let host = region_host(url).ok()?;
        prepared_refreshes().lock().remove(&host)?.abort();
        first_cached_region(&host)
    }

    /// Reports that `failed_url` (a region URL previously returned for `url`'s
    /// host) could not be connected to, dropping it from the cache so it is not
    /// handed out again. When the host's last region URL is dropped the whole
    /// entry is invalidated, forcing a fresh fetch on the next attempt.
    pub fn mark_failed(url: &str, failed_url: &str) {
        if let Ok(host) = region_host(url) {
            region_cache().mark_failed(&host, failed_url);
        }
    }

    /// Caches the region list that the server sent on the session to
    /// `session_url` for `project_url`'s host, for the default TTL. Ignores a
    /// host outside LiveKit Cloud and an empty list.
    ///
    /// Only a TLS session is trusted, and only its TLS region URLs: the cache is
    /// keyed by host, so a list planted on a plaintext session would reach a
    /// later TLS connect to the same host, which sends its token there.
    pub(crate) fn set_server_regions(
        project_url: &str,
        session_url: &str,
        settings: &proto::RegionSettings,
    ) {
        if !uses_tls(session_url) {
            return;
        }
        let Ok(host) = region_host(project_url) else { return };
        let urls: Vec<String> = settings
            .regions
            .iter()
            .filter(|region| uses_tls(&region.url))
            .map(|region| region.url.clone())
            .collect();
        if is_cloud_host(&host) && !urls.is_empty() {
            region_cache().insert(host, urls, None);
        }
    }

    /// Refetches the region list for `url`'s host whenever it goes stale, but at
    /// most every [`RegionCache::DEFAULT_TTL`], so a failover finds a fresh list.
    /// `token` is read before each fetch, so a refreshed token is used. Returns
    /// when `url` is not a LiveKit Cloud URL or the server rejects the token.
    pub(crate) async fn keep_fresh(url: &str, token: impl Fn() -> String) {
        let Ok(host) = region_host(url) else { return };
        if !is_cloud_host(&host) {
            return;
        }
        loop {
            // The floor also paces the retries: a failed fetch leaves the entry stale.
            tokio::time::sleep(region_cache().fresh_for(&host).max(RegionCache::DEFAULT_TTL)).await;
            match Self::fetch_region_urls(url, &token()).await {
                Ok(_) => {}
                Err(SignalError::Client(http::StatusCode::UNAUTHORIZED, _)) => {
                    log::debug!("token rejected, stopping the region refresh for {host}");
                    return;
                }
                Err(err) => log::debug!("region refresh for {host} failed: {err}"),
            }
        }
    }

    /// Invalidates the cached region list for `url`'s host, forcing a fresh
    /// fetch on the next [`Self::fetch_region_urls`] call.
    pub fn invalidate(url: &str) {
        if let Ok(host) = region_host(url) {
            region_cache().invalidate(&host);
        }
    }

    /// Clears the entire region cache. Useful when external state that affects
    /// geo routing changes (e.g. the device's network connectivity), since that
    /// can invalidate every cached host at once.
    #[allow(dead_code)]
    pub fn clear() {
        region_cache().clear();
    }
}

/// Fetches the region list from `endpoint_url`, returning the ordered URLs
/// together with the server's `Cache-Control: max-age` (if any) so the caller
/// can use it as the cache TTL.
pub(crate) async fn fetch_from_endpoint(
    endpoint_url: &str,
    token: &str,
) -> SignalResult<(Vec<String>, Option<Duration>)> {
    let http = super::require_http_client()?;
    let headers = super::bearer_headers(token);
    let endpoint_url = endpoint_url.to_string();

    let fetch_fut = async {
        let res = http
            .get(endpoint_url, headers)
            .await
            .map_err(|e| SignalError::RegionError(error_with_chain(&e)))?;
        let status =
            http::StatusCode::from_u16(res.status).unwrap_or(http::StatusCode::BAD_GATEWAY);
        if !status.is_success() {
            return Err(SignalError::Client(
                status,
                String::from_utf8_lossy(&res.body).into_owned(),
            ));
        }

        // Cache lifetime from the server's `Cache-Control: max-age`, if present.
        let max_age = res
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("cache-control"))
            .and_then(|h| parse_max_age(&h.value));

        let parsed: RegionsResponse = serde_json::from_slice(&res.body)
            .map_err(|e| SignalError::RegionError(error_with_chain(&e)))?;
        Ok((parsed.regions.into_iter().map(|i| i.url).collect(), max_age))
    };

    tokio::time::timeout(REGION_FETCH_TIMEOUT, fetch_fut)
        .await
        .map_err(|_| SignalError::RegionError("region fetch timed out".into()))?
}

fn region_endpoint(url: &str) -> SignalResult<String> {
    let mut url = url::Url::parse(url).map_err(|err| SignalError::UrlParse(err.to_string()))?;
    match url.scheme() {
        "wss" => url.set_scheme("https").unwrap(),
        "ws" => url.set_scheme("http").unwrap(),
        _ => (),
    }
    url.set_path("/settings/regions");

    Ok(url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt;
    use std::io;

    // Mock error types to test error chain preservation
    #[derive(Debug)]
    struct RootCauseError {
        message: String,
    }

    impl fmt::Display for RootCauseError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{}", self.message)
        }
    }

    impl std::error::Error for RootCauseError {}

    #[derive(Debug)]
    struct MiddleError {
        message: String,
        source: RootCauseError,
    }

    impl fmt::Display for MiddleError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{}", self.message)
        }
    }

    impl std::error::Error for MiddleError {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.source)
        }
    }

    #[derive(Debug)]
    struct OuterError {
        message: String,
        source: MiddleError,
    }

    impl fmt::Display for OuterError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{}", self.message)
        }
    }

    impl std::error::Error for OuterError {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.source)
        }
    }

    #[test]
    fn test_error_with_chain_single_error() {
        let err = RootCauseError { message: "root cause".to_string() };
        let result = error_with_chain(&err);
        assert_eq!(result, "root cause");
    }

    #[test]
    fn test_error_with_chain_two_level_chain() {
        let root =
            RootCauseError { message: "invalid peer certificate: UnknownIssuer".to_string() };
        let middle = MiddleError { message: "error trying to connect".to_string(), source: root };
        let result = error_with_chain(&middle);
        assert_eq!(result, "error trying to connect: invalid peer certificate: UnknownIssuer");
    }

    #[test]
    fn test_error_with_chain_three_level_chain() {
        // Simulates the actual error chain from reqwest -> hyper -> TLS
        let root =
            RootCauseError { message: "invalid peer certificate: UnknownIssuer".to_string() };
        let middle = MiddleError { message: "error trying to connect".to_string(), source: root };
        let outer = OuterError {
            message:
                "error sending request for url (https://example.livekit.cloud/settings/regions)"
                    .to_string(),
            source: middle,
        };
        let result = error_with_chain(&outer);
        assert_eq!(
            result,
            "error sending request for url (https://example.livekit.cloud/settings/regions): error trying to connect: invalid peer certificate: UnknownIssuer"
        );
    }

    #[test]
    fn test_error_with_chain_preserves_tls_error_info() {
        // Verify that TLS-specific error messages are preserved in the chain
        let root =
            RootCauseError { message: "invalid peer certificate: UnknownIssuer".to_string() };
        let outer = MiddleError { message: "TLS connection error".to_string(), source: root };
        let result = error_with_chain(&outer);

        // The error message should contain both the outer message and the root cause
        assert!(result.contains("TLS connection error"));
        assert!(result.contains("UnknownIssuer"));
        assert!(result.contains("invalid peer certificate"));
    }

    #[test]
    fn test_region_error_includes_full_chain() {
        // Test that SignalError::RegionError properly includes the full error chain
        let root =
            RootCauseError { message: "invalid peer certificate: UnknownIssuer".to_string() };
        let middle = MiddleError { message: "error trying to connect".to_string(), source: root };
        let outer = OuterError { message: "error sending request".to_string(), source: middle };

        let signal_error = SignalError::RegionError(error_with_chain(&outer));
        let error_string = signal_error.to_string();

        // Verify the full chain is in the error message
        assert!(
            error_string.contains("UnknownIssuer"),
            "Error should contain root cause 'UnknownIssuer', got: {}",
            error_string
        );
        assert!(
            error_string.contains("error trying to connect"),
            "Error should contain middle error, got: {}",
            error_string
        );
        assert!(
            error_string.contains("error sending request"),
            "Error should contain outer error, got: {}",
            error_string
        );
    }

    #[test]
    fn test_error_with_chain_io_error() {
        // Test with a real std::io::Error chain
        let inner = io::Error::new(io::ErrorKind::ConnectionRefused, "connection refused");
        let outer = io::Error::new(io::ErrorKind::Other, inner);

        let result = error_with_chain(&outer);
        assert!(
            result.contains("connection refused"),
            "Should contain the inner error message, got: {}",
            result
        );
    }

    #[test]
    fn test_region_host() {
        assert_eq!(region_host("wss://myapp.livekit.cloud").unwrap(), "myapp.livekit.cloud");
        assert_eq!(region_host("https://myapp.livekit.cloud/rtc").unwrap(), "myapp.livekit.cloud");
        assert!(region_host("not a url").is_err());
    }

    #[test]
    fn fetch_lock_is_shared_per_host() {
        // Same host hands back the same lock, so concurrent callers contend on a
        // single fetch; distinct hosts get independent locks. (RegionCache's own
        // caching behavior is unit-tested in the livekit-region crate.)
        let a1 = fetch_lock("a.livekit.cloud");
        let a2 = fetch_lock("a.livekit.cloud");
        let b = fetch_lock("b.livekit.cloud");
        assert!(Arc::ptr_eq(&a1, &a2), "same host shares one fetch lock");
        assert!(!Arc::ptr_eq(&a1, &b), "different hosts get distinct fetch locks");
    }

    #[test]
    fn test_region_endpoint() {
        assert_eq!(
            region_endpoint("wss://myapp.livekit.cloud").unwrap(),
            "https://myapp.livekit.cloud/settings/regions"
        );
        assert_eq!(
            region_endpoint("ws://myapp.livekit.run").unwrap(),
            "http://myapp.livekit.run/settings/regions"
        );
        assert_eq!(
            region_endpoint("https://myapp.livekit.cloud").unwrap(),
            "https://myapp.livekit.cloud/settings/regions"
        );
    }

    /// The refresh refetches a stale list, but waits at least the default TTL.
    /// The cache ages on the real clock, so this test starts from a stale entry.
    #[tokio::test(start_paused = true)]
    async fn keep_fresh_refetches_a_stale_list() {
        use crate::test_transport::HTTP_REQUESTS;
        crate::test_transport::install_mock_transport();
        const URL: &str = "wss://keep-fresh.livekit.cloud";
        let endpoint = "https://keep-fresh.livekit.cloud/settings/regions".to_string();
        let fetched = || HTTP_REQUESTS.lock().unwrap().contains(&endpoint);
        let host = region_host(URL).unwrap();
        region_cache().insert(host, vec!["wss://r.livekit.cloud".into()], Some(Duration::ZERO));

        let refresh = tokio::spawn(RegionUrlProvider::keep_fresh(URL, || "tok".into()));
        tokio::time::sleep(RegionCache::DEFAULT_TTL - Duration::from_secs(1)).await;
        assert!(!fetched(), "refetched before the default TTL");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(fetched(), "did not refetch the stale list");
        refresh.abort();
    }

    /// `prepare` keeps the region list fresh until a connect takes the prepared region.
    #[tokio::test(start_paused = true)]
    async fn prepare_refreshes_until_a_connect_takes_over() {
        crate::test_transport::install_mock_transport();
        // The mock serves this host with a zero max-age, so every refresh fetches.
        const URL: &str = "wss://maxage0-prepare-refresh.livekit.cloud";
        let fetches = fetch_counter("maxage0-prepare-refresh.livekit.cloud");

        RegionUrlProvider::prepare(URL, "tok").await.expect("prepare");
        assert_eq!(fetches(), 1);
        tokio::time::sleep(RegionCache::DEFAULT_TTL + Duration::from_secs(1)).await;
        assert_eq!(fetches(), 2, "prepare did not refresh the region list");

        assert_eq!(
            RegionUrlProvider::take_prepared(URL).as_deref(),
            Some("wss://us-mock.livekit.cloud")
        );
        tokio::time::sleep(RegionCache::DEFAULT_TTL * 4).await;
        assert_eq!(fetches(), 2, "the refresh kept running after the connect took over");
    }

    /// `cancel_prepared` stops the refresh, and the next connect starts at the project URL.
    #[tokio::test(start_paused = true)]
    async fn cancel_prepared_stops_the_refresh() {
        crate::test_transport::install_mock_transport();
        const URL: &str = "wss://maxage0-prepare-cancel.livekit.cloud";
        let fetches = fetch_counter("maxage0-prepare-cancel.livekit.cloud");

        RegionUrlProvider::prepare(URL, "tok").await.expect("prepare");
        RegionUrlProvider::cancel_prepared(URL);
        tokio::time::sleep(RegionCache::DEFAULT_TTL * 4).await;

        assert_eq!(fetches(), 1, "the refresh kept running after the cancel");
        assert_eq!(RegionUrlProvider::take_prepared(URL), None, "the prepare was not undone");
    }

    /// The connection that `prepare` opens goes to the region it picked, or to the URL itself
    /// when there is none, with the scheme the connect uses. `tests/prepare_connection.rs`
    /// runs the real prepare and cancel: a registered client, as the mock is, turns them off.
    #[tokio::test]
    async fn the_prepared_connection_goes_where_the_connect_dials() {
        const URL: &str = "https://prepare-first-url.livekit.cloud";
        let host = region_host(URL).unwrap();

        assert_eq!(
            first_signal_url(URL).as_deref(),
            Some("wss://prepare-first-url.livekit.cloud/")
        );
        region_cache().insert(host.clone(), vec!["wss://first-url.livekit.cloud".into()], None);
        prepared_refreshes().lock().insert(host, tokio::spawn(std::future::pending()));
        assert_eq!(first_signal_url(URL).as_deref(), Some("wss://first-url.livekit.cloud/"));
        RegionUrlProvider::cancel_prepared(URL);
        assert_eq!(
            first_signal_url(URL).as_deref(),
            Some("wss://prepare-first-url.livekit.cloud/")
        );

        assert_eq!(
            first_signal_url("http://localhost:7880").as_deref(),
            Some("ws://localhost:7880/")
        );
    }

    /// A second `prepare` for a host replaces the first refresh instead of adding one.
    #[tokio::test(start_paused = true)]
    async fn a_second_prepare_replaces_the_refresh() {
        crate::test_transport::install_mock_transport();
        const URL: &str = "wss://maxage0-prepare-twice.livekit.cloud";
        let fetches = fetch_counter("maxage0-prepare-twice.livekit.cloud");

        RegionUrlProvider::prepare(URL, "tok").await.expect("first prepare");
        RegionUrlProvider::prepare(URL, "tok").await.expect("second prepare");
        assert_eq!(fetches(), 2);
        tokio::time::sleep(RegionCache::DEFAULT_TTL + Duration::from_secs(1)).await;
        assert_eq!(fetches(), 3, "expected one refresh, not two");
        RegionUrlProvider::take_prepared(URL);
    }

    /// Counts the region fetches for `host` that the mock served.
    fn fetch_counter(host: &str) -> impl Fn() -> usize {
        let endpoint = format!("https://{host}/settings/regions");
        move || {
            crate::test_transport::HTTP_REQUESTS
                .lock()
                .unwrap()
                .iter()
                .filter(|url| **url == endpoint)
                .count()
        }
    }

    /// The refresh stops when the server rejects the token.
    #[tokio::test(start_paused = true)]
    async fn keep_fresh_stops_on_a_401() {
        crate::test_transport::install_mock_transport();
        // The mock answers a request without a token with a 401.
        let refresh =
            RegionUrlProvider::keep_fresh("wss://keep-fresh-401.livekit.cloud", String::new);
        tokio::time::timeout(Duration::from_secs(60), refresh).await.expect("the refresh stopped");
    }

    #[tokio::test]
    async fn stale_regions_are_not_served_after_a_401() {
        crate::test_transport::install_mock_transport();
        const URL: &str = "wss://stale-401.livekit.cloud";
        let host = region_host(URL).unwrap();
        // A zero max-age makes the entry stale at once.
        region_cache().insert(host, vec!["wss://old.livekit.cloud".into()], Some(Duration::ZERO));

        // The mock answers a request without a token with a 401.
        let result = RegionUrlProvider::fetch_region_urls(URL, "").await;

        assert!(
            matches!(result, Err(SignalError::Client(http::StatusCode::UNAUTHORIZED, _))),
            "expected a 401, got {result:?}"
        );
    }

    /// Server regions are taken only from a `wss` session, and only `wss` ones.
    #[test]
    fn server_regions_need_tls() {
        let settings = |urls: &[&str]| proto::RegionSettings {
            regions: urls
                .iter()
                .map(|url| proto::RegionInfo { url: url.to_string(), ..Default::default() })
                .collect(),
        };
        let cached = |host: &str| match region_cache().get(host) {
            Cached::Fresh(urls) | Cached::Stale(urls) => urls,
            Cached::Miss => vec![],
        };

        // A TLS project URL over a plaintext session.
        RegionUrlProvider::set_server_regions(
            "wss://plain-regions.livekit.cloud",
            "ws://region.plain-regions.livekit.cloud",
            &settings(&["wss://planted.livekit.cloud"]),
        );
        assert!(cached("plain-regions.livekit.cloud").is_empty(), "trusted a plaintext session");

        RegionUrlProvider::set_server_regions(
            "wss://tls-regions.livekit.cloud",
            "wss://tls-regions.livekit.cloud",
            &settings(&["ws://plain.livekit.cloud", "wss://secure.livekit.cloud"]),
        );
        assert_eq!(cached("tls-regions.livekit.cloud"), vec!["wss://secure.livekit.cloud"]);

        // An `https` URL connects over `wss`.
        RegionUrlProvider::set_server_regions(
            "https://https-regions.livekit.cloud",
            "https://https-regions.livekit.cloud",
            &settings(&["https://secure.livekit.cloud"]),
        );
        assert_eq!(cached("https-regions.livekit.cloud"), vec!["https://secure.livekit.cloud"]);
    }

    #[tokio::test]
    async fn test_fetch_non_cloud_url_returns_empty() {
        let result =
            RegionUrlProvider::fetch_region_urls("wss://localhost:7880", "fake-token").await;
        assert_eq!(result.unwrap(), Vec::<String>::new());
    }
}
