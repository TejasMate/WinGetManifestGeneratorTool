# WinGet Manifest Generator Tool

Finds WinGet packages whose upstream project has a newer release than
[winget-pkgs](https://github.com/microsoft/winget-pkgs), checks each one,
and turns the safe ones into [komac](https://github.com/russellbanks/Komac)
update commands.

The tool is written in Rust (`winget-tool`). The earlier Python version is
kept in [`legacy/python/`](legacy/python/) for reference; the first scripts
are in [`legacy/python-v0/`](legacy/python-v0/).

## How it works

| Stage | Command | Network | What it does |
|---|---|---|---|
| Index | `index` | none | Reads the newest installer manifest of every package in a local winget-pkgs clone (packages that left winget-pkgs are dropped) and finds its source (GitHub repo, GitLab, Gitea/Forgejo/Codeberg, Bitbucket, SourceForge, SourceHut, `latest.yml`). |
| Sweep | `sweep` | no API quota | Gets repository tags from the public releases feed (ETag cached) or `git ls-remote`. Repositories that released in the last 30 days are checked every 12 h, quieter ones daily or weekly, each with a fixed offset so the work spreads over runs. Picks a tag **per package**: prereleases, other components (`sdk-v5.0`), other major lines and other numbering schemes are rejected. Each package's own tag pattern is learned from all its WinGet versions (`v{V}`, `cli-v{V}`, `@scope/name@{V}`); a clear pattern decides which tags belong to the package, and a newer tag outside it goes to review. |
| Plan | `plan --urls` | GitHub API (open-PR list, batched release lookups, PR history) | Repository facts in batches of 50 (archived repos go to review; most-starred packages are checked first). When something needs checking, fetches all open winget-pkgs PRs once (duplicates are found locally; a run with nothing new makes no calls), GitHub releases in batches of 40 through GraphQL, and checks candidates in parallel (`plan.parallel`, GitHub calls stay paced). Final results (no matching files, review, tag without release) are kept until a new tag appears. Release files from GitHub, GitLab, Gitea/Forgejo/Codeberg or SourceForge, then the shared candidate check: version style (padded to WinGet's style when safe, else review), release flags (draft, prerelease, age), one-to-one match of the new release's files to the current installers, file check (fully uploaded, reachable, size close to the current file), installer type (first 2 MB of each new file; Inno → NSIS, MSI → EXE and the like go to review, `plan.type_check`), current-URL reuse, and the package's PR history: a PR for this version already exists, the last 3 updates all came from one other account (the publisher's bot or a maintainer; planned anyway after 72 h), or your own recent PRs were closed. Writes `komac_plan.json`, `komac_plan.txt`, `komac_plan_new.txt` / `.json` (new since the last run) and `komac_skipped.csv` (reason per package). Non-GitHub commands carry `--release-notes-url`. |
| Apply | `apply` | komac | Dry run unless `--yes`. Checks each item again right before komac runs, shows komac's output live, retries temporary failures (network, rate limit), and records every result in SQLite so a rerun resumes (`--only-failed` reruns just the failures, `--limit`, `--report <csv>`). `apply --status` shows what happened to submitted PRs (merged, closed, waiting on you, validation failed), the merge rate, and the labels most common on PRs that did not go through. `--only "Microsoft.*,Foo.Bar"` runs just those packages. |
| Debug | `debug-csv` | none | One CSV row per package with every stage's result, plus repository facts (archived, moved, stars). `--html <file>` also writes a searchable page of the same rows. See below. |
| Tags | `tags` | none (`git ls-remote`) | Every tag of every GitHub repository, kept in the database for learning tag patterns. Oldest first within `--budget-minutes` (default 10; about 1,000 repositories a minute), so a full pull spreads over a few runs and each repository is refreshed about weekly (`--max-age-days`). |
| Stats | `stats` | none | Counts and timings of the last sweeps and plans, to spot slowdowns and jumps. |

Other commands: `vanity` (same installer URL with different hashes across
versions; `--removal-plan <csv> --verify-live` keeps only old versions whose
shared file now matches the newest version), `recheck-plan`, `removal-script`, `health`, `probe <owner/repo>`,
`version-cmp <a> <b>`.

## Quick start

Requirements: Rust (stable), git, a clone of winget-pkgs next to this folder
(`../winget-pkgs`), and komac for `apply`.

```powershell
cargo build --release
$tool = ".\target\release\winget-tool.exe"

& $tool sweep --output data/UpstreamNewer.csv       # no API quota
& $tool plan --csv data/UpstreamNewer.csv --urls      # needs GITHUB_TOKEN
& $tool apply                                         # dry run
& $tool apply --yes                                   # submit pull requests
& $tool apply --log                                   # what happened so far
```

## Debug CSV

```powershell
& $tool debug-csv                       # writes data/debug_all_packages.csv
```

Every package in the index gets a row; nothing is filtered out. Each stage
only adds columns, so non-GitHub packages and packages that stopped early
are still there:

`PackageIdentifier, WinGetVersion, SourceType, GitHubRepo, ExtraSourceUrl,
PackagesInRepo, FetchSource, FetchError, CheckedAt, TagsKnown,
UpstreamLatestRaw, UpstreamTag, UpstreamVersion, Behind, TagFilter,
VanityUrl, PlanStatus, PlanDetail, Stage, Reason`

`Stage` is how far the package got (`index`, `fetch`, `up-to-date`,
`filtered`, `review`, `behind`, `deferred`, `plan-skipped`, `planned`, `skip-listed`) and `Reason` says why it
stopped there. It reads only the database from the last `sweep` and, if
present, `data/komac_plan.json` / `data/komac_skipped.csv`.

## Scheduled run (every 3 hours)

[`.github/workflows/komac-plan.yml`](.github/workflows/komac-plan.yml) runs
`sweep`, `plan --urls`, a komac dry run of the new commands, and
`debug-csv` every 3 hours on GitHub Actions. It **never submits pull
requests and never commits**: it publishes the checked komac commands on the
run page and as an artifact, and you run them from your own machine after
review.

- Releases younger than 24 hours wait, so publishers' own bots go first.
- komac (latest release, checksum-verified) dry-runs up to 15 new commands;
  failures are listed on the run page.
- One issue labelled `komac-commands` is updated every run, and a comment
  that mentions you is added when there are new commands, so GitHub
  notifies you. This is the workflow's only write permission.

The state database travels between runs in the Actions cache. Saved plan
results are reused for `recheck_hours` (default 24), so a run only checks new
candidates; `--max-checks` (500 per run, newest candidates first) spreads a large backlog over several
runs. Locally, the same reuse applies to `plan --urls`; `--force` checks
everything again. The run page shows the commands that are new since the
last run first.

Under `CI=true` (or with `--no-untracked`) the index skips the scan for
uncommitted manifests, which takes most of the listing time (about 1 s
instead of 24 s on a full clone).

## Configuration

Optional `winget-tool.toml` in the working folder (or `--config <file>`);
command-line flags win. See [`winget-tool.example.toml`](winget-tool.example.toml)
for every key, including the `[[skip]]` list (packages never to update, each with a reason): paths, the token variable name, the target repository, API
pacing, prerelease and PR-check switches, and the pause between submissions.

The GitHub token is read from the environment variable named by `token_env`
(default `GITHUB_TOKEN`); it is never stored in the config file.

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

## License

See [LICENSE](LICENSE).
