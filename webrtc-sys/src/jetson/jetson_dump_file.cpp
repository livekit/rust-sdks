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

// O_NOFOLLOW, O_NONBLOCK and O_CLOEXEC are GNU extensions on Linux, and the
// build passes -std=c++20, so request them explicitly before any header.
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif

#include "jetson_dump_file.h"

#include <fcntl.h>
#include <sys/stat.h>
#include <unistd.h>

#include <cerrno>
#include <cstdint>

namespace livekit {
namespace {

bool WriteAll(int fd, const uint8_t* bytes, size_t size) {
  size_t written = 0;
  while (written < size) {
    const ssize_t n = ::write(fd, bytes + written, size - written);
    if (n < 0) {
      if (errno == EINTR) {
        continue;
      }
      return false;
    }
    if (n == 0) {
      return false;
    }
    written += static_cast<size_t>(n);
  }
  return true;
}

}  // namespace

bool WriteJetsonDumpFile(const char* path, const void* data, size_t size) {
  if (path == nullptr || (size > 0 && data == nullptr)) {
    return false;
  }
  // O_NOFOLLOW refuses a symbolic link at the fixed dump name instead of
  // following it to another file. O_NONBLOCK keeps a FIFO someone placed there
  // from blocking the open; the fstat below rejects anything that is not a
  // regular file with a single link. The file is truncated only after those
  // checks pass, so nothing else is truncated through a non-regular node.
  const int fd = ::open(
      path, O_WRONLY | O_CREAT | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC, 0666);
  if (fd < 0) {
    return false;
  }
  struct stat st = {};
  bool ok = ::fstat(fd, &st) == 0 && S_ISREG(st.st_mode) && st.st_nlink == 1;
  if (ok) {
    ok = ::ftruncate(fd, 0) == 0;
  }
  if (ok) {
    ok = WriteAll(fd, static_cast<const uint8_t*>(data), size);
  }
  if (::close(fd) != 0) {
    ok = false;
  }
  return ok;
}

}  // namespace livekit
