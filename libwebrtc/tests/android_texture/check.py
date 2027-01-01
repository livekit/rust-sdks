#!/usr/bin/env python3
# Copyright 2026 LiveKit, Inc.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

"""Cross-compile borrowing/unsafe contracts against the real Android Rust API."""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile


def check(target, release):
    here = Path(__file__).resolve().parent
    root = here.parents[2]
    if "android" not in target:
        raise ValueError("An Android target is required to exercise the actual API")
    command = ["cargo", "build", "--locked", "--target", target, "-p", "libwebrtc",
               "--message-format=json-render-diagnostics"]
    if release:
        command.append("--release")
    build = subprocess.run(command, cwd=root, text=True, stdout=subprocess.PIPE, check=True)
    artifacts = [json.loads(line) for line in build.stdout.splitlines() if line.startswith("{")]
    libraries = [Path(name) for item in artifacts
                 if item.get("reason") == "compiler-artifact" and item["target"]["name"] == "libwebrtc"
                 for name in item["filenames"] if name.endswith(".rlib")]
    if len(libraries) != 1:
        raise RuntimeError(f"Expected one libwebrtc artifact, got {libraries}")
    library = libraries[0]
    dependencies = library.parent if library.parent.name == "deps" else library.parent / "deps"
    # Cross-compiled metadata also depends on host-built procedural macros.
    search_paths = {dependencies}
    search_paths.update(Path(name).parent for item in artifacts
                        if item.get("reason") == "compiler-artifact"
                        and "proc-macro" in item["target"]["kind"]
                        for name in item["filenames"])
    search_flags = [arg for path in sorted(search_paths) for arg in ("-L", f"dependency={path}")]
    failures = {"escape": "lifetime may not live long enough", "safe": "E0133",
                "use_after_drop": "E0505"}
    with tempfile.TemporaryDirectory(prefix="livekit-android-api-") as tmp:
        for name in ("valid", "factory", "copied_id", *failures):
            result = subprocess.run([
                "rustc", "--edition=2021", "--crate-type=lib", "--emit=metadata",
                "--target", target, "-C", "panic=abort", "--out-dir", tmp,
                "--extern", f"libwebrtc={library}", *search_flags,
                str(here / (name + ".rs")),
            ], text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=60)
            if name in failures:
                if result.returncode == 0 or failures[name] not in result.stderr:
                    raise RuntimeError(f"{name}: wrong compile-fail result\n{result.stderr}")
            elif result.returncode:
                raise RuntimeError(f"{name}: failed to compile\n{result.stderr}")
            print(f"PASS: {name} ({'rejected' if name in failures else 'compiled'})", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", default="aarch64-linux-android")
    parser.add_argument("--release", action="store_true")
    args = parser.parse_args()
    check(args.target, args.release)
