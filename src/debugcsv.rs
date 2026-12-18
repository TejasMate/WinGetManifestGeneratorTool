//! `debug-csv`: one wide CSV with every WinGet package, for debugging.
//!
//! Rows are never dropped. Each stage only adds columns: the index gives
//! the source and repository, the sweep gives tags and the upstream
//! version, the tag filter gives a verdict, and a plan (when its files are
//! present) gives the final status. `Stage` says how far a package got and
//! `Reason` says why it stopped there.
//!
//! No network: everything comes from the database written by the last
//! `index`/`sweep` run and from `plan.json` / `skipped.csv`.

use crate::index::PackageRef;
use crate::state::State;
use crate::tagpick;
use crate::version::{is_newer, max_version};
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::path::Path;

pub const HEADER: [&str; 25] = [
    "PackageIdentifier",
    "WinGetVersion",
    "SourceType",
    "GitHubRepo",
    "ExtraSourceUrl",
    "PackagesInRepo",
    "FetchSource",
    "FetchError",
    "CheckedAt",
    "TagsKnown",
    "UpstreamLatestRaw",
    "UpstreamTag",
    "UpstreamVersion",
    "Behind",
    "TagFilter",
    "VanityUrl",
    "PlanStatus",
    "PlanDetail",
    "Stage",
    "Reason",
    "RepoArchived",
    "RepoNow",
    "Stars",
    "TagPattern",
    "PatternConfidence",
];

/// Plan results by lower-case package id: (status, detail).
pub fn load_plan_results(plan_dir: &Path) -> HashMap<String, (String, String)> {
    let mut results = HashMap::new();
    if let Ok(text) = std::fs::read_to_string(plan_dir.join("plan.json"))
        && let Ok(items) = serde_json::from_str::<Vec<crate::planner::PlanItem>>(&text)
    {
        for item in items {
            let detail = match &item.checks {
                Some(checks) => {
                    format!("{} -> {} assets {}", item.tag, item.version, checks.assets)
                }
                None => format!("{} -> {} (unchecked, no --urls)", item.tag, item.version),
            };
            results.insert(
                item.package_id.to_ascii_lowercase(),
                ("planned".to_string(), detail),
            );
        }
    }
    if let Ok(mut reader) = csv::Reader::from_path(plan_dir.join("skipped.csv")) {
        for row in reader.records().flatten() {
            let package_id = row.get(0).unwrap_or_default().to_ascii_lowercase();
            let reason = row.get(3).unwrap_or_default().to_string();
            // Not checked yet (per-run limit): not a skip.
            let status = if reason.starts_with("deferred") {
                "deferred"
            } else {
                "skipped"
            };
            results.insert(package_id, (status.to_string(), reason));
        }
    }
    results
}

fn source_type(package: &PackageRef) -> String {
    if !package.github_repo.is_empty() {
        return "github".to_string();
    }
    match package.extra_source.split_once(':') {
        Some((kind, _)) => kind.to_string(),
        None => "none".to_string(),
    }
}

/// Write the CSV; returns (rows, rows per stage).
pub fn write(
    state: &State,
    packages: &[PackageRef],
    plan_dir: &Path,
    output: &Path,
) -> Result<(usize, Vec<(String, usize)>)> {
    let repos = state.repo_state()?;
    let fetch_info = state.repo_fetch_info()?;
    let vanity: HashSet<String> = state
        .vanity_packages()
        .unwrap_or_default()
        .into_iter()
        .collect();
    let plan = load_plan_results(plan_dir);
    // Saved by the plan (no network here).
    let repo_info = state.repo_infos(f64::MAX);
    let stored_tags = state.all_tags();

    // Siblings per repository, for the shared-repo rules of the sweep.
    let mut per_repo: HashMap<&str, Vec<&PackageRef>> = HashMap::new();
    for package in packages {
        if !package.github_repo.is_empty() {
            per_repo
                .entry(package.github_repo.as_str())
                .or_default()
                .push(package);
        }
    }

    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut writer = csv::Writer::from_path(crate::tmp_sibling(output))?;
    writer.write_record(HEADER)?;
    let mut stages: HashMap<String, usize> = HashMap::new();

    for package in packages {
        let lower = package.package_id.to_ascii_lowercase();
        let kind = source_type(package);
        let extra_url = package
            .extra_source
            .split_once(':')
            .map(|(_, url)| url.to_string())
            .unwrap_or_default();
        let siblings = per_repo.get(package.github_repo.as_str());
        let in_repo = siblings.map(|list| list.len()).unwrap_or(0);

        // Tags known for this package: the repository's list, or for an
        // extra source the single cached upstream value.
        let (tags, fetch_source, fetch_error, checked_at, swept) = if kind == "github" {
            let info = fetch_info.get(&package.github_repo);
            let tags = repos
                .get(&package.github_repo)
                .map(|entry| {
                    if entry.versions.is_empty() {
                        entry.upstream.iter().cloned().collect()
                    } else {
                        entry.versions.clone()
                    }
                })
                .unwrap_or_default();
            (
                tags,
                info.map(|i| i.0.clone()).unwrap_or_default(),
                info.map(|i| i.1.clone()).unwrap_or_default(),
                info.map(|i| i.2.clone()).unwrap_or_default(),
                info.is_some(),
            )
        } else if kind != "none" {
            let key = format!("extra:{lower}:{}", package.extra_source);
            let value = state.get_meta(&key).ok().flatten();
            let at = state
                .get_meta(&format!("{key}:at"))
                .ok()
                .flatten()
                .unwrap_or_default();
            (
                value
                    .clone()
                    .filter(|v| !v.is_empty())
                    .into_iter()
                    .collect(),
                if value.is_some() {
                    "extra-source".to_string()
                } else {
                    String::new()
                },
                String::new(),
                at,
                value.is_some(),
            )
        } else {
            (
                Vec::new(),
                String::new(),
                String::new(),
                String::new(),
                false,
            )
        };

        let raw_best = max_version(tags.iter().map(String::as_str)).unwrap_or_default();
        let siblings_differ = siblings
            .map(|list| {
                list.iter()
                    .filter_map(|p| tagpick::major_of(&p.winget_version))
                    .collect::<HashSet<_>>()
                    .len()
                    > 1
            })
            .unwrap_or(false);
        let learn_tags = crate::alltags::for_learning(
            stored_tags.get(&package.github_repo.to_ascii_lowercase()),
            &tags,
        );
        let pattern =
            crate::patterns::learn_for(&package.package_id, &package.versions, &learn_tags);
        let decision = tagpick::pick_with_pattern(
            &tags,
            &package.package_id,
            &package.winget_version,
            siblings_differ,
            pattern.as_ref(),
        );
        let pattern_review = decision.review.clone();
        let picked = decision.pick;

        let (tag_filter, behind, mut stage, mut reason): (String, String, &str, String) = if kind
            == "none"
        {
            ("".into(), "".into(), "index", "no supported source (GitHub, GitLab, Gitea/Forgejo, Bitbucket, SourceForge, SourceHut, latest.yml)".to_string())
        } else if !swept {
            (
                "".into(),
                "unknown".into(),
                "index",
                "not checked yet: run sweep".to_string(),
            )
        } else if tags.is_empty() {
            let why = if !fetch_error.is_empty() {
                fetch_error.clone()
            } else if kind == "github" {
                "no releases or tags found".to_string()
            } else if kind == "latestyml" {
                "no latest.yml/latest.json next to the installer, or nothing newer".to_string()
            } else {
                format!("{kind}: no newer version found at the source")
            };
            ("".into(), "unknown".into(), "fetch", why)
        } else if picked.is_some() {
            (
                "pass".into(),
                "yes".into(),
                "behind",
                "newer upstream version".to_string(),
            )
        } else if !is_newer(&raw_best, &package.winget_version) {
            (
                "up-to-date".into(),
                "no".into(),
                "up-to-date",
                "WinGet already has the newest upstream version".to_string(),
            )
        } else {
            let verdict = match tagpick::judge(
                &raw_best,
                &package.package_id,
                &package.winget_version,
                siblings_differ,
            ) {
                Err(why) => format!("{why:?}"),
                Ok(_) => "Other".to_string(),
            };
            let explain = match verdict.as_str() {
                "Prefix" => "newest tag belongs to another component (prefix)",
                "Component" => "newest tag belongs to another component or variant (suffix)",
                "Unstable" => "newest tag is a prerelease",
                "MajorLine" => "newest tag is on another major line",
                "Shape" => "newest tag uses another numbering scheme",
                _ => "newest tag rejected",
            };
            (
                format!("rejected:{verdict}"),
                "no".into(),
                "filtered",
                format!("{explain}: {raw_best}"),
            )
        };

        if let Some(why) = pattern_review {
            stage = "review";
            reason = why;
        }
        // Version style: padded when safe, else the package needs review.
        let mut fitted_version = String::new();
        if let Some(found) = &picked {
            match tagpick::fit_style(&found.version, &package.winget_version) {
                Ok(fitted) => fitted_version = fitted,
                Err(why) => {
                    fitted_version = found.version.clone();
                    stage = "review";
                    reason = why;
                }
            }
        }

        let info = repo_info.get(&package.github_repo.to_ascii_lowercase());
        let (plan_status, plan_detail) = plan.get(&lower).cloned().unwrap_or_default();
        if stage == "behind" && !plan_status.is_empty() {
            if plan_status == "planned" {
                stage = "planned";
                reason = "ready for apply".to_string();
            } else if plan_status == "deferred" {
                stage = "deferred";
                reason = "behind upstream; not checked yet (per-run limit), a later run checks it"
                    .to_string();
            } else {
                stage = "plan-skipped";
                reason = plan_detail.clone();
            }
        }
        if let Some(why) = crate::settings().skip_reason(&package.package_id) {
            stage = "skip-listed";
            reason = format!("skip list: {why}");
        }
        *stages.entry(stage.to_string()).or_default() += 1;

        let picked_tag = picked.map(|p| p.tag).unwrap_or_default();
        let picked_version = fitted_version;
        writer.write_record([
            package.package_id.as_str(),
            package.winget_version.as_str(),
            kind.as_str(),
            package.github_repo.as_str(),
            extra_url.as_str(),
            &if in_repo > 0 {
                in_repo.to_string()
            } else {
                String::new()
            },
            fetch_source.as_str(),
            fetch_error.as_str(),
            checked_at.as_str(),
            &tags.len().to_string(),
            raw_best.as_str(),
            picked_tag.as_str(),
            picked_version.as_str(),
            behind.as_str(),
            tag_filter.as_str(),
            if vanity.contains(&lower) {
                "true"
            } else {
                "false"
            },
            plan_status.as_str(),
            plan_detail.as_str(),
            stage,
            reason.as_str(),
            info.map(|i| if i.archived { "true" } else { "false" })
                .unwrap_or(""),
            info.and_then(|i| i.moved_to(&package.github_repo))
                .unwrap_or(""),
            &info.map(|i| i.stars.to_string()).unwrap_or_default(),
            &pattern.as_ref().map(|p| p.describe()).unwrap_or_default(),
            &match (&pattern, tags.is_empty()) {
                (Some(p), _) => p.confidence(),
                (None, false) => "none: no WinGet version appears as a tag".to_string(),
                (None, true) => String::new(),
            },
        ])?;
    }
    writer.flush()?;
    drop(writer);
    crate::commit_tmp(output)?;
    let mut counts: Vec<(String, usize)> = stages.into_iter().collect();
    counts.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    Ok((packages.len(), counts))
}

/// A self-contained HTML page for a debug CSV: search box, stage filter,
/// sortable columns. Works offline (no scripts or styles from the web).
pub fn write_html(csv_path: &Path, html_path: &Path) -> Result<()> {
    let mut reader = csv::Reader::from_path(csv_path)?;
    let header: Vec<String> = reader.headers()?.iter().map(str::to_string).collect();
    let mut rows: Vec<Vec<String>> = Vec::new();
    for record in reader.records() {
        rows.push(record?.iter().map(str::to_string).collect());
    }
    let data = serde_json::json!({ "header": header, "rows": rows }).to_string();
    // Keep `</script>` in data from ending the script block.
    let data = data.replace("</", "<\\/");
    let page = HTML_TEMPLATE.replace("__DATA__", &data);
    crate::write_file_atomic(html_path, page)?;
    Ok(())
}

const HTML_TEMPLATE: &str = r##"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>pkgscout packages</title>
<style>
 body{font:14px system-ui,sans-serif;margin:16px;color:#1f2328;background:#fff}
 header{display:flex;gap:8px;flex-wrap:wrap;align-items:center;margin-bottom:10px}
 input,select{font:inherit;padding:6px 8px;border:1px solid #c8ccd1;border-radius:6px}
 input{min-width:280px}
 #count{color:#59636e}
 table{border-collapse:collapse;width:100%}
 th,td{border-bottom:1px solid #e3e6e8;padding:4px 8px;text-align:left;vertical-align:top}
 th{position:sticky;top:0;background:#f6f8fa;cursor:pointer;white-space:nowrap}
 td{max-width:420px;overflow-wrap:anywhere}
 .stage{font-weight:600}
 @media (prefers-color-scheme:dark){body{background:#0d1117;color:#e6edf3}th{background:#161b22}
  th,td{border-color:#30363d}input,select{background:#0d1117;color:#e6edf3;border-color:#30363d}}
</style></head><body>
<header>
 <input id="q" type="search" placeholder="Search package, repo, reason..." autofocus>
 <select id="stage"><option value="">All stages</option></select>
 <select id="cols"><option value="main">Main columns</option><option value="all">All columns</option></select>
 <span id="count"></span>
</header>
<table><thead><tr id="head"></tr></thead><tbody id="body"></tbody></table>
<script>
const DATA = __DATA__;
const H = DATA.header, R = DATA.rows;
const MAIN = ["PackageIdentifier","WinGetVersion","SourceType","GitHubRepo","UpstreamTag","UpstreamVersion","Stage","Reason","TagPattern","PatternConfidence","PlanStatus","Stars"];
const col = n => H.indexOf(n);
const stageIx = col("Stage");
const stages = [...new Set(R.map(r => r[stageIx]))].sort();
const sel = document.getElementById("stage");
for (const s of stages) { const o = document.createElement("option"); o.value = s;
  o.textContent = s + " (" + R.filter(r => r[stageIx] === s).length + ")"; sel.append(o); }
let sortIx = -1, sortDir = 1;
function render() {
  const q = document.getElementById("q").value.toLowerCase().trim();
  const st = sel.value;
  const show = document.getElementById("cols").value === "all" ? H.map((_, i) => i) : MAIN.map(col).filter(i => i >= 0);
  let rows = R.filter(r => (!st || r[stageIx] === st) && (!q || r.some(c => c.toLowerCase().includes(q))));
  if (sortIx >= 0) rows = rows.slice().sort((a, b) => {
    const x = a[sortIx], y = b[sortIx], nx = parseFloat(x), ny = parseFloat(y);
    return (!isNaN(nx) && !isNaN(ny) ? nx - ny : x.localeCompare(y)) * sortDir; });
  document.getElementById("count").textContent = rows.length + " of " + R.length + " packages" + (rows.length > 1000 ? " (first 1000 shown)" : "");
  const head = document.getElementById("head"); head.innerHTML = "";
  for (const i of show) { const th = document.createElement("th");
    th.textContent = H[i] + (i === sortIx ? (sortDir > 0 ? " ▲" : " ▼") : "");
    th.onclick = () => { sortDir = sortIx === i ? -sortDir : 1; sortIx = i; render(); }; head.append(th); }
  const body = document.getElementById("body"); body.innerHTML = "";
  const frag = document.createDocumentFragment();
  for (const r of rows.slice(0, 1000)) { const tr = document.createElement("tr");
    for (const i of show) { const td = document.createElement("td"); td.textContent = r[i];
      if (i === stageIx) td.className = "stage"; tr.append(td); } frag.append(tr); }
  body.append(frag);
}
for (const id of ["q", "stage", "cols"]) document.getElementById(id).addEventListener("input", render);
render();
</script></body></html>
"##;
