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

"""Compile the Android JNI bridge against fault-injecting WebRTC adapters.

Requires a C++20 compiler and JAVA_HOME pointing to JDK headers. Linux also
requires working LeakSanitizer, verified with a deliberately leaking program.
This validates bridge ownership/error handling, not Android EGL/MediaCodec.
"""
import os
from pathlib import Path
import platform
import shlex
import subprocess
import tempfile

here = Path(__file__).resolve().parent
crate = here.parents[1]
java = Path(os.environ["JAVA_HOME"])
compiler = shlex.split(os.environ.get("CXX", "c++"))
sanitizers = ["-std=c++20", "-O1", "-g", "-Wall", "-Wextra", "-Werror",
              "-fsanitize=address,undefined", "-fno-omit-frame-pointer"]
includes = ["-I", str(here / "fakes"), "-I", str(crate / "include"),
            "-I", str(java / "include")]
for host in ("darwin", "linux", "win32"):
    if (java / "include" / host).is_dir():
        includes += ["-I", str(java / "include" / host)]
flags = [*sanitizers, *includes]
linux = platform.system() == "Linux"
env = {**os.environ,
       "ASAN_OPTIONS": f"detect_leaks={int(linux)}:halt_on_error=1",
       "UBSAN_OPTIONS": "halt_on_error=1:print_stacktrace=1",
       "LSAN_OPTIONS": "exitcode=23"}
print(f"Host={platform.system()}/{platform.machine()}; ASan/UBSan enabled", flush=True)
with tempfile.TemporaryDirectory(prefix="livekit-android-jni-") as tmp:
    tmp = Path(tmp)
    if linux:
        # A green test must not be mistaken for proof that the leak checker ran.
        # This separate process must fail before the production-source test runs.
        probe = tmp / "leak_probe.cpp"
        probe.write_text(
            '#include <cstdlib>\n'
            '__attribute__((noinline)) void leak() {\n'
            '  void* p = std::malloc(113);\n'
            '  asm volatile("" : : "r"(p) : "memory");\n'
            '}\nint main() { leak(); }\n')
        probe_binary = tmp / "leak_probe"
        subprocess.run([*compiler, *sanitizers, str(probe), "-o", str(probe_binary)],
                       check=True, timeout=120)
        detected = subprocess.run([str(probe_binary)], env=env, text=True,
                                  capture_output=True, timeout=60)
        if (detected.returncode != 23 or
                "LeakSanitizer: detected memory leaks" not in detected.stderr):
            raise RuntimeError("LeakSanitizer positive control failed: "
                               f"exit={detected.returncode}\n{detected.stderr}")
        print("PASS: LeakSanitizer detected the deliberate 113-byte leak (exit 23)",
              flush=True)
    else:
        print("LeakSanitizer not run on this host; run on Linux for heap leak coverage",
              flush=True)
    binary = tmp / "check"
    subprocess.run([*compiler, *flags, str(here / "bridge_test.cpp"),
                    str(crate / "src/android_texture.cpp"),
                    str(crate / "src/android_codec_factory.cpp"),
                    "-o", str(binary)], check=True, timeout=120)
    subprocess.run([str(binary)], env=env, check=True, timeout=120)
    print("PASS: ASan/UBSan" + ("/LSan" if linux else "") + " bridge regression",
          flush=True)
    # Real JNI calls exercise class lookup from Java and native-attached threads.
    # Keep the fixture loader off the system classpath. The fatal WebRTC lookup
    # adapter makes the former optional GetClass path terminate this subprocess.
    shared = tmp / ("lookup.dylib" if platform.system() == "Darwin" else "lookup.so")
    subprocess.run([*compiler, "-std=c++20", "-Wall", "-Wextra", "-Werror",
                    "-shared", "-fPIC", "-pthread", "-DLIVEKIT_REAL_JVM_TEST",
                    *includes, str(here / "class_loader_test.cpp"),
                    "-o", str(shared)], check=True, timeout=120)
    app_classes, runner_classes = tmp / "app", tmp / "runner"
    subprocess.run([str(java / "bin/javac"), "-d", str(app_classes),
                    str(here / "java/livekit/org/webrtc/WebRtcClassLoader.java")],
                   check=True, timeout=60)
    subprocess.run([str(java / "bin/javac"), "-d", str(runner_classes),
                    str(here / "java/ClassLoaderTest.java")], check=True, timeout=60)
    subprocess.run([str(java / "bin/java"), "-Xcheck:jni", "-cp", str(runner_classes),
                    "ClassLoaderTest", str(shared), str(app_classes)],
                   check=True, timeout=120)
