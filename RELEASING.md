# Releasing dawnsight-engine

This repository maintains a fork of [alhazen-core](https://github.com/alhazen-rs/alhazen-core).
Cargo uses the package name `dawnsight-engine` and Rust imports use `dawnsight_engine`.
The GitHub repository stays at `yitom486/alhazen-core`. Retain the Apache-2.0 license, the
upstream NOTICE and the notices for optional decoders.

## First release

1. Confirm that the version in Cargo.toml and Cargo.lock matches the release candidate.
   Wait for CI to pass on that commit. Use a clean checkout and run
   `cargo publish --locked --dry-run`. Inspect the packaged files with
   `cargo package --list --locked`. A dry run does not verify upload permissions.
2. The first release requires explicit approval and a crates.io token permitted
   to create the crate. Use the maintainer's local Cargo credentials and run
   `cargo publish --locked` once. Do not store a long-lived token in this repository.
3. In the crate settings on crates.io, add a [trusted publisher](https://crates.io/docs/trusted-publishing/)
   for GitHub owner `yitom486`, repository `alhazen-core`, workflow `publish.yml`,
   environment `crates-io`. Configure the matching GitHub environment and protect release tags.
   Do not push a publishing tag for an already published version.

## Later releases

Update the version and lockfile together. After CI passes on the candidate commit,
push a tag of the form `dawnsight-engine-v<version>` on that exact commit.
This triggers a public upload. The workflow checks the version, successful CI and
package build before requesting a short-lived token through GitHub OIDC.
Normal branches and upstream tags do not trigger publication.

Once the new version is available, update the Dawnsight workspace dependency
and lockfile. Keep the dependency key `alhazen-core` and the explicit
`package = "dawnsight-engine"` so existing imports remain valid. Run both
license checks and playback regressions before switching the application.
