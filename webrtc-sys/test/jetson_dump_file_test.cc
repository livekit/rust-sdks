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

// Standalone, hardware-free unit test for the Jetson dump-file helper. It
// depends on nothing but the C++ standard library and POSIX, so it can be
// built and run on any host (no Jetson Multimedia API required):
//
//   c++ -std=c++17 -I ../src/jetson \
//       jetson_dump_file_test.cc ../src/jetson/jetson_dump_file.cpp \
//       -o jetson_dump_file_test && ./jetson_dump_file_test

#include "jetson_dump_file.h"

#include <fcntl.h>
#include <sys/stat.h>
#include <unistd.h>

#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>

namespace {

int g_failures = 0;

void ExpectTrue(bool condition, const char* what) {
  if (!condition) {
    std::fprintf(stderr, "FAIL: %s\n", what);
    ++g_failures;
  }
}

std::string ReadFile(const std::string& path) {
  FILE* f = std::fopen(path.c_str(), "rb");
  if (f == nullptr) {
    return std::string();
  }
  std::string out;
  char buf[256];
  size_t n;
  while ((n = std::fread(buf, 1, sizeof(buf), f)) > 0) {
    out.append(buf, n);
  }
  std::fclose(f);
  return out;
}

void WriteFile(const std::string& path, const std::string& content) {
  FILE* f = std::fopen(path.c_str(), "wb");
  if (f == nullptr) {
    std::fprintf(stderr, "setup: cannot open %s\n", path.c_str());
    std::exit(EXIT_FAILURE);
  }
  std::fwrite(content.data(), 1, content.size(), f);
  std::fclose(f);
}

// Removes a directory the tests created in the working directory and what is
// in it (files, links and the fifo and directory a test made).
void RemoveTree(const char* dir) {
  const char* names[] = {"lk_dump.av1", "lk_dump.h264", "victim"};
  for (const char* name : names) {
    std::string path = std::string(dir) + "/" + name;
    struct stat st = {};
    if (::lstat(path.c_str(), &st) == 0 && S_ISDIR(st.st_mode)) {
      ::rmdir(path.c_str());
    } else {
      ::unlink(path.c_str());
    }
  }
  ::rmdir(dir);
}

// Runs one test in its own temporary directory so the fixed dump names never
// collide and the working directory is restored afterwards.
template <typename Fn>
void InTempDir(const char* name, Fn fn) {
  char tmpl[] = "./lk_jetson_dump_test_XXXXXX";
  char* dir = ::mkdtemp(tmpl);
  if (dir == nullptr) {
    std::fprintf(stderr, "setup: mkdtemp failed for %s\n", name);
    std::exit(EXIT_FAILURE);
  }
  char cwd[4096];
  if (::getcwd(cwd, sizeof(cwd)) == nullptr) {
    std::fprintf(stderr, "setup: getcwd failed for %s\n", name);
    std::exit(EXIT_FAILURE);
  }
  if (::chdir(dir) != 0) {
    std::fprintf(stderr, "setup: chdir failed for %s\n", name);
    std::exit(EXIT_FAILURE);
  }
  fn(dir);
  if (::chdir(cwd) != 0) {
    std::fprintf(stderr, "setup: chdir back failed for %s\n", name);
    std::exit(EXIT_FAILURE);
  }
  RemoveTree(dir);
}

void TestWritesRegularFile() {
  InTempDir("writes regular file", [](const char*) {
    const char data[] = "hello dump";
    ExpectTrue(livekit::WriteJetsonDumpFile("lk_dump.av1", data,
                                            sizeof(data) - 1),
               "regular file write succeeds");
    ExpectTrue(ReadFile("lk_dump.av1") == "hello dump",
               "regular file holds the written bytes");
  });
}

void TestTruncatesExistingRegularFile() {
  InTempDir("truncates existing file", [](const char*) {
    WriteFile("lk_dump.h264", "previous longer content");
    ExpectTrue(livekit::WriteJetsonDumpFile("lk_dump.h264", "new", 3),
               "overwrite of a regular file succeeds");
    ExpectTrue(ReadFile("lk_dump.h264") == "new",
               "regular file is truncated to the new bytes");
  });
}

void TestEmptyDumpCreatesEmptyFile() {
  InTempDir("empty dump", [](const char*) {
    WriteFile("lk_dump.h264", "previous longer content");
    ExpectTrue(livekit::WriteJetsonDumpFile("lk_dump.h264", nullptr, 0),
               "empty dump succeeds");
    ExpectTrue(::access("lk_dump.h264", F_OK) == 0,
               "empty dump creates the file");
    ExpectTrue(ReadFile("lk_dump.h264").empty(),
               "empty dump truncates the file to empty");
  });
}

void TestRefusesNullData() {
  InTempDir("rejects null data", [](const char*) {
    ExpectTrue(!livekit::WriteJetsonDumpFile("lk_dump.av1", nullptr, 1),
               "null data with a non-zero size is refused");
    ExpectTrue(::access("lk_dump.av1", F_OK) != 0,
               "refused call does not create the file");
  });
}

void TestRefusesSymlink() {
  InTempDir("refuses symlink", [](const char*) {
    WriteFile("victim", "keep me");
    ExpectTrue(::symlink("victim", "lk_dump.av1") == 0,
               "setup: symlink created");
    ExpectTrue(!livekit::WriteJetsonDumpFile("lk_dump.av1", "x", 1),
               "symlink at the dump name is refused");
    ExpectTrue(ReadFile("victim") == "keep me",
               "the symlink target is untouched");
  });
}

void TestRefusesHardLink() {
  InTempDir("refuses hard link", [](const char*) {
    WriteFile("victim", "keep me");
    ExpectTrue(::link("victim", "lk_dump.h264") == 0,
               "setup: hard link created");
    ExpectTrue(!livekit::WriteJetsonDumpFile("lk_dump.h264", "x", 1),
               "hard link at the dump name is refused");
    ExpectTrue(ReadFile("victim") == "keep me",
               "the hard-linked file is untouched");
  });
}

void TestRefusesFifoWithoutBlocking() {
  InTempDir("refuses fifo", [](const char*) {
    ExpectTrue(::mkfifo("lk_dump.av1", 0600) == 0, "setup: fifo created");
    ExpectTrue(!livekit::WriteJetsonDumpFile("lk_dump.av1", "x", 1),
               "fifo at the dump name is refused without blocking");
  });
}

void TestRefusesDirectory() {
  InTempDir("refuses directory", [](const char*) {
    ExpectTrue(::mkdir("lk_dump.h264", 0700) == 0, "setup: directory created");
    ExpectTrue(!livekit::WriteJetsonDumpFile("lk_dump.h264", "x", 1),
               "directory at the dump name is refused");
  });
}

}  // namespace

int main() {
  TestWritesRegularFile();
  TestTruncatesExistingRegularFile();
  TestEmptyDumpCreatesEmptyFile();
  TestRefusesNullData();
  TestRefusesSymlink();
  TestRefusesHardLink();
  TestRefusesFifoWithoutBlocking();
  TestRefusesDirectory();

  if (g_failures != 0) {
    std::fprintf(stderr, "%d test(s) failed\n", g_failures);
    return EXIT_FAILURE;
  }
  std::printf("All jetson_dump_file tests passed\n");
  return EXIT_SUCCESS;
}
