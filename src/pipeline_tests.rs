//! Offline end-to-end test: a tiny winget-pkgs tree in a temporary folder,
//! saved tag lists and saved releases, run through the real index, tag
//! picking, debug CSV and plan code. No network is used.

use crate::fetch::FetchOutcome;
use crate::planner::{Candidate, PlanOptions, Release};
use crate::state::State;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

fn manifest(root: &Path, id: &str, version: &str, installers: &[(&str, &str)]) {
    let mut path = root.join("manifests");
    path.push(id[..1].to_ascii_lowercase());
    for part in id.split('.') {
        path.push(part);
    }
    path.push(version);
    std::fs::create_dir_all(&path).unwrap();
    let mut text = format!(
        "PackageIdentifier: {id}\nPackageVersion: {version}\nInstallerType: msi\nInstallers:\n"
    );
    for (arch, url) in installers {
        text.push_str(&format!(
            "- Architecture: {arch}\n  InstallerUrl: {url}\n  InstallerSha256: {}\n",
            "A".repeat(64)
        ));
    }
    text.push_str("ManifestType: installer\nManifestVersion: 1.12.0\n");
    std::fs::write(path.join(format!("{id}.installer.yaml")), text).unwrap();
}

fn release(urls: &[&str]) -> Release {
    Release {
        assets: urls.iter().map(|url| url.to_string()).collect(),
        published_at: Some("2026-01-01T00:00:00Z".to_string()),
        ..Release::default()
    }
}

fn record(state: &State, repo: &str, tags: &[&str], gone: bool) {
    let mut outcome = FetchOutcome::new_for_test(repo);
    if gone {
        outcome.source = "missing".into();
        outcome.error = Some("fatal: repository not found".into());
    } else {
        outcome.source = "atom".into();
        outcome.versions = tags.iter().map(|tag| tag.to_string()).collect();
        outcome.upstream = crate::version::max_version(tags.iter().copied());
    }
    state.record(&outcome).unwrap();
}

#[test]
fn offline_pipeline_from_manifests_to_plan() {
    let root: PathBuf = std::env::temp_dir().join(format!("wt-pipeline-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let gh = "https://github.com";

    // One repository with an app and a CLI (tags v1.1.0 and v1.2.0-cli).
    manifest(
        &root,
        "Foo.App",
        "1.0.0",
        &[(
            "x64",
            &format!("{gh}/foo/app/releases/download/v1.0.0/App-1.0.0-x64.msi"),
        )],
    );
    manifest(
        &root,
        "Foo.AppCli",
        "1.1.0",
        &[(
            "x64",
            &format!("{gh}/foo/app/releases/download/v1.1.0-cli/app-cli-1.1.0-x64.msi"),
        )],
    );
    // A package that names its major line, in a repository with newer majors.
    manifest(
        &root,
        "Sap.Line.17",
        "17.0.9",
        &[(
            "x64",
            &format!("{gh}/sap/line/releases/download/line-17.0.9/line-17.0.9-x64.msi"),
        )],
    );
    // Up to date, and a deleted repository.
    manifest(
        &root,
        "Baz.Done",
        "2.0",
        &[(
            "x64",
            &format!("{gh}/baz/done/releases/download/v2.0/done-2.0.msi"),
        )],
    );
    manifest(
        &root,
        "Qux.Gone",
        "0.1",
        &[(
            "x64",
            &format!("{gh}/qux/gone/releases/download/v0.1/gone-0.1.msi"),
        )],
    );

    // 1. Index (a plain folder, so the walk is used instead of git).
    let packages = crate::index::scan(&root.join("manifests")).unwrap();
    assert_eq!(packages.len(), 5);
    let db = root.join("state.db");
    let state = State::open(&db).unwrap();
    state.save_index(&packages).unwrap();

    // 2. Saved tag lists, as a sweep would have stored them.
    record(
        &state,
        "foo/app",
        &[
            "v1.0.0",
            "v1.1.0",
            "v1.1.0-cli",
            "v1.2.0-cli",
            "v2.0.0-beta.1",
        ],
        false,
    );
    record(
        &state,
        "sap/line",
        &["line-17.0.9", "line-17.0.10", "line-21.0.2"],
        false,
    );
    record(&state, "baz/done", &["v2.0", "v1.9"], false);
    record(&state, "qux/gone", &[], true);

    // 3. Debug CSV: one row per package, each with its stage.
    let plan_dir = root.join("plan");
    std::fs::create_dir_all(&plan_dir).unwrap();
    let csv_path = root.join("debug.csv");
    crate::debugcsv::write(&state, &packages, &plan_dir, &csv_path).unwrap();
    let rows: HashMap<String, HashMap<String, String>> = csv::Reader::from_path(&csv_path)
        .unwrap()
        .deserialize::<HashMap<String, String>>()
        .map(|row| row.unwrap())
        .map(|row| (row["PackageIdentifier"].clone(), row))
        .collect();
    let stage = |id: &str| rows[id]["Stage"].clone();
    let picked = |id: &str| rows[id]["UpstreamTag"].clone();
    assert_eq!(rows.len(), 5, "no package is dropped");
    assert_eq!(
        (stage("Foo.App"), picked("Foo.App")),
        ("behind".into(), "v1.1.0".into())
    );
    assert_eq!(
        (stage("Foo.AppCli"), picked("Foo.AppCli")),
        ("behind".into(), "v1.2.0-cli".into())
    );
    assert_eq!(
        (stage("Sap.Line.17"), picked("Sap.Line.17")),
        ("behind".into(), "line-17.0.10".into())
    );
    assert_eq!(stage("Baz.Done"), "up-to-date");
    assert_eq!(stage("Qux.Gone"), "fetch");

    // 4. Plan with saved releases: asset matching and clean WinGet version.
    let candidates: Vec<Candidate> = ["Foo.App", "Foo.AppCli", "Sap.Line.17"]
        .iter()
        .map(|id| Candidate {
            package_id: id.to_string(),
            repo: rows[*id]["GitHubRepo"].clone(),
            winget_version: rows[*id]["WinGetVersion"].clone(),
            upstream_version: rows[*id]["UpstreamVersion"].clone(),
            upstream_tag: rows[*id]["UpstreamTag"].clone(),
            vanity_url: false,
        })
        .collect();
    let mut fixed = HashMap::new();
    fixed.insert(
        "foo/app@v1.1.0".to_string(),
        release(&[
            &format!("{gh}/foo/app/releases/download/v1.1.0/App-1.1.0-x64.msi"),
            &format!("{gh}/foo/app/releases/download/v1.1.0/App-1.1.0-x64.dmg"),
        ]),
    );
    fixed.insert(
        "foo/app@v1.2.0-cli".to_string(),
        release(&[&format!(
            "{gh}/foo/app/releases/download/v1.2.0-cli/app-cli-1.2.0-x64.msi"
        )]),
    );
    // The line-17 release lacks a Windows installer: must be skipped.
    fixed.insert(
        "sap/line@line-17.0.10".to_string(),
        release(&[&format!(
            "{gh}/sap/line/releases/download/line-17.0.10/line-17.0.10-linux.tar.gz"
        )]),
    );
    let current = packages
        .iter()
        .map(|package| {
            let text = std::fs::read_to_string(&package.manifest_path).unwrap();
            (
                package.package_id.to_ascii_lowercase(),
                (
                    package.winget_version.clone(),
                    crate::assets::parse_current(&text),
                ),
            )
        })
        .collect();
    let settings = crate::config::PlanConfig {
        pr_check: false,
        file_check: false,
        rest_delay_ms: 0,
        search_delay_ms: 0,
        ..Default::default()
    };
    let (items, skipped, _new) = crate::planner::build_plan_with_options(
        &candidates,
        None,
        PlanOptions {
            resolve_urls: true,
            limit: None,
            allow_vanity: false,
            check_current_urls: true,
            current,
            settings,
            target_repo: "microsoft/winget-pkgs".into(),
            max_checks: None,
            force: true,
            extra_sources: HashMap::new(),
            my_login: None,
            fixed_releases: fixed,
            open_prs: Some(Vec::new()),
            fetch_open_prs: false,
            pacer: Default::default(),
        },
        Some(&state),
    );
    let item = |id: &str| items.iter().find(|item| item.package_id == id).unwrap();
    assert_eq!(item("Foo.App").version, "1.1.0");
    assert_eq!(
        item("Foo.App").urls,
        vec![format!(
            "{gh}/foo/app/releases/download/v1.1.0/App-1.1.0-x64.msi"
        )]
    );
    assert_eq!(item("Foo.AppCli").version, "1.2.0");
    assert!(item("Foo.App").checks.as_ref().unwrap().complete());
    let sap = skipped
        .iter()
        .find(|row| row.package_id == "Sap.Line.17")
        .unwrap();
    assert!(sap.reason.starts_with("assets:"), "{}", sap.reason);

    drop(state);
    let _ = std::fs::remove_dir_all(&root);
}
