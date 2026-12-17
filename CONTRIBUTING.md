# Contributing

Thanks for helping. This file covers the Rust tool (`winget-tool`) at the
top level of the repository. The Python code in `legacy/` is kept for
reference only; please do not send changes for it.

## Setup

Requirements:

- Rust, stable toolchain (`rustup`), with `clippy`
- git
- A clone of [winget-pkgs](https://github.com/microsoft/winget-pkgs) next to
  this folder (`../winget-pkgs`), for anything that reads manifests
- [komac](https://github.com/russellbanks/Komac), only to try `apply`

```powershell
cargo build
cargo test
```

Optional settings go in `winget-tool.toml` (see `winget-tool.example.toml`);
the file is ignored by git. The GitHub token is read from the environment
variable named by `token_env` (default `GITHUB_TOKEN`) and never stored.

## Where things live

| File | What it does |
|---|---|
| `src/main.rs` | Command-line interface and the `index`, `sweep`, `vanity` flows |
| `src/index.rs`, `src/filelist.rs` | Find every package's newest installer manifest |
| `src/manifest.rs` | Read installer manifests (YAML) |
| `src/fetch.rs`, `src/extra_sources.rs` | Upstream tags: GitHub feed and git tags, other hosts |
| `src/tagpick.rs`, `src/version.rs` | Choose a tag per package; WinGet version order and style |
| `src/candidate.rs` | The shared checks every planned update must pass |
| `src/assets.rs`, `src/filecheck.rs` | Match new release files to current installers; check them |
| `src/komac.rs`, `src/applyrun.rs` | Build the plan; run komac with a run log |
| `src/prcheck.rs` | Search winget-pkgs for existing pull requests |
| `src/debugcsv.rs` | One-row-per-package debug CSV |
| `src/state.rs`, `src/config.rs` | SQLite state; settings file |

## Rules for changes

These come from the project's own history: the 2025 Python rewrite grew to
18,000 lines that never ran end to end, with a CI pointing at a folder that
no longer existed.

1. **Run it on real data before it lands.** Unit tests are not enough for
   anything that reads manifests or talks to GitHub. Use the replays:
   ```powershell
   cargo test --release -- --ignored history_replay yaml_vs_lines --nocapture
   ```
   and a small `sweep --repos ...` / `plan --urls` on a copy of your database.
2. **CI must pass**: build, tests and `cargo clippy --all-targets -- -D warnings`
   on Windows and Linux. Look at the run after you push.
3. **One copy of each piece of logic.** Change it in place; do not keep
   `_old` or `_new` copies.
4. **Failures stay visible.** A check that cannot run skips the package with
   a written reason. It never quietly means "no PR" or "up to date".
5. **Nothing submits on its own.** Scheduled runs produce commands and
   files; pull requests are opened by a person with `apply --yes`.
6. **Results are files or artifacts, not commits.**
7. **Docs describe what exists and works**, nothing planned or partial.

## Tests

- Put unit tests next to the code (`#[cfg(test)] mod tests`).
- Tests that need the network or the winget-pkgs clone are `#[ignore]`;
  name them `live_*` or describe the replay.
- A bug fix comes with a test that fails without it.

## Commits and pull requests

- Small, focused commits with a subject that says what changed, for example
  `Skip uncommitted-file scan when the clone is fresh`.
- The body explains why, and what was checked (tests, replay numbers).
- Commits list human authors only; do not add tool-generated trailers.
- Open pull requests against `main`. Describe the change, how you tested
  it, and anything you could not test.

## Reporting problems

Open an issue with the command you ran, the package identifier, what you
expected and what happened. A row from `debug-csv` (`Stage` and `Reason`)
usually shows where a package stopped. For security issues, see
[SECURITY.md](SECURITY.md).
