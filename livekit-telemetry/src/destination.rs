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

//! Where batches go and with which credential — decided here, once, for every platform.
//!
//! A platform hands over exactly two things: the LiveKit server URL a room connects to and the
//! participant token it connects with (again on every token refresh). The core derives the
//! ingest URL, checks that the host is LiveKit Cloud, reads the token's unverified claims (the
//! observability grant, the expiry), and routes every batch to the project its session belongs
//! to, so two rooms talking to two projects never share a token or a destination.

use std::{
    collections::HashMap,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{
    alphabet,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
    Engine,
};
use tokio::time::Instant;

use crate::{cache::diagnostic, telemetry::TelemetryResource};

/// The environment variable that points every upload at a collector of your own — a local
/// OpenTelemetry collector for end-to-end tests. Not part of any platform API: set it in the
/// test process's environment before the pipeline starts. Either a URL with a `logs` path
/// segment (its traces URL replaces that segment with `traces`) or a base URL
/// (`http://localhost:4318`, OTLP paths `/v1/logs` and `/v1/traces` are appended).
pub const ENDPOINT_OVERRIDE_ENV: &str = "LK_TELEMETRY_ENDPOINT";

/// The longest a token is believed to stay valid, whatever its `exp` says.
const MAX_TOKEN_LIFETIME: Duration = Duration::from_secs(366 * 24 * 60 * 60);

/// LiveKit Cloud project hosts: `<project>.livekit.cloud` in production,
/// `<project>.staging.livekit.cloud` in staging. Self-hosted servers have no ingest.
const CLOUD_SUFFIX: &str = ".livekit.cloud";

/// Which OTLP signal a batch carries; picks the ingest path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Signal {
    Logs,
    Traces,
}

/// A request target: URL per signal and the bearer token, when one is due.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Target {
    /// The project the batch is sent to (`None` for the test override): what its answer is
    /// attributed to — a 404, a disable, a pause.
    pub project: Option<String>,
    /// The OTLP logs endpoint.
    pub logs: String,
    /// The OTLP traces endpoint.
    pub traces: String,
    /// The bearer token to send, `None` for the test override.
    pub token: Option<String>,
}

impl Target {
    /// The endpoint for `signal`.
    pub fn url(&self, signal: Signal) -> &str {
        match signal {
            Signal::Logs => &self.logs,
            Signal::Traces => &self.traces,
        }
    }
}

/// What the unverified claims of a participant token say — enough to not send with a token the
/// collector is known to refuse. The signature is the collector's business.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Token {
    raw: String,
    /// `observability.write` or `observability.clientWrite`.
    grant: bool,
    /// From `exp`, on both clocks (see [`Expiry`]).
    expires: Option<Expiry>,
    /// The credential's identity (a hash of the raw token): what a refusal is recorded against.
    id: u64,
}

impl From<&str> for Token {
    /// Read a raw participant token's claims; a malformed one carries no grant.
    fn from(raw: &str) -> Self {
        let claims = raw
            .split('.')
            .nth(1)
            .and_then(|payload| {
                const URL_SAFE: GeneralPurpose = GeneralPurpose::new(
                    &alphabet::URL_SAFE,
                    GeneralPurposeConfig::new()
                        .with_decode_padding_mode(DecodePaddingMode::Indifferent),
                );
                URL_SAFE.decode(payload).ok()
            })
            .and_then(|json| serde_json::from_slice::<serde_json::Value>(&json).ok());
        let grant = claims.as_ref().is_some_and(|c| {
            let observability = &c["observability"];
            observability["write"].as_bool() == Some(true)
                || observability["clientWrite"].as_bool() == Some(true)
        });
        // Untrusted input, read conservatively: a past or negative `exp` is expired, and so is
        // one that is not a number at all; a fractional one counts in whole seconds; one beyond
        // any real token lifetime is clamped (an `Instant` that far out would overflow). Only a
        // token without `exp` has no known expiry.
        let expires = claims.as_ref().and_then(|c| c.get("exp")).map(|exp| {
            let now = unix_now_secs();
            let wall_secs = exp.as_f64().filter(|exp| exp.is_finite()).unwrap_or(0.0);
            let left = if wall_secs > now {
                Duration::from_secs_f64((wall_secs - now).min(MAX_TOKEN_LIFETIME.as_secs_f64()))
            } else {
                Duration::ZERO
            };
            let monotonic = Instant::now().checked_add(left).unwrap_or_else(Instant::now);
            Expiry { monotonic, wall_secs }
        });
        let id = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            raw.hash(&mut hasher);
            hasher.finish()
        };
        Self { raw: raw.to_owned(), grant, expires, id }
    }
}

/// When a token stops being usable, on both clocks. The monotonic one lets tests move time and
/// keeps a backward wall-clock jump from extending a token's life; the wall clock catches what
/// the monotonic one misses while the device sleeps (it stops on Android and Apple platforms),
/// so a token whose `exp` passed during a long sleep is not sent on resume. Either says expired.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Expiry {
    monotonic: Instant,
    /// `exp` as unix seconds; `0` for an `exp` that is not a finite number.
    wall_secs: f64,
}

impl Expiry {
    fn passed(&self) -> bool {
        Instant::now() >= self.monotonic || unix_now_secs() >= self.wall_secs
    }
}

fn unix_now_secs() -> f64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64();
    #[cfg(test)]
    let now = now + tests::WALL_OFFSET_SECS.with(|offset| offset.get());
    now
}

impl Token {
    fn expired(&self) -> bool {
        self.expires.is_some_and(|at| at.passed())
    }

    /// May be sent: carries the grant, not expired, not refused.
    fn usable(&self, refused: &Refusals) -> bool {
        self.grant && !self.expired() && !refused.contains(self)
    }
}

/// Why a project receives nothing (anymore). Each is logged once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dead {
    /// Not a LiveKit Cloud host (self-hosted, a typo): there is no ingest to talk to.
    NotCloud,
    /// The project's own token carries no observability grant: the customer did not opt in.
    NoGrant,
    /// The collector answered 404: no client ingest on this host. Revived by the next token
    /// (a new connect or refresh), so a misrouted answer cannot silence a project for good.
    NotFound,
    /// The collector said the project's data recording is disabled by its owner.
    Disabled,
}

/// One LiveKit Cloud project, keyed by its host.
#[derive(Debug, Default)]
struct Project {
    /// The latest token any room handed over for the project: what process-level batches and
    /// batches from a previous launch are sent with.
    latest: Option<Token>,
    /// A token with the grant was seen: the customer opted in. Refreshed tokens may lack the
    /// grant (today's server drops it on refresh) without withdrawing that.
    consented: bool,
    dead: Option<Dead>,
}

/// Offer `new` for a token slot: a refused token is never taken, into any slot; a token with the
/// grant wins; one without it does not replace a usable granted token (today's refreshes drop
/// the grant).
fn offer(slot: &mut Option<Token>, new: &Token, refused: &Refusals) {
    if refused.contains(new) {
        return;
    }
    let keep = slot.as_ref().is_some_and(|t| t.raw == new.raw || (!new.grant && t.usable(refused)));
    if !keep {
        *slot = Some(new.clone());
    }
}

/// Credentials the collector refused, by identity, shared by every slot: a refused token is never
/// sent again, whichever Room or project hands it over. An entry lives until its token expires;
/// tokens without `exp` stay refused for the life of the process.
// ponytail: grows with refusals of tokens without `exp` (LiveKit tokens always carry one); a cap
// if a server ever mints tokens without expiry.
#[derive(Debug, Default)]
struct Refusals(HashMap<u64, Option<Expiry>>);

impl Refusals {
    fn contains(&self, token: &Token) -> bool {
        self.0.contains_key(&token.id)
    }

    /// Returns whether the refusal is new.
    fn add(&mut self, token: &Token) -> bool {
        self.prune();
        self.0.insert(token.id, token.expires).is_none()
    }

    /// Forget refusals whose token expired, when the next refusal comes in (not at routine
    /// cleanup: pruning there is the open decision of review 4486909931, since it would let a
    /// later handover of a forgotten refused token go out once). The monotonic clock alone
    /// decides, as it did before the wall-clock expiry was added: a wall-clock correction must
    /// not forget a refusal that a later correction would make sendable again.
    fn prune(&mut self) {
        let now = Instant::now();
        self.0.retain(|_, expires| expires.is_none_or(|at| now < at.monotonic));
    }
}

/// The owner of process-level records (device state, pre-room errors, self-telemetry): no Room,
/// so they go to the latest project with its latest token.
pub(crate) const PROCESS_OWNER: &str = "process";

/// Where a batch is headed.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Route {
    /// Ready: send now.
    Send(Target),
    /// Keep it cached: no destination yet, or no usable token (missing, expired, grant-less,
    /// refused) until the platform hands over a fresh one. A hard hold: no escape hatch sends
    /// it anyway.
    Wait,
    /// Drop it: its project receives nothing.
    Drop,
}

/// A [`Route`] by reference: what [`Destinations::alive`] checks at the door, without formatting
/// the ingest URLs or cloning the token a [`Target`] carries.
enum Resolved<'a> {
    Override(&'a Target),
    Send { host: &'a str, token: &'a Token },
    Wait,
    Drop,
}

/// Every project and session this process talks to, plus the test override. Tokens live here,
/// in memory only: never persisted, never in a batch.
#[derive(Debug, Default)]
pub(crate) struct Destinations {
    projects: HashMap<String, Project>,
    /// Unowned recomputable dead projects were compacted. They still count toward all-dead
    /// routing, but never override a currently alive project or a new Room's own token.
    compacted_dead: bool,
    /// Each Room session's own latest token per project, by (host, session id): its batches for
    /// that project are sent with it and never with another Room's, nor with the token it later
    /// got for another project.
    sessions: HashMap<(String, String), Token>,
    /// Each Room session's first project: where the records it captured before it had a server
    /// go. A Room's records never fall back to another Room's project.
    rooms: HashMap<String, String>,
    refused: Refusals,
    /// The host process-level batches (device state, pre-room logs, self-telemetry) go to: the
    /// project most recently handed a token, while it is alive.
    latest: Option<String>,
    /// [`ENDPOINT_OVERRIDE_ENV`]: every batch goes there, no Cloud rules, no token.
    endpoint_override: Option<Target>,
    /// The query that Cloud ingest URLs carry: see [`client_query`].
    client_query: String,
}

impl Destinations {
    /// No projects yet. With `endpoint_override` (see [`ENDPOINT_OVERRIDE_ENV`]) every batch goes
    /// there instead.
    pub fn new(endpoint_override: Option<&str>) -> Self {
        Self {
            endpoint_override: endpoint_override
                .filter(|e| !e.is_empty())
                .and_then(override_target),
            ..Self::default()
        }
    }

    /// Name the reporting SDK in every Cloud ingest URL (see [`client_query`]). Without one, the
    /// URLs carry no query.
    pub fn with_sdk(mut self, sdk: Option<&TelemetryResource>) -> Self {
        self.client_query = sdk.map(client_query).unwrap_or_default();
        self
    }

    /// The first project a Room session was routed to: where what it captured before it had a
    /// server belongs.
    pub fn first_project(&self, owner: &str) -> Option<String> {
        self.rooms.get(owner).cloned()
    }

    /// Whether every batch goes to the test override.
    pub fn has_override(&self) -> bool {
        self.endpoint_override.is_some()
    }

    /// Session `owner`'s server URL and token (at connect, and again on every refresh). Returns
    /// the project key its batches carry, or `None` when the URL has no host.
    pub fn set(&mut self, url: &str, token: &str, owner: &str) -> Option<String> {
        let Server { key: host, cloud } = Server::parse(url)?;
        if self.endpoint_override.is_some() {
            return Some(host);
        }
        // The first project is the Room's even when it receives nothing: what the Room captured
        // before it had a server belongs there, and is dropped with it.
        self.rooms.entry(owner.to_owned()).or_insert_with(|| host.clone());
        let project = self.projects.entry(host.clone()).or_default();
        if project.dead.is_none() && !cloud {
            project.dead = Some(Dead::NotCloud);
            diagnostic(
                log::Level::Warn,
                format!("{host} is not LiveKit Cloud: client telemetry stays on this device"),
            );
        }
        if matches!(project.dead, Some(Dead::NotCloud | Dead::Disabled)) {
            return Some(host);
        }
        let token = Token::from(token);
        if project.dead == Some(Dead::NotFound) {
            diagnostic(log::Level::Debug, format!("new token for {host}: trying its ingest again"));
            project.dead = None;
        }
        if token.grant {
            project.consented = true;
            if project.dead == Some(Dead::NoGrant) {
                project.dead = None;
            }
        } else if !project.consented && project.dead.is_none() {
            project.dead = Some(Dead::NoGrant);
            diagnostic(
                log::Level::Info,
                format!("the token for {host} has no observability grant: telemetry stays local"),
            );
        }
        offer(&mut project.latest, &token, &self.refused);
        let key = (host.clone(), owner.to_owned());
        let mut own = self.sessions.remove(&key);
        offer(&mut own, &token, &self.refused);
        self.sessions.extend(own.map(|own| (key, own)));
        self.latest = Some(host.clone());
        Some(host)
    }

    /// Where a batch goes: `host` is its project as captured with its records, `owner` the
    /// session that produced them. A Room known to this process sends with its own latest token
    /// for that project and waits when it has none; process-level batches and a previous
    /// launch's use the project's latest. A Room's records captured before it had a server go
    /// to its first project, never to another Room's.
    pub fn route(&self, host: Option<&str>, owner: Option<&str>) -> Route {
        match self.resolve(host, owner) {
            Resolved::Override(target) => Route::Send(target.clone()),
            Resolved::Send { host, token } => Route::Send(Target {
                project: Some(host.to_owned()),
                logs: ingest_url(host, Signal::Logs, &self.client_query),
                traces: ingest_url(host, Signal::Traces, &self.client_query),
                token: Some(token.raw.clone()),
            }),
            Resolved::Wait => Route::Wait,
            Resolved::Drop => Route::Drop,
        }
    }

    /// [`route`](Self::route)'s decision, before anything is built for it.
    fn resolve<'a>(&'a self, host: Option<&'a str>, owner: Option<&'a str>) -> Resolved<'a> {
        if let Some(target) = &self.endpoint_override {
            return Resolved::Override(target);
        }
        let room = owner.filter(|o| *o != PROCESS_OWNER);
        let host = match (host, room) {
            (Some(host), _) => host,
            (None, Some(room)) => match self.rooms.get(room) {
                Some(first) => first.as_str(),
                None => return Resolved::Wait,
            },
            (None, None) => match self.fallback() {
                Some(host) => host,
                // Nothing to talk to yet: wait. Only dead projects so far: nobody will ever
                // take process-level data, so it is not kept either.
                None if self.all_dead() => return Resolved::Drop,
                None => return Resolved::Wait,
            },
        };
        let Some(project) = self.projects.get(host) else { return Resolved::Wait };
        if project.dead.is_some() {
            return Resolved::Drop;
        }
        let token = match room {
            Some(room) if self.rooms.contains_key(room) => {
                self.sessions.get(&(host.to_owned(), room.to_owned()))
            }
            _ => project.latest.as_ref(),
        };
        match token {
            Some(token) if token.usable(&self.refused) => Resolved::Send { host, token },
            _ => Resolved::Wait,
        }
    }

    /// The host of the project process-level batches go to: the latest, else any alive one.
    fn fallback(&self) -> Option<&str> {
        let alive = |host: &&String| self.projects.get(*host).is_some_and(|p| p.dead.is_none());
        self.latest
            .as_ref()
            .filter(alive)
            .or_else(|| self.projects.keys().find(alive))
            .map(String::as_str)
    }

    fn all_dead(&self) -> bool {
        (self.compacted_dead || !self.projects.is_empty())
            && self.projects.values().all(|p| p.dead.is_some())
    }

    /// Whether session `owner`, routed to `host`, should still collect: `false` once its
    /// project is known to receive nothing, so its records are dropped at the door instead of
    /// cached. A Room without a server yet waits for its first project, like [`route`](Self::route).
    pub fn alive(&self, host: Option<&str>, owner: Option<&str>) -> bool {
        !matches!(self.resolve(host, owner), Resolved::Drop)
    }

    /// The collector refused `token` (401/403): it is not sent again, from any slot; batches that
    /// would use it wait for the next one.
    pub fn refuse(&mut self, token: &str) {
        if self.refused.add(&Token::from(token)) {
            diagnostic(
                log::Level::Warn,
                "the collector refused a token; waiting for a new one".into(),
            );
        }
    }

    /// Keep credentials only where something still needs them. `live` maps every session still
    /// alive — held by its Room, or by records, windows or spans not yet cached — to its current
    /// project; its credentials stay (for each project it was routed to: records it captured for
    /// an earlier project may still be queued). `backlog` is (project or none, owner) of every
    /// cached batch: their credentials stay too. Project-level copies stay while a live session
    /// is routed there or the backlog has batches for the project (process-level batches: the
    /// latest project).
    pub fn retain_owners(
        &mut self,
        live: &HashMap<String, Option<String>>,
        backlog: &std::collections::HashSet<(Option<String>, String)>,
    ) {
        // A Room's batch captured before it had a server is cached without a project: it goes
        // to that Room's first project, so it backs that project's credential.
        let backlog: std::collections::HashSet<(Option<String>, String)> = backlog
            .iter()
            .map(|(host, owner)| match (host, self.rooms.get(owner)) {
                (None, Some(first)) if owner != PROCESS_OWNER => {
                    (Some(first.clone()), owner.clone())
                }
                _ => (host.clone(), owner.clone()),
            })
            .collect();
        let backed =
            |host: &str, owner: &str| backlog.contains(&(Some(host.to_owned()), owner.to_owned()));
        self.sessions.retain(|(host, owner), _| backed(host, owner) || live.contains_key(owner));
        self.rooms
            .retain(|owner, _| live.contains_key(owner) || backlog.iter().any(|(_, o)| o == owner));
        let unrouted = backlog.iter().any(|(host, _)| host.is_none());
        let latest = self.latest.clone();
        // A kept Room credential or first project keeps its project's entry too.
        let held: std::collections::HashSet<String> = self
            .sessions
            .keys()
            .map(|(host, _)| host)
            .chain(self.rooms.values())
            .cloned()
            .collect();
        // Compact only state a later handover can recompute. Disabled is authoritative for
        // the process; a 404 may also carry earlier consent that a grantless refresh cannot
        // reconstruct. Current owners/backlog keep their complete routing state.
        self.projects.retain(|host, project| {
            let needed = live.values().any(|route| route.as_deref() == Some(host))
                || backlog.iter().any(|(h, _)| h.as_deref() == Some(host))
                || (unrouted && latest.as_deref() == Some(host))
                || held.contains(host);
            if !needed {
                project.latest = None;
            }
            if needed {
                return true;
            }
            match project.dead {
                Some(Dead::Disabled) => true,
                Some(Dead::NotFound) if project.consented => true,
                Some(_) => {
                    self.compacted_dead = true;
                    false
                }
                None => false,
            }
        });
        if self.latest.as_ref().is_some_and(|host| !self.projects.contains_key(host)) {
            self.latest = None;
        }
        // Release retired ownership allocations too; retaining entries alone leaves the
        // largest historical table allocated. Keep spare capacity proportional to live state.
        self.projects.shrink_to(self.projects.len().saturating_mul(2));
        self.sessions.shrink_to(self.sessions.len().saturating_mul(2));
        self.rooms.shrink_to(self.rooms.len().saturating_mul(2));
    }

    /// How many credentials are held, Room and project copies together.
    #[cfg(test)]
    pub fn credentials(&self) -> usize {
        self.sessions.len() + self.projects.values().filter(|p| p.latest.is_some()).count()
    }

    /// Whether something may still be sent to the project on `host`: a live session is routed
    /// there or a cached batch is for it (see [`retain_owners`](Self::retain_owners)), and it
    /// is not known to receive nothing.
    pub fn in_use(&self, host: &str) -> bool {
        self.projects.get(host).is_some_and(|project| project.dead.is_none())
    }

    /// Try `host`'s ingest again if it answered 404 (a reconnect). Returns whether it did.
    pub fn revive(&mut self, host: &str) -> bool {
        match self.projects.get_mut(host) {
            Some(project) if project.dead == Some(Dead::NotFound) => {
                project.dead = None;
                true
            }
            _ => false,
        }
    }

    /// The project on `host` receives nothing (see [`Dead`] for how long).
    pub fn kill(&mut self, host: &str, why: Dead) {
        let project = self.projects.entry(host.to_owned()).or_default();
        if project.dead.is_none() {
            match why {
                Dead::NotFound => diagnostic(
                    log::Level::Warn,
                    format!("{host} has no client telemetry ingest; going silent"),
                ),
                Dead::Disabled => diagnostic(
                    log::Level::Warn,
                    format!("{host} disabled data recording; going silent"),
                ),
                Dead::NotCloud | Dead::NoGrant => {}
            }
            project.dead = Some(why);
        }
    }
}

/// A server URL, parsed (WHATWG URL rules, the same a browser or `URLSession` applies): its
/// routing key (a Cloud project's host, or `<scheme>+` and the escaped host and port for any other
/// URL, for example `ws+localhost%3A7880`) and whether it is a LiveKit Cloud project a token may be
/// sent to. The key ends every cached batch's id, which is a file name: it holds no character a
/// file name cannot hold on any platform.
struct Server {
    key: String,
    cloud: bool,
}

impl Server {
    fn parse(url: &str) -> Option<Self> {
        let url = url::Url::parse(url).ok()?;
        // An absolute DNS name ends in one dot and names the same host.
        let host = url.host_str()?;
        let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
        if host.is_empty() {
            return None;
        }
        let key = match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.clone(),
        };
        // Credentials only ever go to `https://<project>.livekit.cloud/…`, built from the
        // validated host alone: a TLS scheme, a domain of letters, digits, `-` and `.` (a DNS
        // hostname) under the Cloud suffix with a label of its own, the default port, no
        // userinfo. Anything else — a look-alike that only a string check would accept
        // (`evil.example\.livekit.cloud` is host `evil.example`), a plaintext scheme, an odd port
        // — is not Cloud.
        let cloud = matches!(url.scheme(), "wss" | "https")
            && matches!(url.host(), Some(url::Host::Domain(_)))
            && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
            && host.strip_suffix(CLOUD_SUFFIX).is_some_and(|label| !label.is_empty())
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none();
        // A non-Cloud URL never shares a key with a Cloud host: it can neither feed nor kill it.
        let key = if cloud { key } else { format!("{}+{}", url.scheme(), file_safe(&key)) };
        Some(Self { key, cloud })
    }
}

/// `text` with every byte other than a lowercase letter, a digit, `.`, `-` or `_` written as
/// `%XX`: a port's `:`, the brackets and colons of an IPv6 address and the `*` or `"` a URL host
/// may hold are not allowed in a Windows file name.
fn file_safe(text: &str) -> String {
    let mut safe = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'_' => safe.push(byte as char),
            _ => safe.push_str(&format!("%{byte:02X}")),
        }
    }
    safe
}

/// `https://<host>/observability/client/{logs,traces}/otlp/v0`: the client table set.
fn ingest_url(host: &str, signal: Signal, query: &str) -> String {
    let signal = match signal {
        Signal::Logs => "logs",
        Signal::Traces => "traces",
    };
    format!("https://{host}/observability/client/{signal}/otlp/v0{query}")
}

/// `?sdk=<sdk>&version=<version>`, the parameters and values that signaling's connect URL
/// carries, so the collector can read them with the same parser and filter uploads by SDK
/// without decoding a batch.
fn client_query(sdk: &TelemetryResource) -> String {
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("sdk", sdk.sdk.client_info_name())
        .append_pair("version", &sdk.sdk_version)
        .finish();
    format!("?{query}")
}

/// The targets of [`ENDPOINT_OVERRIDE_ENV`]; `None` (logged) when it is not an HTTP URL, so no
/// batch is ever built for a request the transport cannot make.
fn override_target(endpoint: &str) -> Option<Target> {
    let endpoint = endpoint.trim_end_matches('/');
    let url = url::Url::parse(endpoint).ok().filter(|u| matches!(u.scheme(), "http" | "https"));
    let Some(mut url) = url else {
        log::warn!("{ENDPOINT_OVERRIDE_ENV} is not an HTTP URL: ignoring it");
        return None;
    };
    // A logs URL has a whole `logs` path segment; its traces URL swaps that segment.
    let traces = url.path_segments().and_then(|segments| {
        let mut segments: Vec<String> = segments.map(str::to_owned).collect();
        let logs = segments.iter().rposition(|s| s == "logs")?;
        segments[logs] = "traces".to_owned();
        Some(segments.join("/"))
    });
    let (logs, traces) = match traces {
        Some(path) => {
            url.set_path(&path);
            (endpoint.to_owned(), url.to_string())
        }
        None => (format!("{endpoint}/v1/logs"), format!("{endpoint}/v1/traces")),
    };
    Some(Target { project: None, logs, traces, token: None })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An unsigned JWT with these claims — enough for the core, which never verifies.
    pub(crate) fn jwt(claims: serde_json::Value) -> String {
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        format!(
            "{}.{}.sig",
            engine.encode(br#"{"alg":"HS256"}"#),
            engine.encode(claims.to_string())
        )
    }

    pub(crate) fn granted(ttl_secs: u64) -> String {
        let exp = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_secs() + ttl_secs;
        jwt(serde_json::json!({ "exp": exp, "observability": { "write": true } }))
    }

    pub(crate) fn grantless(ttl_secs: u64) -> String {
        let exp = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_secs() + ttl_secs;
        jwt(serde_json::json!({ "exp": exp, "video": { "roomJoin": true } }))
    }

    fn send(route: Route) -> Target {
        match route {
            Route::Send(target) => target,
            other => panic!("expected a target, got {other:?}"),
        }
    }

    #[test]
    fn cloud_ingest_urls_name_the_sdk_as_signaling_does() {
        let sdk = |sdk, version: &str| TelemetryResource {
            sdk,
            sdk_version: version.into(),
            os_name: "iOS".into(),
            os_version: "18.5".into(),
            device_model: None,
        };
        let token = granted(600);
        for (resource, query) in [
            (sdk(crate::Sdk::Swift, "2.9.0"), "?sdk=swift&version=2.9.0"),
            (sdk(crate::Sdk::ReactNative, "2.9.0-beta.1"), "?sdk=reactnative&version=2.9.0-beta.1"),
            (sdk(crate::Sdk::Flutter, "2.5.0+1"), "?sdk=flutter&version=2.5.0%2B1"),
        ] {
            let mut d = Destinations::new(None).with_sdk(Some(&resource));
            let host = d.set("wss://proj.livekit.cloud", &token, "s");
            let target = send(d.route(host.as_deref(), Some("s")));
            let base = "https://proj.livekit.cloud/observability/client";
            assert_eq!(target.logs, format!("{base}/logs/otlp/v0{query}"));
            assert_eq!(target.traces, format!("{base}/traces/otlp/v0{query}"));
        }

        let mut unnamed = Destinations::new(None).with_sdk(None);
        let host = unnamed.set("wss://proj.livekit.cloud", &token, "s");
        let target = send(unnamed.route(host.as_deref(), Some("s")));
        assert_eq!(target.logs, "https://proj.livekit.cloud/observability/client/logs/otlp/v0");
    }

    #[test]
    fn only_livekit_cloud_hosts_get_an_ingest_url() {
        let mut d = Destinations::default();
        let token = granted(600);
        let host = d.set("wss://Proj.LiveKit.Cloud/rtc?access_token=x#f", &token, "s");
        assert_eq!(host.as_deref(), Some("proj.livekit.cloud"));
        let target = send(d.route(host.as_deref(), Some("s")));
        assert_eq!(target.logs, "https://proj.livekit.cloud/observability/client/logs/otlp/v0");
        assert_eq!(target.traces, "https://proj.livekit.cloud/observability/client/traces/otlp/v0");
        assert_eq!(target.token.as_deref(), Some(token.as_str()));

        let staging = d.set("https://p.staging.livekit.cloud", &token, "s");
        assert!(matches!(d.route(staging.as_deref(), None), Route::Send(_)), "staging is Cloud");

        for url in
            ["ws://localhost:7880", "wss://livekit.example.com", "wss://livekit.cloud.evil.io"]
        {
            let host = d.set(url, &token, "s");
            assert_eq!(d.route(host.as_deref(), None), Route::Drop, "{url}: no ingest");
        }
        assert_eq!(d.set("nonsense", &token, "s"), None);
        let empty = d.set("wss:///rtc", &token, "s"); // the parser reads host `rtc`
        assert_eq!(d.route(empty.as_deref(), None), Route::Drop);
    }

    /// Whatever a string check would accept, the token only goes to a host the URL parser agrees is
    /// `<project>.livekit.cloud`, over TLS, on the default port, without userinfo — and the
    /// endpoint is built from that host alone.
    #[test]
    fn look_alike_server_urls_never_get_the_token() {
        let token = granted(600);
        for url in [
            "wss://evil.example\\.livekit.cloud",
            "wss://evil.example\\x.livekit.cloud/rtc",
            "wss://user:pass@p.livekit.cloud",
            "wss://evil.example@p.livekit.cloud",
            "wss://p.livekit.cloud:8443",
            "ws://p.livekit.cloud",
            "http://p.livekit.cloud",
            "wss://livekit.cloud",
            "wss://.livekit.cloud",
            "wss://p.livekit.cloud.evil.io",
            "wss://p.livekit.cloud%2eevil.io",
            "wss://evil.io#.livekit.cloud",
            "wss://evil.io?.livekit.cloud",
            "wss://[::1]",
            "wss://1.2.3.4",
            "wss://p.livekit.cloud\u{0}.evil",
        ] {
            let mut d = Destinations::default();
            let host = d.set(url, &token, "s");
            let route = d.route(host.as_deref(), Some("s"));
            assert!(!matches!(route, Route::Send(_)), "{url} → {host:?} must not get the token");
        }
        let mut d = Destinations::default();
        let host = d.set("WSS://P.LiveKit.Cloud:443/rtc?x=1#y", &token, "s");
        let target = send(d.route(host.as_deref(), Some("s")));
        assert_eq!(target.logs, "https://p.livekit.cloud/observability/client/logs/otlp/v0");
    }

    /// An absolute DNS name (`p.livekit.cloud.`) is the same project: its key and ingest URL
    /// drop the trailing dot.
    #[test]
    fn a_trailing_dot_names_the_same_cloud_project() {
        let mut d = Destinations::default();
        let token = granted(600);
        let host = d.set("wss://p.livekit.cloud./rtc", &token, "s");
        assert_eq!(host.as_deref(), Some("p.livekit.cloud"));
        let target = send(d.route(host.as_deref(), Some("s")));
        assert_eq!(target.logs, "https://p.livekit.cloud/observability/client/logs/otlp/v0");
        assert_eq!(d.set("wss://p.livekit.cloud/rtc", &token, "s"), host, "one key");
        for url in ["wss://livekit.cloud.", "wss://.livekit.cloud.", "wss://p.livekit.cloud.."] {
            let mut d = Destinations::default();
            let host = d.set(url, &token, "s");
            assert_ne!(host.as_deref(), Some("p.livekit.cloud"), "{url}");
            assert!(!matches!(d.route(host.as_deref(), Some("s")), Route::Send(_)), "{url}");
        }
    }

    #[test]
    fn a_token_without_the_grant_is_not_consent() {
        let mut d = Destinations::default();
        let host = d.set("wss://p.livekit.cloud", &grantless(600), "s");
        assert_eq!(d.route(host.as_deref(), Some("s")), Route::Drop, "never opted in");
        assert_eq!(d.route(None, None), Route::Drop, "and no project takes process data");
        let host = d.set("wss://p.livekit.cloud", &granted(600), "s");
        assert!(matches!(d.route(host.as_deref(), Some("s")), Route::Send(_)), "a grant opts in");
    }

    #[tokio::test(start_paused = true)]
    async fn a_refresh_that_drops_the_grant_keeps_the_granted_token_until_it_expires() {
        let mut d = Destinations::default();
        let join = granted(60);
        let host = d.set("wss://p.livekit.cloud", &join, "s");
        d.set("wss://p.livekit.cloud", &grantless(600), "s");
        assert_eq!(send(d.route(host.as_deref(), Some("s"))).token, Some(join), "still granted");
        tokio::time::advance(Duration::from_secs(61)).await;
        assert_eq!(d.route(host.as_deref(), Some("s")), Route::Wait, "expired: hold, never drop");
        let refreshed = granted(600);
        d.set("wss://p.livekit.cloud", &refreshed, "s");
        assert_eq!(send(d.route(host.as_deref(), Some("s"))).token, Some(refreshed));
    }

    #[test]
    fn a_refused_token_is_never_sent_again() {
        let mut d = Destinations::default();
        let first = granted(600);
        let host = d.set("wss://p.livekit.cloud", &first, "s").expect("host");
        d.refuse(&first);
        assert_eq!(d.route(Some(&host), Some("s")), Route::Wait);
        d.set("wss://p.livekit.cloud", &first, "s");
        assert_eq!(d.route(Some(&host), Some("s")), Route::Wait, "handing it over again: still no");
        d.set("wss://p.livekit.cloud", &granted(900), "s");
        assert!(matches!(d.route(Some(&host), Some("s")), Route::Send(_)));
    }

    // Tests only: seconds added to the wall clock this thread reads, to model a clock
    // correction without touching the system clock.
    thread_local! {
        pub(super) static WALL_OFFSET_SECS: std::cell::Cell<f64> = const { std::cell::Cell::new(0.0) };
    }

    /// A refused token stays refused while a slot still holds it, whatever the wall clock did
    /// in between: a forward jump past `exp` before the 401 lands, then a correction back,
    /// must not let the same token go out again from the Room's slot.
    #[test]
    fn a_refused_token_stays_refused_across_a_wall_clock_jump() {
        let mut d = Destinations::default();
        let token = granted(600);
        let host = d.set("wss://p.livekit.cloud", &token, "s").expect("host");
        assert!(matches!(d.route(Some(&host), Some("s")), Route::Send(_)));
        let live: HashMap<String, Option<String>> = [("s".to_owned(), Some(host.clone()))].into();
        // The wall clock jumps 1,200 s ahead, past `exp`, before the collector's 401 lands.
        WALL_OFFSET_SECS.with(|offset| offset.set(1_200.0));
        d.refuse(&token);
        d.retain_owners(&live, &Default::default());
        // The clock is corrected back; the Room's slot still holds the token.
        WALL_OFFSET_SECS.with(|offset| offset.set(0.0));
        assert_eq!(d.route(Some(&host), Some("s")), Route::Wait, "refused, whatever the clock did");
        // Control: with no jump the same sequence waits as well.
        let mut d = Destinations::default();
        let host = d.set("wss://p.livekit.cloud", &token, "s").expect("host");
        d.refuse(&token);
        d.retain_owners(&live, &Default::default());
        assert_eq!(d.route(Some(&host), Some("s")), Route::Wait);
    }

    /// A refusal outlives the Room that held the token: with the wall clock jumped past `exp`
    /// when the 401 lands, the Room retired, and the clock corrected back, a new Room handing
    /// over the identical token is still refused. Once the token's established validity has
    /// passed on the monotonic clock and nothing holds it, the refusal goes (bounded retention).
    #[tokio::test(start_paused = true)]
    async fn a_refusal_outlives_the_room_that_held_the_token_across_a_wall_clock_jump() {
        let mut d = Destinations::default();
        let token = granted(600);
        let host = d.set("wss://p.livekit.cloud", &token, "s").expect("host");
        WALL_OFFSET_SECS.with(|offset| offset.set(1_200.0));
        d.refuse(&token);
        // The Room is gone with nothing cached: its slot retires, the refusal must not.
        d.retain_owners(&Default::default(), &Default::default());
        WALL_OFFSET_SECS.with(|offset| offset.set(0.0));
        d.set("wss://p.livekit.cloud", &token, "t");
        assert_eq!(d.route(Some(&host), Some("t")), Route::Wait, "the same token stays refused");
        assert!(d.refused.contains(&Token::from(token.as_str())));
        // Past the token's established validity with nothing holding it, the next refusal of
        // another token forgets it (the published head's rule); routine cleanup never does.
        let mut d = Destinations::default();
        d.set("wss://p.livekit.cloud", &token, "s");
        WALL_OFFSET_SECS.with(|offset| offset.set(1_200.0));
        d.refuse(&token);
        WALL_OFFSET_SECS.with(|offset| offset.set(0.0));
        d.retain_owners(&Default::default(), &Default::default());
        assert!(d.refused.contains(&Token::from(token.as_str())), "kept until the deadline");
        tokio::time::advance(Duration::from_secs(700)).await;
        d.retain_owners(&Default::default(), &Default::default());
        assert!(d.refused.contains(&Token::from(token.as_str())), "cleanup forgets nothing");
        d.refuse(&granted(60));
        assert!(!d.refused.contains(&Token::from(token.as_str())), "the next refusal does");
    }

    /// The monotonic clock runs past the token's validity while the wall clock stands still (a
    /// backward correction, or a wall clock that was ahead): with the old Room still alive and
    /// holding the refused token, routine cleanup must not forget the refusal, or a new Room
    /// handing over the identical token re-reads a future deadline and sends it.
    #[tokio::test(start_paused = true)]
    async fn a_refused_token_held_by_a_live_room_stays_refused_past_its_monotonic_deadline() {
        let mut d = Destinations::default();
        let token = granted(600);
        let host = d.set("wss://p.livekit.cloud", &token, "s").expect("host");
        d.refuse(&token);
        let live: HashMap<String, Option<String>> = [("s".to_owned(), Some(host.clone()))].into();
        tokio::time::advance(Duration::from_secs(601)).await;
        d.retain_owners(&live, &Default::default());
        d.set("wss://p.livekit.cloud", &token, "t");
        assert_eq!(d.route(Some(&host), Some("t")), Route::Wait, "the same token stays refused");
    }

    /// The same with the old Room retired before the monotonic deadline passed: the published
    /// head keeps the refusal (it forgets one only when another token is refused), and so does
    /// this head. Forgetting it at routine cleanup is the deferred decision of thread
    /// 4486909931: it would let a new Room send the refused token once more.
    #[tokio::test(start_paused = true)]
    async fn a_refused_token_stays_refused_after_its_holder_retired_and_its_deadline_passed() {
        let mut d = Destinations::default();
        let token = granted(600);
        let host = d.set("wss://p.livekit.cloud", &token, "s").expect("host");
        d.refuse(&token);
        d.retain_owners(&Default::default(), &Default::default());
        tokio::time::advance(Duration::from_secs(601)).await;
        d.retain_owners(&Default::default(), &Default::default());
        d.set("wss://p.livekit.cloud", &token, "t");
        assert_eq!(d.route(Some(&host), Some("t")), Route::Wait, "the same token stays refused");
        // The negative control, the published head's rule: the next refusal of another token
        // forgets a refusal whose established deadline passed while nothing held it.
        d.refuse(&granted(60));
        assert!(!d.refused.contains(&Token::from(token.as_str())), "forgotten at the next refusal");
    }

    #[test]
    fn rooms_never_borrow_each_others_tokens() {
        let mut d = Destinations::default();
        let (a, b, c) = (granted(600), granted(700), granted(800));
        let host_a = d.set("wss://a.livekit.cloud", &a, "room-a");
        let host_b = d.set("wss://b.livekit.cloud", &b, "room-b");
        d.set("wss://a.livekit.cloud", &c, "room-c"); // a second room on project a
        let target = send(d.route(host_a.as_deref(), Some("room-a")));
        assert!(target.logs.starts_with("https://a.") && target.token == Some(a.clone()));
        let target = send(d.route(host_a.as_deref(), Some("room-c")));
        assert_eq!(target.token, Some(c.clone()), "same project, its own token");
        let target = send(d.route(host_b.as_deref(), Some("room-b")));
        assert!(target.logs.starts_with("https://b.") && target.token == Some(b));
        d.refuse(&a);
        assert_eq!(d.route(host_a.as_deref(), Some("room-a")), Route::Wait, "no borrowing c");
        let previous_launch = send(d.route(host_a.as_deref(), Some("gone")));
        assert_eq!(previous_launch.token, Some(c), "a previous launch's batch: project's latest");
        d.kill("b.livekit.cloud", Dead::Disabled);
        assert!(send(d.route(None, None)).logs.starts_with("https://a."), "process: a live one");
    }

    /// A Room's batches keep the project they were captured for — after it reconnects to another
    /// project they still go to the first with the first project's token — and records it captured
    /// before it had a server never go to another Room's project.
    #[test]
    fn ownership_survives_a_room_changing_projects() {
        let mut d = Destinations::default();
        let (a, b) = (granted(600), granted(700));
        let host_a = d.set("wss://a.livekit.cloud", &a, "room").expect("a");
        d.set("wss://b.livekit.cloud", &b, "room");
        let target = send(d.route(Some(&host_a), Some("room")));
        assert!(target.logs.starts_with("https://a.") && target.token == Some(a));

        d.set("wss://c.livekit.cloud", &granted(800), "other");
        assert_eq!(d.route(None, Some("unconnected")), Route::Wait, "no borrowing c");
        let early = send(d.route(None, Some("room")));
        assert!(early.logs.starts_with("https://a."), "a Room's first project");
        assert!(matches!(d.route(None, Some(PROCESS_OWNER)), Route::Send(_)));
    }

    /// A refusal belongs to the credential — no slot, Room, project or process route can make it
    /// usable again — and credentials follow the live Rooms and their backlog, project-level copies
    /// included.
    #[test]
    fn refusals_stick_and_credentials_follow_live_rooms() {
        let mut d = Destinations::default();
        let tokens: Vec<String> = (0..40).map(|n| granted(600 + n)).collect();
        for (n, token) in tokens.iter().enumerate() {
            d.set("wss://p.livekit.cloud", token, &format!("room-{n}"));
            d.refuse(token);
        }
        for (n, token) in tokens.iter().enumerate() {
            let room = format!("room-{n}");
            d.set("wss://p.livekit.cloud", token, &room); // handed over again
            assert_eq!(d.route(Some("p.livekit.cloud"), Some(&room)), Route::Wait, "{n}");
            d.set("wss://p.livekit.cloud", token, &format!("new-{n}")); // by a new Room
            assert_eq!(d.route(Some("p.livekit.cloud"), Some(&format!("new-{n}"))), Route::Wait);
            assert_eq!(d.route(None, Some(PROCESS_OWNER)), Route::Wait, "{n}: process route");
            assert_eq!(d.route(Some("p.livekit.cloud"), Some("gone")), Route::Wait, "{n}: restart");
        }
        // Refuse A, let B become the latest, hand A over again: A stays refused everywhere.
        let (a, b) = (granted(900), granted(901));
        d.set("wss://q.livekit.cloud", &a, "ra");
        d.refuse(&a);
        d.set("wss://q.livekit.cloud", &b, "rb");
        d.set("wss://q.livekit.cloud", &a, "ra");
        let process = send(d.route(Some("q.livekit.cloud"), Some("gone")));
        assert_eq!(process.token, Some(b), "the project copy is b, never the refused a");

        // Churn: 50 projects, their Rooms gone, nothing cached: nothing is retained.
        for n in 0..50 {
            d.set(&format!("wss://c{n}.livekit.cloud"), &granted(1000 + n), &format!("churn-{n}"));
        }
        let live: HashMap<String, Option<String>> =
            [("rb".to_owned(), Some("q.livekit.cloud".to_owned()))].into();
        d.retain_owners(&live, &Default::default());
        assert_eq!(d.credentials(), 2, "rb's token and q's project copy, nothing else");
        let backlog = [(Some("q.livekit.cloud".to_owned()), "ra".to_owned())].into();
        d.set("wss://q.livekit.cloud", &granted(902), "ra");
        d.retain_owners(&Default::default(), &backlog);
        assert_eq!(d.credentials(), 2, "a gone Room's backlog keeps its credential and q's copy");
    }

    #[test]
    fn not_found_recovers_with_the_next_token_disabled_does_not() {
        let mut d = Destinations::default();
        let host = d.set("wss://p.livekit.cloud", &granted(600), "s").expect("host");
        d.kill(&host, Dead::NotFound);
        assert_eq!(d.route(Some(&host), Some("s")), Route::Drop);
        d.set("wss://p.livekit.cloud", &granted(700), "s");
        assert!(matches!(d.route(Some(&host), Some("s")), Route::Send(_)), "a new connect retries");
        d.kill(&host, Dead::Disabled);
        d.set("wss://p.livekit.cloud", &granted(800), "s");
        assert_eq!(d.route(Some(&host), Some("s")), Route::Drop, "the owner's switch stands");
    }

    #[test]
    fn the_override_takes_everything_without_a_token() {
        let d = Destinations::new(Some("http://localhost:4318/"));
        let target = send(d.route(None, None));
        assert_eq!(target.logs, "http://localhost:4318/v1/logs");
        assert_eq!(target.traces, "http://localhost:4318/v1/traces");
        assert_eq!(target.token, None);
        let full = Destinations::new(Some("https://h/observability/client/logs/otlp/v0"));
        assert_eq!(
            send(full.route(Some("ignored"), None)).traces,
            "https://h/observability/client/traces/otlp/v0"
        );
        let mut local = Destinations::new(Some("http://localhost:4318"));
        let host = local.set("ws://localhost:7880", "not-a-jwt", "s");
        assert!(matches!(local.route(host.as_deref(), Some("s")), Route::Send(_)));
    }

    #[test]
    fn an_override_that_is_not_an_http_url_is_ignored() {
        crate::test_log::capture();
        for endpoint in ["not a url", "localhost:4318", "ftp://collector/v1/logs", "/v1/logs"] {
            let d = Destinations::new(Some(endpoint));
            assert!(!d.has_override(), "{endpoint}");
            assert_eq!(d.route(None, None), Route::Wait, "{endpoint}: no collector, no override");
            let lines = crate::test_log::take();
            assert!(
                lines.iter().any(|l| l.contains(ENDPOINT_OVERRIDE_ENV)),
                "{endpoint}: {lines:?}"
            );
        }
    }

    #[test]
    fn the_override_swaps_only_a_whole_logs_segment() {
        let targets = |endpoint| {
            let target = send(Destinations::new(Some(endpoint)).route(None, None));
            (target.logs, target.traces)
        };
        assert_eq!(
            targets("http://logs-collector:4318"),
            (
                "http://logs-collector:4318/v1/logs".to_owned(),
                "http://logs-collector:4318/v1/traces".to_owned()
            )
        );
        assert_eq!(
            targets("http://collector:4318/catalogs"),
            (
                "http://collector:4318/catalogs/v1/logs".to_owned(),
                "http://collector:4318/catalogs/v1/traces".to_owned()
            )
        );
    }

    /// A plaintext or userinfo URL on a Cloud host gets a routing key of its own: it never
    /// revives the Cloud project with a token from an insecure connect, and never silences it.
    #[test]
    fn non_cloud_urls_never_share_a_routing_key_with_cloud() {
        let cloud = "p.livekit.cloud";
        let mut d = Destinations::default();
        d.set("wss://p.livekit.cloud", &grantless(600), "a");
        let plain = d.set("ws://p.livekit.cloud", &granted(600), "b");
        assert_ne!(plain.as_deref(), Some(cloud));
        assert_eq!(d.route(Some(cloud), Some("b")), Route::Drop, "still never opted in");
        assert_eq!(d.route(plain.as_deref(), Some("b")), Route::Drop, "not Cloud");

        let mut d = Destinations::default();
        d.set("wss://p.livekit.cloud", &granted(600), "a");
        d.kill(cloud, Dead::NotFound);
        d.set("ws://p.livekit.cloud", &granted(700), "b");
        assert_eq!(d.route(Some(cloud), Some("a")), Route::Drop, "only a Cloud connect revives");

        for first in ["ws://p.livekit.cloud", "wss://user@p.livekit.cloud"] {
            let mut d = Destinations::default();
            d.set(first, &granted(600), "a");
            let host = d.set("wss://p.livekit.cloud", &granted(600), "b");
            assert!(matches!(d.route(host.as_deref(), Some("b")), Route::Send(_)), "{first}");
        }
    }

    /// A secure registration followed by plaintext on the same hostname cannot share tokens.
    #[test]
    fn secure_then_plaintext_keeps_cloud_credentials_isolated() {
        let mut d = Destinations::default();
        let secure_token = granted(600);
        let cloud = d.set("wss://p.livekit.cloud", &secure_token, "secure").unwrap();
        for (n, scheme) in ["ws", "http"].into_iter().enumerate() {
            let owner = format!("plain-{n}");
            let plain = d.set(&format!("{scheme}://p.livekit.cloud"), &granted(700), &owner);
            assert_ne!(plain.as_deref(), Some(cloud.as_str()));
            assert_eq!(d.route(plain.as_deref(), Some(&owner)), Route::Drop);
            assert_eq!(d.route(None, Some(&owner)), Route::Drop);
            assert_eq!(
                send(d.route(Some(&cloud), Some("secure"))).token.as_deref(),
                Some(secure_token.as_str())
            );
            assert_eq!(send(d.route(None, None)).token.as_deref(), Some(secure_token.as_str()));
        }
        let control = granted(800);
        d.set("https://p.livekit.cloud", &control, "second-secure");
        assert_eq!(send(d.route(Some(&cloud), Some("second-secure"))).token, Some(control));
        assert_eq!(send(d.route(Some(&cloud), Some("secure"))).token, Some(secure_token));
    }

    #[test]
    fn a_room_without_a_project_waits_for_its_first_one() {
        let mut d = Destinations::default();
        d.set("ws://localhost:7880", &granted(600), "a");
        assert!(!d.alive(None, None), "process data: only dead projects so far");
        assert!(d.alive(None, Some("b")), "a Room without a server waits");
    }

    #[test]
    fn the_project_table_follows_the_live_sessions() {
        let mut d = Destinations::default();
        for n in 0..1000 {
            d.set(&format!("wss://p{n}.livekit.cloud"), &granted(600), &format!("room-{n}"));
        }
        d.kill("p0.livekit.cloud", Dead::Disabled);
        d.retain_owners(&Default::default(), &Default::default());
        assert_eq!(d.projects.len(), 1, "only the owner's switch stays");
        let route = d.route(Some("p0.livekit.cloud"), Some("room-0"));
        assert_eq!(route, Route::Drop, "and keeps the project silent");
    }

    #[test]
    fn routing_keys_are_file_names_on_every_platform() {
        // What Windows refuses in a file name: a routing key ends every cached batch's id.
        let refused = |c: char| c.is_control() || r#"<>:"/\|?*"#.contains(c);
        let urls = [
            "ws://localhost:7880",
            "wss://[::1]:7880",
            "wss://a*b\"c.example",
            "wss://x*y.livekit.cloud",
            "https://p.livekit.cloud:8443",
            "wss://p.livekit.cloud",
        ];
        let mut d = Destinations::default();
        let keys: Vec<String> =
            urls.iter().map(|url| d.set(url, &granted(600), "s").expect(url)).collect();
        assert!(keys.iter().all(|key| !key.contains(refused)), "{keys:?}");
        let distinct: std::collections::HashSet<&String> = keys.iter().collect();
        assert_eq!(distinct.len(), keys.len(), "distinct servers keep distinct keys: {keys:?}");
        assert_eq!(keys[5], "p.livekit.cloud", "a Cloud project is keyed by its host");
    }

    #[test]
    fn early_records_belong_to_a_first_project_that_is_not_cloud() {
        let mut d = Destinations::default();
        let token = granted(600);
        let first = d.set("ws://localhost:7880", &token, "room").expect("a host");
        d.set("wss://later.livekit.cloud", &token, "room");
        assert_eq!(d.first_project("room"), Some(first));
        assert_eq!(d.route(None, Some("room")), Route::Drop, "dropped with that project");
    }

    #[test]
    fn early_records_belong_to_a_first_project_that_is_disabled() {
        let mut d = Destinations::default();
        let token = granted(600);
        d.set("wss://disabled.livekit.cloud", &token, "other");
        d.kill("disabled.livekit.cloud", Dead::Disabled);
        d.set("wss://disabled.livekit.cloud", &token, "room");
        d.set("wss://later.livekit.cloud", &token, "room");
        assert_eq!(d.first_project("room").as_deref(), Some("disabled.livekit.cloud"));
        assert_eq!(d.route(None, Some("room")), Route::Drop, "dropped with that project");
    }

    #[test]
    fn a_dead_project_outlives_its_room() {
        for (url, token) in
            [("ws://localhost:7880", granted(600)), ("wss://p.livekit.cloud", grantless(600))]
        {
            let mut d = Destinations::default();
            d.set(url, &token, "room");
            d.retain_owners(&Default::default(), &Default::default());
            assert_eq!(d.route(None, Some(PROCESS_OWNER)), Route::Drop, "{url}");
            assert!(!d.alive(None, Some(PROCESS_OWNER)), "{url}: process data is not collected");
        }
    }

    /// Recomputable dead destinations leave no per-Room state after their last owner retires.
    #[test]
    fn dead_project_churn_is_compacted_without_reviving_process_capture() {
        let mut d = Destinations::default();
        for n in 0..1000 {
            d.set(&format!("ws://host-{n}.example"), &granted(600), "room");
            d.set(&format!("wss://p{n}.livekit.cloud"), &grantless(600), "room");
            d.retain_owners(&Default::default(), &Default::default());
        }
        assert!(d.projects.is_empty(), "unowned recomputable dead projects must compact");
        assert_eq!(d.projects.capacity(), 0);
        assert!(d.rooms.is_empty() && d.sessions.is_empty());
        assert_eq!((d.rooms.capacity(), d.sessions.capacity()), (0, 0));
        assert_eq!(d.credentials(), 0);
        assert!(d.latest.is_none(), "the last routing key must be released too");
        assert_eq!(d.route(None, None), Route::Drop);
        assert_eq!(d.route(None, Some("new-room")), Route::Wait);
        let token = granted(700);
        let host = d.set("wss://p0.livekit.cloud", &token, "new-room");
        assert_eq!(send(d.route(host.as_deref(), Some("new-room"))).token, Some(token));
        d.kill("p0.livekit.cloud", Dead::Disabled);
        assert_eq!(d.route(None, None), Route::Drop, "previously alive is now dead");
        d.retain_owners(&Default::default(), &Default::default());
        assert_eq!(d.route(None, None), Route::Drop);
        d.set("wss://p0.livekit.cloud", &granted(800), "late");
        assert_eq!(d.route(None, Some("late")), Route::Drop, "Disabled stays authoritative");
    }

    /// Current and queued owners retain routing, including consent remembered after a 404.
    #[test]
    fn compaction_preserves_needed_dead_routes_and_late_grantless_reconnects() {
        let mut d = Destinations::default();
        let host = d.set("wss://p.livekit.cloud", &granted(600), "room").unwrap();
        d.kill(&host, Dead::NotFound);
        d.retain_owners(&Default::default(), &Default::default());
        d.set("wss://p.livekit.cloud", &grantless(700), "late");
        assert_eq!(d.route(Some(&host), Some("late")), Route::Wait, "consent is remembered");
        let dead = d.set("wss://no.livekit.cloud", &grantless(600), "queued").unwrap();
        let backlog = [(None, "queued".to_owned())].into();
        d.retain_owners(&Default::default(), &backlog);
        assert_eq!(d.first_project("queued"), Some(dead));
        assert_eq!(d.route(None, Some("queued")), Route::Drop);
        d.set("wss://alive.livekit.cloud", &granted(600), "alive");
        assert!(matches!(d.route(None, None), Route::Send(_)));
        d.retain_owners(&Default::default(), &Default::default());
        // No live destination remains; only dead knowledge survives, never an historical-alive bit.
        assert_eq!(d.route(None, None), Route::Drop);
    }

    /// A past, negative, fractional-past or malformed `exp` is expired (a hard hold); only a
    /// missing one means no known expiry.
    #[tokio::test(start_paused = true)]
    async fn untrusted_expiry_claims_fail_closed() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_secs_f64();
        let token = |exp: serde_json::Value| {
            jwt(serde_json::json!({ "exp": exp, "observability": { "write": true } }))
        };
        for exp in [
            serde_json::json!(-1),
            serde_json::json!(0),
            serde_json::json!(now - 0.5),
            serde_json::json!(-1e308),
            serde_json::json!("tomorrow"),
            serde_json::json!(true),
            serde_json::json!(null),
            serde_json::json!({}),
        ] {
            let mut d = Destinations::default();
            let host = d.set("wss://p.livekit.cloud", &token(exp.clone()), "s");
            assert_eq!(d.route(host.as_deref(), Some("s")), Route::Wait, "exp {exp}: expired");
        }
        let mut d = Destinations::default();
        let host = d.set("wss://p.livekit.cloud", &token(serde_json::json!(now + 60.9)), "s");
        assert!(matches!(d.route(host.as_deref(), Some("s")), Route::Send(_)), "fractional future");
        let host = d.set("wss://p.livekit.cloud", &token(serde_json::json!(1e300)), "s");
        assert!(matches!(d.route(host.as_deref(), Some("s")), Route::Send(_)), "extreme: clamped");
    }

    /// The wall clock is checked too: the monotonic clock stops while the device sleeps, so a
    /// token whose `exp` passed during a long sleep is expired on resume.
    #[test]
    fn expiry_is_checked_on_the_wall_clock_too() {
        let mut token = Token::from(granted(600).as_str());
        assert!(!token.expired());
        token.expires.as_mut().expect("exp").wall_secs = unix_now_secs() - 1.0;
        assert!(token.expired(), "monotonic deadline ahead, wall-clock expiry passed");
        let mut d = Destinations::default();
        d.set("wss://p.livekit.cloud", &token.raw, "s");
        d.sessions
            .values_mut()
            .chain(d.projects.values_mut().filter_map(|p| p.latest.as_mut()))
            .for_each(|t| t.expires.as_mut().expect("exp").wall_secs = unix_now_secs() - 1.0);
        assert_eq!(d.route(Some("p.livekit.cloud"), Some("s")), Route::Wait, "a hard hold");
    }

    #[test]
    fn tokens_are_read_not_verified() {
        assert!(Token::from(granted(60).as_str()).grant);
        let client_write = jwt(serde_json::json!({ "observability": { "clientWrite": true } }));
        let parsed = Token::from(client_write.as_str());
        assert!(parsed.grant && parsed.expires.is_none(), "no exp: no known expiry");
        assert!(!Token::from("garbage").grant);
        assert!(!Token::from("a.!!!.c").grant);
    }
}
