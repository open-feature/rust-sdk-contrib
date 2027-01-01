# Contributing

This repository holds OpenFeature providers for Rust that live outside the core
[Rust SDK](https://github.com/open-feature/rust-sdk). If something in this guide is wrong or
missing, open an issue or a pull request.

## System Requirements

- Rust stable, installed with [rustup](https://rustup.rs). CI uses the latest stable toolchain.
- `protoc`, the Protocol Buffers compiler. `open-feature-flagd` generates its gRPC code in
  `build.rs`, so the workspace does not build without it: `brew install protobuf` on macOS,
  `sudo apt-get install protobuf-compiler` on Debian or Ubuntu.
- Docker, for the flagd tests that start flagd in containers with `testcontainers`. See
  [`crates/flagd/docs/contributing.md`](./crates/flagd/docs/contributing.md).
- [cargo-hack](https://github.com/taiki-e/cargo-hack), to run the MSRV check locally:
  `cargo install cargo-hack`.

## Compilation target(s)

Every crate uses `edition = "2024"` and sets `rust-version` in its `Cargo.toml`. The minimum
supported Rust version (MSRV) is currently `1.88`, and changes must keep building on it. The
workspace uses `resolver = "3"`, which makes Cargo prefer dependency versions that support each
crate's `rust-version`.

CI checks each crate with the toolchain it declares. To run the same check locally (cargo-hack adds a
missing toolchain through rustup):

```bash
cargo hack check --rust-version --workspace --all-features --exclude open-feature-contrib
```

It builds flagd with all features, so it needs `protoc` and up-to-date submodules like any other
build. `--exclude open-feature-contrib` skips the empty root package. It declares no
`rust-version`, so cargo-hack would stop with an error, and it is never published.

## Setup workspace

Each crate lives in its own directory under `crates/` and is published to crates.io separately:

| Directory                        | Crate                     | Release lane          |
| -------------------------------- | ------------------------- | --------------------- |
| `crates/env-var`                 | `open-feature-env-var`    | independent providers |
| `crates/flagd`                   | `open-feature-flagd`      | flagd family          |
| `crates/flagd-evaluation-engine` | `flagd-evaluation-engine` | flagd family          |
| `crates/flagsmith`               | `open-feature-flagsmith`  | independent providers |
| `crates/flipt`                   | `open-feature-flipt`      | independent providers |
| `crates/ofrep`                   | `open-feature-ofrep`      | flagd family          |

The root `Cargo.toml` defines the workspace and the shared dependency versions under
`[workspace.dependencies]`. The root `open-feature-contrib` package only anchors the workspace and
is never released. Each crate's maintainers are listed in `.github/component_owners.yml`. They are
assigned to, and asked to review, pull requests that change their crate.

`crates/flagd` has two git submodules: `schemas` holds the flagd protobuf definitions needed to
build it, and `flagd-testbed` holds the flag files and Gherkin features its tests run against.
Clone with submodules:

```bash
git clone --recurse-submodules https://github.com/open-feature/rust-sdk-contrib.git
```

or fetch them in an existing clone:

```bash
git submodule update --init --recursive
```

Renovate bumps the submodules, and `git pull` does not move your checked-out submodules along with
them. If flagd fails to build because a `.proto` file is missing, your `schemas` checkout is stale:
run `git submodule update --init --recursive` again. To have `git pull` and `git checkout` do this for
you, run `git config submodule.recurse true` once in your clone.

Keep the `branch` lines in `.gitmodules`: Renovate reads them as the pinned version.

## Adding a crate

1. Create `crates/<name>/` with a `README.md` and a `Cargo.toml` that sets `name`
   (`open-feature-<name>` for providers), `version`, `edition = "2024"`, the same `rust-version` as
   the other crates, `license = "Apache-2.0"`, `description` and `repository`. Don't add a
   `CHANGELOG.md`; release-please creates it with the first release.
2. Add `"crates/<name>"` to `members` in the root `Cargo.toml`, and use workspace dependencies where
   they exist.
3. Register it with release-please in the independent providers lane (the flagd family is only for
   crates that are part of flagd):
   - add `"crates/<name>": { "initial-version": "<version>" }` to `packages` in
     `release-please-independent-providers-config.json` (see [Versioning](#versioning));
   - add `"crates/<name>"` to the independent providers `publish_order` in
     `.github/workflows/release-please.yml`.
4. CI needs no change: the build, test, lint and MSRV jobs run over the whole workspace. Edit
   `.github/workflows/rust.yml` only if the crate needs extra system tools.
5. Add the crate and its maintainers to `.github/component_owners.yml`.

### Versioning

A new crate's first version comes from `initial-version` on its entry in
`release-please-independent-providers-config.json`, for example
`"crates/acme": { "initial-version": "0.1.0" }`. Don't add the crate to
`.release-please-manifest-independent-providers.json`: release-please treats a manifest entry as an
earlier release and bumps from it, and it adds the entry itself when it releases the crate. Without
`initial-version`, the first release is `1.0.0`.

## Documentation

Every published crate needs a `README.md` in its directory that explains what the crate does and
how to install and use it, plus how to develop it: required system dependencies and how to run its
tests locally. Document public APIs with doc comments.

## Code Styles

Code is formatted with `rustfmt` and linted with Clippy, both with their default settings. Before
you push:

```bash
cargo fmt --all
cargo clippy --workspace -- -D warnings
```

CI's `lint` job runs `cargo fmt --all --check` and the same Clippy command, so any formatting
difference or Clippy warning fails the build.

## Testing

Published crates need reasonable test coverage. End-to-end tests are welcome; if they need a running
service, start it from the test with `testcontainers`, as `crates/flagd` does, so that CI covers them
without extra pipeline setup.

Run every test in the workspace with:

```bash
cargo test --workspace
```

This includes the flagd container tests, which need Docker. Without Docker, test one crate at a time
(`cargo test -p open-feature-ofrep`) or run only flagd's unit tests
(`cargo test -p open-feature-flagd --lib`).

CI (`.github/workflows/rust.yml`) runs the tests, the lint job and the MSRV check on every pull
request, and its `CI Gate` job fails if any of them fails. On an independent provider's release PR
(branch `release-please--branches--main--components--<crate>`), the test and Clippy steps cover only
that crate; formatting and the MSRV check still cover the whole workspace.

## Developer Certificate of Origin

Every commit needs a `Signed-off-by` line certifying that you wrote the change or otherwise have the
right to contribute it, under the
[Developer Certificate of Origin](https://openfeature.dev/community/technical-guidelines/#developer-certificate-of-origin).
The DCO check on pull requests fails without it. `git commit -s` adds the line:

```text
fix(flagd): handle empty flag sets

Signed-off-by: Jane Doe <jane@example.com>
```

## Versioning and releasing

This repository uses [release-please](https://github.com/googleapis/release-please) and semantic
versioning. Don't bump versions, edit `CHANGELOG.md` files or create tags by hand.

### Pull request titles

Pull requests are squash-merged, and the PR title becomes the commit message on `main`.
release-please reads those commit messages to choose version bumps and write changelogs, so PR titles
must follow [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/). The
`PR Sanity Checks` job (`.github/workflows/pull-request.yml`, which calls the shared workflow in
[open-feature/.github](https://github.com/open-feature/.github)) fails until the title matches, and
runs again when you edit the title:

```text
<type>(<scope>): <description>
```

- **type**: one of `feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`, `build`, `ci`,
  `chore` or `revert`. Changes typed `build`, `ci`, `style` or `test` are left out of changelogs.
- **scope**: the crate's directory name, such as `flagd`, `ofrep`, `flagd-evaluation-engine` or
  `env-var`. Leave it out for changes that are not about one crate.
- **breaking change**: put `!` before the colon, for example
  `feat(ofrep)!: add a request timeout and read OFREP_* environment variables`.

### Releases

release-please runs from `.github/workflows/release-please.yml` on every push to `main`. Crates
release in two lanes, shown in the table under [Setup workspace](#setup-workspace): the flagd family
shares one release PR, and each independent provider gets its own.

How a release happens:

1. As changes land on `main`, `openfeaturebot` opens or updates the release PRs for crates with
   releasable changes. A release PR bumps the version in the crate's `Cargo.toml` and in the lane's
   manifest, and adds the new entries to the crate's `CHANGELOG.md`.
2. A maintainer merges the release PR when it is time to ship.
3. release-please tags the merge commit as `<crate>-v<version>` (for example
   `open-feature-flagd-v0.4.0`) and creates a GitHub release.
4. The same workflow run publishes the released crates to crates.io.

## Dependencies

Keep dependencies to a minimum. Dependencies only one crate uses go in that crate's `Cargo.toml`;
move a dependency to `[workspace.dependencies]` once a second crate needs it. Take the Rust SDK
(`open-feature`) from the workspace so the crates stay on the same SDK version.
