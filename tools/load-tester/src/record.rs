use std::{
    num::NonZeroU32,
    ops::Range,
    time::{SystemTime, UNIX_EPOCH},
};

use livekit::RoomOptions;
use serde::{Deserialize, Serialize};

use crate::{
    media::{AudioProfile, VideoProfile},
    score::Scoring,
};

pub type UnixMs = u64;

pub const NULL_DECODER: &str = "NullVideoDecoder";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ParticipantId(pub u32);

impl ParticipantId {
    pub fn identity(self) -> String {
        format!("lt-{:05}", self.0)
    }

    pub fn parse(identity: &str) -> Option<Self> {
        identity.strip_prefix("lt-")?.parse().ok().map(Self)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Audio,
    Video,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Publish {
    #[default]
    Both,
    Audio,
    Video,
}

impl Publish {
    pub fn includes(self, kind: MediaKind) -> bool {
        match self {
            Publish::Both => true,
            Publish::Audio => kind == MediaKind::Audio,
            Publish::Video => kind == MediaKind::Video,
        }
    }

    fn is_both(&self) -> bool {
        *self == Publish::Both
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Slo {
    pub max_join_failures: u32,
    pub join_p95_ms: u32,
    pub ttff_p95_ms: u32,
    pub audio_mos_floor: f32,
    pub video_stall_ceiling: f32,
    pub max_disconnects: u32,
    pub max_missing_subscriptions: u32,
    pub max_bad_subscriptions: u32,
    pub max_video_pauses: u32,
    pub video_score_floor: Option<f32>,
    pub delay_ceiling_ms: Option<f32>,
}

impl Default for Slo {
    fn default() -> Self {
        Self {
            max_join_failures: 0,
            join_p95_ms: 5_000,
            ttff_p95_ms: 3_000,
            audio_mos_floor: 3.5,
            video_stall_ceiling: 0.05,
            max_disconnects: 0,
            max_missing_subscriptions: 0,
            max_bad_subscriptions: 0,
            max_video_pauses: 0,
            video_score_floor: None,
            delay_ceiling_ms: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TesterLimits {
    pub max_lag_ms: f32,
    pub max_thread_util: f32,
    pub max_cpu_share: f32,
    pub max_cpu_limited_layer_share: f32,
    pub max_udp_drops: u64,
}

impl Default for TesterLimits {
    fn default() -> Self {
        Self {
            max_lag_ms: 100.0,
            max_thread_util: 0.85,
            max_cpu_share: 0.85,
            max_cpu_limited_layer_share: 0.10,
            max_udp_drops: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub url: String,
    pub room: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_size: Option<NonZeroU32>,
    pub publishers: u32,
    #[serde(skip_serializing_if = "Publish::is_both")]
    pub publish: Publish,
    pub steps: Vec<u32>,
    pub video: VideoProfile,
    pub tiles: u32,
    pub tile_height: Option<u32>,
    pub null_video_decoder: bool,
    pub single_peer_connection: bool,
    pub workers: u16,
    pub join_rate: f32,
    pub settle_s: u32,
    pub hold_s: u32,
    pub slo: Slo,
    pub limits: TesterLimits,
    pub audio: AudioProfile,
    pub scoring: Scoring,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            url: String::new(),
            room: "load-test".into(),
            room_size: None,
            publishers: 4,
            publish: Publish::Both,
            steps: (1..=10).map(|i| i * 10).collect(),
            video: VideoProfile::default(),
            tiles: 9,
            tile_height: None,
            null_video_decoder: false,
            single_peer_connection: RoomOptions::default().single_peer_connection,
            workers: default_workers(),
            join_rate: 5.0,
            settle_s: 10,
            hold_s: 30,
            slo: Slo::default(),
            limits: TesterLimits::default(),
            audio: AudioProfile::default(),
            scoring: Scoring::default(),
        }
    }
}

fn default_workers() -> u16 {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    (cores / 4).clamp(1, u16::MAX as usize) as u16
}

impl Settings {
    pub fn tile_height(&self) -> u32 {
        self.tile_height.unwrap_or(self.video.height)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.url.is_empty(),
            "url is not set: pass --url, export LIVEKIT_URL, or set url in the config file"
        );
        let increasing = self.steps.windows(2).all(|w| w[0] < w[1]);
        anyhow::ensure!(
            self.steps.first().is_some_and(|&first| first > 0) && increasing,
            "steps must be positive and strictly increasing"
        );
        match self.room_size {
            None => {
                anyhow::ensure!(
                    self.publishers <= self.steps[0],
                    "publishers {} must fit in the first step ({})",
                    self.publishers,
                    self.steps[0]
                );
                anyhow::ensure!(self.steps[0] > 1, "a first step of 1 leaves no one to subscribe");
            }
            Some(size) => {
                anyhow::ensure!(
                    self.publishers <= size.get(),
                    "publishers {} must fit in a room (room_size {size})",
                    self.publishers
                );
                anyhow::ensure!(size.get() > 1, "room_size 1 leaves no one in a room to subscribe");
                if let Some(step) = self.steps.iter().find(|&&step| step % size != 0) {
                    anyhow::bail!("step {step} must be a multiple of room_size {size}");
                }
            }
        }
        anyhow::ensure!(
            self.publish.includes(MediaKind::Audio) || self.tiles > 0,
            "tiles 0 with publish \"video\" leaves nothing to subscribe to"
        );
        let positive = [
            ("publishers", self.publishers),
            ("workers", u32::from(self.workers)),
            ("video.width", self.video.width),
            ("video.height", self.video.height),
            ("video.fps", self.video.fps),
            ("tile_height", self.tile_height()),
        ];
        for (key, v) in positive {
            anyhow::ensure!(v > 0, "{key} must be positive");
        }
        anyhow::ensure!(self.join_rate > 0.0, "join_rate must be positive, got {}", self.join_rate);
        self.scoring.validate()?;
        match non_finite(&toml::Table::try_from(self)?) {
            Some(key) => anyhow::bail!("{key} must be a finite number"),
            None => Ok(()),
        }
    }

    pub fn room_name(&self, id: ParticipantId) -> String {
        match self.room_size {
            None => self.room.clone(),
            Some(_) => format!("{}-{:05}", self.room, self.seat(id).room),
        }
    }

    pub fn is_publisher(&self, id: ParticipantId) -> bool {
        self.seat(id).index < self.publishers
    }

    pub fn wants(&self, sub: ParticipantId, publ: ParticipantId, kind: MediaKind) -> bool {
        let seat = self.seat(publ);
        sub != publ
            && self.is_publisher(publ)
            && self.seat(sub).room == seat.room
            && self.publish.includes(kind)
            && (kind == MediaKind::Audio || seat.index < self.tiles)
    }

    // Publishers and subscribers take turns separately, so neither piles onto one worker when
    // room_size and workers share a factor.
    pub fn worker(&self, id: ParticipantId) -> usize {
        let turn = match self.room_size {
            None => id.0,
            Some(size) => {
                let seat = self.seat(id);
                if seat.index < self.publishers {
                    seat.room * self.publishers + seat.index
                } else {
                    seat.room * (size.get() - self.publishers) + seat.index - self.publishers
                }
            }
        };
        turn as usize % usize::from(self.workers)
    }

    fn seat(&self, id: ParticipantId) -> Seat {
        match self.room_size {
            None => Seat { room: 0, index: id.0 },
            Some(size) => Seat { room: id.0 / size, index: id.0 % size },
        }
    }
}

struct Seat {
    room: u32,
    index: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Record {
    Run(RunHeader),
    Step(StepRecord),
    Join(JoinRecord),
    Subscription(SubscriptionRecord),
    Window(WindowRecord),
    Uplink(UplinkRecord),
    Health(HealthRecord),
    Event(EventRecord),
    WorkerExit(WorkerExitRecord),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunHeader {
    pub version: String,
    pub started: UnixMs,
    pub cores: u32,
    pub settings: Settings,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StepRecord {
    pub index: u32,
    pub participants: u32,
    pub first_new: u32,
    pub measure_start: UnixMs,
    pub measure_end: UnixMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abort: Option<Abort>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Abort {
    Interrupted,
    WorkerExited,
    JoinTimeout,
}

impl StepRecord {
    pub fn measures(&self, at: UnixMs, dur_ms: u32) -> bool {
        at.saturating_sub(dur_ms as u64) >= self.measure_start && at <= self.measure_end
    }

    pub fn new_ids(&self) -> Range<u32> {
        self.first_new..self.participants
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JoinRecord {
    pub at: UnixMs,
    pub id: ParticipantId,
    pub outcome: JoinOutcome,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum JoinOutcome {
    Joined {
        connect_ms: u32,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pc_fallback: bool,
    },
    Failed {
        error: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubscriptionRecord {
    pub at: UnixMs,
    pub sub: ParticipantId,
    pub publ: ParticipantId,
    pub track: String,
    pub kind: MediaKind,
    pub ttff_ms: u32,
    pub decoder: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WindowRecord {
    pub at: UnixMs,
    pub dur_ms: u32,
    pub sub: ParticipantId,
    pub publ: ParticipantId,
    pub track: String,
    pub rtt_ms: f32,
    pub media: MediaWindow,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MediaWindow {
    Audio(AudioWindow),
    Video(VideoWindow),
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AudioWindow {
    pub packets_received: u64,
    pub packets_lost: i64,
    pub samples: u64,
    pub concealed: u64,
    pub concealment_events: u64,
    pub jb_delay_s: f64,
    pub jb_emitted: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VideoWindow {
    pub packets_received: u64,
    pub packets_lost: i64,
    pub bytes: u64,
    pub frames_decoded: u32,
    pub frames_dropped: u32,
    pub freeze_count: u32,
    pub stalled_ms: u32,
    pub height: u32,
    pub expected_height: u32,
    pub layer_fps: f32,
    pub layers_below: u32,
    pub jb_delay_s: f64,
    pub jb_emitted: u64,
    pub nacks: u32,
    pub plis: u32,
    #[serde(default)]
    pub pauses: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UplinkRecord {
    pub at: UnixMs,
    pub dur_ms: u32,
    pub id: ParticipantId,
    pub kind: MediaKind,
    pub layers: Vec<UplinkLayer>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UplinkLayer {
    pub rid: String,
    pub bitrate_bps: u32,
    pub fps: f32,
    pub height: u32,
    pub limitation: Limitation,
    pub remote_loss: Option<f32>,
    pub rtt_ms: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Limitation {
    None,
    Cpu,
    Bandwidth,
    Other,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HealthRecord {
    pub at: UnixMs,
    pub dur_ms: u32,
    pub worker: u16,
    pub cpu_cores: f32,
    pub lag_max_ms: f32,
    pub hottest_thread: Option<ThreadLoad>,
    pub udp_drops: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ThreadLoad {
    pub name: String,
    pub util: f32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EventRecord {
    pub at: UnixMs,
    pub id: ParticipantId,
    pub event: ParticipantEvent,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ParticipantEvent {
    Reconnecting,
    Disconnected { reason: String },
    ServerQuality { about: ParticipantId, quality: ServerQuality },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerQuality {
    Excellent,
    Good,
    Poor,
    Lost,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerExitRecord {
    pub at: UnixMs,
    pub worker: u16,
    pub status: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerInit {
    pub worker: u16,
    pub settings: Settings,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JoinCommand {
    pub id: ParticipantId,
    pub token: String,
}

fn non_finite(table: &toml::Table) -> Option<String> {
    table.iter().find_map(|(key, value)| match value {
        toml::Value::Float(f) if !f.is_finite() => Some(key.clone()),
        toml::Value::Table(inner) => non_finite(inner).map(|path| format!("{key}.{path}")),
        _ => None,
    })
}

pub fn now_ms() -> UnixMs {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as UnixMs)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use proptest::prelude::*;

    use super::*;

    fn valid(room_size: Option<u32>, publishers: u32, participants: u32) -> Settings {
        Settings {
            url: "ws://localhost:7880".into(),
            room_size: room_size.map(|n| NonZeroU32::new(n).expect("nonzero")),
            publishers,
            steps: vec![participants],
            ..Settings::default()
        }
    }

    fn layout() -> impl Strategy<Value = (Option<u32>, u32, u32)> {
        let rooms = (1u32..6, 1u32..6).prop_flat_map(|(size, rooms)| {
            (0..=size).prop_map(move |publishers| (Some(size), publishers, size * rooms))
        });
        let single = (1u32..20).prop_flat_map(|participants| {
            (0..=participants).prop_map(move |p| (None, p, participants))
        });
        prop_oneof![rooms, single]
    }

    fn publish() -> impl Strategy<Value = Publish> {
        prop_oneof![Just(Publish::Both), Just(Publish::Audio), Just(Publish::Video)]
    }

    proptest! {
        #[test]
        fn wanted_subscriptions_stay_in_the_room_skip_self_and_count_as_expected(
            (room_size, publishers, participants) in layout(),
            tiles in 0u32..8,
            publish in publish(),
        ) {
            let settings = Settings { tiles, publish, ..valid(room_size, publishers, participants) };
            let room_len = room_size.unwrap_or(participants);
            let names: BTreeSet<String> =
                (0..participants).map(|id| settings.room_name(ParticipantId(id))).collect();
            prop_assert_eq!(names.len() as u32, participants / room_len);
            let watched = publishers.min(tiles);
            for sub in (0..participants).map(ParticipantId) {
                let mut wanted = 0;
                for publ in (0..participants).map(ParticipantId) {
                    for kind in [MediaKind::Audio, MediaKind::Video] {
                        if settings.wants(sub, publ, kind) {
                            prop_assert_ne!(sub, publ);
                            prop_assert_eq!(settings.room_name(sub), settings.room_name(publ));
                            wanted += 1;
                        }
                    }
                }
                let index = sub.0 % room_len;
                let others = |senders: u32| senders - u32::from(index < senders);
                let expected = match publish {
                    Publish::Both => others(publishers) + others(watched),
                    Publish::Audio => others(publishers),
                    Publish::Video => others(watched),
                };
                prop_assert_eq!(wanted, expected, "{:?}", sub);
            }
        }

        #[test]
        fn validate_accepts_exactly_the_layouts_that_want_a_subscription(
            (room_size, publishers, participants) in layout(),
            tiles in 0u32..8,
            publish in publish(),
        ) {
            let settings = Settings { tiles, publish, ..valid(room_size, publishers, participants) };
            let ids = || (0..participants).map(ParticipantId);
            let wanted = ids().any(|sub| {
                ids().any(|publ| {
                    [MediaKind::Audio, MediaKind::Video]
                        .into_iter()
                        .any(|kind| settings.wants(sub, publ, kind))
                })
            });
            prop_assert_eq!(settings.validate().is_ok(), wanted);
        }

        #[test]
        fn workers_share_publishers_and_subscribers_evenly(
            (room_size, publishers, participants) in layout(),
            workers in 1u16..6,
        ) {
            let settings = Settings { workers, ..valid(room_size, publishers, participants) };
            let mut load = vec![[0u32; 2]; usize::from(workers)];
            for id in (0..participants).map(ParticipantId) {
                load[settings.worker(id)][usize::from(settings.is_publisher(id))] += 1;
                if room_size.is_none() {
                    prop_assert_eq!(settings.worker(id), id.0 as usize % usize::from(workers));
                }
            }
            for role in 0..2 {
                let most = load.iter().map(|l| l[role]).max();
                let least = load.iter().map(|l| l[role]).min();
                prop_assert!(most.zip(least).is_some_and(|(m, l)| m - l <= 1), "{:?}", load);
            }
        }
    }

    #[test]
    fn rooms_reject_a_step_that_splits_a_room_and_more_publishers_than_seats() {
        let ok = valid(Some(2), 2, 4);
        ok.validate().expect("rooms of 2 with 2 publishers and a step of 4");
        let split = Settings { steps: vec![4, 7], ..ok.clone() };
        assert!(split.validate().is_err(), "a step of 7 splits a room of 2");
        let crowded = Settings { publishers: 3, ..ok };
        let error = crowded.validate().expect_err("3 publishers do not fit a room of 2");
        assert_eq!(error.to_string(), "publishers 3 must fit in a room (room_size 2)");
    }

    #[test]
    fn layouts_that_want_no_subscription_are_rejected_with_the_cause() {
        let cases = [
            (
                Settings { publish: Publish::Audio, steps: vec![2, 4], ..valid(Some(1), 1, 2) },
                "room_size 1 leaves no one in a room to subscribe",
            ),
            (
                Settings { publish: Publish::Video, tiles: 0, ..valid(None, 2, 4) },
                "tiles 0 with publish \"video\" leaves nothing to subscribe to",
            ),
            (
                Settings { publish: Publish::Video, tiles: 0, ..valid(Some(2), 2, 4) },
                "tiles 0 with publish \"video\" leaves nothing to subscribe to",
            ),
            (valid(None, 0, 4), "publishers must be positive"),
            (valid(Some(2), 0, 4), "publishers must be positive"),
            (
                Settings { publish: Publish::Audio, steps: vec![1, 4], ..valid(None, 1, 1) },
                "a first step of 1 leaves no one to subscribe",
            ),
        ];
        for (settings, cause) in cases {
            let error = settings.validate().expect_err(cause);
            assert_eq!(error.to_string(), cause);
        }
    }

    #[test]
    fn rooms_are_named_by_a_zero_padded_index() {
        let single = valid(None, 2, 4);
        assert_eq!(single.room_name(ParticipantId(3)), "load-test");
        let rooms = valid(Some(2), 2, 4);
        assert_eq!(rooms.room_name(ParticipantId(1)), "load-test-00000");
        assert_eq!(rooms.room_name(ParticipantId(2)), "load-test-00001");
    }

    #[test]
    fn a_default_header_leaves_out_room_size_and_publish() {
        let default = serde_json::to_string(&Settings::default()).expect("serializes");
        assert!(
            !default.contains("\"room_size\"") && !default.contains("\"publish\""),
            "{default}"
        );
        let rooms = Settings {
            room_size: NonZeroU32::new(2),
            publish: Publish::Audio,
            ..Settings::default()
        };
        let text = serde_json::to_string(&rooms).expect("serializes");
        assert_eq!(serde_json::from_str::<Settings>(&text).expect("parses"), rooms);
    }
}
