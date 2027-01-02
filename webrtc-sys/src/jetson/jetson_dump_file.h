/*
 * Copyright 2026 LiveKit, Inc.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

#ifndef LIVEKIT_JETSON_DUMP_FILE_H_
#define LIVEKIT_JETSON_DUMP_FILE_H_

#include <cstddef>

namespace livekit {

/// Writes a debug dump to the fixed file `path` in the working directory.
///
/// The file is opened without following symbolic links and the opened
/// descriptor is checked to be a regular file with no other links before it is
/// truncated, so a symlink, FIFO, device or hard link created at that name in
/// the working directory cannot redirect or block the dump. Returns false when
/// the file cannot be opened safely or the write fails.
bool WriteJetsonDumpFile(const char* path, const void* data, size_t size);

}  // namespace livekit

#endif  // LIVEKIT_JETSON_DUMP_FILE_H_
