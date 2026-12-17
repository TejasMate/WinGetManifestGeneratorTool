#!/usr/bin/env python3
"""Count hosts using only the latest manifest per package (16,879 files in DB index).

Also writes per-host repo lists. Fast: reads ~17k files, not 208k."""
import sqlite3, re, collections, sys
from pathlib import Path

DB = Path(sys.argv[1] if len(sys.argv) > 1 else "data/cache_test.db")
OUT = Path(sys.argv[2] if len(sys.argv) > 2 else "data/host_counts_db.txt")

HOST_PATTERNS = {
    "codeberg.org": re.compile(r"https?://codeberg\.org/([^/\s\"'<>]+)/([^/\s\"'<>?#]+)", re.I),
    "gitea.com": re.compile(r"https?://gitea\.com/([^/\s\"'<>]+)/([^/\s\"'<>?#]+)", re.I),
    "forgejo (code.forgejo.org)": re.compile(r"https?://code\.forgejo\.org/([^/\s\"'<>]+)/([^/\s\"'<>?#]+)", re.I),
    "bitbucket.org": re.compile(r"https?://(?:www\.)?bitbucket\.org/([^/\s\"'<>]+)/([^/\s\"'<>?#]+)", re.I),
    "git.sr.ht (sourcehut)": re.compile(r"https?://git\.sr\.ht/(?:~)?([^/\s\"'<>]+)/([^/\s\"'<>?#]+)", re.I),
    "github.com": re.compile(r"https?://(?:www\.)?github\.com/([^/\s\"'<>]+)/([^/\s\"'<>?#]+)", re.I),
    "gitlab.com": re.compile(r"https?://gitlab\.com/([^/\s\"'<>]+)/([^/\s\"'<>?#]+)", re.I),
}
SELFHOST_RE = re.compile(r"https?://([^/\s\"'<>]*(?:gitea|forgejo)[^/\s\"'<>]*)/([^/\s\"'<>]+)/([^/\s\"'<>?#]+)", re.I)
KNOWN = {"codeberg.org", "gitea.com", "code.forgejo.org"}

def clean(repo):
    repo = re.sub(r"\.git$", "", repo, flags=re.I)
    return repo.rstrip(".,;:)\"'")

c = sqlite3.connect(str(DB))
rows = c.execute("select package_id, manifest_path, extra_source from package_index").fetchall()
print(f"index rows: {len(rows)}", flush=True)

stats = {h: {"packages": set(), "repos": set(), "installer_pkgs": set()} for h in HOST_PATTERNS}
selfhost = {"packages": set(), "repos": set()}
selfhost_counter = collections.Counter()
word_counter = collections.Counter()
missing = 0

for pkg_id, manifest_path, extra in rows:
    p = Path(manifest_path.replace("\\", "/"))
    # paths in DB are relative to winget-tool-rs/
    try:
        text = p.read_text(encoding="utf-8", errors="ignore")
    except OSError:
        missing += 1
        continue
    lower = text.lower()
    for w in ("codeberg", "gitea", "forgejo", "bitbucket", "sr.ht", "sourcehut"):
        if w in lower:
            word_counter[w] += 1
    installer_lines = [ln for ln in text.splitlines() if "installerurl" in ln.lower()]
    for host, rx in HOST_PATTERNS.items():
        found = set()
        for m in rx.finditer(text):
            r = clean(m.group(2))
            if r and r not in (".", ".."):
                found.add(f"{m.group(1).lower()}/{r.lower()}")
        if found:
            stats[host]["packages"].add(pkg_id)
            stats[host]["repos"].update(found)
            if any(rx.search(ln) for ln in installer_lines):
                stats[host]["installer_pkgs"].add(pkg_id)
    for m in SELFHOST_RE.finditer(text):
        hn = m.group(1).lower()
        if hn in KNOWN:
            continue
        r = clean(m.group(3))
        if r:
            selfhost["packages"].add(pkg_id)
            selfhost["repos"].add(f"{hn}/{m.group(2).lower()}/{r.lower()}")
            selfhost_counter[hn] += 1
    # also record known forgejo org host separately already covered

print(f"missing files: {missing}", flush=True)
lines = [f"DB: {DB}  index rows: {len(rows)}  missing: {missing}", ""]
for host, s in stats.items():
    lines.append(f"{host}: packages={len(s['packages'])} repos={len(s['repos'])} installer_host_packages={len(s['installer_pkgs'])}")
lines.append(f"other self-hosted gitea/forgejo hosts: packages={len(selfhost['packages'])} repos={len(selfhost['repos'])}")
for h, n in selfhost_counter.most_common():
    lines.append(f"  {h}: repo mentions={n}")
lines.append("word mentions (latest manifests): " + ", ".join(f"{k}={v}" for k, v in word_counter.most_common()))
lines.append("")
for host in ("codeberg.org", "gitea.com", "forgejo (code.forgejo.org)", "bitbucket.org", "git.sr.ht (sourcehut)"):
    s = stats[host]
    lines.append(f"== {host} packages ({len(s['packages'])}) ==")
    lines.extend(sorted(s["packages"]))
    lines.append(f"== {host} repos ({len(s['repos'])}) ==")
    lines.extend(sorted(s["repos"]))
    lines.append("")
txt = "\n".join(lines) + "\n"
OUT.write_text(txt, encoding="utf-8")
print(txt[:6000])
print(f"written {OUT}", flush=True)
