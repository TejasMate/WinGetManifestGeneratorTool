# How PkgScout works

The details behind the [README](../README.md): every stage, the debug CSV, the scheduled run and configuration.

## Stages

| Stage | Command | Network | What it does |
|---|---|---|---|
| Index | `index` | none | Reads the newest installer manifest of every package in a local winget-pkgs clone (packages that left winget-pkgs are dropped) and finds its source (GitHub repo, GitLab, Gitea/Forgejo/Codeberg, Bitbucket, SourceForge, SourceHut, `latest.yml`). |
| Sweep | `sweep` | no API quota | Gets repository tags from the public releases feed (ETag cached) or `git ls-remote`. Repositories that released in the last 30 days are checked every 12 h, quieter ones daily or weekly, each with a fixed offset so the work spreads over runs. Picks a tag **per package**: prereleases, other components (`sdk-v5.0`), other major lines and other numbering schemes are rejected. Each package's own tag pattern is learned from all its WinGet versions (`v{V}`, `cli-v{V}`, `@scope/name@{V}`); a clear pattern decides which tags belong to the package, and a newer tag outside it goes to review. |
| Plan | `plan --urls` | GitHub API (open-PR list, batched release lookups, PR history) | Repository facts in batches of 50 (archived repos go to review; most-starred packages are checked first). When something needs checking, fetches all open winget-pkgs PRs once (duplicates are found locally; a run with nothing new makes no calls), GitHub releases in batches of 40 through GraphQL, and checks candidates in parallel (`plan.parallel`, GitHub calls stay paced). Final results (no matching files, review, tag without release) are kept until a new tag appears. Release files from GitHub, GitLab, Gitea/Forgejo/Codeberg or SourceForge, then the shared candidate check: version style (padded to WinGet's style when safe, else review), release flags (draft, prerelease, age), one-to-one match of the new release's files to the current installers, file check (fully uploaded, reachable, size close to the current file), installer type (first 2 MB of each new file; Inno → NSIS, MSI → EXE and the like go to review, `plan.type_check`), current-URL reuse, and the package's PR history: a PR for this version already exists, the last 3 updates all came from one other account (the publisher's bot or a maintainer; planned anyway after 72 h), or your own recent PRs were closed. Writes `plan.json`, `plan.txt`, `plan_new.txt` / `.json` (new since the last run) and `skipped.csv` (reason per package). Non-GitHub commands carry `--release-notes-url`. |
| Apply | `apply` | built-in manifest engine | Dry run unless `--yes`. Checks each item again right before running. First writes the manifests to a temporary folder; when the new installer manifest has another installer type, architecture or scope than the current one, the item is held as `review` and nothing is submitted. Otherwise submits that update directly via GitHub GraphQL (installers are downloaded once), and your older open PRs for the package are closed with a comment pointing at the new one (`apply.close_superseded`, needs `my_login`). Retries temporary failures (network, rate limit), and records every result in SQLite so a rerun resumes (`--only-failed` reruns just the failures, `--limit`, `--report <csv>`). `apply --status` shows what happened to submitted PRs (merged, closed, waiting on you, validation failed), the merge rate, and the labels most common on PRs that did not go through. `--only "Microsoft.*,Foo.Bar"` runs just those packages. |
| Debug | `debug-csv` | none | One CSV row per package with every stage's result, plus repository facts (archived, moved, stars). `--html <file>` also writes a searchable page of the same rows. See below. |
| Tags | `tags` | none (`git ls-remote`) | Every tag of every GitHub repository, kept in the database for learning tag patterns. Oldest first within `--budget-minutes` (default 10; about 1,000 repositories a minute), so a full pull spreads over a few runs and each repository is refreshed about weekly (`--max-age-days`). |
| Stats | `stats` | none | Counts and timings of the last sweeps and plans, to spot slowdowns and jumps. |
| Dead URLs | `dead-urls` | none (plain HTTP to every host) | Checks the installer URLs of every manifest in winget-pkgs, not only GitHub ones, a share per run (`--max-urls`, `--minutes`); each distinct URL once, however many versions or packages share it. HEAD, then a one-byte GET when HEAD is refused; at most 4 requests to one host at a time. A URL is reported only after it failed from day 1 to day 31 on at least 4 different days with no success in between (`dead_urls.fail_days`, `min_failed_days`). **dead**: every failure was proof (404, 410, unknown domain) — versions whose URLs are all dead get a `pkgscout remove` command in `dead_remove_commands.txt`, and `whole_package` marks packages with no working version left. **failing**: failed throughout but at least once for a reason that is not proof (timeout, 5xx, 403) — listed in `dead_versions.csv` for a look, no command. Failing URLs are rechecked daily, working ones every 14 days (winget-pkgs has about 360,000 distinct installer URLs). Never submits. |

## Coverage: packages nobody else updates

`coverage` reads the target repository's merged PRs of the last 120 days
(kept in the database, fetched incrementally) and sorts every package:

- **automated**: an automated account updated it. An account counts as
  automated with 100+ merged PRs across 30+ packages in the window
  (`coverage.automated_prs`, `automated_packages`), or `bot` in its name.
- **people**: only other accounts (publishers, maintainers) updated it.
- **none**: nobody updated it. Your own account never counts.

The plan checks `none` first, then `people`, then `automated`, so the
updates nobody else will send go out first. `data/coverage.csv` lists every
package with its class and source (GitHub, a rule, another forge, or a
website without a source yet: the next rules to write).

## Website sources (rules)

About half of all winget-pkgs packages are released on vendors' own
websites, not on a Git host. For these, `rules/*.toml` holds one rule per
package that says where the newest version is published:

| kind | reads |
|---|---|
| `json`, `yaml` | an update document; `path` (`a.b.0.c`) gives the version |
| `page` | a web page; `regex` finds the version |
| `sort` | a web page; the highest of all `regex` matches |
| `redirect` | where a "latest" link redirects; `regex` finds the version in it |
| `electron` | an electron-builder `latest.yml` |
| `tauri` | a Tauri updater JSON |
| `appinstaller` | an App Installer XML (MSIX) |
| `todesktop` | a ToDesktop `td-latest.json` (`app_id`) |
| `msdownload` | a Microsoft Download Center page (`ms_id`) |

`installers` lists URL templates with `{version}`, `{packageVersion}`,
`{captures.name}` (a named regex group), `{data.a.b}` (a value of the JSON
or YAML document) and `{version|from|to}` (replace text in the value).
`version = "{version}.0"` builds the WinGet version from the found one;
`version_remove = "esr"` cuts text out of it. Without templates, the URLs
the source lists are used.

```toml
[[rule]]
id = "Vendor.App"
kind = "json"
url = "https://updates.example.com/stable/latest.json"
path = "version"
installers = ["https://dl.example.com/v{version}/App-{version}-x64.msi"]
```

A rule only says where to look. The found version and files then go through
every check a GitHub release goes through: version style, file check
(reachable, size), installer type, PR history and duplicates, and the
installer shape in `apply`. New files are paired with the current
installers by their whole URL apart from the version, so installers with
the same file name in different folders stay apart.

- `import-rules <folders>...` converts package definitions written as JSON
  files or TypeScript `defineShard({...})` files into `rules/imported.toml`
  (regenerated on each import; put your own rules in another file, later
  file names win).
- `rules-check [--files] [--only <ids>]` asks every rule once and writes
  `data/rules_check.csv`: found version, WinGet version, and whether it is
  newer, the same, failed, or names files that do not exist.

Other commands: `vanity` (same installer URL with different hashes across
versions; `--removal-plan <csv>` downloads each shared file and keeps only old
versions whose file now matches the newest version; `--skip-live-check` skips
that check, and `--live-limit N` checks only the first N rows), `recheck-plan`, `removal-script`, `health`, `config show` (the settings in effect and where they came from; never prints the token), `config init` (writes a starter pkgscout.toml), `doctor` (preflight before a batch run), `probe <owner/repo>`,
`version-cmp <a> <b>`.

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
present, `data/plan.json` / `data/skipped.csv`.

## Scheduled run (every 3 hours)

[`.github/workflows/plan.yml`](../.github/workflows/plan.yml) runs
`sweep`, `plan --urls`, a dry run of the new commands, and
`debug-csv` every 3 hours on GitHub Actions. It **never submits pull
requests and never commits**: it publishes the checked update commands on the
run page and as an artifact, and you run them from your own machine after
review.

- Releases younger than 24 hours wait, so publishers' own bots go first.
- Built-in manifest engine dry-runs up to 15 new commands;
  failures are listed on the run page.
- One issue labelled `plan-commands` is updated every run, and a comment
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

Optional `pkgscout.toml` in the working folder (or `--config <file>`);
command-line flags win. See [`pkgscout.example.toml`](../pkgscout.example.toml)
for every key, including the `[[skip]]` list (packages never to update, each with a reason): paths, the token variable name, the target repository, API
pacing, prerelease and PR-check switches, and the pause between submissions.

The GitHub token is read from the environment variable named by `token_env`
(default `GITHUB_TOKEN`); it is never stored in the config file.

