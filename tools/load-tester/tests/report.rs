use std::{
    mem::discriminant,
    num::NonZeroU32,
    path::{Path, PathBuf},
};

use load_tester::{
    record::{
        AudioWindow, EventRecord, JoinOutcome, JoinRecord, Limitation, MediaKind, MediaWindow,
        ParticipantEvent, ParticipantId, Publish, Record, RunHeader, ServerQuality, Settings,
        Shard, StepRecord, UnixMs, UplinkLayer, UplinkRecord, WindowRecord,
    },
    report::{read_files, Capacity, Ledger, RunReport, Verdict},
};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

fn read_file(path: PathBuf) -> anyhow::Result<RunReport> {
    read_files(&[path], |_| Ok(()))
}

fn shard(index: u32, count: u32) -> Shard {
    Shard { index, count: NonZeroU32::new(count).expect("nonzero") }
}

fn write_run(name: &str, records: &[Record]) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let lines: Vec<String> =
        records.iter().map(|r| serde_json::to_string(r).expect("serializes")).collect();
    std::fs::write(&path, lines.join("\n") + "\n").expect("writes");
    path
}

fn ramp_records() -> Vec<Record> {
    let text = std::fs::read_to_string(fixture("ramp.jsonl")).expect("fixture reads");
    text.lines().map(|line| serde_json::from_str(line).expect("a record")).collect()
}

fn ramp_header(index: u32, count: u32) -> Record {
    let Some(Record::Run(mut header)) = ramp_records().into_iter().next() else {
        panic!("line 1 is the run header")
    };
    header.settings.shard = shard(index, count);
    Record::Run(header)
}

fn split_ramp() -> [Vec<Record>; 2] {
    let mut shards = [vec![ramp_header(0, 2)], vec![ramp_header(1, 2)]];
    let Record::Run(header) = &shards[0][0] else { unreachable!() };
    let settings = header.settings.clone();
    for record in ramp_records().into_iter().skip(1) {
        let owner = match &record {
            Record::Step(_) => {
                shards.iter_mut().for_each(|s| s.push(record.clone()));
                continue;
            }
            Record::Health(h) => u32::from(h.worker) % 2,
            Record::WorkerExit(w) => u32::from(w.worker) % 2,
            Record::Window(w) => settings.shard_of(w.sub),
            Record::Subscription(s) => settings.shard_of(s.sub),
            Record::Join(j) => settings.shard_of(j.id),
            Record::Uplink(u) => settings.shard_of(u.id),
            Record::Event(e) => settings.shard_of(e.id),
            Record::Run(_) => panic!("one run header"),
        };
        shards[owner as usize].push(record);
    }
    shards
}

fn write_shards(name: &str, shards: &[Vec<Record>]) -> Vec<PathBuf> {
    shards
        .iter()
        .enumerate()
        .map(|(i, records)| write_run(&format!("{name}-shard-{i}.jsonl"), records))
        .collect()
}

#[test]
fn ramp_fixture_yields_pass_then_fail_then_invalid() {
    let report = read_file(fixture("ramp.jsonl")).expect("fixture parses");
    assert_eq!(report.steps.len(), 3);

    assert!(matches!(report.steps[0].verdict, Verdict::Pass), "{:?}", report.steps[0].verdict);

    let Verdict::Fail(breaches) = &report.steps[1].verdict else {
        panic!("step 2 should fail, got {:?}", report.steps[1].verdict)
    };
    assert!(breaches.iter().any(|b| b.starts_with("audio MOS p95")), "{breaches:?}");
    assert!(breaches.iter().any(|b| b.starts_with("video stalled p95")), "{breaches:?}");
    assert_eq!((report.steps[1].server_poor, report.steps[1].server_lost), (2, 1));

    let Verdict::Invalid(issues) = &report.steps[2].verdict else {
        panic!("step 3 should be invalid, got {:?}", report.steps[2].verdict)
    };
    assert!(issues.contains(&"worker_thread 97% on worker 1".to_string()), "{issues:?}");

    assert_eq!(report.capacity, Some(Capacity::SfuLimited { ok: Some(4), failed_at: 8 }));
}

#[test]
fn ramp_fixture_report_matches_its_golden_file() {
    let report = read_file(fixture("ramp.jsonl")).expect("fixture parses");
    assert_eq!(report.to_string(), include_str!("fixtures/ramp.report.txt"));
}

#[test]
fn audio_only_rooms_pass_on_healthy_audio_with_video_slos_set() {
    let report = read_file(fixture("audio-rooms.jsonl")).expect("fixture parses");
    let step = &report.steps[0];
    assert!(matches!(step.verdict, Verdict::Pass), "{:?}", step.verdict);
    assert_eq!(
        report.to_string().lines().next(),
        Some("workers 2  rooms of 2  publishers 2 per room x audio only  hold 30s  single peer connection, auto-subscribe")
    );
}

#[test]
fn a_silent_subscription_in_a_later_room_counts_as_missing() {
    let text = std::fs::read_to_string(fixture("audio-rooms.jsonl")).expect("fixture reads");
    let mut records = text.lines().map(|line| serde_json::from_str(line).expect("a record"));
    let Some(Record::Run(header)) = records.next() else { panic!("line 1 is the run header") };
    let mut ledger = Ledger::new(header);
    for record in records {
        if !matches!(&record, Record::Window(w) if w.sub == ParticipantId(2)) {
            ledger.push(record);
        }
    }
    assert_eq!(ledger.finish().steps[0].missing_subscriptions, 1);
}

#[test]
fn ramp_split_into_two_shards_merges_to_the_single_file_judgment() {
    let single = read_file(fixture("ramp.jsonl")).expect("fixture parses");
    let merged = read_files(&write_shards("ramp-judgment", &split_ramp()), |_| Ok(()))
        .expect("shards merge");
    assert_eq!(merged.steps.len(), single.steps.len());
    for (m, s) in merged.steps.iter().zip(&single.steps) {
        let step = s.step.index;
        assert_eq!(discriminant(&m.verdict), discriminant(&s.verdict), "step {step}");
        assert_eq!((m.join_ms, m.ttff_ms), (s.join_ms, s.ttff_ms), "step {step}");
        assert_eq!((&m.audio, &m.video), (&s.audio, &s.video), "step {step}");
        assert_eq!(m.stalled_share, s.stalled_share, "step {step}");
        assert_eq!(m.join_failures, s.join_failures, "step {step}");
        assert_eq!(m.missing_subscriptions, s.missing_subscriptions, "step {step}");
        assert_eq!(m.bad_subscriptions, s.bad_subscriptions, "step {step}");
        assert_eq!((m.server_poor, m.server_lost), (s.server_poor, s.server_lost), "step {step}");
    }
    assert_eq!(merged.capacity, single.capacity);
}

#[test]
fn merged_ramp_report_matches_its_golden_file() {
    let merged =
        read_files(&write_shards("ramp-golden", &split_ramp()), |_| Ok(())).expect("shards merge");
    assert_eq!(merged.to_string(), include_str!("fixtures/ramp.merged.report.txt"));
}

#[test]
fn shard_files_merge_in_any_order() {
    let paths = write_shards("ramp-reversed", &split_ramp());
    let merged =
        read_files(&[paths[1].clone(), paths[0].clone()], |_| Ok(())).expect("shards merge");
    assert_eq!(merged.to_string(), include_str!("fixtures/ramp.merged.report.txt"));
    for step in &merged.steps {
        let shards: Vec<Option<u32>> = step.testers.iter().map(|t| t.shard).collect();
        assert_eq!(shards, [Some(0), Some(1)], "step {}", step.step.index);
    }
}

#[test]
fn a_merged_tester_keeps_its_own_machine_cpu_share() {
    let paths = write_shards("ramp-machines", &split_ramp());
    let merged = read_files(&paths, |_| Ok(())).expect("shards merge");
    for (i, path) in paths.iter().enumerate() {
        let own = read_file(path.clone()).expect("shard parses");
        for (m, o) in merged.steps.iter().zip(&own.steps) {
            let share = o.testers[0].cpu_share;
            assert!(share.is_some(), "shard {i} step {}", o.step.index);
            assert_eq!(m.testers[i].cpu_share, share, "shard {i} step {}", o.step.index);
        }
    }
}

#[test]
fn a_merge_ends_at_the_last_step_every_shard_measured() {
    let [first, mut second] = split_ramp();
    let steps_seen = |records: &[Record]| {
        records.iter().take_while(|r| !matches!(r, Record::Step(s) if s.index == 2)).count()
    };
    second.truncate(steps_seen(&second) + 1);
    let merged = read_files(&write_shards("ramp-short", &[first, second]), |_| Ok(()))
        .expect("shards merge");
    assert_eq!(merged.steps.len(), 2);
}

fn settings_of_shard(index: u32, participants: u32) -> Settings {
    Settings {
        url: "ws://localhost:7880".into(),
        publishers: 1,
        publish: Publish::Audio,
        steps: vec![participants],
        shard: shard(index, 2),
        ..Settings::default()
    }
}

fn step_one(participants: u32, measure: (UnixMs, UnixMs), go: Option<UnixMs>) -> StepRecord {
    StepRecord {
        index: 1,
        participants,
        go,
        measure_start: measure.0,
        measure_end: measure.1,
        ..Default::default()
    }
}

fn shard_run(settings: Settings, step: StepRecord, records: Vec<Record>) -> Vec<Record> {
    let header = RunHeader { version: "0.1.0".into(), started: 1_000_000, cores: 8, settings };
    [vec![Record::Run(header)], records, vec![Record::Step(step)]].concat()
}

fn joined(id: u32, connect_ms: u32) -> Record {
    Record::Join(JoinRecord {
        at: 1_050_000,
        id: ParticipantId(id),
        outcome: JoinOutcome::Joined { connect_ms, pc_fallback: false },
    })
}

fn audio_from_publisher_0(sub: u32, at: UnixMs, concealed: u64) -> Record {
    Record::Window(WindowRecord {
        at,
        dur_ms: 5_000,
        sub: ParticipantId(sub),
        publ: ParticipantId(0),
        track: "TR_A0".into(),
        rtt_ms: 38.0,
        media: MediaWindow::Audio(AudioWindow {
            packets_received: 250,
            samples: 240_000,
            concealed,
            jb_delay_s: 10_800.0,
            jb_emitted: 240_000,
            ..Default::default()
        }),
    })
}

fn one_publisher_shard(index: u32, step: StepRecord, windows: Vec<Record>) -> Vec<Record> {
    shard_run(settings_of_shard(index, 2), step, [vec![joined(index, 400)], windows].concat())
}

const HOLD: (UnixMs, UnixMs) = (1_100_000, 1_130_000);

#[test]
fn a_subscriber_on_another_shard_than_its_publisher_counts_a_missing_subscription() {
    let step = step_one(2, HOLD, None);
    let window = audio_from_publisher_0(1, 1_129_000, 360);
    for (windows, missing) in [(vec![], 1), (vec![window], 0)] {
        let name = format!("one-publisher-{missing}");
        let shards = [
            one_publisher_shard(0, step.clone(), vec![]),
            one_publisher_shard(1, step.clone(), windows),
        ];
        let paths = write_shards(&name, &shards);
        let own = read_file(paths[1].clone()).expect("shard 1 parses");
        let own_step = &own.steps[0];
        assert_eq!(own_step.missing_subscriptions, missing, "shard 1 alone");
        assert_eq!(own_step.join_failures, 0, "shard 1 alone");
        assert_eq!(
            matches!(own_step.verdict, Verdict::Pass),
            missing == 0,
            "{:?}",
            own_step.verdict
        );
        let summary = own.to_string();
        assert!(summary.lines().next().is_some_and(|l| l.contains("shard 1 of 2")), "{summary}");
        let merged = read_files(&paths, |_| Ok(())).expect("shards merge");
        assert_eq!(merged.steps[0].missing_subscriptions, missing, "merged");
    }
}

#[test]
fn each_shard_measures_only_inside_its_own_window() {
    let concealed_tenth = 24_000;
    let shard_1 = vec![
        audio_from_publisher_0(1, 1_139_000, 360),
        audio_from_publisher_0(1, 1_108_000, concealed_tenth),
    ];
    let shards = [
        one_publisher_shard(0, step_one(2, HOLD, None), vec![]),
        one_publisher_shard(1, step_one(2, (1_110_000, 1_140_000), None), shard_1),
    ];
    let paths = write_shards("own-window", &shards);
    let own = read_file(paths[1].clone()).expect("shard 1 parses");
    let merged = read_files(&paths, |_| Ok(())).expect("shards merge");
    for (which, report) in [("shard 1 alone", &own), ("merged", &merged)] {
        let step = &report.steps[0];
        assert!(matches!(step.verdict, Verdict::Pass), "{which}: {:?}", step.verdict);
        assert_eq!(step.audio.as_ref().map(|a| a.score.n), Some(1), "{which}");
    }
}

#[test]
fn shards_that_started_a_step_at_different_times_do_not_merge() {
    let started = |go: [Option<UnixMs>; 2], name: &str| {
        let shards =
            [0, 1].map(|i| one_publisher_shard(i, step_one(2, HOLD, go[i as usize]), vec![]));
        let paths = write_shards(name, &shards);
        let names: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
        (read_files(&paths, |_| Ok(())), names)
    };
    let (merged, names) = started([Some(1_090_000), Some(1_090_500)], "go-differs");
    let expected = format!(
        "{} and {} are not shards of one run: step 1 started at 1090000 and 1090500",
        names[0], names[1]
    );
    assert_eq!(merged.expect_err("refused").to_string(), expected);
    let (merged, _) = started([Some(1_090_000), None], "go-interrupted");
    merged.expect("a shard without a go time still merges");
}

#[test]
fn a_step_that_passes_merged_names_the_shard_that_failed_it_alone() {
    let mut settings = settings_of_shard(0, 20);
    settings.slo.max_missing_subscriptions = 100;
    let shards = [0, 1].map(|index| {
        let joins = (index..20).step_by(2).map(|id| joined(id, if id == 0 { 6_000 } else { 400 }));
        let settings = Settings { shard: shard(index, 2), ..settings.clone() };
        shard_run(settings, step_one(20, HOLD, None), joins.collect())
    });
    let merged =
        read_files(&write_shards("failed-alone", &shards), |_| Ok(())).expect("shards merge");
    assert!(matches!(merged.steps[0].verdict, Verdict::Pass), "{:?}", merged.steps[0].verdict);
    let note = "Shard 0 failed step 1 on its own (join p95 6.00s > 5.00s), which stops a lockstep run there.";
    assert_eq!(merged.notes, [note]);
    let text = merged.to_string();
    let after_capacity = text.lines().skip_while(|l| !l.starts_with("Capacity:")).nth(1);
    assert_eq!(after_capacity, Some(note), "{text}");

    let paths = write_shards("failed-alone-rejudged", &shards);
    let relaxed = read_files(&paths, |s| {
        s.slo.join_p95_ms = 10_000;
        Ok(())
    })
    .expect("shards merge");
    assert_eq!(relaxed.notes, Vec::<String>::new());
}

fn quality(at: UnixMs, from: u32, quality: ServerQuality) -> Record {
    let event = ParticipantEvent::ServerQuality { about: ParticipantId(1), quality };
    Record::Event(EventRecord { at, id: ParticipantId(from), event })
}

#[test]
fn the_latest_server_quality_report_wins_across_shards() {
    let step = step_one(2, HOLD, None);
    let shards = [
        one_publisher_shard(0, step.clone(), vec![quality(1_120_000, 0, ServerQuality::Poor)]),
        one_publisher_shard(1, step, vec![quality(1_110_000, 1, ServerQuality::Excellent)]),
    ];
    let merged =
        read_files(&write_shards("latest-quality", &shards), |_| Ok(())).expect("shards merge");
    assert_eq!(merged.steps[0].server_poor, 1);
}

fn video_uplink(id: u32, limitation: Limitation) -> Record {
    let layer = UplinkLayer {
        rid: "f".into(),
        bitrate_bps: 1_500_000,
        fps: 30.0,
        height: 720,
        limitation,
        remote_loss: None,
        rtt_ms: None,
    };
    Record::Uplink(UplinkRecord {
        at: 1_125_000,
        dur_ms: 5_000,
        id: ParticipantId(id),
        kind: MediaKind::Video,
        layers: vec![layer],
    })
}

#[test]
fn the_uplink_line_shows_the_most_cpu_limited_tester() {
    let step = step_one(2, HOLD, None);
    let window = audio_from_publisher_0(1, 1_129_000, 360);
    let shards = [
        one_publisher_shard(0, step.clone(), vec![video_uplink(0, Limitation::Cpu)]),
        one_publisher_shard(1, step, vec![video_uplink(1, Limitation::None), window]),
    ];
    let text = read_files(&write_shards("cpu-limited", &shards), |_| Ok(()))
        .expect("shards merge")
        .to_string();
    assert!(text.contains(", 100% CPU-limited."), "{text}");
}

#[test]
fn a_merge_refuses_files_that_are_not_every_shard_of_one_run() {
    let error = |name: &str, headers: Vec<Record>| {
        let shards: Vec<Vec<Record>> = headers.into_iter().map(|h| vec![h]).collect();
        let paths = write_shards(name, &shards);
        let names: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
        let error = read_files(&paths, |_| Ok(())).expect_err("refused");
        (error.to_string(), names)
    };

    let Record::Run(mut longer) = ramp_header(1, 2) else { unreachable!() };
    longer.settings.hold_s += 1;
    let (message, names) = error("differ", vec![ramp_header(0, 2), Record::Run(longer)]);
    let expected =
        format!("{} and {} are not shards of one run: their settings differ", names[0], names[1]);
    assert_eq!(message, expected);

    let (message, names) = error("missing", vec![ramp_header(0, 3), ramp_header(1, 3)]);
    assert_eq!(message, format!("shard 2 of 3 is missing from {}, {}", names[0], names[1]));

    let (message, names) = error("duplicate", vec![ramp_header(0, 2), ramp_header(0, 2)]);
    assert_eq!(message, format!("{} and {} are both shard 0", names[0], names[1]));
}
