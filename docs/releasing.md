# Releasing crates and viewer clients

## Version 0.1.1

The publishable workspace crates share version `0.1.1`. The desktop viewer,
pet client, Apell guest and native RPC test harness have `publish = false`. Before this release,
only the Codex, Pi, and OpenCode
protocol crates shipped as `0.1.0`. Use the publish script's `--list` mode below
to check which current versions are already available on crates.io.
The Codex protocol retains those published enum and struct shapes; newer token
usage and history metadata are exposed through additive accessors.

Every crate includes its README, MIT license, and any test fixtures it needs.
Internal dependencies have both a local path and a `0.1.1` registry requirement.
The binaries are `tokn-session` (package `tokn-session-cli`),
`tokn-session-hub`, and `tokn-viewer-api`. The pet client is a private
workspace binary and stays out of the registry release.
Browser assets and desktop bundles are separate distributions.

## Validate

Builds require Rust 1.95 or newer and a C/C++ toolchain. Hub passkey support
needs OpenSSL development libraries and `pkg-config` on Linux. Packaging the
entire unpublished dependency graph uses Cargo 1.99 or newer, which stages
workspace dependencies locally while verifying the archives.

Run these from a clean checkout of the intended release commit:

```sh
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
cargo test --workspace --locked
cargo run -p tokn-session-cli --locked -- list --source codex --session-dir crates/codex/fixtures --limit 1
cargo +1.95.0 check --workspace --exclude tokn-session-viewer --all-targets --locked
cargo package --workspace --exclude tokn-session-viewer --exclude tokn-interaction-tests --exclude tokn-session-apell --exclude tokn-pet-client --locked
```

Packaging verifies the publishable crates without uploading. Cargo orders
the dependency graph and resolves the unpublished workspace versions from a
temporary local registry. Inspect `target/package/*.crate` before publication.
The release-check workflow repeats archive verification and the Rust 1.95 check
for pull requests and main. It also extracts the archives into a temporary
workspace and tests their sources, using local path patches solely to resolve
unpublished sibling crates. That supplemental check generates a separate lock;
packaging verifies the original registry lockfiles. Existing CI checks the
full workspace and viewer.

For installed-service smoke tests, build from the extracted packages and use
`--help`, `tokn-session list`, and API-only service startup. Browser assets must
be supplied with `--web-root`; they are not embedded in the Rust packages.
Pi live input uses Unix sockets and is only supported on Unix.

## Publish

Publishing is a separate, explicit action after the release PR is merged and
CI passes. Run it from a clean checkout of that reviewed commit with a crates.io
owner credential configured through Cargo; never commit the credential. The
script requires Python 3 and Cargo 1.99 or newer:

```sh
./scripts/publish-crates.py --list
./scripts/publish-crates.py --dry-run
./scripts/publish-crates.py
```

The script discovers publishable workspace crates from Cargo metadata and
checks each current version on crates.io. It skips versions already uploaded,
including yanked versions, and excludes private or other-registry-only crates.
An older published version does not skip the current release. Registry errors
stop the script before any upload. `--list` only displays the remaining versions;
`--dry-run` verifies them; running without either flag publishes them.

Publication builds use a separate `release-publish` directory inside Cargo's
configured target directory. The publish dry run repeats verification and
aborts every upload. Its temporary archives remain under
`target/release-publish/package/tmp-crate` with the default target directory;
use `cargo package` for the reviewable `target/package/*.crate` files.

Cargo uploads dependency crates before their consumers and waits for registry
availability. If a run stops after some uploads, rerun the script: it checks
crates.io again and passes only the remaining versions to Cargo.
Published versions are immutable: fix any shipped mistake with a new version.
After confirming all packages are available, tag the same commit `v0.1.1` and
prepare the release on GitHub. Attach the [SSH server binaries](#ssh-server-binaries)
before publishing it. Install the four executable packages into a fresh directory
with `cargo install --version 0.1.1 --locked` and repeat the smoke tests.

## SSH server binaries

The [SSH server release workflow](../.github/workflows/ssh-server-release.yml)
builds `tokn-viewer-api` from the same tag as Desktop and CLI. It exercises the
staged binary against a temporary viewer supervisor on each target and saves
the tested binaries as workflow artifacts. Run the workflow with
**Attach the tested binaries…** unchecked to validate a branch or tag.

For a stable release, create the Git tag and a matching GitHub draft release.
Dispatch the workflow on the tag with attachment enabled, then publish the
release after all four assets appear. Attachment checks that the tag still
points to the built commit, reuses matching assets on retry, and reports
conflicting assets to the release operator.

Each raw executable is named `tokn-viewer-api-{target}`. Clients look up the
exact version tag and asset name and verify the SHA-256 that GitHub records for
that asset before uploading it through SSH. Keep release tags and assets
immutable after publication. Enable immutable releases in GitHub when available.

| Target | Build baseline |
| --- | --- |
| `x86_64-unknown-linux-gnu` | Ubuntu 22.04, glibc 2.35 |
| `aarch64-unknown-linux-gnu` | Ubuntu 22.04, glibc 2.35 |
| `x86_64-apple-darwin` | macOS 13 deployment target |
| `aarch64-apple-darwin` | macOS 13 deployment target |

## Mobile delivery through Apell

Android and iOS use the Tokn Session `.apel` package inside Apell. The standalone
viewer mobile targets, native build workflow and APK/simulator publication scripts
are removed. Publish the applet package rather than maintaining a second native
mobile shell. Existing installed viewers pair Apell as a new device; private
identities are not automatically transferred across OS application sandboxes.
See [the Apell applet](viewer-apell.md) for builds, installation and verification.

CI builds and validates the complete package for every pull request and main
push, and retains `apell-package` as an Actions artifact. After the main CI jobs
pass, the main-only publisher checks its SHA-256 and uploads `tokn-session.apel`
and `tokn-session.sha256` to the existing `nightly` release. It moves the nightly
tag to the built commit and keeps the release marked as a prerelease. Apell can
install and update it using `tokn-ai/tokn-session@nightly`, including builds with
an unchanged applet version.

Publication is serialized; delayed runs skip if their commit is no longer main.
To retry a failed upload, rerun the latest main CI run. Only the publisher has
repository-content write permission, using the workflow's GitHub token.
