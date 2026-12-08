# Releasing rust-sdks

This repository releases with [verwalter](https://github.com/livekit/verwalter).
The commands that are the same in every repository are in the
[verwalter cheat sheet](https://github.com/livekit/verwalter/blob/main/docs/cheat-sheet.md).
This file holds what is specific to this repository.

## Packages

| Package | Tag | Goes to |
|---|---|---|
| Each crate in `[workspace].members` of `verwalter.toml`, except `livekit-ffi` | `<crate>/v<version>` | crates.io |
| `livekit-ffi` | `livekit-ffi/v<version>` | GitHub release assets (the list is `release.required_assets` in `verwalter.toml`). npm: `@livekit/rtc-ffi-bindings` and its 5 platform packages. Maven Central: `io.livekit:livekit-ffi-android`. pub.dev: `livekit_ffi`. Swift: `livekit/livekit-ffi-xcframework`. |

`livekit-ffi` is not on crates.io. Its version is also in the
`package.json` files of `livekit-ffi-node-bindings`, and the release PR moves
them together.

A changeset names each crate that it changes. A change to `livekit` usually
also needs `livekit-ffi`, because `livekit-ffi` depends on it.

## Workflows

| File | Starts when | Does |
|---|---|---|
| `changeset-check.yml` | Called by `ci.yml` on a PR | Fails a PR that changes a crate without a changeset. Runs the API check (`.github/scripts/api_check.sh`). A changeset level below what the change needs fails the PR. |
| `release-pr.yml` | A push to `main` | Keeps the release PR `release/main` current. |
| `release.yml` | The release PR merges | Builds the `livekit-ffi` files, tags, creates the GitHub releases, publishes, and checks the end state. The header of the file explains the three stages. |
| `ffi-builds.yml`, `uniffi-cdylib.yml`, `node-builds.yml` | Called by `release.yml` | Build the `livekit-ffi` files and the Node bindings. They create no tag and no release. |
| `uniffi-packages.yml` | Called by `release.yml`, or run by hand with `tag_name` | Publishes the Android package to Maven Central, and opens a PR for the Swift package. |
| `uniffi-dart-publish.yml` | Started by `release.yml` at the tag, or run by hand at the tag with `tag_name` | Publishes `livekit_ffi` to pub.dev. |
| `webrtc-builds.yml` | A push of a `webrtc-*` tag | Builds libwebrtc. This is not part of a verwalter release. |

## Release

1. Merge the release PR.
2. Watch the run of `release.yml`: `gh run list --workflow release.yml --limit 1`.
3. If the release has `livekit-ffi`, merge the PR `v<version>` that
   `uniffi-swift.yml` opens in `livekit/livekit-ffi-xcframework`.

`release.yml` keeps the `livekit-ffi` release a draft until every file of
`release.required_assets` is on it. Only then does the release become public.

A release is complete when:

- each tag of the release PR has a public GitHub release
- the `livekit-ffi` release has each file of `release.required_assets`
- crates.io has each released crate
- for `livekit-ffi`: npm, Maven Central, pub.dev and `livekit/livekit-ffi-xcframework` have the version
- the `verify` job is green. It checks the points above.

### A new crate

crates.io trusted publishing cannot publish a crate for the first time. Do
these steps after the crate is on `main` and before you merge the release PR:

1. Add the crate to `[workspace].members` in `verwalter.toml`.
2. A member of [livekit/cargo-owners](https://crates.io/teams/github:livekit:cargo-owners)
   publishes the crate from a local checkout with the version `0.0.0`. Do not
   commit that version.
3. Add the team as an owner: `cargo owner -a github:livekit:cargo-owners`.
4. On crates.io, add trusted publishing with the workflow file `release.yml`,
   and turn on "Require trusted publishing for all new versions".
5. Merge the release PR.
6. After the release, yank the placeholder: `cargo yank --version 0.0.0`.

A crate that ships only as a binary, such as `livekit-ffi`, sets
`publish = false` in its `Cargo.toml` and `publish.registry = "none"` in
`verwalter.toml`.

## Pre-release

Not used.

## A release failed

Find the cause first. The paths by cause are in the
[recovery section](https://github.com/livekit/verwalter/blob/main/docs/release-workflows.md#recovery).

| Situation | Command |
|---|---|
| A job failed for a transient reason | `gh run rerun <run-id> --failed` |
| The workflow file needed a fix, and the fix is on `main` | `gh workflow run release.yml -f ref=<merge-commit>` |
| Only one package needs the run again | `gh workflow run release.yml -f ref=<merge-commit> -f package=<package>` |
| The Android or Swift package of `livekit-ffi` failed | `gh workflow run uniffi-packages.yml -f tag_name=livekit-ffi/v<version>` |
| The pub.dev package of `livekit-ffi` failed | `gh workflow run uniffi-dart-publish.yml --ref livekit-ffi/v<version> -f tag_name=livekit-ffi/v<version>` |
| The released commit is wrong | `verwalter release --abandon <tag>`, then a changeset and the next version |

Prefer a re-run of the failed jobs. It keeps the merge commit and the built
files. A run by hand without `ref` releases the head of `main`.

A run by hand for a public `livekit-ffi` release builds nothing. It
publishes the packages that are missing. A release without all its files
blocks that publish.

crates.io, npm, Maven Central and pub.dev do not accept a version twice. A
bad version stays. Yank it on crates.io, and release a fix as the next
version.

## After a release

If the release has `livekit-ffi`:

- `livekit/python-sdks`: update the submodule `livekit-rtc/rust-sdks` to the tag.
- `livekit/client-sdk-unity`: run `Scripts~/update_ffi.py <version>`.

## Who to ask

The LiveKit client team.
