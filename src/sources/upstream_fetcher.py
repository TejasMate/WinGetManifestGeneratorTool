"""Zero-quota upstream release fetcher.

Determines which packages in a local ``winget-pkgs`` clone are behind their
GitHub upstream without spending a single unit of REST API quota:

* ``https://github.com/{owner}/{repo}/releases.atom`` - the public Atom feed
  served by github.com (not api.github.com), so it never touches the 5,000/hr
  primary limit. Returns the most recent releases, which filters out bare tags.
* ``git ls-remote --tags --refs`` - the git protocol, also unmetered. Used for
  repositories that publish tags but no releases, or whose feed is unavailable.

The package index (which ids exist, their newest local version, and which GitHub
repository hosts their installers) is cached in SQLite, so only the first run
pays the ~50s manifest walk. Use ``--packages`` or ``--repos`` to touch a
handful of identifiers while developing, or ``--rebuild-index`` after pulling
new manifests.

Output is restricted to packages whose upstream version sorts strictly higher
than the version currently published in the local clone, using WinGet's own
version ordering (see ``utils/version_compare.py``).

Usage::

    # fast loop: three packages only, index loaded from cache
    python -m src.sources.upstream_fetcher --packages Publisher.App,Publisher.Other
    python -m src.sources.upstream_fetcher --repos owner/repo,owner/other

    # full sweep
    python -m src.sources.upstream_fetcher --repo-root ../winget-pkgs
"""

from __future__ import annotations

import argparse
import concurrent.futures
import csv
import hashlib
import json
import logging
import os
import re
import sqlite3
import subprocess
import sys
import threading
import time
import xml.etree.ElementTree as ET
from dataclasses import dataclass, field
from datetime import datetime, timezone
from pathlib import Path
from typing import Dict, Iterable, List, Optional, Sequence, Tuple

try:
    from utils.version_compare import compare_versions, is_newer, max_version
except ImportError:  # direct script execution
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
    from utils.version_compare import compare_versions, is_newer, max_version

try:
    import requests
except ImportError:  # pragma: no cover - requests is a project dependency
    requests = None

LOG = logging.getLogger("upstream_fetcher")

ATOM_URL = "https://github.com/{repo}/releases.atom"
GITHUB_REPO_RE = re.compile(
    r"https?://(?:www\.)?github\.com/([A-Za-z0-9][A-Za-z0-9._-]*)/([A-Za-z0-9._-]+)"
)
ATOM_NS = {"atom": "http://www.w3.org/2005/Atom"}

# Path segments that appear on github.com but are not repositories.
RESERVED_OWNERS = {
    "orgs", "sponsors", "features", "about", "pricing", "login", "marketplace",
    "topics", "collections", "settings", "notifications", "apps", "explore",
}

_thread_local = threading.local()


def _session():
    """One requests session per worker thread."""

    if requests is None:
        raise RuntimeError("requests is required for the Atom feed fetcher")
    session = getattr(_thread_local, "session", None)
    if session is None:
        session = requests.Session()
        session.headers.update(
            {
                "User-Agent": "winget-manifest-generator/upstream-fetcher",
                "Accept": "application/atom+xml, application/xml;q=0.9, */*;q=0.8",
            }
        )
        _thread_local.session = session
    return session


def _utc_now() -> str:
    return datetime.now(timezone.utc).isoformat(timespec="seconds")


# --------------------------------------------------------------------------- #
# Local index
# --------------------------------------------------------------------------- #


@dataclass
class PackageRef:
    package_id: str
    winget_version: str
    manifest_path: Path
    repo: str = ""


def _strip_repo_suffix(url: str) -> str:
    return url.split("?", 1)[0].split("#", 1)[0].rstrip("/")


def extract_github_repo(manifest_text: str) -> str:
    """Return the ``owner/repo`` that actually hosts the installers.

    Only ``InstallerUrl``/``InstallerUrls`` lines are considered, so a
    ``PublisherUrl`` or a release-note link cannot misattribute the package to
    an unrelated repository. Falls back to the whole manifest when the
    installer itself is not hosted on GitHub. Returns ``""`` when nothing matches.
    """

    installer_matches: List[re.Match] = []
    for line in manifest_text.splitlines():
        if "InstallerUrl" in line:
            installer_matches.extend(GITHUB_REPO_RE.finditer(line))

    for match in installer_matches or list(GITHUB_REPO_RE.finditer(manifest_text)):
        owner, repo = match.group(1), match.group(2)
        if owner.lower() in RESERVED_OWNERS:
            continue
        repo = _strip_repo_suffix(repo)
        if repo.endswith(".git"):
            repo = repo[: -len(".git")]
        if owner and repo:
            return f"{owner}/{repo}".lower()
    return ""


def scan_manifests(manifests_root: Path) -> Dict[str, PackageRef]:
    """Walk the clone and resolve the newest version plus GitHub repo per id.

    Package identifiers come from the manifest filename and versions from the
    version directory, so only one file per package is opened (the newest one)
    to locate its repository. Costs roughly 50s on the full clone; the result is
    cached by :func:`load_index`.
    """

    newest: Dict[str, Tuple[str, Path]] = {}
    scanned = 0

    for dirpath, _dirnames, filenames in os.walk(manifests_root):
        for filename in filenames:
            if not filename.endswith(".installer.yaml"):
                continue
            scanned += 1
            package_id = filename[: -len(".installer.yaml")]
            version = Path(dirpath).name
            current = newest.get(package_id)
            if current is None or compare_versions(version, current[0]) > 0:
                newest[package_id] = (version, Path(dirpath) / filename)

    index: Dict[str, PackageRef] = {}
    for package_id, (version, path) in newest.items():
        try:
            text = path.read_text(encoding="utf-8", errors="replace")
        except OSError as exc:
            LOG.debug("Cannot read %s: %s", path, exc)
            text = ""
        index[package_id] = PackageRef(package_id, version, path, extract_github_repo(text))

    LOG.info("Indexed %s installer manifests into %s packages", scanned, len(index))
    return index


def load_index(db: "StateDB", manifests_root: Path, rebuild: bool = False) -> Dict[str, PackageRef]:
    """Return the package index, from SQLite unless a rebuild is requested."""

    if not rebuild:
        cached = db.load_index()
        if cached:
            LOG.info("Package index loaded from cache: %s packages", len(cached))
            return cached
    index = scan_manifests(manifests_root)
    db.save_index(index)
    return index


def group_by_repo(index: Dict[str, PackageRef]) -> Dict[str, List[PackageRef]]:
    grouped: Dict[str, List[PackageRef]] = {}
    for ref in index.values():
        if ref.repo:
            grouped.setdefault(ref.repo, []).append(ref)
    return grouped


def apply_filters(
    index: Dict[str, PackageRef],
    packages: Optional[Sequence[str]],
    repos: Optional[Sequence[str]],
) -> Dict[str, PackageRef]:
    """Narrow the index to the ids/repos named on the command line."""

    selected = index
    if packages:
        wanted = {p.strip().lower() for p in packages if p.strip()}
        selected = {
            package_id: ref
            for package_id, ref in selected.items()
            if package_id.lower() in wanted
        }
        missing = wanted - {package_id.lower() for package_id in selected}
        if missing:
            LOG.warning("Not found in the local clone: %s", ", ".join(sorted(missing)))

    if repos:
        wanted_repos = {r.strip().lower() for r in repos if r.strip()}
        selected = {pid: ref for pid, ref in selected.items() if ref.repo in wanted_repos}
        present = {ref.repo for ref in selected.values()}
        missing = wanted_repos - present
        if missing:
            LOG.warning("No packages found for: %s", ", ".join(sorted(missing)))

    return selected


# --------------------------------------------------------------------------- #
# Fetchers (both unmetered)
# --------------------------------------------------------------------------- #


def parse_atom_versions(xml_text: str) -> List[str]:
    """Extract version candidates from a releases Atom feed."""

    try:
        root = ET.fromstring(xml_text)
    except ET.ParseError:
        return []

    versions: List[str] = []
    for entry in root.findall("atom:entry", ATOM_NS):
        link = entry.find("atom:link", ATOM_NS)
        href = link.get("href", "") if link is not None else ""
        if "/releases/tag/" in href:
            tag = href.rsplit("/releases/tag/", 1)[-1]
            tag = _strip_repo_suffix(tag).replace("%2B", "+")
            if tag:
                versions.append(tag)
                continue
        title = entry.findtext("atom:title", default="", namespaces=ATOM_NS).strip()
        if title:
            versions.append(title)
    return versions


def fetch_atom(repo: str, etag: Optional[str], timeout: float = 20.0) -> Tuple[str, List[str], Optional[str], Optional[str]]:
    """Fetch a repository's release feed.

    Returns ``(status, versions, new_etag, error)`` where status is one of
    ``ok``, ``not_modified``, ``missing`` (404) or ``error``.
    """

    url = ATOM_URL.format(repo=repo)
    headers = {"If-None-Match": etag} if etag else {}
    last_error: Optional[str] = None

    for attempt in range(3):
        try:
            response = _session().get(url, headers=headers, timeout=timeout)
        except Exception as exc:  # noqa: BLE001 - network errors are expected
            last_error = f"{type(exc).__name__}: {exc}"
            time.sleep(1 + attempt * 2)
            continue

        if response.status_code == 304:
            return "not_modified", [], etag, None
        if response.status_code == 404:
            return "missing", [], None, "404"
        if response.status_code in (403, 429) or response.status_code >= 500:
            last_error = f"HTTP {response.status_code}"
            time.sleep(1 + attempt * 2)
            continue
        if response.status_code != 200:
            return "error", [], None, f"HTTP {response.status_code}"

        return "ok", parse_atom_versions(response.text), response.headers.get("ETag"), None

    return "error", [], None, last_error


def fetch_tags(repo: str, timeout: float = 30.0) -> Tuple[List[str], Optional[str]]:
    """List tags via the git protocol (no REST quota, no auth)."""

    try:
        completed = subprocess.run(
            ["git", "ls-remote", "--tags", "--refs", f"https://github.com/{repo}"],
            capture_output=True,
            text=True,
            timeout=timeout,
        )
    except (subprocess.SubprocessError, OSError) as exc:
        return [], f"{type(exc).__name__}: {exc}"

    if completed.returncode != 0:
        message = (completed.stderr or "").strip().splitlines()
        return [], message[-1] if message else f"git exit {completed.returncode}"

    tags: List[str] = []
    for line in completed.stdout.splitlines():
        parts = line.split("\t")
        if len(parts) != 2:
            continue
        ref = parts[1]
        if not ref.startswith("refs/tags/"):
            continue
        tag = ref[len("refs/tags/"):].replace("%2B", "+")
        if any(char.isdigit() for char in tag):
            tags.append(tag)
    return tags, None


@dataclass
class FetchResult:
    repo: str
    upstream: Optional[str] = None
    source: str = "none"
    etag: Optional[str] = None
    digest: Optional[str] = None
    error: Optional[str] = None
    checked_at: str = field(default_factory=_utc_now)


def fetch_repo(
    repo: str,
    etag: Optional[str] = None,
    prefer_atom: bool = True,
    cached_upstream: Optional[str] = None,
) -> FetchResult:
    """Resolve the newest upstream version for one repository."""

    if prefer_atom:
        status, versions, new_etag, error = fetch_atom(repo, etag)
        if status == "not_modified":
            if cached_upstream:
                return FetchResult(
                    repo=repo,
                    upstream=cached_upstream,
                    source="atom-cached",
                    etag=etag,
                )
            # 304 but no version on record (fresh state): revalidate without the
            # ETag so the feed body is returned and its versions can be parsed.
            status, versions, new_etag, error = fetch_atom(repo, None)
        if status == "not_modified":
            return FetchResult(repo=repo, source="atom-cached", etag=etag)
        if versions:
            best = max_version(versions)
            if best:
                return FetchResult(
                    repo=repo,
                    upstream=best,
                    source="atom",
                    etag=new_etag,
                    digest=_digest(versions),
                )
        if status == "missing" or not versions:
            tags, tag_error = fetch_tags(repo)
            if tags:
                best = max_version(tags)
                if best:
                    return FetchResult(
                        repo=repo,
                        upstream=best,
                        source="tags",
                        etag=new_etag,
                        digest=_digest(tags),
                    )
            return FetchResult(
                repo=repo,
                source="none",
                etag=new_etag,
                error=tag_error or error or "no releases or tags",
            )
        return FetchResult(repo=repo, source="none", etag=new_etag, error=error)

    tags, error = fetch_tags(repo)
    if tags:
        best = max_version(tags)
        if best:
            return FetchResult(repo=repo, upstream=best, source="tags", digest=_digest(tags))
    return FetchResult(repo=repo, source="none", error=error or "no tags")


def _digest(versions: Sequence[str]) -> str:
    joined = "\n".join(sorted(versions, key=str))
    return hashlib.sha256(joined.encode("utf-8")).hexdigest()


# --------------------------------------------------------------------------- #
# State
# --------------------------------------------------------------------------- #


SCHEMA = """
CREATE TABLE IF NOT EXISTS repos (
    repo           TEXT PRIMARY KEY,
    upstream       TEXT,
    source         TEXT,
    etag           TEXT,
    digest         TEXT,
    error          TEXT,
    checked_at     TEXT,
    checked_epoch  REAL
);
CREATE TABLE IF NOT EXISTS emissions (
    package_id       TEXT,
    repo             TEXT,
    winget_version   TEXT,
    upstream_version TEXT,
    detected_at      TEXT,
    PRIMARY KEY (package_id, winget_version, upstream_version)
);
CREATE TABLE IF NOT EXISTS package_index (
    package_id     TEXT PRIMARY KEY,
    winget_version TEXT,
    github_repo    TEXT,
    manifest_path  TEXT
);
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT
);
"""


class StateDB:
    def __init__(self, path: Path) -> None:
        path.parent.mkdir(parents=True, exist_ok=True)
        self.connection = sqlite3.connect(str(path), timeout=30.0)
        self.connection.execute("PRAGMA journal_mode=WAL")
        self.connection.execute("PRAGMA busy_timeout=30000")
        self.connection.executescript(SCHEMA)
        self.connection.commit()

    # -- repository state -------------------------------------------------- #

    def repo_rows(self) -> Dict[str, Tuple[Optional[str], Optional[str], float]]:
        cursor = self.connection.execute(
            "SELECT repo, upstream, etag, checked_epoch FROM repos"
        )
        return {
            repo: (upstream, etag, checked_epoch or 0.0)
            for repo, upstream, etag, checked_epoch in cursor
        }

    def record(self, result: FetchResult) -> None:
        self.connection.execute(
            """
            INSERT INTO repos (repo, upstream, source, etag, digest, error, checked_at, checked_epoch)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(repo) DO UPDATE SET
                upstream=excluded.upstream,
                source=excluded.source,
                etag=excluded.etag,
                digest=excluded.digest,
                error=excluded.error,
                checked_at=excluded.checked_at,
                checked_epoch=excluded.checked_epoch
            """,
            (
                result.repo,
                result.upstream,
                result.source,
                result.etag,
                result.digest,
                result.error,
                result.checked_at,
                time.time(),
            ),
        )

    def record_emissions(self, rows: Iterable[Tuple[str, str, str, str]]) -> int:
        inserted = 0
        for row in rows:
            cursor = self.connection.execute(
                "INSERT OR IGNORE INTO emissions "
                "(package_id, repo, winget_version, upstream_version, detected_at) "
                "VALUES (?, ?, ?, ?, ?)",
                (*row, _utc_now()),
            )
            inserted += cursor.rowcount
        return inserted

    # -- index cache ------------------------------------------------------- #

    def load_index(self) -> Dict[str, PackageRef]:
        cursor = self.connection.execute(
            "SELECT package_id, winget_version, github_repo, manifest_path FROM package_index"
        )
        return {
            package_id: PackageRef(package_id, version, Path(path), repo or "")
            for package_id, version, repo, path in cursor
        }

    def save_index(self, index: Dict[str, PackageRef]) -> None:
        self.connection.executemany(
            "INSERT OR REPLACE INTO package_index "
            "(package_id, winget_version, github_repo, manifest_path) VALUES (?, ?, ?, ?)",
            (
                (ref.package_id, ref.winget_version, ref.repo, str(ref.manifest_path))
                for ref in index.values()
            ),
        )
        self.connection.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('index_built_at', ?)",
            (_utc_now(),),
        )
        self.connection.commit()

    def commit(self) -> None:
        self.connection.commit()

    def close(self) -> None:
        self.connection.close()


# --------------------------------------------------------------------------- #
# Pipeline
# --------------------------------------------------------------------------- #


def resolve_repo_root(explicit: Optional[str]) -> Path:
    candidates: List[Path] = []
    if explicit:
        candidates.append(Path(explicit))
    here = Path(__file__).resolve()
    candidates.extend(
        [
            Path.cwd() / "winget-pkgs",
            Path.cwd().parent / "winget-pkgs",
            here.parents[2] / "winget-pkgs",
            here.parents[3] / "winget-pkgs",
        ]
    )
    for candidate in candidates:
        if (candidate / "manifests").is_dir():
            return candidate.resolve()
    raise SystemExit(
        "Could not locate a winget-pkgs clone; pass --repo-root explicitly "
        f"(tried: {', '.join(str(c) for c in candidates)})"
    )


def sweep(
    grouped: Dict[str, List[PackageRef]],
    db: StateDB,
    workers: int,
    ttl_hours: float,
    force: bool,
    limit: Optional[int],
    prefer_atom: bool,
) -> Tuple[Dict[str, FetchResult], Dict[str, int]]:
    known = db.repo_rows()
    now = time.time()
    due: List[Tuple[str, Optional[str]]] = []

    for repo in sorted(grouped):
        upstream, etag, checked_epoch = known.get(repo, (None, None, 0.0))
        fresh = (now - checked_epoch) < ttl_hours * 3600
        if fresh and upstream and not force:
            continue
        due.append((repo, etag))

    if limit:
        due = due[:limit]

    LOG.info(
        "Sweeping %s repositories (%s skipped inside %.1fh TTL)",
        len(due),
        len(grouped) - len(due),
        ttl_hours,
    )

    results: Dict[str, FetchResult] = {}
    stats = {"atom": 0, "atom-cached": 0, "tags": 0, "none": 0, "error": 0}
    started = time.time()

    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, workers)) as pool:
        futures = {
            pool.submit(
                fetch_repo, repo, etag, prefer_atom, known.get(repo, (None, None, 0.0))[0]
            ): repo
            for repo, etag in due
        }
        for index, future in enumerate(concurrent.futures.as_completed(futures), 1):
            repo = futures[future]
            try:
                result = future.result()
            except Exception as exc:  # noqa: BLE001 - one repo must not kill the sweep
                result = FetchResult(repo=repo, error=f"{type(exc).__name__}: {exc}")
            # A 304 means "unchanged", not "unknown": keep the version resolved
            # by an earlier run, otherwise every cached repo would look
            # release-less and no staleness would ever be reported.
            if result.upstream is None and result.source == "atom-cached":
                result.upstream = known.get(repo, (None, None, 0.0))[0]

            results[repo] = result
            stats[result.source] = stats.get(result.source, 0) + 1
            if result.error:
                stats["error"] += 1
            db.record(result)
            if index % 250 == 0:
                db.commit()
                LOG.info("  %s/%s repositories checked", index, len(due))

    db.commit()
    stats["fetch_seconds"] = int(time.time() - started)

    # Reuse previously resolved upstreams for repositories skipped by the TTL.
    for repo in grouped:
        if repo in results:
            continue
        upstream, etag, _ = known.get(repo, (None, None, 0.0))
        if upstream:
            results[repo] = FetchResult(repo=repo, upstream=upstream, source="cached", etag=etag)

    return results, stats


def collect_newer(
    grouped: Dict[str, List[PackageRef]], results: Dict[str, FetchResult]
) -> List[Dict[str, str]]:
    rows: List[Dict[str, str]] = []
    for repo, packages in grouped.items():
        result = results.get(repo)
        if not result or not result.upstream:
            continue
        for ref in packages:
            if is_newer(result.upstream, ref.winget_version):
                rows.append(
                    {
                        "PackageIdentifier": ref.package_id,
                        "GitHubRepo": repo,
                        "WinGetVersion": ref.winget_version,
                        "UpstreamVersion": result.upstream,
                        "DetectionSource": result.source,
                        "CheckedAt": result.checked_at,
                    }
                )
    rows.sort(key=lambda row: (row["GitHubRepo"], row["PackageIdentifier"]))
    return rows


def write_outputs(rows: List[Dict[str, str]], output_dir: Path) -> Tuple[Path, Path]:
    output_dir.mkdir(parents=True, exist_ok=True)
    csv_path = output_dir / "UpstreamNewer.csv"
    jsonl_path = output_dir / "UpstreamNewer.jsonl"

    fieldnames = [
        "PackageIdentifier",
        "GitHubRepo",
        "WinGetVersion",
        "UpstreamVersion",
        "DetectionSource",
        "CheckedAt",
    ]
    with csv_path.open("w", encoding="utf-8", newline="") as handle:
        writer = csv.DictWriter(handle, fieldnames=fieldnames)
        writer.writeheader()
        writer.writerows(rows)

    with jsonl_path.open("w", encoding="utf-8") as handle:
        for row in rows:
            handle.write(json.dumps(row, ensure_ascii=False) + "\n")

    return csv_path, jsonl_path


def parse_args(argv: Optional[Sequence[str]] = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Zero-quota sweep of GitHub upstream versions for winget-pkgs."
    )
    parser.add_argument("--repo-root", help="path to the winget-pkgs clone")
    parser.add_argument("--db", default="data/upstream_state.db", help="SQLite state file")
    parser.add_argument("--out", default="data", help="directory for result files")
    parser.add_argument(
        "--workers",
        type=int,
        default=8,
        help="concurrent fetchers (higher values get feed requests throttled)",
    )
    parser.add_argument(
        "--packages",
        help="comma-separated package identifiers to check (fast test loop)",
    )
    parser.add_argument(
        "--repos",
        help="comma-separated owner/repo values to check (fast test loop)",
    )
    parser.add_argument(
        "--rebuild-index",
        action="store_true",
        help="rescan the manifests directory instead of using the cached index",
    )
    parser.add_argument(
        "--ttl-hours",
        type=float,
        default=12.0,
        help="skip repositories checked more recently than this (0 = never skip)",
    )
    parser.add_argument("--force", action="store_true", help="ignore the TTL")
    parser.add_argument("--limit", type=int, help="only check the first N repositories")
    parser.add_argument(
        "--tags-only",
        action="store_true",
        help="use git ls-remote only (skips the Atom feed)",
    )
    parser.add_argument("--quiet", action="store_true")
    return parser.parse_args(argv)


def _split(value: Optional[str]) -> Optional[List[str]]:
    if not value:
        return None
    return [part for part in (item.strip() for item in value.split(",")) if part]


def main(argv: Optional[Sequence[str]] = None) -> int:
    args = parse_args(argv)
    logging.basicConfig(
        level=logging.WARNING if args.quiet else logging.INFO,
        format="%(asctime)s - %(levelname)s - %(message)s",
    )

    started = time.time()
    repo_root = resolve_repo_root(args.repo_root)
    LOG.info("winget-pkgs clone: %s", repo_root)

    db = StateDB(Path(args.db))
    try:
        index = load_index(db, repo_root / "manifests", rebuild=args.rebuild_index)
        index_seconds = time.time() - started

        selected = apply_filters(index, _split(args.packages), _split(args.repos))
        grouped = group_by_repo(selected)

        results, stats = sweep(
            grouped,
            db,
            workers=args.workers,
            ttl_hours=args.ttl_hours,
            force=args.force,
            limit=args.limit,
            prefer_atom=not args.tags_only,
        )
        rows = collect_newer(grouped, results)
        new_rows = db.record_emissions(
            (r["PackageIdentifier"], r["GitHubRepo"], r["WinGetVersion"], r["UpstreamVersion"])
            for r in rows
        )
        db.commit()
    finally:
        db.close()

    csv_path, jsonl_path = write_outputs(rows, Path(args.out))

    repos_with_upstream = sum(1 for r in results.values() if r.upstream)

    print()
    print("Zero-quota upstream sweep")
    print(f"  packages in index         : {len(index)}")
    print(f"  packages selected         : {len(selected)}")
    print(f"  repositories selected     : {len(grouped)}")
    print(f"  repositories with upstream: {repos_with_upstream}")
    print(f"  fetched this run          : {stats.get('atom', 0) + stats.get('tags', 0) + stats.get('atom-cached', 0)}")
    print(f"    atom                    : {stats.get('atom', 0)}")
    print(f"    atom (304, unchanged)   : {stats.get('atom-cached', 0)}")
    print(f"    git ls-remote tags      : {stats.get('tags', 0)}")
    print(
        f"    unresolved              : {stats.get('none', 0)}"
        " (no releases, deleted repo, or fetch error)"
    )
    print(f"  packages behind upstream  : {len(rows)}")
    print(f"  new since previous run    : {new_rows}")
    print(f"  API quota consumed        : 0")
    print(f"  index                     : {index_seconds:.1f}s")
    print(f"  fetch                     : {stats.get('fetch_seconds', 0)}s")
    print(f"  elapsed                   : {time.time() - started:.1f}s")
    print(f"  written                   : {csv_path}, {jsonl_path}")

    if rows:
        print()
        print("  first rows:")
        for row in rows[:10]:
            print(
                "    {PackageIdentifier}: {WinGetVersion} -> {UpstreamVersion} [{DetectionSource}]".format(**row)
            )
    return 0


if __name__ == "__main__":
    sys.exit(main())
