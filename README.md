# PkgScout

[![CI](https://github.com/TejasMate/PkgScout/actions/workflows/ci.yml/badge.svg)](https://github.com/TejasMate/PkgScout/actions/workflows/ci.yml)
[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)
[![Release](https://img.shields.io/github/v/release/TejasMate/PkgScout)](https://github.com/TejasMate/PkgScout/releases)

PkgScout is both an everyday WinGet manifest CLI (`new`, `update`, `remove`, `submit`, `show`, `list`, `analyze`, `sync`, `cleanup`) and an automated zero-quota upstream watcher for [winget-pkgs](https://github.com/microsoft/winget-pkgs).

## Installation

- **Prebuilt binaries** (Windows `x64`/`arm64`, Linux `x64`, macOS `arm64`/`x64`): download from the [releases page](https://github.com/TejasMate/PkgScout/releases).
  Each archive has a `.sha256` file and a build provenance attestation. Check one with `gh attestation verify <archive> --repo TejasMate/PkgScout`.
- **From source with Cargo** (Rust ≥ 1.96):
  ```sh
  cargo install --git https://github.com/TejasMate/PkgScout --locked
  ```
- **Homebrew formula template**: see [`packaging/homebrew/pkgscout.rb`](packaging/homebrew/pkgscout.rb).
- **Publishing to WinGet**: PkgScout can package its own releases directly:
  ```sh
  pkgscout update TejasMate.PkgScout --version 0.1.0 \
    --urls https://github.com/TejasMate/PkgScout/releases/download/v0.1.0/pkgscout-v0.1.0-windows-x64.zip \
           https://github.com/TejasMate/PkgScout/releases/download/v0.1.0/pkgscout-v0.1.0-windows-arm64.zip
  ```

## Everyday CLI Usage (No Local Clone Needed)

Store your GitHub Personal Access Token (`public_repo` scope) once in the OS credential store (masked input), or set `GITHUB_TOKEN`:

```sh
pkgscout token update
pkgscout update Publisher.Package --version 1.2.3 --urls https://example.com/app-x64.msi
pkgscout update Publisher.Package --version 1.2.3 --urls https://example.com/app-x64.msi --edit
pkgscout update Publisher.Package --version 1.2.3 --urls https://example.com/app-x64.msi --dry-run        # print the manifests, send nothing
pkgscout update Publisher.Package --version 1.2.3 --urls https://example.com/app-x64.msi -o ./out --exit   # write the manifests to a folder
pkgscout update Publisher.Package --version 1.2.3 --urls https://example.com/app-x64.msi --replace         # supersede an older version in the same PR
pkgscout new
pkgscout show Publisher.Package
pkgscout list Publisher.Package --json
pkgscout analyze ./installer.exe --hash --json
pkgscout sync
pkgscout complete zsh > ~/.zfunc/_pkgscout
```

`update` needs a `--urls` value for every installer the previous version had; fewer URLs is an error, so an architecture is never dropped by accident. Installer downloads are capped by size and time (`[download]` in the config file), and requests to internal addresses are refused.

## Check Your Setup

```sh
pkgscout doctor            # git, winget-pkgs clone, database, token scopes, fork, REST and GraphQL rate limits
pkgscout doctor --json     # the same as JSON, for a CI preflight step (exit 1 if a check fails)
pkgscout config show       # the settings in use (never prints the token)
pkgscout config init       # write a starter pkgscout.toml
```

## Automated Update Pipeline

1. **Index**: reads the newest manifest of every package in a local `winget-pkgs` clone (`../winget-pkgs`) and identifies its source (GitHub, GitLab, Gitea/Forgejo, SourceForge, or `rules/*.toml` website rules).
2. **Sweep**: fetches each repository's tags from public feeds (zero API quota) and picks the right tag per package using learned tag patterns.
3. **Plan**: verifies release assets, version style, file reachability and size, installer type, duplicate/recent PRs, and active maintainers.
4. **Apply**: generates manifests concurrently in dry-run mode (or submits PRs serially with `--yes`) and logs every result in SQLite. Holds updates for `review` (exit code `2`) if installer type, architecture, or scope changed, and exits `1` on failures. Supports `--json` for CI scripts.
5. **Dead URLs**: tracks broken installer URLs across `winget-pkgs` over 30+ days and can verify or submit removals directly in-process via `pkgscout dead-urls --apply [--yes]`.

```powershell
pkgscout sweep --output data/UpstreamNewer.csv
pkgscout plan --csv data/UpstreamNewer.csv --urls
pkgscout apply --json                                 # concurrent dry run (exit 0 clean, 2 review, 1 failed)
pkgscout apply --yes                                  # submit pull requests
pkgscout apply --status --json                        # inspect open/merged/failed PR states
```

Full pipeline details: [docs/how-it-works.md](docs/how-it-works.md).

## Development

```powershell
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
# Replays on real winget-pkgs history (needs ../winget-pkgs):
cargo test --release -- --ignored history_replay yaml_vs_lines --nocapture
```

The workspace has two crates: `pkgscout` (the CLI, pipeline and GitHub code) and `crates/analysis` (installer parsers for EXE, MSI, MSIX, NSIS, Inno, Burn, Squirrel, ZIP and more). The analysis crate has no network or terminal code.

See [CHANGELOG.md](CHANGELOG.md) for release notes.

## License

PkgScout is licensed under the [GNU General Public License v3.0 or later](LICENSE).
