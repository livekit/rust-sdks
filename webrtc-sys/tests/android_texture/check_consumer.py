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

"""Build the production AAR rules and check minified JAR/AAR consumer DEX files.

The library uses its actual Gradle configuration. This fixture omits generated
UniFFI sources and native libraries, and tests rule delivery rather than ART,
MediaCodec or GPU execution. No app-owned WebRTC keep rules are supplied.
"""
import argparse
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import zipfile

from check_r8 import (android_tools, check_jni_zero_negative, check_members,
                      required_members, without_jni_zero_rules)


def dex_members(apk, tools, directory):
    """Read the names, descriptors and invocation flags from all APK DEX files."""
    found = {}
    with zipfile.ZipFile(apk) as archive:
        for name in archive.namelist():
            if not re.fullmatch(r"classes\d*\.dex", name):
                continue
            dex = directory / name
            dex.write_bytes(archive.read(name))
            output = subprocess.check_output([tools / "dexdump", "-d", dex], text=True, timeout=120)
            pattern = (r"\(in L([^;]+);\)\s+name\s+: '([^']+)'\s+"
                       r"type\s+: '([^']+)'\s+access\s+: 0x([0-9a-fA-F]+)")
            for cls, method, signature, flags in re.findall(pattern, output):
                # D8 may widen Java visibility; JNI requires the invocation kind.
                found[(cls.replace("/", "."), method, signature)] = int(flags, 16) & 0x8
    return found


def check(jar, gradle, gradle_args):
    """Check both delivery routes, absent rules and partial JNI-zero protection."""
    here = Path(__file__).resolve().parent
    root = here.parents[2]
    tools, _ = android_tools()
    required = required_members(jar)
    rules = root / "webrtc-sys/android/consumer-rules.pro"
    with tempfile.TemporaryDirectory(prefix="livekit-aar-consumer-") as tmp:
        tmp = Path(tmp)
        library = tmp / "library/livekit-ffi/support/android"
        shutil.copytree(root / "livekit-ffi/support/android", library,
                        ignore=shutil.ignore_patterns("build", ".gradle", "local.properties", "jniLibs"))
        rule_copy = tmp / "library/webrtc-sys/android/consumer-rules.pro"
        rule_copy.parent.mkdir(parents=True)
        shutil.copyfile(rules, rule_copy)
        runner = str(Path(gradle).resolve()) if gradle else str(library / "gradlew")

        def build(directory, *tasks):
            subprocess.run([runner, "--no-daemon", "-PRELEASE_SIGNING_ENABLED=false",
                            *gradle_args, *tasks], cwd=directory, check=True, timeout=900)

        build(library, "assembleRelease")
        aars = list((library / "build/outputs/aar").glob("*-release.aar"))
        if len(aars) != 1:
            raise RuntimeError(f"Expected one AAR, got {aars}")
        with zipfile.ZipFile(aars[0]) as archive:
            delivered = archive.read("proguard.txt").decode()
        for line in rules.read_text().splitlines():
            if line.strip() and not line.lstrip().startswith("#") and line not in delivered:
                raise RuntimeError(f"AAR did not deliver rule: {line}")

        app = tmp / "consumer"
        shutil.copytree(here / "consumer", app)
        (app / "gradle.properties").write_text("android.useAndroidX=true\norg.gradle.jvmargs=-Xmx2048m\n")
        shutil.copyfile(jar, app / "protected.jar")
        shutil.copyfile(aars[0], app / "ffi.aar")
        with zipfile.ZipFile(jar) as source, zipfile.ZipFile(app / "unmodified.jar", "w") as raw:
            for entry in source.infolist():
                if not entry.filename.startswith("META-INF/proguard/"):
                    raw.writestr(entry, source.read(entry))
        # Remove only JNI-zero rules to prove that retaining the old WebRTC
        # surface cannot mask a missing initialization entry on either route.
        for source_path, output, resource in (
            (jar, app / "partial.jar", "META-INF/proguard/livekit-webrtc.pro"),
            (aars[0], app / "partial.aar", "proguard.txt"),
        ):
            with zipfile.ZipFile(source_path) as source, zipfile.ZipFile(output, "w") as partial:
                for entry in source.infolist():
                    contents = source.read(entry)
                    if entry.filename == resource:
                        contents = without_jni_zero_rules(contents.decode()).encode()
                    partial.writestr(entry, contents)
        # These test-only suppressions concern dependencies outside the isolated
        # fixture. They are never packaged as consumer rules.
        (app / "missing-classes.pro").write_text("\n".join(
            "-dontwarn " + cls for cls in (
                "androidx.annotation.**", "java.lang.invoke.LambdaMetafactory",
                "java.lang.invoke.StringConcatFactory", "livekit.org.jni_zero.JniZeroJni")))
        flavors = ("unprotected", "embedded", "aar", "missingJniZeroEmbedded", "missingJniZeroAar")
        build(app, *("assemble" + flavor[0].upper() + flavor[1:] + "Release" for flavor in flavors))
        for flavor in flavors:
            apks = list((app / "build/outputs/apk" / flavor / "release").glob("*.apk"))
            if len(apks) != 1:
                raise RuntimeError(f"Expected one {flavor} APK, got {apks}")
            actual = dex_members(apks[0], tools, tmp)
            if flavor == "unprotected":
                missing = [key for key, flags in required.items() if actual.get(key) != flags]
                if not missing:
                    raise RuntimeError("Negative control failed: raw input preserved every JNI entry")
                print(f"PASS: negative control lost {len(missing)} JNI members", flush=True)
            elif flavor.startswith("missingJniZero"):
                check_jni_zero_negative(actual, required, flavor)
            else:
                check_members(actual, required)
                print(f"PASS: {flavor} consumer retained {len(required)} JNI members in DEX", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("jar", type=Path)
    parser.add_argument("--gradle", help="Use an installed Gradle instead of the production wrapper")
    parser.add_argument("--gradle-arg", action="append", default=[])
    args = parser.parse_args()
    check(args.jar.resolve(), args.gradle, args.gradle_arg)
