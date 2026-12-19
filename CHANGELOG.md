# Changelog

All notable changes to PkgScout are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Fixed
- Avoided out-of-bounds panics in NSIS `SectionGet`/`SectionSet` debug logging on malformed entries.
- Stopped `RateLimit::new` from panicking when monotonic system uptime is shorter than the rate-limit delay.
- Replaced `.unwrap()` manifest assumptions in `update_version` with explicit errors.
- Routed engine status and PR creation messages to `stderr` so `apply --json` and `dead-urls --apply --json` keep `stdout` valid JSON.

## [0.1.0] - 2026-12-19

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
- `config show`: the settings in effect, where they came from, and whether a token is set.
- `config init`: writes a starter `pkgscout.toml`.
- `doctor`: one preflight before a batch run (git, winget-pkgs clone, database, token and scopes, fork and its sync status, REST and GraphQL rate limits; `--json` for CI).
- `[download]` settings `max_download_mb` and `download_timeout_secs` stop oversized or stalled installer downloads (defaults 4096 MB and 1800 s; 0 turns a limit off).
- Maintainer commands (`version-cmp`, `import-rules`, `tags`, `debug-csv`, `recheck-plan`,
  `removal-script`) are hidden from `--help`; they still work.
- `--version` shows the commit the binary was built from.
- A one-line notice when a newer release exists (interactive terminals only,
  once a day; `PKGSCOUT_NO_UPDATE_CHECK=1` turns it off).
- CI checks formatting; weekly dependency audit and monthly GitHub schema refresh workflows.

### Security
- A DNS resolver drops internal addresses from every lookup, so host names that resolve to loopback, the local network or a metadata service are refused, on the first request and after redirects (both HTTP clients).
- The first request to an internal IP address or `localhost` is refused, not only redirects; multicast, benchmarking, documentation, reserved and `192.0.0.0/24` ranges count as internal. All HTTP clients are built from one hardened builder.
- Files taken from one MSIX bundle share one size budget (`download.max_download_mb`), so many entries cannot together exceed it.
- Each release also carries a ready-to-use Homebrew formula (`pkgscout.rb`) with the real version and SHA-256 values.
- Download URLs are checked for internal addresses before any request, including the HTTP-to-HTTPS probe.
- Release archives carry build provenance attestations (`gh attestation verify`), next to the existing `.sha256` files.
- Redirects to loopback, private, link-local and shared-address IPs (and `localhost`) are refused, so a vendor URL cannot send a runner to a cloud metadata service. A host name that only resolves to an internal address is not caught.
- Files copied out of an archive (zip, MSIX bundle, Squirrel package) are capped at `download.max_download_mb`, so a hostile archive cannot fill the disk.
- The update notice keeps its cache in the user's own cache folder, not in the shared temporary folder.
- `apply` works in randomly named temporary folders created exclusively, not predictable paths.
- Two `unwrap` calls on caller invariants (zip prompt, downloader) return errors instead.

### Fixed
- Installer analysis no longer reserves memory a file's header asks for: a crafted Advanced Installer, NSIS or PE file could make the tool try to allocate tens of gigabytes and abort. Sizes read from a file now grow with the data that arrives, and files over the archive limit are refused.
- Tags with a dash (such as `v0.2.0-rc.1`) are published as pre-releases.
- `update --no-download` writes installer hashes in upper case, as the download path does.
- A failed extra-source probe is no longer cached as "no answer"; it is tried again next run.
- `sweep --vanity-csv` is ignored when its `.prov.json` names another winget-pkgs commit.
- `health` says to run `index` when the database does not exist.
- Output files are written to a temp file and renamed; feed retries honour `Retry-After`.
- Errors from engine commands print as one readable line instead of a blank `Error:` with the message indented below.
- `update` with fewer `--urls` than the previous version had installer URLs fails with a clear error instead of silently dropping installers.
- On Linux and macOS a timed-out child process now takes its whole process group down with it.
- CI workflow token is limited to `contents: read`, and CI also runs on macOS.

### Changed
- Installer analysis lives in its own workspace crate, `crates/analysis`, so it builds and caches separately. Run `cargo test --workspace` and `cargo clippy --workspace` to cover both crates.
- License changed from MIT to GPL-3.0-or-later.

### Removed
- The earlier Python tool (`legacy/`); it remains in the git history.

[0.1.0]: https://github.com/TejasMate/PkgScout/releases/tag/v0.1.0
