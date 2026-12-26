# CI, reviews and releases

## The tests workflow

`.github/workflows/test.yml` runs on every pull request and on `main`: a native build, a WebAssembly build
(`wasm32-unknown-unknown`), `cargo clippy` with warnings as errors, `cargo test --lib`, and
`cargo publish --dry-run`, which checks that the files crates.io would get build on their own. A last step writes
Opus files made at test time (Ogg and WebM, mono and stereo) and checks that the native program and the
WebAssembly build (through `run-wasm.mjs`) give the same bytes on them: the card, two decoded stretches (one
from the start, one far enough in to seek) and the length. It does the same with a WAV whose tempo changes, and
checks that each of these cards has a stored beat grid (`core.grid`). Its job, `test`, is a required check on `main`.

Run the same locally before pushing:

```sh
cargo build --release --locked
cargo build --release --locked --lib --target wasm32-unknown-unknown
cargo clippy --release --locked --all-targets -- -D warnings
cargo test --release --locked --lib
# The parity step, as test.yml runs it:
OPUS_FIXTURES=/tmp/opus cargo test --release --locked --lib _fixture -- --ignored
for f in /tmp/opus/*; do
  target/release/tastr-engine card "$f" native.json && node run-wasm.mjs \
    target/wasm32-unknown-unknown/release/tastr_engine.wasm card "$f" wasm.json && cmp native.json wasm.json
done
```

The Tastr app has more tests of the engine (whole cards compared with stored ones and with librosa). They run in
the app when it moves to a newer commit of this repository, so a change here that passes can still be sent back
from there.

## Fuzzing

`fuzz.yml` runs the fuzz target in `fuzz/` (cargo-fuzz, nightly Rust) for three minutes: on pull requests that
change the decoder, the resampler, the C interface or the fuzz target, every Monday, and on **Run workflow**. The
target feeds random bytes to `load` (decode, then resample), which may refuse them but must not panic, abort or
make a huge allocation. A failing input is kept as the run's `fuzz-crash` artifact. It isn't a required check.

Run it locally with:

```sh
rustup toolchain install nightly --profile minimal
cargo install cargo-fuzz --locked
cargo +nightly fuzz run decode -- -max_total_time=180 -max_len=4096
```

## Codex code reviews

OpenAI Codex reviews each pull request as an advisory second reviewer, following the guidelines in
[AGENTS.md](../AGENTS.md). `codex-review.yml` is a required check that waits until that review is done (it passes
anyway after 30 minutes, and says so on the pull request). `codex-lgtm.yml` adds a "Codex: LGTM" comment when a
review finds nothing. Codex skips pull requests that change `.github/workflows/`; comment `@codex review` on
those.

## Code scanning

`codeql.yml` runs CodeQL on every pull request to `main`, on every push to `main` and once a week (Mondays), for
the Rust code and for the GitHub Actions workflows, with no build step (`build-mode: none`). Results show under
**Security > Code scanning**. It is advisory: the `analyze` jobs are not a required check, so a finding never
blocks a merge. Once the alerts have settled, the owner can add them to the ruleset.

The workflow has read access to the contents and write access to security events only, and its actions are pinned
by commit. The repository's **Code security** settings need **Code scanning** set up through this workflow (not
"Default setup", which would run a second scan) and, for the same page, **Secret protection** with **Push
protection** on.

## Auto-merge

`automerge.yml` turns on auto-merge (squash) for the owner's pull requests, so each merges once `test` and
`codex-review` pass. The owner is matched by login (`pocketIlmatto`): in an organisation GitHub marks the owner's
pull requests MEMBER, not OWNER. A pull request that anyone else opened, an agent such as `claude[bot]` included,
waits for the owner's review and merge. So does one of hers that someone else pushed to, took `hold` off or reopened:
an auto-merge that is on for it is turned off, and the run's summary says why. Pushes are read from GitHub's activity
list for the branch, back to its latest creation. The `hold` label keeps a pull request for the owner. It needs
**Settings > General > Pull Requests > Allow auto-merge**, and the `AUTOMERGE_TOKEN` secret for anything beyond
docs.

`automerge.yml` and `codex-review.yml` run on `pull_request_target`, so their rules always come from `main`. Since
December 2026 GitHub blocks that event in public repositories unless an Actions policy allows it, and the runs end
in `startup_failure`. The TastrHq organisation has one (**Settings > Actions > Policies**) that allows
`pull_request_target` for these two workflows in this repository only. Neither workflow checks out or runs pull
request code.

## Release

`release.yml` builds the `tastr-engine` program for macOS (Apple silicon) and Linux (x86-64, ARM), publishes the
crate to crates.io, and attaches these to a GitHub release, with `SHA256SUMS`:

| File | What it is |
| --- | --- |
| `tastr-engine-<version>-<platform>.tar.gz` | The command-line program, with `LICENSE`, `NOTICE` and `README.md` |
| `libtastr_engine-<version>-linux-x86_64.so`, `-linux-arm64.so`, `-macos-arm64.dylib` | The engine as a library, for programs that load it through its C interface (`src/lib.rs`) |
| `tastr_engine-<version>.wasm` | The WebAssembly build, for the browser |

Programs that use the engine can download these instead of compiling Rust; pin the SHA-256 of each file you use
rather than trusting `SHA256SUMS` alone. Every file also has a signed build provenance attestation, so anyone can
check that this repository's release workflow built it, and from which commit:

```sh
gh attestation verify tastr-engine-<version>-linux-x86_64.tar.gz --repo TastrHq/tastr-engine
```

Releases made before the repository moved to TastrHq in December 2026 (0.9.0 and earlier) were signed under the old
name, so check those with `--repo pocketIlmatto/tastr-engine`.

### When to release

Changes collect on `main` and go out together, so the app and crates.io users aren't asked to take a new version
after every merge.

- **Each pull request** adds its lines under `## Unreleased` in `CHANGELOG.md` and leaves `version` in
  `Cargo.toml` alone. Stage versions (`src/stages/mod.rs`) still move in the pull request that changes results.
- **Regular releases** happen when the owner decides: about once a month while there are unreleased changes, or
  sooner when something waiting on `main` is wanted in the app. A month with nothing user-facing has no release.
- **Security releases** go out within two days of the fix merging, as a patch version with whatever is on `main`.
  A fix gets one when it is:
  - a memory-safety bug (out-of-bounds access or similar in `unsafe` code, including the C interface);
  - a high or critical advisory (RustSec or a GitHub security alert) in a dependency the engine's builds use; or
  - input that can take down or exhaust a shared service that runs the engine (more than failing its own
    analysis).

  A crash or refusal that only fails the analysis of the file that caused it is a regular fix. The pull request
  says "Security release: yes" and why, and the owner still starts the release.
- **Between releases** a program that pins the engine can pin a commit on `main` to get a fix early; the app then
  builds the engine from source instead of downloading the release files.

### Making a release

A crates.io version can't be replaced, only yanked, so a version publishes once, and only with the owner's OK.

1. In a pull request, bump `version` in `Cargo.toml` and rename `## Unreleased` in `CHANGELOG.md` to
   `## <version>`. That section becomes the release notes.
2. After it merges, start the release either way:
   - **Actions > release > Run workflow** on `main` with the version (`0.6.2`). The workflow makes the tag itself,
     so nobody needs to push one.
   - Or push a tag `v0.6.2` on that commit of `main`.
3. `prepare` checks that the version matches `Cargo.toml`, that the commit is on `main`, that the tag doesn't
   exist yet (Run workflow only), that `CHANGELOG.md` has the section and that crates.io doesn't have the version.
   Then the builds and tests run on every platform.
4. `publish` waits in the `release` environment until the owner approves it (**Review deployments** on the run).
   It publishes with crates.io trusted publishing: no stored token, just a short-lived one that crates.io gives this
   job after checking GitHub's OIDC login for this repository, `release.yml` and the `release` environment.
5. `release` signs the attestations, makes the tag if it doesn't exist (on the commit that was built), and
   creates the GitHub release with the files and the changelog section.

If `release` fails after `publish` succeeded, **Re-run failed jobs**: the crate is already out, and the release
step only needs the files. **Run workflow** without a version builds the chosen branch and keeps the files as a
workflow artifact for a week, with no release.

### Settings the owner keeps

- crates.io, crate **Settings > Trusted Publishing**: a GitHub publisher with owner `TastrHq`, repository
  `tastr-engine`, workflow `release.yml`, environment `release`; and **Require trusted publishing for all new
  versions** turned on, so an API token can't publish.
- GitHub **Settings > Environments > release**: **Required reviewers** the owner, and **Deployment branches and
  tags** limited to `main` and tags `v*`.
- Optional: **Settings > General > Releases > Enable release immutability**, so a published release's tag and files
  can't change.

## Dependency updates

Dependabot opens one grouped pull request a month for Cargo packages and one for GitHub Actions
(`.github/dependabot.yml`).

## Secrets

Repository **Settings > Secrets and variables > Actions**. Nothing else is needed: this repository deploys
nothing, and crates.io publishing uses trusted publishing rather than a token ([Release](#release)).

| Secret | Used by | Made at | Renew |
| --- | --- | --- | --- |
| `AUTOMERGE_TOKEN` (optional) | `automerge.yml` | GitHub **Settings > Developer settings > Fine-grained tokens**, resource owner **TastrHq**, this repository (one token may cover `TastrHq/tastr` too), **Contents**, **Pull requests** and **Workflows**: Read and write | New token, replace the secret, revoke the old |
