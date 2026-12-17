import csv, sys
from collections import defaultdict

raw_path = sys.argv[1] if len(sys.argv) > 1 else "/tmp/dup_raw.txt"
out_csv = sys.argv[2] if len(sys.argv) > 2 else "data/duplicate_urls.csv"

groups = defaultdict(dict)  # (pkg_low, url_low) -> version -> (sha, url, pkg)
url_packages = defaultdict(set)
cur_pkg = ""
cur_ver = ""
pending_url = None
files_seen = set()

with open(raw_path, encoding="utf-8", errors="ignore") as f:
    for line in f:
        # format: path:content  (grep -H, no line numbers)
        path, sep, content = line.partition(":")
        if not sep:
            continue
        # path ends with .installer.yaml ; content may contain colons (urls)
        if path in files_seen and content.startswith("PackageIdentifier:"):
            cur_pkg = ""
            pending_url = None
        files_seen.add(path)
        s = content.strip()
        if s.startswith("PackageIdentifier:"):
            cur_pkg = s.split(":", 1)[1].strip()
        elif s.startswith("PackageVersion:"):
            cur_ver = s.split(":", 1)[1].strip()
        elif s.startswith("InstallerUrl:"):
            pending_url = s.split(":", 1)[1].strip().strip('"').strip("'")
        elif s.startswith("InstallerSha256:") and pending_url and cur_pkg:
            sha = s.split(":", 1)[1].strip().upper()
            ver = cur_ver
            if not ver:
                parts = path.replace("\\", "/").split("/")
                ver = parts[-2] if len(parts) >= 2 else "?"
            groups[(cur_pkg.lower(), pending_url.lower())][ver] = (sha, pending_url, cur_pkg)
            url_packages[pending_url.lower()].add(cur_pkg.lower())
            pending_url = None
        elif s.startswith("- Architecture:") or s.startswith("Architecture:"):
            pending_url = None

print(f"files={len(files_seen)} groups={len(groups)}", flush=True)
dup_diff, dup_same = [], []
for (pkg_low, url_low), verts in groups.items():
    if len(verts) < 2:
        continue
    shas = {v[0] for v in verts.values()}
    disp = next(iter(verts.values()))
    item = (disp[2], disp[1], sorted(verts.keys()), shas)
    (dup_diff if len(shas) > 1 else dup_same).append(item)

dup_diff.sort(key=lambda x: x[0].lower())
dup_same.sort(key=lambda x: x[0].lower())

with open(out_csv, "w", newline="", encoding="utf-8") as f:
    w = csv.writer(f)
    w.writerow(["PackageIdentifier", "InstallerUrl", "Versions", "VersionCount", "DistinctSha256Count", "Kind"])
    for pkg, url, versions, shas in dup_diff:
        w.writerow([pkg, url, ";".join(versions), len(versions), len(shas), "different-hash"])
    for pkg, url, versions, shas in dup_same:
        w.writerow([pkg, url, ";".join(versions), len(versions), len(shas), "same-hash"])

print(f"different-hash: {len(dup_diff)}")
print(f"same-hash: {len(dup_same)}")
print(f"urls used by >1 package: {sum(1 for v in url_packages.values() if len(v) > 1)}")
print("--- top different-hash by version count ---")
for pkg, url, versions, shas in sorted(dup_diff, key=lambda x: -len(x[2]))[:25]:
    print(f"{pkg} | {len(versions)} versions | {len(shas)} hashes | {url}")
    print(f"   {', '.join(versions[:15])}{' ...' if len(versions) > 15 else ''}")
print(f"WROTE {out_csv}")
