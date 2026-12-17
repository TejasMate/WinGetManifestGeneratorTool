# PkgScout

[![CI](https://github.com/TejasMate/PkgScout/actions/workflows/ci.yml/badge.svg)](https://github.com/TejasMate/PkgScout/actions/workflows/ci.yml)
[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)
[![Release](https://img.shields.io/github/v/release/TejasMate/PkgScout)](https://github.com/TejasMate/PkgScout/releases)

PkgScout finds packages in [winget-pkgs](https://github.com/microsoft/winget-pkgs)
whose upstream project has a newer release, checks each one carefully, and
turns the safe ones into [komac](https://github.com/russellbanks/Komac)
update commands for you to review and submit.

## How it works

1. **Index**: reads the newest manifest of every package in a local winget-pkgs clone and finds its source (GitHub, GitLab, Gitea/Forgejo, SourceForge and more). Packages released on vendors' own websites follow source rules in `rules/` (JSON and YAML update files, web pages, redirects, Electron, Tauri and MSIX feeds).
2. **Sweep**: gets each repository's tags from public feeds (no API quota) and picks the right tag per package, learning each package's own tag pattern.
3. **Plan**: checks every candidate: release files, version style, file reachability and size, installer type, open or recent PRs, and who usually maintains the package.
4. **Apply**: runs komac for the planned updates, as a dry run unless you pass `--yes`, and records every result. An update that changes the installer type, architecture or scope is held for review; after a submission, your older open PRs for the package are closed.
5. **Dead URLs**: checks installer URLs of all winget-pkgs manifests over time and lists versions whose files have been gone for a month, with `komac remove` commands.

A GitHub Actions workflow runs the first three stages every 3 hours and
publishes the checked commands. It never submits pull requests; you do that
from your own machine after review.

Full details: [docs/how-it-works.md](docs/how-it-works.md).

## Quick start

Requirements: Rust (stable), git, a clone of winget-pkgs next to this folder
(`../winget-pkgs`), and komac for `apply`.

```powershell
cargo build --release
$tool = ".\target\release\pkgscout.exe"

& $tool sweep --output data/UpstreamNewer.csv       # no API quota
& $tool plan --csv data/UpstreamNewer.csv --urls      # needs GITHUB_TOKEN
& $tool apply                                         # dry run
& $tool apply --yes                                   # submit pull requests
& $tool apply --log                                   # what happened so far
```

Prebuilt Windows and Linux binaries are on the [releases page](https://github.com/TejasMate/PkgScout/releases).

## Development

```powershell
cargo test
cargo clippy --all-targets
# Replays on real winget-pkgs history (needs ../winget-pkgs):
cargo test --release -- --ignored history_replay yaml_vs_lines --nocapture
```

`offline_pipeline_from_manifests_to_plan` runs index, tag picking, the
debug CSV and the plan on a small generated winget-pkgs tree with no
network; it is part of `cargo test`.

See [CHANGELOG.md](CHANGELOG.md) for what changed in each release.

## License

PkgScout is licensed under the [GNU General Public License v3.0 or later](LICENSE).
