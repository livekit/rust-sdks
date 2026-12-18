# AGENTS.md

## API changes

- Breaking public API changes are to be avoided unless necessary to complete your task
  - Be explicit when you plan to make breaking API changes
- When introducing new API surface, always default to private or `pub(crate)` unless there is a specific reason to expose publicly
- Introduce new public APIs sparingly
- New APIs should have idiomatic doc comments
  - All new functions and types should have at least a one-line description
  - Stay concise and elaborate only when necessary to document unexpected behavior or requirements
  - Use intra-doc links
- Include doc tests when doing so meaningfully clarifies API usage
  - Design to be runnable (i.e., no `ignore`)
  - Hide lines that are only for setup from generated docs by prefixing with `#`

## Dependencies

- When using APIs from third-party crates, never assume you already know the API
  - **ALWAYS** reference [_docs.rs_](https://docs.rs) for docs of the specific version being used
- Pull in new dependencies as a last resort
  - Explore docs of existing dependencies first to discover new APIs that can be leveraged to get the desired behavior

## Design patterns & conventions

- Functions should generally accept `&str`/`&[T]` rather than `String`/`Vec<T>`
- Generally avoid clones, but pay special attention when cloning in a high-frequency code path
  - In such cases, reach for smart pointers (e.g., `Arc<T>`) instead
- When porting code from other languages, avoid mechanical translation
  - Apply Rust-specific design patterns and conventions when doing so improves readability or safety
  - Some patterns common in other languages are heavily discouraged in Rust (e.g., singleton)
- Leverage the [new type pattern](https://doc.rust-lang.org/rust-by-example/generics/new_types.html) where applicable
- Implement `From`/`TryFrom` for performing conversion between types
- Avoid large, catch-all error enums for new APIs
  - Prefer smaller, context-scoped enums whose variants are limited to errors that can actually occur at that call site
- Prefer the actor pattern for async tasks
  - Model as a struct encapsulating local state with an async, consuming run method
  - Other methods can operate on `&self` to keep `run` small
- The `livekit` crate is designed to be async runtime agnostic

## Safety

- Avoid `unwrap` except in tests
  - When unavoidable, prefer `expect` instead and provide a concise message explaining what went wrong (e.g., "Invalid state")
- Avoid `unsafe` unless absolutely necessary
  - Typically will only be used in an FFI context (i.e., in `webrtc-sys`)
- When unavoidable, follow these guidelines
  - Wrap unsafe code in a safe function or struct
  - Isolate only the unsafe operations
  - Every unsafe block should have a `// SAFETY:` comment explaining why the operation is actually safe (e.g., verifying pointers are non-null)

## Memory lifecycle

Rust memory safety does not prevent leaks: `Arc` cycles, stored callbacks, detached tasks, unbounded channels, and native handles can retain resources indefinitely.

- Treat every `Arc::clone`, `Rc::clone`, callback capture, observer registration, and spawned task as an ownership edge. If an owner transitively stores the callback/task, the callback/task must not strongly capture that owner.
- Use `Weak` for non-owning back-references. A strong back-reference is allowed only when teardown explicitly unregisters or clears it before releasing the owner, and a lifecycle regression test proves cleanup.
- A callback stored by an object must not capture a strong clone of that same object. Reviewers must flag `move` closures capturing `Arc` when the receiver can retain the callback.
- Every task, thread, subscription, FFI handle, observer, timer, and channel must have a named owner and deterministic shutdown path. Tasks/threads must be cancelled and joined; observers must be unregistered; channels and queues must be bounded or explicitly justified.
- For lifecycle-sensitive changes, test observable destruction: `Weak::upgrade() == None`, FFI handle maps empty, task completion, and thread/FD counts returning near baseline. `Drop` code alone is not evidence that destruction occurs because reference cycles prevent it from running.
- Any new FFI handle must add a repeated `initialize → use → disconnect/drop → shutdown` workload. Include success, failure/cancellation, and partial-initialization teardown where applicable.
- Review ownership changes by sketching the strong-reference graph. Every cycle must contain a weak edge or an explicit, tested unlink operation.

When reviewing changed code, search for `Arc::clone`, `.clone()` inside `move` closures, `tokio::spawn`, unbounded channels, callback setters, listener registration, and FFI `store_handle`. Report lifecycle risks even when the code is type-safe.

## Style guidelines

- Always format using `cargo fmt`
- Avoid excessive nesting and prefer [`let-else`](https://doc.rust-lang.org/rust-by-example/flow_control/let_else.html)
- Avoid long parameter lists; group related inputs into a purpose-built struct when it improves readability

## UniFFI integration

Several crates export items to Swift/Kotlin/Python through UniFFI — `livekit-ffi` (its `core-modules` feature), plus `livekit-common`, `livekit-datatrack`, and `livekit-net`, each carrying its own `uniffi.toml`. The Kotlin bindgen has sharp edges that `cargo build`, `cargo test`, and the Swift/Node/Python bindings do **not** catch: they surface only when the generated Kotlin is compiled, and one bad name fails the entire generated file.

- Verify any change to UniFFI-exported API by actually generating and compiling the Kotlin bindings (`cargo make android-package` from `livekit-ffi/`) — a green `cargo build` proves nothing here
- **Never export a method named `close`**
  - UniFFI gives every object a non-`suspend` `close()` to satisfy `AutoCloseable`. An exported Rust method also called `close` differs from it only by `suspend`, which Kotlin rejects as conflicting overloads — see [mozilla/uniffi-rs#2955](https://github.com/mozilla/uniffi-rs/issues/2955)
  - Work around it with a Kotlin-only rename, so the Rust source and the Swift/Node/Python bindings keep the original name:
    ```toml
    [bindings.kotlin.rename]
    "ByteStreamWriter.close" = "close_stream"
    ```
  - The rename must go in the `uniffi.toml` of the crate that **declares** the item, not in `livekit-ffi/uniffi.toml`: a rename table only reaches items from the crate that owns it. `WsConnection.close` is renamed in `livekit-net/uniffi.toml` for exactly this reason
- **Never name a field of an exported enum or record `message`**
  - For an error variant carrying a `message` field, UniFFI emits a constructor property `message` next to an `override val message` inherited from `Throwable` in one class body, which does not compile — and their types differ (`String` vs `String?`), so they cannot be merged into a single override. See [mozilla/uniffi-rs#2938](https://github.com/mozilla/uniffi-rs/issues/2938), closed without a fix
  - Unlike `close`, this **cannot** be renamed away: UniFFI keys the rename table by crate name but looks up enum and record members by the item's full module path, so a rename for anything declared in a submodule is silently ignored (method renames use the crate name and do work)
  - Name the field `reason` in Rust instead — see `DataStreamError` in `livekit-ffi/src/core_modules/data_stream/common.rs`
- A new crate that exports UniFFI items needs its own `uniffi.toml`, including `omit_checksums = true` under `[bindings.kotlin]`
  - The Kotlin checksum test is broken on ARM in every UniFFI release this workspace can use; the full explanation lives in `livekit-ffi/uniffi.toml` and the root `Cargo.toml`
- **Never use `uniffi(flat_error)` on an error that foreign code can return**
  - Flat errors lower (Rust → foreign) but cannot be lifted: the derived `Lift` exists only to satisfy trait bounds, and its `try_read`/`try_lift` are `panic!("Can't lift flat errors")`. In an FFI callback that panic has nowhere to unwind to, so the host process aborts — and nothing catches it earlier, since the build, bindings generation, and Kotlin compilation all pass
  - Applies to the error type of any `#[uniffi::export(with_foreign)]` trait or callback interface, since foreign code implements the method. `flat_error` is correct only for an error that travels Rust → foreign exclusively, e.g. `PublishError` in `livekit-datatrack/src/local/mod.rs`
  - Give a host-thrown error a single `Failed { reason: String }` variant plus `From<uniffi::UnexpectedUniFFICallbackError>`, so an undeclared exception surfaces as an error rather than aborting — see `PacketDeliveryError` in `livekit-ffi/src/core_modules/data_stream/common.rs`

## CI workflow structure

`.github/workflows/ci.yml` is the pull request, `main` push, and manual-dispatch aggregator. It computes path changes once and calls the validation workflows through `workflow_call`; repository rulesets should require only its final `CI` job.

- Keep build and test implementation details in their reusable workflows. The aggregator owns event handling, path filters, and the final dependency list.
- Manual runs intentionally execute every aggregated stage, including stages skipped by normal path filters.
- Pull requests use path filters, while every `main` push runs builds, tests, feature-combination checks, and Dart tests.
- Formatting, API tests, and license checks retain their broad existing coverage. The changeset check runs only for pull requests and responds to label changes.
- The protobuf generation workflows remain standalone because they write generated changes back to pull request branches. Release and package-publishing workflows are also outside the review aggregate.
- When adding or renaming files that affect a filtered stage, update the corresponding filter in `ci.yml` in the same change.
- The `core` filter of `ci.yml` lists the files that no build, test or feature-combination job reads. Add a file there only if that holds: a file that is not listed runs these jobs.
- Do not cache `target/` with `actions/cache`. One run of the build matrix saves more than the 10 GB that a repository can keep, and GitHub then evicts every cache. Use sccache.
- Keep sccache on its local folder, which `actions/cache` saves as one file for each job, only on `main`. Only the test jobs and the macOS build jobs save it: the folders of all jobs are 9.0 GiB, too much for the 10 GB limit. Do not set `SCCACHE_GHA_ENABLED`: that backend uploads one cache entry for each compiled crate, and GitHub allows 200 uploads per minute for a repository.
- When adding a new pull request validation workflow, make it reusable, call it from `ci.yml`, and add it to the final `CI` job's `needs` list. Retain `workflow_dispatch` when standalone diagnostics are useful.

## Feature combinations

`.github/workflows/feature-combinations-curated.yml` is the only job in CI that exercises features in *combination*. A `dep:` that one feature pulls in but the code uses unconditionally, or a `?/` forward that silently no-ops, compiles fine under default features and breaks only for the caller who picks a particular set — nothing else catches that.

**The workflow lists no crate names.** Each crate declares how it wants to be checked, in its own `Cargo.toml` directly below its `[features]` table, and the workflow reads those declarations with `cargo metadata`:

```toml
[package.metadata.feature-combinations]
mode = "powerset"   # cargo hack --feature-powerset --depth 2
```

```toml
[package.metadata.feature-combinations]
mode = "curated"    # only the combinations listed below
check = [
    ["default"],                    # a plain `cargo check`
    [],                             # --no-default-features
    ["native", "rustls-tls-webpki-roots"],
    ["default", "rustls-tls-webpki-roots"],   # defaults *plus* one
]
```

A crate with no such table is not feature-checked at all. Today twelve crates are `"powerset"`, `livekit`, `livekit-api` and `livekit-session` are `"curated"`, and `livekit-ffi` deliberately declares nothing.

- **When adding a workspace crate**, give it `mode = "powerset"` and stop there
  - Its features are then picked up automatically as they are added, and no CI file changes
  - Reach for `"curated"` only when the powerset is genuinely too expensive — that is a real loss of coverage, so it needs a reason recorded next to the table
  - cargo-hack only varies the features of packages it is given. A crate with no table still gets built as a dependency, which makes it easy to assume it is covered when it is not
- **When adding a feature to a `"curated"` crate** (`livekit`, `livekit-api`, `livekit-session`), add the configurations a user would plausibly select to that crate's `check` list
  - A curated crate's new feature is invisible to this job until it is listed there — this is the standing cost of `"curated"`
  - Each entry is a complete feature set, run as `--no-default-features --features <entry joined by commas>`. Spell defaults as `"default"`, since a bare `[]` already means "no features at all"
  - Pair the feature with what it realistically ships alongside (a TLS backend together with `native`, say) rather than listing it on its own
  - Do not add combinations nobody can select — internal `__lk-*` flags and two-TLS-backends-at-once are deliberately absent, and were most of what made the full powerset expensive
- **Check any change to these tables without building anything.** This prints exactly what CI will do:
  ```bash
  cargo metadata --no-deps --format-version 1 | jq -r '
    .packages[] | .name as $c | .metadata["feature-combinations"] as $fc
    | select($fc != null)
    | if $fc.mode == "curated" then ($fc.check[] | "curated  \($c) \(join(","))")
      else "powerset \($c)" end' | tr -d '\r'
  ```
  For a `"powerset"` crate, `cargo hack -p <crate> --feature-powerset --depth 2 --print-command-list check` enumerates the combinations cargo-hack would run
- The workflow validates the tables before running anything and fails on a typo'd `mode`, a `"curated"` crate with an empty `check`, a `"powerset"` crate carrying a `check` list that would be silently ignored, or either package set resolving to empty. A malformed table fails the job rather than quietly dropping a crate from CI
- Keep `--depth 2`. `livekit` alone goes from 67 combinations to 232 at depth 3, and pairwise interactions are where these bugs actually live
- A feature that pulls in `openssl-sys` cannot build for the three Android targets — there is no Android OpenSSL to link against. Add it to their `exclude_features` in the workflow matrix rather than trying to make it work; Android ships rustls (see `ffi-builds.yml`). It is honoured by both halves of the job
- `livekit-ffi` declares no table on purpose: its combinations cost more than everything else in the job combined, because each TLS change rebuilds `livekit` underneath it. Its two surfaces are mutually exclusive and cannot be combined anyway; the shipped configurations are declared in `[package.metadata.platform-features]` and covered by `builds.yml`, `ffi-builds.yml` and `uniffi-cdylib.yml` instead

## Documenting changes

- Releases are managed by [_verwalter_](https://github.com/livekit/verwalter), configured in `verwalter.toml`
- The release steps and the recovery commands are in [`RELEASING.md`](RELEASING.md)
- Every PR that changes a crate needs a changeset; a PR that needs no release takes the `internal` label instead
- Write the changeset with `verwalter changeset --level <patch|minor|major>` or create it manually in `/.changeset`
- List only the crates whose own behavior changed
  - A crate that depends on a bumped crate gets a `patch` bump automatically, so it needs no entry
- Choose the level by the public API. Every crate here is `0.x`, where a breaking change is `minor` and an addition or a fix is `patch`
  - verwalter applies the level as written: `minor` on `0.2.0` gives `0.3.0`
  - The changeset check runs `cargo semver-checks` for each changed crate with a changeset, and fails the PR if the level is below what the API change of that PR needs. It uses default features only, and `livekit-ffi` has no check (`[check].api` in `verwalter.toml`)
- Write the changeset summary as a single unwrapped line of plain prose
  - No Markdown blocks — headings, bullet lists, tables, code fences, blockquotes, or bold-led paragraphs. Inline backticks are fine
  - Do not add the PR number or the author: verwalter adds both to the changelog entry
  - Keep it to a sentence or two written for someone reading the release notes; rationale, alternatives, and migration detail belong in the PR description
- Never edit a version or the release PR (`release/main`) by hand; a push to `main` regenerates it
- Never merge the release PR yourself. If you want to cut a new release, ask the human user to do it for you by manually merging the release PR, therefore strictly confirming the intention.
- A new published workspace crate needs its directory in `[workspace] members` of `verwalter.toml`; the changeset check fails the PR until it is there
