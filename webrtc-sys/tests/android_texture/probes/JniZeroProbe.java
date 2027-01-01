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

import java.lang.reflect.Method;
import java.util.List;
import java.util.Map;

/** Runs the Java helper that native InitVM invokes; this does not load native WebRTC. */
public final class JniZeroProbe {
  public static void main(String[] args) throws Exception {
    Class<?> cls = Class.forName("livekit.org.jni_zero.JniZero");
    Method init = cls.getDeclaredMethod("init");
    init.setAccessible(true);
    Object[] values = (Object[]) init.invoke(null);
    if (values.length != 3 || !(values[0] instanceof List) || !((List<?>) values[0]).isEmpty()
        || !(values[1] instanceof Map) || !((Map<?, ?>) values[1]).isEmpty()
        || !(values[2] instanceof ClassLoader)) {
      throw new AssertionError("Unexpected JNI-zero initialization values");
    }
    System.out.println("JNI-zero init returned empty list/map and a class loader");
  }
}
