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

#[path = "../android_jar.rs"]
mod android_jar;

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "livekit-android-jar-{}-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).expect("clock before epoch").as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&path).expect("create test directory");
        Self(path)
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn input_jar(path: &Path) {
    let mut jar = zip::ZipWriter::new(fs::File::create(path).expect("create input"));
    for (name, bytes) in [("Example.class", b"original".as_slice()), (android_jar::RULES, b"old")] {
        jar.start_file(name, zip::write::SimpleFileOptions::default()).expect("entry");
        jar.write_all(bytes).expect("write entry");
    }
    jar.finish().expect("finish input");
}

#[test]
fn packages_without_modifying_input_or_duplicating_rules() {
    let dir = TempDir::new();
    let input = dir.path("input.jar");
    let output = dir.path("libwebrtc.jar");
    input_jar(&input);
    let before = fs::read(&input).expect("input bytes");
    for optional in [false, true] {
        assert!(android_jar::package(&input, &output, optional).expect("package"));
        let mut jar =
            zip::ZipArchive::new(fs::File::open(&output).expect("output")).expect("valid output");
        assert_eq!(
            jar.file_names()
                .map(|name| name.expect("entry name"))
                .filter(|name| name.as_ref() == android_jar::RULES)
                .count(),
            1
        );
        let mut rules = Vec::new();
        jar.by_name(android_jar::RULES)
            .expect("rules")
            .read_to_end(&mut rules)
            .expect("read rules");
        assert_eq!(rules, include_bytes!("../android/consumer-rules.pro"));
        let mut original = String::new();
        jar.by_name("Example.class")
            .expect("class")
            .read_to_string(&mut original)
            .expect("class bytes");
        assert_eq!(original, "original");
        assert_eq!(fs::read(&input).expect("unchanged input"), before);
    }
}

#[test]
fn switching_to_custom_sdk_without_jar_removes_previous_artifact() {
    let dir = TempDir::new();
    let input = dir.path("input.jar");
    let output = dir.path("libwebrtc.jar");
    input_jar(&input);
    assert!(android_jar::package(&input, &output, false).expect("first build"));
    assert!(!android_jar::package(&dir.path("missing.jar"), &output, true)
        .expect("custom classes are supplied separately"));
    assert!(!output.exists());
    assert!(!android_jar::package(&dir.path("missing.jar"), &output, true)
        .expect("idempotent missing input"));
}

#[test]
fn required_missing_input_fails_and_removes_previous_artifact() {
    let dir = TempDir::new();
    let output = dir.path("libwebrtc.jar");
    fs::write(&output, b"stale").expect("old output");
    assert!(android_jar::package(&dir.path("missing.jar"), &output, false).is_err());
    assert!(!output.exists());
}

#[test]
fn invalid_input_is_not_treated_as_optional_and_removes_previous_artifact() {
    let dir = TempDir::new();
    let input = dir.path("invalid.jar");
    let output = dir.path("libwebrtc.jar");
    fs::write(&input, b"not a jar").expect("invalid input");
    fs::write(&output, b"stale").expect("old output");
    assert!(android_jar::package(&input, &output, true).is_err());
    assert!(!output.exists());
}

#[test]
fn optional_directory_input_still_fails() {
    let dir = TempDir::new();
    let input = dir.path("directory.jar");
    fs::create_dir(&input).expect("input directory");
    assert!(android_jar::package(&input, &dir.path("output.jar"), true).is_err());
}

#[test]
fn cleanup_errors_cannot_be_reported_as_success() {
    let dir = TempDir::new();
    let output = dir.path("libwebrtc.jar");
    fs::create_dir(&output).expect("unremovable output directory");
    assert!(android_jar::package(&dir.path("missing.jar"), &output, true).is_err());
}
