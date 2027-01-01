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

import java.net.URL;
import java.net.URLClassLoader;
import java.nio.file.Path;

public class ClassLoaderTest {
  private static native void check(ClassLoader loader, String missing);

  public static void main(String[] args) throws Exception {
    System.load(args[0]);
    String[] missingClasses = {"", "EglBase$Context", "VideoFrame$TextureBuffer", "RendererCommon",
        "DefaultVideoEncoderFactory", "WrappedVideoDecoderFactory"};
    for (String name : missingClasses) {
      String missing = name.isEmpty() ? "" : "livekit.org.webrtc." + name;
      // Fixtures are absent from the system classpath. A native-attached
      // thread must use this application loader, even after a failed lookup.
      try (URLClassLoader loader = new URLClassLoader(
               new URL[] {Path.of(args[1]).toUri().toURL()}, null) {
        @Override
        protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
          if (name.equals(missing))
            throw new ClassNotFoundException(name);
          return super.loadClass(name, resolve);
        }
      }) {
        loader.loadClass("livekit.org.webrtc.WebRtcClassLoader");
        check(loader, missing);
      }
    }
    System.out.println("PASS: real JVM optional-class failures and recovery; Java/native threads");
  }
}
