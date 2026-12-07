use std::path::{Path, PathBuf};

use load_tester::{
    record::{ParticipantId, Record},
    report::{read_file, Capacity, Ledger, Verdict},
};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

#[test]
fn ramp_fixture_yields_pass_then_fail_then_invalid() {
    let report = read_file(&fixture("ramp.jsonl"), |_| Ok(())).expect("fixture parses");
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
    let report = read_file(&fixture("ramp.jsonl"), |_| Ok(())).expect("fixture parses");
    assert_eq!(report.to_string(), include_str!("fixtures/ramp.report.txt"));
}

#[test]
fn audio_only_rooms_pass_on_healthy_audio_with_video_slos_set() {
    let report = read_file(&fixture("audio-rooms.jsonl"), |_| Ok(())).expect("fixture parses");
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
