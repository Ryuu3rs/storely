# Contributing

Thanks for helping. Bug reports, ideas and pull requests are all welcome.

## Running from source

Needs Windows 10 1809+, [Rust](https://rustup.rs) 1.88+ and the Visual Studio C++ build tools.

```
cargo run --bin Storely
cargo run --bin storely-cli -- list
```

From source, admin actions (deep clean, WindowsApps clean-up, apps with a Windows service, changing the default
drive) are switched off unless the folder can only be changed by admins - use an installed build to test those.

## Checks

```
cargo test --lib --bins
cargo clippy --lib --bins -- -D warnings
cargo test --test live -- --ignored     # downloads about 100 MB, installs nothing; see the top of tests\live.rs first
```

Code style: short doc comments, few other comments (only where the why isn't obvious), plain-English messages for users.

## Building an installer

`pwsh -File build.ps1` runs the tests, builds, writes the licence notices, starts the result as a smoke test and makes
`dist\Storely-Setup-<version>-x64.exe` (needs Inno Setup 6). `-Arch arm64` builds the ARM64 one, also on an x64 PC if
the ARM64 C++ build tools are installed. A new library with a licence that isn't on the list in `tools\notices.ps1`
stops the build, so somebody looks at it first.

## Releasing (maintainers)

1. Bump `version` in `Cargo.toml`, add the section to `CHANGELOG.md`, commit.
2. Push it as `release/X.Y.Z` and wait for CI: it builds and tests both installers. Tags can't be moved afterwards.
3. Merge to main, then tag and push: `git tag vX.Y.Z && git push origin vX.Y.Z`. The Release workflow builds x64 and
   ARM64 natively and attaches both installers to a draft release.
4. On the maintainer's PC (where the signing key lives, with Python and `pip install pynacl`):
   `python tools\sign_release.py --publish vX.Y.Z` - downloads the installers, checks they were built by that workflow,
   writes and uploads the signed `SHA256SUMS`, and publishes the release. Installed copies only accept updates signed
   with that key.
