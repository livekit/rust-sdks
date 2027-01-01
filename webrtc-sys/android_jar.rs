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

use std::fs;
use std::io::{Cursor, ErrorKind, Write};
use std::path::Path;

pub const RULES: &str = "META-INF/proguard/livekit-webrtc.pro";

/// Packages the Java artifact, removing a previous output even when the input is
/// absent or invalid. Returns false only for an explicitly optional missing JAR.
pub fn package(input: &Path, output: &Path, optional: bool) -> zip::result::ZipResult<bool> {
    match fs::remove_file(output) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let file = match fs::File::open(input) {
        Ok(file) => file,
        Err(error) if optional && error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let mut input = zip::ZipArchive::new(file)?;
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for i in 0..input.len() {
        let entry = input.by_index_raw(i)?;
        if entry.name()? != RULES {
            writer.raw_copy_file(entry)?;
        }
    }
    writer.start_file(RULES, zip::write::SimpleFileOptions::default())?;
    writer.write_all(include_bytes!("android/consumer-rules.pro"))?;
    fs::write(output, writer.finish()?.into_inner())?;
    Ok(true)
}
