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
    collections::HashSet,
    env,
    ffi::OsString,
    fs,
    io::{self, BufRead, Write},
    path::{self, Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicU64, Ordering},
        Once,
    },
};

use anyhow::{anyhow, Context, Result};
use fs2::FileExt;
use regex::Regex;
use reqwest::StatusCode;

pub const SCRATH_PATH: &str = "livekit_webrtc";
pub const WEBRTC_TAG: &str = "webrtc-a6e4448";
pub const IGNORE_DEFINES: [&str; 2] = ["CR_CLANG_REVISION", "CR_XCODE_VERSION"];

pub fn target_os() -> String {
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap();
    let target = env::var("TARGET").unwrap();
    let is_simulator = target.ends_with("-sim");

    match target_os.as_str() {
        "windows" => "win",
        "macos" => "mac",
        "ios" => {
            if is_simulator {
                "ios-simulator"
            } else {
                "ios-device"
            }
        }
        _ => &target_os,
    }
    .to_string()
}

pub fn target_arch() -> String {
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    match target_arch.as_str() {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        _ => &target_arch,
    }
    .to_owned()
}

/// The full name of the webrtc library
/// e.g. mac-x64-release (Same name on GH releases)
pub fn webrtc_triple() -> String {
    let profile = if use_debug() { "debug" } else { "release" };
    format!("{}-{}-{}", target_os(), target_arch(), profile)
}

/// Using debug builds of webrtc is still experimental for now
/// On Windows, Rust doesn't link against libcmtd on debug, which is an issue
/// Default to false (even on cargo debug)
pub fn use_debug() -> bool {
    let var = env::var("LK_DEBUG_WEBRTC");
    var.is_ok() && var.unwrap() == "true"
}

/// The location of the custom build is defined by the user
pub fn custom_dir() -> Option<path::PathBuf> {
    non_empty_env_path(|key| env::var_os(key), "LK_CUSTOM_WEBRTC")
}

/// Location of the downloaded prebuilt libwebrtc binaries.
///
/// By default, binaries are stored in a version- and target-keyed persistent user cache
/// directory (`<cache>/<WEBRTC_TAG>/<triple>`) so worktrees, separate repositories, and
/// `cargo clean` reuse the archive instead of re-downloading it.
///
/// Set `LK_WEBRTC_CACHE_DIR` to choose a custom cache root, or set
/// `LK_WEBRTC_DISABLE_CACHE=1` (or `true`) to fall back to Cargo's per-target `scratch`
/// directory. If the cache directory is unavailable or not writable (and not already
/// populated), this falls back automatically to `scratch`.
pub fn prebuilt_dir() -> path::PathBuf {
    let target_os = target_os();
    let triple = webrtc_triple();
    prebuilt_dir_with(
        |key| env::var_os(key),
        &target_os,
        &triple,
        WEBRTC_TAG,
        &scratch::path(SCRATH_PATH),
    )
}

fn non_empty_env_path(env: impl Fn(&str) -> Option<OsString>, key: &str) -> Option<PathBuf> {
    let val = env(key)?;
    (!val.is_empty()).then(|| PathBuf::from(val))
}

fn cache_disabled(env: impl Fn(&str) -> Option<OsString>) -> bool {
    let Some(val) = env("LK_WEBRTC_DISABLE_CACHE") else {
        return false;
    };
    let Some(val) = val.to_str() else {
        return false;
    };
    val == "1" || val.eq_ignore_ascii_case("true")
}

/// Resolves the persistent cache root and reports whether it came from an explicit
/// `LK_WEBRTC_CACHE_DIR` override.
fn resolve_cache_root(env: impl Fn(&str) -> Option<OsString>) -> Option<(PathBuf, bool)> {
    if let Some(dir) = non_empty_env_path(&env, "LK_WEBRTC_CACHE_DIR") {
        return Some((dir, true));
    }

    #[cfg(not(windows))]
    {
        if let Some(xdg) = non_empty_env_path(&env, "XDG_CACHE_HOME") {
            if xdg.is_absolute() {
                return Some((xdg.join("livekit-webrtc"), false));
            }
        }
        if let Some(home) = non_empty_env_path(&env, "HOME") {
            #[cfg(target_os = "macos")]
            {
                return Some((home.join("Library/Caches/livekit-webrtc"), false));
            }
            #[cfg(not(target_os = "macos"))]
            {
                return Some((home.join(".cache/livekit-webrtc"), false));
            }
        }
    }

    #[cfg(windows)]
    {
        if let Some(local) = non_empty_env_path(&env, "LOCALAPPDATA") {
            return Some((local.join("livekit-webrtc"), false));
        }
        if let Some(profile) = non_empty_env_path(&env, "USERPROFILE") {
            return Some((profile.join("AppData").join("Local").join("livekit-webrtc"), false));
        }
    }

    None
}

fn scratch_prebuilt_dir(scratch_root: &Path, triple: &str, tag: &str) -> PathBuf {
    scratch_root.join(format!("livekit/{triple}-{tag}/{triple}"))
}

/// Relative paths required for a complete prebuilt libwebrtc bundle for `target_os`
/// (using [`target_os()`] naming).
fn required_bundle_paths(target_os: &str) -> Vec<&'static str> {
    let mut paths = vec![
        "webrtc.ninja",
        "LICENSE.md",
        "include/api/peer_connection_interface.h",
        if target_os == "win" { "lib/webrtc.lib" } else { "lib/libwebrtc.a" },
    ];
    if target_os == "android" {
        paths.push("libwebrtc.jar");
    } else {
        paths.push("desktop_capture.ninja");
    }
    paths
}

fn is_complete_webrtc_dir(dir: &Path, target_os: &str) -> bool {
    required_bundle_paths(target_os).iter().all(|rel| dir.join(rel).is_file())
}

fn is_bundle_ready(dir: &Path, is_custom: bool, target_os: &str) -> bool {
    if is_custom {
        dir.exists()
    } else {
        is_complete_webrtc_dir(dir, target_os)
    }
}

fn open_lock_file(lock_path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new().create(true).write(true).truncate(false).open(lock_path)
}

/// Verifies `dir` can accept new sibling entries (such as a staging directory and rename target).
/// Opening a preexisting lock file alone is insufficient on Unix when the directory itself is
/// read-only (`0555`) while the lock file remains owner-writable.
fn probe_dir_writable(dir: &Path) -> bool {
    static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);
    probe_dir_writable_with(dir, || PROBE_SEQ.fetch_add(1, Ordering::Relaxed))
}

fn probe_dir_writable_with(dir: &Path, mut next_seq: impl FnMut() -> u64) -> bool {
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    const MAX_PROBE_ATTEMPTS: usize = 64;
    let pid = std::process::id();
    for _ in 0..MAX_PROBE_ATTEMPTS {
        let seq = next_seq();
        let probe = dir.join(format!(".livekit-webrtc-probe-{pid}-{seq}"));
        match fs::create_dir(&probe) {
            Ok(()) => {
                let _ = fs::remove_dir(&probe);
                return true;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return false,
        }
    }
    false
}

fn can_populate_cache_dir(tag_dir: &Path, triple: &str) -> bool {
    if !probe_dir_writable(tag_dir) {
        return false;
    }
    let lock_path = tag_dir.join(format!(".{triple}.lock"));
    open_lock_file(&lock_path).is_ok()
}

fn prebuilt_dir_with(
    env: impl Fn(&str) -> Option<OsString>,
    target_os: &str,
    triple: &str,
    tag: &str,
    scratch_root: &Path,
) -> PathBuf {
    if !cache_disabled(&env) {
        if let Some((cache_root, is_explicit)) = resolve_cache_root(&env) {
            let tag_dir = cache_root.join(tag);
            let candidate = tag_dir.join(triple);
            if is_complete_webrtc_dir(&candidate, target_os)
                || can_populate_cache_dir(&tag_dir, triple)
            {
                return candidate;
            }
            if is_explicit {
                static WARNED_UNWRITABLE_CACHE: Once = Once::new();
                WARNED_UNWRITABLE_CACHE.call_once(|| {
                    println!(
                        "cargo:warning=LK_WEBRTC_CACHE_DIR ({}) is not writable; falling back to cargo scratch dir",
                        cache_root.display()
                    );
                });
            }
        }
    }

    scratch_prebuilt_dir(scratch_root, triple, tag)
}

fn emit_rerun_env_directives() {
    println!("cargo:rerun-if-env-changed=LK_DEBUG_WEBRTC");
    println!("cargo:rerun-if-env-changed=LK_CUSTOM_WEBRTC");
    println!("cargo:rerun-if-env-changed=LK_WEBRTC_CACHE_DIR");
    println!("cargo:rerun-if-env-changed=LK_WEBRTC_DISABLE_CACHE");
    #[cfg(not(windows))]
    {
        println!("cargo:rerun-if-env-changed=XDG_CACHE_HOME");
        println!("cargo:rerun-if-env-changed=HOME");
    }
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-env-changed=LOCALAPPDATA");
        println!("cargo:rerun-if-env-changed=USERPROFILE");
    }
}

fn rerun_artifact_paths(webrtc_dir: &Path, is_custom: bool, target_os: &str) -> Vec<PathBuf> {
    required_bundle_paths(target_os)
        .into_iter()
        .map(|rel| webrtc_dir.join(rel))
        .filter(|path| !is_custom || path.exists())
        .collect()
}

fn emit_rerun_artifact_directives(webrtc_dir: &Path, is_custom: bool, target_os: &str) {
    for path in rerun_artifact_paths(webrtc_dir, is_custom, target_os) {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

pub fn download_url() -> String {
    format!(
        "https://github.com/livekit/rust-sdks/releases/download/{}/{}.zip",
        WEBRTC_TAG,
        format!("webrtc-{}", webrtc_triple())
    )
}

/// Used location of libwebrtc depending on whether it's a custom build or not
pub fn webrtc_dir() -> path::PathBuf {
    if let Some(path) = custom_dir() {
        return path;
    }

    prebuilt_dir()
}

pub fn webrtc_defines() -> Vec<(String, Option<String>)> {
    // read preprocessor definitions from webrtc.ninja
    let defines_re = Regex::new(r"-D(\w+)(?:=([^\s]+))?").unwrap();
    let mut files = vec![webrtc_dir().join("webrtc.ninja")];
    // include desktop_capture.ninja to avoid ABI mismatch for DesktopCaptureOptions due to WEBRTC_USE_X11 missing
    // libwebrtc does not implement desktop capture on Android
    if env::var("CARGO_CFG_TARGET_OS").unwrap() != "android" {
        files.push(webrtc_dir().join("desktop_capture.ninja"));
    }

    let mut seen = HashSet::new();
    let mut vec = Vec::new();

    for path in files {
        let gni = fs::File::open(&path)
            .unwrap_or_else(|e| panic!("Could not open ninja file: {path:?}\n{e:?}"));

        let mut defines_line = String::default();
        io::BufReader::new(gni).read_line(&mut defines_line).unwrap();
        for cap in defines_re.captures_iter(&defines_line) {
            let define_name = &cap[1];
            let define_value = cap.get(2).map(|m| m.as_str());
            if IGNORE_DEFINES.contains(&define_name) {
                continue;
            }
            let value = define_value.map(str::to_string);
            let name = define_name.to_owned();
            if seen.insert((name.clone(), value.clone())) {
                vec.push((name, value));
            }
        }
    }

    vec
}

pub fn configure_jni_symbols() -> Result<()> {
    download_webrtc().context("Failed to download WebRTC binaries for JNI configuration")?;

    let toolchain = android_ndk_toolchain().context("Failed to locate Android NDK toolchain")?;
    let toolchain_bin = toolchain.join("bin");

    let webrtc_dir = webrtc_dir();
    let webrtc_lib = webrtc_dir.join("lib");

    let out_dir = path::PathBuf::from(env::var("OUT_DIR").unwrap());

    // Find JNI symbols
    let readelf_output = Command::new(toolchain_bin.join("llvm-readelf"))
        .arg("-Ws")
        .arg(webrtc_lib.join("libwebrtc.a"))
        .output()
        .expect("failed to run llvm-readelf");

    let jni_regex = Regex::new(r"(Java_livekit_org_webrtc.*)").unwrap();
    let content = String::from_utf8_lossy(&readelf_output.stdout);
    let jni_symbols: Vec<&str> =
        jni_regex.captures_iter(&content).map(|cap| cap.get(1).unwrap().as_str()).collect();

    if jni_symbols.is_empty() {
        return Err(anyhow!("No JNI symbols found")); // Shouldn't happen
    }

    // Keep JNI symbols
    for symbol in &jni_symbols {
        println!("cargo:rustc-link-arg=-Wl,--undefined={}", symbol);
    }

    // Version script
    let vs_path = out_dir.join("webrtc_jni.map");
    let mut vs_file = fs::File::create(&vs_path).context("Failed to create version script file")?;

    let jni_symbols = jni_symbols.join("; ");
    write!(vs_file, "JNI_WEBRTC {{\n\tglobal: {}; \n}};", jni_symbols)
        .context("Failed to write version script")?;

    println!("cargo:rustc-link-arg=-Wl,--version-script={}", vs_path.display());

    Ok(())
}

pub fn download_webrtc() -> Result<()> {
    emit_rerun_env_directives();

    let target_os = target_os();
    let custom = custom_dir();
    let is_custom = custom.is_some();
    let webrtc_dir = custom.unwrap_or_else(prebuilt_dir);

    // Fast path without locking so already-populated (including read-only) caches work directly.
    if is_bundle_ready(&webrtc_dir, is_custom, &target_os) {
        emit_rerun_artifact_directives(&webrtc_dir, is_custom, &target_os);
        return Ok(());
    }

    let triple = webrtc_triple();
    let lock_dir =
        webrtc_dir.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(lock_dir)
        .with_context(|| format!("Failed to create WebRTC cache directory {lock_dir:?}"))?;
    let flock = open_lock_file(&lock_dir.join(format!(".{triple}.lock")))
        .context("Failed to open lock file for WebRTC download")?;
    flock.lock_exclusive().context("Failed to acquire exclusive lock for WebRTC download")?;

    // Re-check under the exclusive lock in case a concurrent build finished populating it.
    if !is_bundle_ready(&webrtc_dir, is_custom, &target_os) {
        if !is_custom {
            remove_incomplete_entry(&webrtc_dir)?;
        }
        fetch_and_extract_bundle(&webrtc_dir, lock_dir, &triple, &target_os)?;
    }

    emit_rerun_artifact_directives(&webrtc_dir, is_custom, &target_os);
    Ok(())
}

fn remove_incomplete_entry(path: &Path) -> Result<()> {
    if path.symlink_metadata().is_err() {
        return Ok(());
    }
    if path.is_dir() {
        fs::remove_dir_all(path).context("Failed to remove incomplete WebRTC cache directory")?;
    } else {
        fs::remove_file(path).context("Failed to remove invalid WebRTC cache entry")?;
    }
    Ok(())
}

fn fetch_and_extract_bundle(
    webrtc_dir: &Path,
    lock_dir: &Path,
    triple: &str,
    target_os: &str,
) -> Result<()> {
    let mut resp = reqwest::blocking::get(download_url());
    for attempt in 1..3 {
        let transient = match &resp {
            Ok(resp) => {
                resp.status().is_server_error() || resp.status() == StatusCode::TOO_MANY_REQUESTS
            }
            Err(_) => true,
        };
        if !transient {
            break;
        }
        println!("cargo:warning=webrtc download attempt {} failed, retrying in 5s...", attempt);
        std::thread::sleep(std::time::Duration::from_secs(5));
        resp = reqwest::blocking::get(download_url());
    }
    let mut resp = resp.context("Failed to send HTTP request to download WebRTC")?;
    if resp.status() != StatusCode::OK {
        return Err(anyhow!("failed to download webrtc: {}", resp.status()));
    }

    let out_dir = env::var("OUT_DIR").unwrap();
    let tmp_path = PathBuf::from(out_dir).join("webrtc.zip");
    let mut file = fs::File::options()
        .write(true)
        .read(true)
        .create(true)
        .truncate(true)
        .open(&tmp_path)
        .context("Failed to create temporary file for WebRTC download")?;
    resp.copy_to(&mut file).context("Failed to write WebRTC download to temporary file")?;

    // Extract into a sibling temp dir, validate completeness, normalize permissions, then
    // atomically rename into place so concurrent observers see either no `webrtc_dir` or a
    // complete, readable bundle.
    let tmp_extract = lock_dir.join(format!(".{triple}.tmp"));
    let _ = fs::remove_dir_all(&tmp_extract); // clean up leftover from a crashed build
    fs::create_dir_all(&tmp_extract).context("Failed to create temp extraction dir")?;

    let mut archive = zip::ZipArchive::new(file).context("Failed to open WebRTC zip archive")?;
    archive.extract(&tmp_extract).context("Failed to extract WebRTC archive")?;
    drop(archive);

    // The zip root is `{triple}/`, so extracted content sits at `tmp_extract/{triple}/`.
    let extracted = tmp_extract.join(triple);
    if !is_complete_webrtc_dir(&extracted, target_os) {
        let _ = fs::remove_dir_all(&tmp_extract);
        let _ = fs::remove_file(&tmp_path);
        return Err(anyhow!(
            "extracted WebRTC archive at {} is missing required artifacts for target {target_os}",
            extracted.display()
        ));
    }

    #[cfg(unix)]
    ensure_owner_readable(&extracted).context("Failed to normalize libwebrtc file permissions")?;

    fs::rename(&extracted, webrtc_dir).context("Failed to move extracted WebRTC into place")?;
    let _ = fs::remove_dir_all(&tmp_extract);
    fs::remove_file(&tmp_path).context("Failed to remove temporary WebRTC zip file")?;
    Ok(())
}

#[cfg(unix)]
fn ensure_owner_readable(root: &path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fn walk(p: &path::Path) -> Result<()> {
        let meta = fs::symlink_metadata(p)?;
        // Don't try to chmod through symlinks — follow them only via the
        // entries we walk into normally. set_permissions on a symlink may
        // affect the target on some platforms; just skip.
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        let mut perms = meta.permissions();
        let mut mode = perms.mode();
        mode |= 0o600; // owner read+write
        if meta.is_dir() {
            mode |= 0o100; // owner traverse
        }
        perms.set_mode(mode);
        // Best-effort: if the file is on a read-only mount or owned by another
        // user (shouldn't happen here), we just skip rather than failing the
        // build over a permission tweak.
        let _ = fs::set_permissions(p, perms);
        if meta.is_dir() {
            for entry in fs::read_dir(p)? {
                walk(&entry?.path())?;
            }
        }
        Ok(())
    }
    walk(root)
}

pub fn android_ndk_toolchain() -> Result<path::PathBuf> {
    let host_os = host_os();

    let home = env::var("HOME");
    let local = env::var("LOCALAPPDATA");

    let home = if host_os == Some("linux") {
        path::PathBuf::from(home.unwrap())
    } else if host_os == Some("darwin") {
        path::PathBuf::from(home.unwrap()).join("Library")
    } else if host_os == Some("windows") {
        path::PathBuf::from(local.unwrap())
    } else {
        return Err(anyhow!("Unsupported host OS"));
    };

    let ndk_dir = || -> Option<path::PathBuf> {
        let ndk_env = env::var("ANDROID_NDK_HOME");
        if let Ok(ndk_env) = ndk_env {
            return Some(path::PathBuf::from(ndk_env));
        }

        let ndk_dir = home.join("Android/sdk/ndk");
        if !ndk_dir.exists() {
            return None;
        }

        // Find the highest version
        let versions = fs::read_dir(ndk_dir.clone());
        if versions.is_err() {
            return None;
        }

        let version = versions
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|dir| dir.file_name().to_str().map(ToOwned::to_owned))
            .filter_map(|dir| semver::Version::parse(&dir).ok())
            .max_by(semver::Version::cmp);

        version.as_ref()?;

        let version = version.unwrap();
        Some(ndk_dir.join(version.to_string()))
    }();

    if let Some(ndk_dir) = ndk_dir {
        let llvm_dir = if host_os == Some("linux") {
            "linux-x86_64"
        } else if host_os == Some("darwin") {
            "darwin-x86_64"
        } else if host_os == Some("windows") {
            "windows-x86_64"
        } else {
            return Err(anyhow!("Unsupported host OS"));
        };

        Ok(ndk_dir.join(format!("toolchains/llvm/prebuilt/{}", llvm_dir)))
    } else {
        Err(anyhow!("Android NDK not found, please set ANDROID_NDK_HOME to your NDK path"))
    }
}

fn host_os() -> Option<&'static str> {
    let host = env::var("HOST").unwrap();
    if host.contains("darwin") {
        Some("darwin")
    } else if host.contains("linux") {
        Some("linux")
    } else if host.contains("windows") {
        Some("windows")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = env::temp_dir().join(format!(
                "webrtc-sys-build-test-{}-{}-{id}",
                std::process::id(),
                label
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn populate_complete_dir(dir: &Path, target_os: &str) {
        for rel in required_bundle_paths(target_os) {
            let full = dir.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&full, b"stub").unwrap();
        }
    }

    fn map_env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: HashMap<String, OsString> =
            pairs.iter().map(|(k, v)| ((*k).to_string(), OsString::from(*v))).collect();
        move |key| map.get(key).cloned()
    }

    #[test]
    fn explicit_cache_dir_takes_precedence() {
        let tmp = TestDir::new("explicit");
        let cache = tmp.path().join("custom-cache");
        let scratch = tmp.path().join("scratch");
        let env = map_env(&[
            ("LK_WEBRTC_CACHE_DIR", cache.to_str().unwrap()),
            ("XDG_CACHE_HOME", tmp.path().join("xdg").to_str().unwrap()),
            ("HOME", tmp.path().join("home").to_str().unwrap()),
            ("LOCALAPPDATA", tmp.path().join("local").to_str().unwrap()),
        ]);

        let dir = prebuilt_dir_with(env, "linux", "linux-x64-release", "webrtc-test", &scratch);
        assert_eq!(dir, cache.join("webrtc-test/linux-x64-release"));
        assert!(cache.join("webrtc-test/.linux-x64-release.lock").is_file());
    }

    #[test]
    fn disable_cache_uses_scratch() {
        let tmp = TestDir::new("disabled");
        let cache = tmp.path().join("cache");
        let scratch = tmp.path().join("scratch");

        for flag in ["1", "true", "TRUE"] {
            let env = map_env(&[
                ("LK_WEBRTC_CACHE_DIR", cache.to_str().unwrap()),
                ("LK_WEBRTC_DISABLE_CACHE", flag),
            ]);
            let dir = prebuilt_dir_with(env, "mac", "mac-arm64-release", "webrtc-test", &scratch);
            assert_eq!(dir, scratch_prebuilt_dir(&scratch, "mac-arm64-release", "webrtc-test"));
        }
    }

    #[test]
    fn unwritable_cache_root_falls_back_to_scratch() {
        let tmp = TestDir::new("unwritable");
        // A regular file as cache root makes `create_dir_all` fail portably on all OSes and UIDs.
        let blocked = tmp.path().join("not-a-directory");
        fs::write(&blocked, b"file").unwrap();
        let scratch = tmp.path().join("scratch");

        let env = map_env(&[("LK_WEBRTC_CACHE_DIR", blocked.to_str().unwrap())]);
        let dir = prebuilt_dir_with(env, "linux", "linux-x64-release", "webrtc-test", &scratch);
        assert_eq!(dir, scratch_prebuilt_dir(&scratch, "linux-x64-release", "webrtc-test"));
    }

    #[cfg(unix)]
    #[test]
    fn read_only_tag_dir_with_writable_lock_falls_back_to_scratch() {
        use std::os::unix::fs::PermissionsExt;

        struct RestoreMode(PathBuf);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }

        let tmp = TestDir::new("ro-tag-dir");
        let cache = tmp.path().join("cache");
        let tag_dir = cache.join("webrtc-test");
        let scratch = tmp.path().join("scratch");
        fs::create_dir_all(&tag_dir).unwrap();

        // Preexisting owner-writable lock file inside a read-only (0555) tag directory.
        let lock_path = tag_dir.join(".linux-x64-release.lock");
        fs::write(&lock_path, b"").unwrap();
        fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&tag_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let _guard = RestoreMode(tag_dir.clone());

        // Skip if running with root/CAP_DAC_OVERRIDE privileges that bypass 0555 mode bits.
        let probe = tag_dir.join(".perm-check");
        if fs::create_dir(&probe).is_ok() {
            let _ = fs::remove_dir(&probe);
            return;
        }

        let env = map_env(&[("LK_WEBRTC_CACHE_DIR", cache.to_str().unwrap())]);
        let dir = prebuilt_dir_with(env, "linux", "linux-x64-release", "webrtc-test", &scratch);
        assert_eq!(dir, scratch_prebuilt_dir(&scratch, "linux-x64-release", "webrtc-test"));
    }

    #[test]
    fn target_aware_completeness_checks_platform_artifacts() {
        let tmp = TestDir::new("complete");
        let cache = tmp.path().join("cache");
        let scratch = tmp.path().join("scratch");

        let linux_dir = cache.join("webrtc-test/linux-x64-release");
        populate_complete_dir(&linux_dir, "linux");
        assert!(is_complete_webrtc_dir(&linux_dir, "linux"));
        assert!(!is_complete_webrtc_dir(&linux_dir, "win"));
        assert!(!is_complete_webrtc_dir(&linux_dir, "android"));

        let win_dir = cache.join("webrtc-test/win-x64-release");
        populate_complete_dir(&win_dir, "win");
        assert!(is_complete_webrtc_dir(&win_dir, "win"));
        assert!(!is_complete_webrtc_dir(&win_dir, "linux"));

        let android_dir = cache.join("webrtc-test/android-arm64-release");
        populate_complete_dir(&android_dir, "android");
        assert!(is_complete_webrtc_dir(&android_dir, "android"));
        // Android does not require desktop_capture.ninja, but does require libwebrtc.jar.
        assert!(!android_dir.join("desktop_capture.ninja").exists());
        fs::remove_file(android_dir.join("libwebrtc.jar")).unwrap();
        assert!(!is_complete_webrtc_dir(&android_dir, "android"));

        // Removing desktop_capture.ninja or a header invalidates a desktop cache entry.
        let partial_dir = cache.join("webrtc-test/mac-arm64-release");
        populate_complete_dir(&partial_dir, "mac");
        fs::remove_file(partial_dir.join("desktop_capture.ninja")).unwrap();
        assert!(!is_complete_webrtc_dir(&partial_dir, "mac"));

        let missing_headers = cache.join("webrtc-test/mac-x64-release");
        populate_complete_dir(&missing_headers, "mac");
        fs::remove_file(missing_headers.join("include/api/peer_connection_interface.h")).unwrap();
        assert!(!is_complete_webrtc_dir(&missing_headers, "mac"));

        // Complete cache hits must not create a lock file (supports read-only cache mounts).
        let env = map_env(&[("LK_WEBRTC_CACHE_DIR", cache.to_str().unwrap())]);
        let resolved =
            prebuilt_dir_with(env, "linux", "linux-x64-release", "webrtc-test", &scratch);
        assert_eq!(resolved, linux_dir);
        assert!(!cache.join("webrtc-test/.linux-x64-release.lock").exists());
    }

    #[test]
    fn rerun_artifact_paths_tracks_required_files_and_filters_missing_custom_files() {
        let tmp = TestDir::new("rerun-paths");
        let cached = tmp.path().join("cached");
        populate_complete_dir(&cached, "linux");

        let cached_paths = rerun_artifact_paths(&cached, false, "linux");
        assert!(cached_paths.contains(&cached.join("lib/libwebrtc.a")));
        assert!(cached_paths.contains(&cached.join("desktop_capture.ninja")));
        assert!(cached_paths.contains(&cached.join("LICENSE.md")));

        // Custom builds may omit LICENSE.md; only existing paths should be watched so Cargo
        // does not rerun the build script on every build.
        let custom = tmp.path().join("custom");
        fs::create_dir_all(custom.join("lib")).unwrap();
        fs::write(custom.join("lib/libwebrtc.a"), b"stub").unwrap();
        let custom_paths = rerun_artifact_paths(&custom, true, "linux");
        assert_eq!(custom_paths, vec![custom.join("lib/libwebrtc.a")]);
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_default_cache_respects_absolute_xdg_and_falls_back_to_home() {
        let tmp = TestDir::new("unix-defaults");
        let xdg = tmp.path().join("xdg");
        let home = tmp.path().join("home");

        let (root, explicit) = resolve_cache_root(map_env(&[
            ("XDG_CACHE_HOME", xdg.to_str().unwrap()),
            ("HOME", home.to_str().unwrap()),
        ]))
        .unwrap();
        assert!(!explicit);
        assert_eq!(root, xdg.join("livekit-webrtc"));

        // Per XDG spec, relative XDG_CACHE_HOME is ignored in favor of HOME.
        let (root, explicit) = resolve_cache_root(map_env(&[
            ("XDG_CACHE_HOME", "relative/cache"),
            ("HOME", home.to_str().unwrap()),
        ]))
        .unwrap();
        assert!(!explicit);
        #[cfg(target_os = "macos")]
        assert_eq!(root, home.join("Library/Caches/livekit-webrtc"));
        #[cfg(not(target_os = "macos"))]
        assert_eq!(root, home.join(".cache/livekit-webrtc"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_default_cache_uses_localappdata_then_userprofile() {
        let tmp = TestDir::new("win-defaults");
        let local = tmp.path().join("local");
        let profile = tmp.path().join("profile");

        let (root, explicit) = resolve_cache_root(map_env(&[
            ("LOCALAPPDATA", local.to_str().unwrap()),
            ("USERPROFILE", profile.to_str().unwrap()),
        ]))
        .unwrap();
        assert!(!explicit);
        assert_eq!(root, local.join("livekit-webrtc"));

        let (root, explicit) =
            resolve_cache_root(map_env(&[("USERPROFILE", profile.to_str().unwrap())])).unwrap();
        assert!(!explicit);
        assert_eq!(root, profile.join("AppData").join("Local").join("livekit-webrtc"));
    }

    #[test]
    fn probe_dir_writable_retries_colliding_probe_names() {
        let tmp = TestDir::new("probe-collision");
        let dir = tmp.path().join("cache-tag");
        fs::create_dir_all(&dir).unwrap();

        let pid = std::process::id();
        // Precreate both a colliding directory and a colliding regular file.
        fs::create_dir(dir.join(format!(".livekit-webrtc-probe-{pid}-0"))).unwrap();
        fs::write(dir.join(format!(".livekit-webrtc-probe-{pid}-1")), b"stale").unwrap();

        let mut seq = 0u64;
        assert!(probe_dir_writable_with(&dir, || {
            let current = seq;
            seq += 1;
            current
        }));
        assert_eq!(seq, 3);
        assert!(!dir.join(format!(".livekit-webrtc-probe-{pid}-2")).exists());
    }

    #[test]
    fn empty_env_paths_are_ignored() {
        assert!(
            non_empty_env_path(map_env(&[("LK_CUSTOM_WEBRTC", "")]), "LK_CUSTOM_WEBRTC").is_none()
        );
        assert_eq!(
            non_empty_env_path(map_env(&[("LK_CUSTOM_WEBRTC", "/tmp/w")]), "LK_CUSTOM_WEBRTC"),
            Some(PathBuf::from("/tmp/w"))
        );
    }
}
