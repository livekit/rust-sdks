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

"""Check JNI members across the entire WebRTC artifact after R8."""
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import zipfile

package = "livekit.org.webrtc."
context = "Llivekit/org/webrtc/EglBase$Context;"
buffer = "Llivekit/org/webrtc/VideoFrame$Buffer;"
matrix = "Landroid/graphics/Matrix;"
# R8 must preserve names as well as types in JNI signatures.
methods = {
    "ContextUtils": {"initialize": "(Landroid/content/Context;)V"},
    "WrappedVideoDecoderFactory": {"<init>": f"({context})V"},
    "DefaultVideoEncoderFactory": {"<init>": f"({context}ZZ)V"},
    "VideoFrame": {"<init>": f"({buffer}IJJ)V", "getBuffer": f"(){buffer}", "release": "()V"},
    "VideoFrame$Buffer": {"retain": "()V", "release": "()V"},
    "VideoFrame$TextureBuffer": {
        "getTextureId": "()I",
        "getType": "()Llivekit/org/webrtc/VideoFrame$TextureBuffer$Type;",
        "getTransformMatrix": f"(){matrix}",
    },
    "VideoFrame$TextureBuffer$Type": {"getGlTarget": "()I"},
    "RendererCommon": {"convertMatrixFromAndroidGraphicsMatrix": f"({matrix})[F"},
}


# These sentinels must be discovered from annotations, not injected into the
# expected set. A scanner regression must fail before R8 is even invoked.
jni_zero_entries = {
    ("livekit.org.jni_zero.JniZero", "init", "()[Ljava/lang/Object;"),
    ("livekit.org.jni_zero.JniZero", "crashIfMultiplexingMisaligned", "(JJ)V"),
    ("livekit.org.jni_zero.CommonApis", "mapToArray", "(Ljava/util/Map;)[Ljava/lang/Object;"),
    ("livekit.org.jni_zero.CommonApis", "arrayToMap", "([Ljava/lang/Object;)Ljava/util/Map;"),
}
native_annotations = {
    "livekit.org.webrtc.CalledByNative",
    "livekit.org.webrtc.CalledByNativeUnchecked",
    "livekit.org.jni_zero.CalledByNative",
    "livekit.org.jni_zero.CalledByNativeUnchecked",
    "livekit.org.jni_zero.CalledByNativeForTesting",
    "livekit.org.jni_zero.AccessedByNative",
}


def jar_members(jar):
    """Read methods/fields from every class, without an owner-package allowlist."""
    with zipfile.ZipFile(jar) as archive:
        classes = [n[:-6].replace("/", ".") for n in archive.namelist()
                   if n.endswith(".class")]
    if not classes:
        return {}
    output = subprocess.check_output(
        ["javap", "-p", "-s", "-v", "-classpath", str(jar), *classes],
        text=True, timeout=120,
    )
    result = {}
    for cls in re.split(r"(?m)^Classfile ", output)[1:]:
        name = cls.splitlines()[0].split("!/", 1)[1][:-6].replace("/", ".")
        for block in re.split(r"(?m)^  (?=\S)", cls):
            declaration = block.splitlines()[0]
            descriptor = re.search(r"(?m)^    descriptor: (\S+)", block)
            flags = re.search(r"(?m)^    flags: \(0x([0-9a-fA-F]+)\)", block)
            if not declaration.endswith(";") or not descriptor or not flags or declaration == "static {};":
                continue
            member = declaration.split("(", 1)[0].rstrip(";").split()[-1]
            member = "<init>" if member == name else member
            bits = int(flags[1], 16)
            annotations = set(re.findall(
                r"(?m)^\s+([\w.$]+\.(?:CalledByNative(?:Unchecked|ForTesting)?|AccessedByNative))(?:\(|$)",
                block))
            unknown = annotations - native_annotations
            if unknown:
                raise RuntimeError(f"Unrecognized JNI annotations on {name}.{member}: {unknown}")
            called = bool(annotations)
            # JNI lookup does not enforce Java visibility. Android desugaring
            # can widen package/private access, but static/instance must match.
            result[(name, member, descriptor[1])] = (bits & 0x8, called or bool(bits & 0x100))
    return result


def required_members(jar):
    """Combine discovered JNI members with direct bridge lookups."""
    original = jar_members(jar)
    required = {key: flags for key, (flags, called) in original.items() if called}
    for cls, signatures in methods.items():
        for name, descriptor in signatures.items():
            key = (package + cls, name, descriptor)
            if key not in original:
                raise RuntimeError(f"Input JAR is missing {key}")
            required[key] = original[key][0]
    # These generated calls were missed when only the direct bridge was tested.
    for name in ("createDecoder", "getSupportedCodecs"):
        if not any(k[0] == package + "VideoDecoderFactory" and k[1] == name for k in required):
            raise RuntimeError(f"No generated decoder factory signature found for {name}")
    for key in jni_zero_entries:
        if required.get(key) != 0x8:
            raise RuntimeError(f"JNI-zero entry was not discovered as an annotated static method: {key}")
    return required


def check_members(actual, required):
    """Require original owner/name/descriptor and static versus instance access."""
    missing = [key for key, flags in required.items() if actual.get(key) != flags]
    if missing:
        raise RuntimeError(f"{len(missing)} JNI members missing or changed: {missing[:5]}")


def classfile_members(jar):
    """Read member identities and static/instance flags from an R8 JAR."""
    return {key: flags for key, (flags, _) in jar_members(jar).items()}


def without_jni_zero_rules(rules):
    """Reproduce the old partial protection while retaining all other rules."""
    pattern = r"(?m)^-keepclasseswithmembers[^\n]*\{\s+@livekit\.org\.jni_zero\.[^}]+\}\n"
    stripped, count = re.subn(pattern, "", rules)
    if not count:
        raise RuntimeError("No JNI-zero annotation rules found for the negative control")
    return stripped


def check_jni_zero_negative(actual, required, label):
    """A partial-rule artifact must lose JNI-zero while retaining the old surface."""
    check_members(actual, {key: flags for key, flags in required.items()
                           if not key[0].startswith("livekit.org.jni_zero.")})
    if any(actual.get(key) == required[key] for key in jni_zero_entries):
        raise RuntimeError(f"{label}: negative control retained a JNI-zero sentinel")
    # Use the same complete checker as the positive path, and require rejection.
    try:
        check_members(actual, required)
    except RuntimeError:
        print(f"PASS: {label} rejected missing JNI-zero entries; other JNI members retained", flush=True)
    else:
        raise RuntimeError(f"{label}: incomplete JNI protection passed")


def run_r8(jar, rules, output, tools, platform, libraries=()):
    """Shrink only the artifact; Java probes must not influence reachability."""
    command = ["java", "-cp", tools / "lib/d8.jar", "com.android.tools.r8.R8",
               "--release", "--classfile", "--lib", platform / "android.jar"]
    for library in libraries:
        command += ["--lib", library]
    result = subprocess.run([*command, "--pg-conf", rules, "--output", output, jar],
                            text=True, capture_output=True, timeout=120)
    if result.returncode:
        raise RuntimeError(f"R8 failed ({result.returncode}):\n{result.stdout}{result.stderr}")


def probe_jni_zero(jar, classes, missing=False):
    """Execute the Java InitVM helper on the host JDK, without native WebRTC/ART."""
    result = subprocess.run(["java", "-cp", os.pathsep.join((str(classes), str(jar))),
                             "JniZeroProbe"], text=True, capture_output=True, timeout=30)
    if missing:
        if not result.returncode or "ClassNotFoundException: livekit.org.jni_zero.JniZero" not in result.stderr:
            raise RuntimeError(f"Wrong negative initialization result: {result.stdout}{result.stderr}")
        print("PASS: partial-rule JAR fails JNI-zero initialization lookup", flush=True)
    elif result.returncode:
        raise RuntimeError(f"JNI-zero Java initialization failed: {result.stdout}{result.stderr}")
    else:
        print(f"PASS: {jar.name}: {result.stdout.strip()}", flush=True)


def check_scanner(jar, rules, directory, tools, platform):
    """Exercise constructors, overloads, native flags and fields outside org.webrtc."""
    classes = directory / "fixture-classes"
    classes.mkdir()
    source = Path(__file__).with_name("probes") / "JniSignatureFixture.java"
    subprocess.run(["javac", "-cp", jar, "-d", classes, source], check=True, timeout=60)
    fixture = directory / "fixture.jar"
    with zipfile.ZipFile(fixture, "w") as archive:
        for path in classes.rglob("*.class"):
            archive.write(path, path.relative_to(classes).as_posix())
    owner = "livekit.fixture.JniSignatureFixture"
    expected = {(owner, name, descriptor): flags for name, descriptor, flags in (
        ("<init>", "()V", 0), ("overload", "(I)I", 0),
        ("overload", "(Ljava/lang/String;)I", 0x8), ("unchecked", "()V", 0x8),
        ("testOnly", "()V", 0x8), ("handle", "J", 0),
        ("staticNative", "()V", 0x8), ("instanceNative", "()V", 0))}
    discovered = {key: flags for key, (flags, required) in jar_members(fixture).items() if required}
    if discovered != expected:
        raise RuntimeError(f"Scanner fixture mismatch: {discovered}")
    shrunk = directory / "fixture-minified.jar"
    run_r8(fixture, rules, shrunk, tools, platform, libraries=(jar,))
    check_members(classfile_members(shrunk), expected)
    print("PASS: scanner/R8 fixture: constructors, overloads, both annotations, native methods and field", flush=True)


def android_tools():
    """Locate Java 17-compatible Android SDK Build Tools."""
    sdk = Path(os.environ["ANDROID_HOME"])
    tools = sdk / "build-tools/35.0.0"
    platform = sdk / "platforms/android-34"
    if not (tools / "lib/d8.jar").is_file() or not (platform / "android.jar").is_file():
        raise RuntimeError("Install SDK platforms;android-34 and build-tools;35.0.0")
    return tools, platform


def check_jar(jar):
    """Require packaged rules and preserve every direct/generated JNI signature."""
    tools, platform = android_tools()
    required = required_members(jar)
    resource = "META-INF/proguard/livekit-webrtc.pro"
    expected = Path(__file__).resolve().parents[2] / "android/consumer-rules.pro"
    with tempfile.TemporaryDirectory() as tmp:
        rules = Path(tmp) / "rules.pro"
        result = Path(tmp) / "minified.jar"
        with zipfile.ZipFile(jar) as archive:
            if archive.namelist().count(resource) != 1:
                raise RuntimeError("Missing or duplicate WebRTC consumer rules")
            contents = archive.read(resource)
            if contents != expected.read_bytes():
                raise RuntimeError("Stale WebRTC consumer rules")
            # Standalone R8 needs the embedded rules passed explicitly.
            rules.write_bytes(contents)
        # Annotation stubs, JDK bootstrap methods and generated JNI glue are
        # outside this isolated JAR. These suppressions never ship to apps.
        with rules.open("a") as out:
            for name in ("androidx.annotation.**", "java.lang.invoke.LambdaMetafactory",
                         "java.lang.invoke.StringConcatFactory", "livekit.org.jni_zero.JniZeroJni"):
                out.write(f"\n-dontwarn {name}\n")
        tmp = Path(tmp)
        check_scanner(jar, rules, tmp, tools, platform)
        probe = Path(__file__).with_name("probes") / "JniZeroProbe.java"
        subprocess.run(["javac", "-d", tmp, probe], check=True, timeout=60)
        probe_jni_zero(jar, tmp)
        run_r8(jar, rules, result, tools, platform)
        check_members(classfile_members(result), required)
        probe_jni_zero(result, tmp)
        partial_rules = tmp / "without-jni-zero.pro"
        partial_rules.write_text(without_jni_zero_rules(rules.read_text()))
        partial_input = tmp / "partial-input.jar"
        # R8 also reads embedded rules. Replace those as well so the positive
        # JAR cannot silently repair the deliberately incomplete configuration.
        with zipfile.ZipFile(jar) as source, zipfile.ZipFile(partial_input, "w") as target:
            for entry in source.infolist():
                contents = source.read(entry)
                if entry.filename == resource:
                    contents = without_jni_zero_rules(contents.decode()).encode()
                target.writestr(entry, contents)
        partial = tmp / "without-jni-zero.jar"
        run_r8(partial_input, partial_rules, partial, tools, platform)
        check_jni_zero_negative(classfile_members(partial), required, "R8 partial-rule control")
        probe_jni_zero(partial, tmp, missing=True)
    print(f"PASS: {len(required)} direct/generated JNI members survived R8")


if __name__ == "__main__":
    check_jar(Path(sys.argv[1]))
