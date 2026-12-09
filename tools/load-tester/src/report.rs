use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    fs::File,
    io::BufReader,
    path::{Path, PathBuf},
};

use anyhow::{bail, Context};
use serde_json::{de::IoRead, StreamDeserializer};

use crate::{
    record::{
        Abort, HealthRecord, JoinOutcome, Limitation, MediaKind, MediaWindow, ParticipantEvent,
        ParticipantId, Publish, Record, RunHeader, ServerQuality, Settings, Shard, Slo, StepRecord,
        TesterLimits, ThreadLoad, UplinkLayer, WorkerExitRecord, NULL_DECODER,
    },
    score::{self, Reason, Score},
};

const WORST_LISTED: usize = 5;

enum Tail {
    Low,
    High,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rollup {
    pub n: usize,
    pub p50: f32,
    pub tail: f32,
    pub worst: f32,
}

impl Rollup {
    fn of(values: &mut [f32], bad: Tail) -> Option<Self> {
        if values.is_empty() {
            return None;
        }
        values.sort_by(f32::total_cmp);
        let n = values.len();
        let (tail, worst) = match bad {
            Tail::High => (values[nearest_rank(n, 95)], values[n - 1]),
            Tail::Low => (values[nearest_rank(n, 5)], values[0]),
        };
        Some(Self { n, p50: values[nearest_rank(n, 50)], tail, worst })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ScoreRollup {
    pub score: Rollup,
    pub dominant: Option<Reason>,
}

impl ScoreRollup {
    fn of(scores: &[Score]) -> Option<Self> {
        let mut values: Vec<f32> = scores.iter().map(|s| s.value).collect();
        let score = Rollup::of(&mut values, Tail::Low)?;
        let mut deficits: BTreeMap<Reason, f32> = BTreeMap::new();
        for s in scores {
            *deficits.entry(s.reason).or_default() += s.deficit();
        }
        let dominant = deficits
            .into_iter()
            .filter(|(_, d)| *d > 0.0)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(r, _)| r);
        Some(Self { score, dominant })
    }
}

#[derive(Debug)]
pub struct ParticipantRollup {
    pub id: ParticipantId,
    pub audio: Option<ScoreRollup>,
    pub video: Option<ScoreRollup>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct WorkerHealth {
    pub samples: u32,
    pub mean_cpu_cores: f32,
    pub lag_max_ms: f32,
    pub hottest_thread: Option<ThreadLoad>,
    pub udp_drops: Option<u64>,
}

impl WorkerHealth {
    fn add(&mut self, h: &HealthRecord) {
        self.samples += 1;
        self.mean_cpu_cores += (h.cpu_cores - self.mean_cpu_cores) / self.samples as f32;
        self.lag_max_ms = self.lag_max_ms.max(h.lag_max_ms);
        self.udp_drops = self.udp_drops.max(h.udp_drops);
        if let Some(t) = &h.hottest_thread {
            if self.hottest_thread.as_ref().is_none_or(|hot| t.util > hot.util) {
                self.hottest_thread = Some(t.clone());
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct Tester {
    pub shard: Option<u32>,
    pub abort: Option<Abort>,
    pub workers: BTreeMap<u16, WorkerHealth>,
    pub cpu_share: Option<f32>,
    pub cpu_limited_layer_share: Option<f32>,
    pub worker_exits: Vec<WorkerExitRecord>,
}

#[derive(Debug, Default)]
pub struct StepReport {
    pub step: StepRecord,
    pub joins_attempted: u32,
    pub join_failures: u32,
    pub disconnects: u32,
    pub missing_subscriptions: u32,
    pub bad_subscriptions: u32,
    pub video_pauses: u32,
    pub join_ms: Option<Rollup>,
    pub ttff_ms: Option<Rollup>,
    pub audio: Option<ScoreRollup>,
    pub video: Option<ScoreRollup>,
    pub stalled_share: Option<Rollup>,
    pub one_way_delay_ms: Option<Rollup>,
    pub participants: Vec<ParticipantRollup>,
    pub server_poor: u32,
    pub server_lost: u32,
    pub decoder_mismatches: u32,
    pub pc_fallbacks: u32,
    pub testers: Vec<Tester>,
    pub bandwidth_limited_layer_share: Option<f32>,
    pub uplink_loss_pct: Option<Rollup>,
    pub uplink_rtt_ms: Option<Rollup>,
    pub verdict: Verdict,
}

#[derive(Debug, Default)]
pub enum Verdict {
    #[default]
    Pass,
    Fail(Vec<String>),
    Invalid(Vec<String>),
}

#[derive(Debug, PartialEq)]
pub enum Capacity {
    SfuLimited { ok: Option<u32>, failed_at: u32 },
    TesterLimited { ok: Option<u32>, invalid_at: u32 },
    NotReached { ok: u32 },
}

#[derive(Debug)]
pub struct RunReport {
    pub header: RunHeader,
    pub steps: Vec<StepReport>,
    pub capacity: Option<Capacity>,
    pub notes: Vec<String>,
}

pub struct Ledger {
    header: RunHeader,
    roster: BTreeSet<ParticipantId>,
    pending: Vec<Record>,
    steps: Vec<StepReport>,
}

#[derive(Default)]
struct Scores {
    audio: Vec<Score>,
    video: Vec<Score>,
}

#[derive(Clone, Copy)]
struct Source<'a> {
    shard: u32,
    cores: u32,
    step: &'a StepRecord,
    records: &'a [Record],
}

#[derive(Clone, Copy, Default)]
struct LayerCount {
    all: u32,
    cpu: u32,
    bandwidth: u32,
}

impl LayerCount {
    fn add(&mut self, layers: &[UplinkLayer]) {
        let limited = |why| layers.iter().filter(|l| l.limitation == why).count() as u32;
        self.all += layers.len() as u32;
        self.cpu += limited(Limitation::Cpu);
        self.bandwidth += limited(Limitation::Bandwidth);
    }

    fn cpu_share(&self) -> Option<f32> {
        (self.all > 0).then(|| self.cpu as f32 / self.all as f32)
    }

    fn bandwidth_share(&self) -> Option<f32> {
        (self.all > 0).then(|| self.bandwidth as f32 / self.all as f32)
    }
}

impl Ledger {
    pub fn new(header: RunHeader) -> Self {
        Self { header, roster: BTreeSet::new(), pending: Vec::new(), steps: Vec::new() }
    }

    pub fn push(&mut self, record: Record) -> Option<&StepReport> {
        let Record::Step(step) = record else {
            self.pending.push(record);
            return None;
        };
        let pending = std::mem::take(&mut self.pending);
        let source = Source {
            shard: self.header.settings.shard.index,
            cores: self.header.cores,
            step: &step,
            records: &pending,
        };
        self.step(&[source]);
        self.steps.last()
    }

    pub fn finish(self) -> RunReport {
        let capacity = capacity(&self.steps);
        RunReport { capacity, header: self.header, steps: self.steps, notes: Vec::new() }
    }

    fn step(&mut self, sources: &[Source]) {
        for record in sources.iter().flat_map(|s| s.records) {
            match record {
                Record::Join(j) if matches!(j.outcome, JoinOutcome::Joined { .. }) => {
                    self.roster.insert(j.id);
                }
                Record::Event(e) if matches!(e.event, ParticipantEvent::Disconnected { .. }) => {
                    self.roster.remove(&e.id);
                }
                _ => {}
            }
        }
        let report = self.evaluate(sources);
        self.steps.push(report);
    }

    fn evaluate(&self, sources: &[Source]) -> StepReport {
        let settings = &self.header.settings;
        let step = whole_step(sources);
        let owned = step.new_ids().filter(|&id| settings.owns(ParticipantId(id)));
        let several = sources.len() > 1;
        let testers = sources
            .iter()
            .map(|s| Tester {
                shard: several.then_some(s.shard),
                abort: s.step.abort,
                ..Default::default()
            })
            .collect();
        let mut report =
            StepReport { joins_attempted: owned.count() as u32, testers, ..Default::default() };
        let mut joined = BTreeSet::new();
        let mut join_ms = Vec::new();
        let mut ttff_ms = Vec::new();
        let mut server_quality = BTreeMap::new();
        let mut scores: BTreeMap<ParticipantId, Scores> = BTreeMap::new();
        let mut stalled = Vec::new();
        let mut delays = Vec::new();
        let mut subscriptions: BTreeMap<(ParticipantId, ParticipantId, MediaKind), bool> =
            BTreeMap::new();
        let (mut uplink_loss, mut uplink_rtt) = (Vec::new(), Vec::new());
        let mut layers = LayerCount::default();
        let mut machine_layers = vec![LayerCount::default(); sources.len()];

        for (i, record) in in_time_order(sources) {
            let own = sources[i].step;
            match record {
                Record::Join(j) if own.new_ids().contains(&j.id.0) => {
                    if let JoinOutcome::Joined { connect_ms, pc_fallback } = j.outcome {
                        joined.insert(j.id);
                        join_ms.push(connect_ms as f32);
                        report.pc_fallbacks += u32::from(pc_fallback);
                    }
                }
                Record::Subscription(s) => {
                    ttff_ms.push(s.ttff_ms as f32);
                    let wrong_decoder = settings.null_video_decoder
                        && s.kind == MediaKind::Video
                        && s.decoder.as_deref().is_some_and(|d| d != NULL_DECODER);
                    report.decoder_mismatches += u32::from(wrong_decoder);
                }
                Record::Event(e) => match &e.event {
                    ParticipantEvent::Reconnecting | ParticipantEvent::Disconnected { .. } => {
                        report.disconnects += 1
                    }
                    ParticipantEvent::ServerQuality { about, quality } => {
                        server_quality.insert(*about, *quality);
                    }
                },
                Record::Window(w) if own.measures(w.at, w.dur_ms) => {
                    let scored = settings.scoring.score(w);
                    delays.push(score::one_way_delay_ms(w));
                    let of_sub = scores.entry(w.sub).or_default();
                    let slo = &settings.slo;
                    let (kind, good) = match &w.media {
                        MediaWindow::Audio(_) => {
                            of_sub.audio.push(scored);
                            (MediaKind::Audio, score::mos(scored.value) >= slo.audio_mos_floor)
                        }
                        MediaWindow::Video(v) => {
                            of_sub.video.push(scored);
                            let stall = score::stalled_share(v, w.dur_ms);
                            stalled.push(stall);
                            report.video_pauses += v.pauses;
                            let good = stall <= slo.video_stall_ceiling
                                && slo.video_score_floor.is_none_or(|floor| scored.value >= floor);
                            (MediaKind::Video, good)
                        }
                    };
                    *subscriptions.entry((w.sub, w.publ, kind)).or_default() |= good;
                }
                Record::Uplink(u) if own.measures(u.at, u.dur_ms) => {
                    for layer in &u.layers {
                        uplink_loss.extend(layer.remote_loss.map(|loss| loss * 100.0));
                        uplink_rtt.extend(layer.rtt_ms);
                    }
                    if u.kind == MediaKind::Video {
                        layers.add(&u.layers);
                        machine_layers[i].add(&u.layers);
                    }
                }
                Record::Health(h) => report.testers[i].workers.entry(h.worker).or_default().add(h),
                Record::WorkerExit(w) => report.testers[i].worker_exits.push(w.clone()),
                _ => {}
            }
        }

        report.join_failures = report.joins_attempted.saturating_sub(joined.len() as u32);
        // Another shard hosts the ids this ledger does not own, and judges whether they joined.
        let hosted_elsewhere =
            (0..step.participants).map(ParticipantId).filter(|&id| !settings.owns(id));
        let publishers: Vec<ParticipantId> =
            self.roster.iter().copied().chain(hosted_elsewhere).collect();
        for &sub in &self.roster {
            for &publ in &publishers {
                for kind in [MediaKind::Audio, MediaKind::Video] {
                    if settings.wants(sub, publ, kind)
                        && !subscriptions.contains_key(&(sub, publ, kind))
                    {
                        report.missing_subscriptions += 1;
                    }
                }
            }
        }

        let all_audio: Vec<Score> = scores.values().flat_map(|s| &s.audio).copied().collect();
        let all_video: Vec<Score> = scores.values().flat_map(|s| &s.video).copied().collect();
        report.audio = ScoreRollup::of(&all_audio);
        report.video = ScoreRollup::of(&all_video);
        report.participants = scores
            .iter()
            .map(|(&id, s)| ParticipantRollup {
                id,
                audio: ScoreRollup::of(&s.audio),
                video: ScoreRollup::of(&s.video),
            })
            .collect();
        report.bad_subscriptions = subscriptions.values().filter(|good| !**good).count() as u32;
        report.join_ms = Rollup::of(&mut join_ms, Tail::High);
        report.ttff_ms = Rollup::of(&mut ttff_ms, Tail::High);
        report.stalled_share = Rollup::of(&mut stalled, Tail::High);
        report.one_way_delay_ms = Rollup::of(&mut delays, Tail::High);
        report.server_poor = count_quality(&server_quality, ServerQuality::Poor);
        report.server_lost = count_quality(&server_quality, ServerQuality::Lost);
        for ((tester, source), machine) in
            report.testers.iter_mut().zip(sources).zip(machine_layers)
        {
            let cores = source.cores.max(1) as f32;
            tester.cpu_share = (!tester.workers.is_empty())
                .then(|| tester.workers.values().map(|w| w.mean_cpu_cores).sum::<f32>() / cores);
            tester.cpu_limited_layer_share = machine.cpu_share();
        }
        report.bandwidth_limited_layer_share = layers.bandwidth_share();
        report.uplink_loss_pct = Rollup::of(&mut uplink_loss, Tail::High);
        report.uplink_rtt_ms = Rollup::of(&mut uplink_rtt, Tail::High);
        report.step = step;

        let issues = tester_issues(&report, &settings.limits);
        report.verdict = if !issues.is_empty() {
            Verdict::Invalid(issues)
        } else {
            let found = breaches(&report, &settings.slo);
            if found.is_empty() {
                Verdict::Pass
            } else {
                Verdict::Fail(found)
            }
        };
        report
    }
}

fn whole_step(sources: &[Source]) -> StepRecord {
    sources.iter().fold(sources[0].step.clone(), |mut whole, s| {
        whole.measure_start = whole.measure_start.min(s.step.measure_start);
        whole.measure_end = whole.measure_end.max(s.step.measure_end);
        whole.abort = whole.abort.or(s.step.abort);
        whole
    })
}

// server_quality keeps each participant's last report, and several shards report on the same
// participant, so the last report visited must be the latest in time.
fn in_time_order<'a>(sources: &'a [Source]) -> impl Iterator<Item = (usize, &'a Record)> {
    let mut next = vec![0; sources.len()];
    std::iter::from_fn(move || {
        let (i, record) = sources
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.records.get(next[i]).map(|r| (i, r)))
            .min_by_key(|(_, r)| r.at())?;
        next[i] += 1;
        Some((i, record))
    })
}

fn count_quality(latest: &BTreeMap<ParticipantId, ServerQuality>, wanted: ServerQuality) -> u32 {
    latest.values().filter(|q| **q == wanted).count() as u32
}

fn breaches(report: &StepReport, slo: &Slo) -> Vec<String> {
    let mut found = Vec::new();
    if report.join_failures > slo.max_join_failures {
        found.push(format!(
            "{} join failures > {} allowed",
            report.join_failures, slo.max_join_failures
        ));
    }
    if report.disconnects > slo.max_disconnects {
        found.push(format!("{} disconnects > {} allowed", report.disconnects, slo.max_disconnects));
    }
    if report.missing_subscriptions > slo.max_missing_subscriptions {
        found.push(format!(
            "{} subscriptions never delivered media > {} allowed",
            report.missing_subscriptions, slo.max_missing_subscriptions
        ));
    }
    if report.bad_subscriptions > slo.max_bad_subscriptions {
        found.push(format!(
            "{} subscriptions below the floor for the whole hold > {} allowed",
            report.bad_subscriptions, slo.max_bad_subscriptions
        ));
    }
    if report.video_pauses > slo.max_video_pauses {
        found.push(format!(
            "{} video pauses with no packets for 5s or more > {} allowed",
            report.video_pauses, slo.max_video_pauses
        ));
    }
    if let Some(tail) = report.join_ms.map(|r| r.tail).filter(|t| *t > slo.join_p95_ms as f32) {
        found.push(format!("join p95 {} > {}", secs(tail), secs(slo.join_p95_ms as f32)));
    }
    if let Some(tail) = report.ttff_ms.map(|r| r.tail).filter(|t| *t > slo.ttff_p95_ms as f32) {
        found.push(format!("ttff p95 {} > {}", secs(tail), secs(slo.ttff_p95_ms as f32)));
    }
    if let Some(mos) =
        report.audio.as_ref().map(|a| score::mos(a.score.tail)).filter(|m| *m < slo.audio_mos_floor)
    {
        found.push(format!("audio MOS p95 {mos:.2} < {:.2}", slo.audio_mos_floor));
    }
    if let (Some(floor), Some(video)) = (slo.video_score_floor, &report.video) {
        if video.score.tail < floor {
            found.push(format!("video score p95 {:.0} < {floor:.0}", video.score.tail));
        }
    }
    if let Some(tail) =
        report.stalled_share.map(|r| r.tail).filter(|t| *t > slo.video_stall_ceiling)
    {
        found.push(format!(
            "video stalled p95 {:.1}% > {:.1}%",
            tail * 100.0,
            slo.video_stall_ceiling * 100.0
        ));
    }
    if let (Some(ceiling), Some(delay)) = (slo.delay_ceiling_ms, report.one_way_delay_ms) {
        if delay.tail > ceiling {
            found.push(format!("one-way delay p95 {:.0}ms > {ceiling:.0}ms", delay.tail));
        }
    }
    found
}

fn tester_issues(report: &StepReport, limits: &TesterLimits) -> Vec<String> {
    let mut issues = Vec::new();
    for tester in &report.testers {
        let found = tester.issues(limits);
        match tester.shard {
            None => issues.extend(found),
            Some(shard) if !found.is_empty() => {
                issues.push(format!("shard {shard}: {}", found.join(", ")))
            }
            Some(_) => {}
        }
    }
    issues
}

impl Tester {
    fn issues(&self, limits: &TesterLimits) -> Vec<String> {
        let mut issues = Vec::new();
        match self.abort {
            Some(Abort::Interrupted) => issues.push("run interrupted with Ctrl-C".to_string()),
            Some(Abort::JoinTimeout) => issues.push("some join results never arrived".to_string()),
            Some(Abort::WorkerExited) | None => {}
        }
        for w in &self.worker_exits {
            issues.push(format!("worker {} exited ({})", w.worker, w.status));
        }
        for (worker, h) in &self.workers {
            if h.lag_max_ms > limits.max_lag_ms {
                issues.push(format!("tester lag {:.0}ms on worker {worker}", h.lag_max_ms));
            }
            if let Some(t) = h.hottest_thread.as_ref().filter(|t| t.util > limits.max_thread_util) {
                issues.push(format!("{} {:.0}% on worker {worker}", t.name, t.util * 100.0));
            }
            if let Some(drops) = h.udp_drops.filter(|d| *d > limits.max_udp_drops) {
                issues.push(format!("{drops} UDP receive drops in 5s on worker {worker}"));
            }
        }
        if let Some(share) = self.cpu_share.filter(|s| *s > limits.max_cpu_share) {
            issues.push(format!("tester CPU {:.0}% of the machine", share * 100.0));
        }
        if let Some(share) =
            self.cpu_limited_layer_share.filter(|s| *s > limits.max_cpu_limited_layer_share)
        {
            issues.push(format!("{:.0}% of publisher layer-windows CPU-limited", share * 100.0));
        }
        issues
    }
}

pub fn capacity(steps: &[StepReport]) -> Option<Capacity> {
    if steps.is_empty() {
        return None;
    }
    let mut ok = None;
    for s in steps {
        match s.verdict {
            Verdict::Pass => ok = Some(s.step.participants),
            Verdict::Fail(_) => {
                return Some(Capacity::SfuLimited { ok, failed_at: s.step.participants })
            }
            Verdict::Invalid(_) => {
                return Some(Capacity::TesterLimited { ok, invalid_at: s.step.participants })
            }
        }
    }
    Some(Capacity::NotReached { ok: ok.unwrap_or(0) })
}

fn nearest_rank(sorted_len: usize, pct: usize) -> usize {
    (sorted_len * pct).div_ceil(100).max(1) - 1
}

fn secs(ms: f32) -> String {
    format!("{:.2}s", ms / 1000.0)
}

fn reason_suffix(r: &ScoreRollup) -> String {
    r.dominant.map_or(String::new(), |reason| format!(" ({})", reason.as_str()))
}

impl StepReport {
    fn hottest_thread(&self) -> Option<(Option<u32>, u16, &ThreadLoad)> {
        self.testers
            .iter()
            .flat_map(|tester| {
                tester.workers.iter().filter_map(move |(&w, h)| {
                    h.hottest_thread.as_ref().map(|t| (tester.shard, w, t))
                })
            })
            .max_by(|a, b| a.2.util.total_cmp(&b.2.util))
    }

    fn notes(&self) -> Option<String> {
        match &self.verdict {
            Verdict::Pass => None,
            Verdict::Fail(items) | Verdict::Invalid(items) => {
                Some(format!("       {}", items.join("; ")))
            }
        }
    }

    fn tester_cell(&self) -> String {
        if let Some((shard, worker, t)) = self.hottest_thread() {
            let at = match shard {
                Some(shard) => format!("s{shard} w{worker}"),
                None => format!("w{worker}"),
            };
            return format!("{} {:.0}% ({at})", t.name, t.util * 100.0);
        }
        let busiest = self
            .testers
            .iter()
            .filter_map(|t| t.cpu_share.map(|share| (t.shard, share)))
            .max_by(|a, b| a.1.total_cmp(&b.1));
        busiest.map_or("-".into(), |(shard, share)| match shard {
            Some(shard) => format!("cpu {:.0}% (s{shard})", share * 100.0),
            None => format!("cpu {:.0}%", share * 100.0),
        })
    }
}

fn row(cells: [&str; 9]) -> String {
    let [step, people, verdict, join, ttff, audio, video, freeze, tester] = cells;
    format!(
        "{step:<5} {people:<7} {verdict:<8} {join:>8} {ttff:>8}  {audio:<30} {video:<28} {freeze:>10}  {tester}"
    )
}

pub fn step_header() -> String {
    row([
        "step",
        "people",
        "verdict",
        "join p95",
        "ttff p95",
        "audio MOS p50/p95/worst",
        "video score p50/p95/worst",
        "stall p95",
        "tester load",
    ])
}

pub fn step_line(step: &StepReport) -> String {
    let verdict = match step.verdict {
        Verdict::Pass => "pass",
        Verdict::Fail(_) => "FAIL",
        Verdict::Invalid(_) => "INVALID",
    };
    let audio = step.audio.as_ref().map_or("-".into(), |a| {
        format!(
            "{:.2}/{:.2}/{:.2}{}",
            score::mos(a.score.p50),
            score::mos(a.score.tail),
            score::mos(a.score.worst),
            reason_suffix(a)
        )
    });
    let video = step.video.as_ref().map_or("-".into(), |v| {
        format!("{:.0}/{:.0}/{:.0}{}", v.score.p50, v.score.tail, v.score.worst, reason_suffix(v))
    });
    let stall = step.stalled_share.map_or("-".into(), |r| format!("{:.1}%", r.tail * 100.0));
    let join = step.join_ms.map_or("-".into(), |r| secs(r.tail));
    let ttff = step.ttff_ms.map_or("-".into(), |r| secs(r.tail));
    let mut line = row([
        &step.step.index.to_string(),
        &step.step.participants.to_string(),
        verdict,
        &join,
        &ttff,
        &audio,
        &video,
        &stall,
        &step.tester_cell(),
    ]);
    if let Some(notes) = step.notes() {
        line.push('\n');
        line.push_str(&notes);
    }
    line
}

impl RunReport {
    fn reference(&self) -> Option<&StepReport> {
        self.steps.iter().find(|s| !matches!(s.verdict, Verdict::Pass)).or(self.steps.last())
    }

    fn capacity_sentence(&self) -> Option<String> {
        let capacity = self.capacity.as_ref()?;
        Some(match capacity {
            Capacity::SfuLimited { ok: Some(ok), failed_at } => format!(
                "Capacity: {ok} participants. At {failed_at} participants, SLOs broke while the tester stayed healthy."
            ),
            Capacity::SfuLimited { ok: None, failed_at } => format!(
                "Capacity: fewer than {failed_at} participants. SLOs broke at the first step while the tester stayed healthy."
            ),
            Capacity::TesterLimited { ok, invalid_at } => {
                let floor = ok.map_or("no participants verified".to_string(), |n| {
                    format!("at least {n} participants")
                });
                format!(
                    "Capacity: {floor}. At {invalid_at} participants, the step was INVALID, so it says nothing about the SFU. The line under that step says why."
                )
            }
            Capacity::NotReached { ok } => {
                format!("Capacity: not reached. Every step passed, up to {ok} participants.")
            }
        })
    }
}

fn uplink_line(step: &StepReport) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(loss) = step.uplink_loss_pct {
        parts.push(format!("loss p95 {:.1}%", loss.tail));
    }
    if let Some(rtt) = step.uplink_rtt_ms {
        parts.push(format!("RTT p95 {:.0}ms", rtt.tail));
    }
    if let Some(share) = step.bandwidth_limited_layer_share {
        parts.push(format!("{:.0}% of video layers bandwidth-limited", share * 100.0));
    }
    let cpu_limited =
        step.testers.iter().filter_map(|t| t.cpu_limited_layer_share).max_by(f32::total_cmp);
    if let Some(share) = cpu_limited {
        parts.push(format!("{:.0}% CPU-limited", share * 100.0));
    }
    (!parts.is_empty())
        .then(|| format!("Uplink at {}: {}.", step.step.participants, parts.join(", ")))
}

fn worst_line(step: &StepReport) -> Option<String> {
    let mut worst: Vec<(f32, String)> = Vec::new();
    for p in &step.participants {
        let id = p.id.identity();
        if let Some(a) = &p.audio {
            let mos = score::mos(a.score.tail);
            worst.push((a.score.tail, format!("{id} audio MOS p95 {mos:.2}{}", reason_suffix(a))));
        }
        if let Some(v) = &p.video {
            worst.push((
                v.score.tail,
                format!("{id} video score p95 {:.0}{}", v.score.tail, reason_suffix(v)),
            ));
        }
    }
    if worst.is_empty() {
        return None;
    }
    worst.sort_by(|a, b| a.0.total_cmp(&b.0));
    let items: Vec<String> = worst.into_iter().take(WORST_LISTED).map(|(_, t)| t).collect();
    Some(format!("Worst at {}: {}", step.step.participants, items.join(", ")))
}

impl fmt::Display for RunReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = &self.header.settings;
        let video = s.publish.includes(MediaKind::Video);
        let mut workers = format!("workers {}", s.workers);
        if let Some(shards) = self.steps.first().map(|step| step.testers.len()).filter(|&n| n > 1) {
            workers += &format!(" in {shards} shards");
        }
        if video {
            let decoder = if s.null_video_decoder { "null" } else { "real" };
            workers += &format!(" ({decoder} video decoder)");
        }
        let mut parts = vec![workers];
        if s.shard.count.get() > 1 {
            parts.push(format!("shard {} of {}", s.shard.index, s.shard.count));
        }
        let per_room = match s.room_size {
            None => "",
            Some(size) => {
                parts.push(format!("rooms of {size}"));
                " per room"
            }
        };
        let camera = format!("{} {} {}", s.video, s.video.codec, s.video.layering());
        let sends = match s.publish {
            Publish::Both => camera,
            Publish::Video => format!("{camera}, no audio"),
            Publish::Audio => "audio only".to_string(),
        };
        parts.push(format!("publishers {}{per_room} x {sends}", s.publishers));
        if video {
            parts.push(format!("tiles {} @ {}p", s.tiles, s.tile_height()));
        }
        parts.push(format!("hold {}s", s.hold_s));
        let peer_connection = if s.single_peer_connection { "single" } else { "dual" };
        parts.push(format!("{peer_connection} peer connection, auto-subscribe"));
        if !s.stun_only.is_empty() {
            parts.push("STUN only, no private host candidates".to_string());
        }
        writeln!(f, "{}", parts.join("  "))?;
        writeln!(f)?;
        writeln!(f, "{}", step_header())?;
        for step in &self.steps {
            writeln!(f, "{}", step_line(step))?;
        }
        writeln!(f)?;

        if let Some(sentence) = self.capacity_sentence() {
            writeln!(f, "{sentence}")?;
        }
        for note in &self.notes {
            writeln!(f, "{note}")?;
        }
        if let Some(step) = self.reference() {
            if let Some(line) = worst_line(step) {
                writeln!(f, "{line}")?;
            }
            if let Some(line) = uplink_line(step) {
                writeln!(f, "{line}")?;
            }
            if step.server_poor + step.server_lost > 0 {
                writeln!(
                    f,
                    "SFU-reported quality at {}: {} POOR, {} LOST.",
                    step.step.participants, step.server_poor, step.server_lost
                )?;
            }
        }
        let decoder_mismatches: u32 = self.steps.iter().map(|s| s.decoder_mismatches).sum();
        if decoder_mismatches > 0 {
            writeln!(
                f,
                "Warning: {decoder_mismatches} video subscriptions did not run {NULL_DECODER} although it was requested."
            )?;
        }
        let pc_fallbacks: u32 = self.steps.iter().map(|s| s.pc_fallbacks).sum();
        if pc_fallbacks > 0 {
            writeln!(
                f,
                "Warning: {pc_fallbacks} participants fell back to two peer connections because the server does not support one."
            )?;
        }
        Ok(())
    }
}

/// Re-scores one run's JSONL file, or the shard files of one run together, after `rejudge`
/// adjusts the settings recorded in the header.
pub fn read_files(
    paths: &[PathBuf],
    rejudge: impl FnOnce(&mut Settings) -> anyhow::Result<()>,
) -> anyhow::Result<RunReport> {
    let mut files =
        paths.iter().map(|path| RunFile::open(path)).collect::<anyhow::Result<Vec<_>>>()?;
    let mut header = match files.as_slice() {
        [] => bail!("no run file given"),
        [one] => one.header.clone(),
        several => merged_header(several)?,
    };
    files.sort_by_key(|file| file.header.settings.shard.index);
    rejudge(&mut header.settings)?;
    let mut alone: Vec<Ledger> = match files.as_slice() {
        [_] => Vec::new(),
        several => several.iter().map(|file| Ledger::new(alone_header(&header, file))).collect(),
    };
    let mut ledger = Ledger::new(header);
    while let Some(steps) = files.iter_mut().map(Iterator::next).collect::<Option<Vec<_>>>() {
        let steps = steps.into_iter().collect::<anyhow::Result<Vec<_>>>()?;
        let mut started = files
            .iter()
            .zip(&steps)
            .filter_map(|(file, (_, step))| Some((file, step.index, step.go?)));
        if let Some((first, index, at)) = started.next() {
            if let Some((other, _, go)) = started.find(|&(_, _, go)| go != at) {
                bail!(
                    "{} and {} are not shards of one run: step {index} started at {at} and {go}",
                    first.path.display(),
                    other.path.display()
                );
            }
        }
        let sources: Vec<Source> = files
            .iter()
            .zip(&steps)
            .map(|(file, (records, step))| Source {
                shard: file.header.settings.shard.index,
                cores: file.header.cores,
                step,
                records,
            })
            .collect();
        ledger.step(&sources);
        for (ledger, &source) in alone.iter_mut().zip(&sources) {
            ledger.step(&[source]);
        }
    }
    let mut report = ledger.finish();
    report.notes = failed_alone(&report.steps, &alone);
    Ok(report)
}

fn alone_header(merged: &RunHeader, file: &RunFile) -> RunHeader {
    let own = &file.header.settings;
    RunHeader {
        settings: Settings { shard: own.shard, workers: own.workers, ..merged.settings.clone() },
        ..file.header.clone()
    }
}

fn failed_alone(merged: &[StepReport], shards: &[Ledger]) -> Vec<String> {
    let mut notes = Vec::new();
    for (i, step) in merged.iter().enumerate() {
        if !matches!(step.verdict, Verdict::Pass) {
            continue;
        }
        for shard in shards {
            if let Verdict::Fail(items) | Verdict::Invalid(items) = &shard.steps[i].verdict {
                notes.push(format!(
                    "Shard {} failed step {} on its own ({}), which stops a lockstep run there.",
                    shard.header.settings.shard.index,
                    step.step.index,
                    items.join("; ")
                ));
            }
        }
    }
    notes
}

fn merged_header(files: &[RunFile]) -> anyhow::Result<RunHeader> {
    let masked =
        |s: &Settings| Settings { shard: Shard { index: 0, ..s.shard }, workers: 0, ..s.clone() };
    let first = &files[0];
    for file in &files[1..] {
        anyhow::ensure!(
            masked(&file.header.settings) == masked(&first.header.settings),
            "{} and {} are not shards of one run: their settings differ",
            first.path.display(),
            file.path.display()
        );
    }
    let count = first.header.settings.shard.count.get();
    let mut by_index: BTreeMap<u32, &RunFile> = BTreeMap::new();
    for file in files {
        let index = file.header.settings.shard.index;
        anyhow::ensure!(
            index < count,
            "{} is shard {index}, but its run has {count} shards",
            file.path.display()
        );
        if let Some(other) = by_index.insert(index, file) {
            bail!("{} and {} are both shard {index}", other.path.display(), file.path.display());
        }
    }
    if let Some(missing) = (0..count).find(|index| !by_index.contains_key(index)) {
        let names: Vec<String> = files.iter().map(|f| f.path.display().to_string()).collect();
        bail!("shard {missing} of {count} is missing from {}", names.join(", "));
    }
    let shard_0 = &by_index[&0].header;
    Ok(RunHeader {
        version: shard_0.version.clone(),
        started: files.iter().map(|f| f.header.started).min().unwrap_or(shard_0.started),
        cores: files.iter().map(|f| f.header.cores).sum(),
        settings: Settings {
            shard: Shard::default(),
            workers: files.iter().map(|f| f.header.settings.workers).fold(0, u16::saturating_add),
            ..shard_0.settings.clone()
        },
    })
}

struct RunFile {
    path: PathBuf,
    header: RunHeader,
    records: StreamDeserializer<'static, IoRead<BufReader<File>>, Record>,
}

impl RunFile {
    fn open(path: &Path) -> anyhow::Result<Self> {
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let mut records = serde_json::Deserializer::from_reader(BufReader::new(file)).into_iter();
        let header = match records.next() {
            Some(Ok(Record::Run(header))) => header,
            Some(Ok(_)) | None => bail!("{}: line 1 must be the run header", path.display()),
            Some(Err(e)) => bail!("{}:{}: {e}", path.display(), e.line()),
        };
        Ok(Self { path: path.to_path_buf(), header, records })
    }
}

impl Iterator for RunFile {
    type Item = anyhow::Result<(Vec<Record>, StepRecord)>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut records = Vec::new();
        loop {
            match self.records.next()? {
                Ok(Record::Step(step)) => return Some(Ok((records, step))),
                Ok(record) => records.push(record),
                Err(e) if e.is_eof() => return None,
                Err(e) => {
                    return Some(Err(anyhow::anyhow!("{}:{}: {e}", self.path.display(), e.line())))
                }
            }
        }
    }
}
