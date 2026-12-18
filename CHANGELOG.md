# Changelog

All notable changes to PkgScout are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/).

## [0.1.0] - 2026-12-18

First release of the Rust tool, renamed from WinGetManifestGeneratorTool.

### Added
- `index`, `sweep`, `plan`, `apply` pipeline: finds winget-pkgs packages
  whose upstream has a newer release and turns the safe ones into update
  commands.
- Sources: GitHub, GitLab, Gitea/Forgejo/Codeberg and SourceForge.
- Zero-quota sweep from public release feeds and `git ls-remote`, with
  recency-based rechecks spread over runs.
- Per-package tag picking, including learned tag patterns, suffix tags and
  version-line pinning.
- Candidate checks: version style, release flags and age, one-to-one file
  match, file reachability and size, installer type, open and merged PRs,
  maintainer detection, and a skip list.
- Batched GraphQL release lookups, a single open-PR list per run, and
  parallel checks with shared pacing.
- `apply --status` to follow submitted PRs; `debug-csv` with an HTML page;
  `stats`, `vanity`, `health` and `probe`.
- A 3-hourly GitHub Actions workflow that publishes checked update commands
  and never submits pull requests.
- Release workflow publishing Windows and Linux binaries.

### Changed
- License changed from MIT to GPL-3.0-or-later.

### Removed
- The earlier Python tool (`legacy/`); it remains in the git history.

[0.1.0]: https://github.com/TejasMate/PkgScout/releases/tag/v0.1.0
