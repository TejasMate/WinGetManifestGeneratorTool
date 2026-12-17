import os, re, csv, sys
from collections import defaultdict

root = sys.argv[1] if len(sys.argv) > 1 else "../winget-pkgs/manifests"
out_csv = sys.argv[2] if len(sys.argv) > 2 else "data/duplicate_urls.csv"

# key: (package_id_lower, url_lower) -> {version: sha}
groups = defaultdict(dict)
url_packages = defaultdict(set)
files = 0
urls_seen = 0

for dirpath, dirs, filenames in os.walk(root):
    for fn in filenames:
        if not fn.endswith(".installer.yaml"):
            continue
        files += 1
        path = os.path.join(dirpath, fn)
        try:
            with open(path, encoding="utf-8", errors="ignore") as f:
                lines = f.readlines()
        except OSError:
            continue
        pkg = ""
        ver = os.path.basename(dirpath)
        pending_url = None
        for line in lines:
            s = line.strip()
            if s.startswith("PackageIdentifier:"):
                pkg = s.split(":", 1)[1].strip()
            elif s.startswith("InstallerUrl:"):
                url = s.split(":", 1)[1].strip().strip('"').strip("'")
                pending_url = url
                urls_seen += 1
            elif s.startswith("InstallerSha256:") and pending_url:
                sha = s.split(":", 1)[1].strip().upper()
                # version from PackageVersion if present else dir
                groups[(pkg.lower(), pending_url.lower())][ver] = (sha, pending_url, pkg)
                url_packages[pending_url.lower()].add(pkg.lower())
                pending_url = None
            elif s.startswith("- Architecture:") or s.startswith("Architecture:"):
                pending_url = None

dup_diff_sha = []
dup_same_sha = []
for (pkg_low, url_low), verts in groups.items():
    if len(verts) < 2:
        continue
    shas = {v[0] for v in verts.values()}
    pkg_disp = next(iter(verts.values()))[2]
    url_disp = next(iter(verts.values()))[1]
    versions = sorted(verts.keys())
    if len(shas) > 1:
        dup_diff_sha.append((pkg_disp, url_disp, versions, shas))
    else:
        dup_same_sha.append((pkg_disp, url_disp, versions, shas))

dup_diff_sha.sort(key=lambda x: x[0].lower())
dup_same_sha.sort(key=lambda x: x[0].lower())

with open(out_csv, "w", newline="", encoding="utf-8") as f:
    w = csv.writer(f)
    w.writerow(["PackageIdentifier", "InstallerUrl", "Versions", "VersionCount", "DistinctSha256Count", "Kind"])
    for pkg, url, versions, shas in dup_diff_sha:
        w.writerow([pkg, url, ";".join(versions), len(versions), len(shas), "different-hash"])
    for pkg, url, versions, shas in dup_same_sha:
        w.writerow([pkg, url, ";".join(versions), len(versions), len(shas), "same-hash"])

print(f"files={files} urls={urls_seen} groups={len(groups)}")
print(f"same-package same-url different-hash: {len(dup_diff_sha)} packages/urls")
print(f"same-package same-url same-hash: {len(dup_same_sha)}")
print(f"urls used by more than one package: {sum(1 for v in url_packages.values() if len(v)>1)}")
print("--- top different-hash (by version count) ---")
for pkg, url, versions, shas in sorted(dup_diff_sha, key=lambda x: -len(x[2]))[:20]:
    print(f"{pkg} | {len(versions)} versions | {len(shas)} hashes | {url}")
    print(f"   versions: {', '.join(versions[:12])}{' ...' if len(versions)>12 else ''}")
print("--- first 20 different-hash alphabetical ---")
for pkg, url, versions, shas in dup_diff_sha[:20]:
    print(f"{pkg} | {len(versions)} versions | {url}")
print(f"WROTE {out_csv}")
