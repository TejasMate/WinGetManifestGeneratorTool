//! Installer manifests read with a real YAML parser.
//!
//! The line parser in `vanity.rs` stays as a fallback for files that are not
//! valid YAML. The YAML path fixes what the line parser gets wrong: keys in
//! an unusual order inside an installer item, trailing `# comments` after a
//! URL, quoting and block scalars. It also gives the installer type, nested
//! installer type and scope, with root-level values applied as defaults the
//! way WinGet applies them.

use yaml_rust2::{Yaml, YamlLoader};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Installer {
    pub url: String,
    pub sha256: String,
    pub architecture: Option<String>,
    pub installer_type: Option<String>,
    pub nested_installer_type: Option<String>,
    pub scope: Option<String>,
}

impl Installer {
    pub fn is_portable(&self) -> bool {
        self.installer_type.as_deref() == Some("portable")
            || self.nested_installer_type.as_deref() == Some("portable")
    }
}

/// Scalar as text: YAML may type `1.0` as a float or `true` as a bool.
fn text(value: &Yaml) -> Option<String> {
    let found = match value {
        Yaml::String(text) | Yaml::Real(text) => text.clone(),
        Yaml::Integer(number) => number.to_string(),
        Yaml::Boolean(flag) => flag.to_string(),
        _ => return None,
    };
    let trimmed = found.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn lower(value: &Yaml) -> Option<String> {
    text(value).map(|value| value.to_ascii_lowercase())
}

/// Parse one installer manifest. Errors when the text is not valid YAML or
/// has no `Installers` list, so the caller can fall back.
pub fn parse(source: &str) -> Result<Vec<Installer>, String> {
    let source = source.trim_start_matches('\u{feff}');
    let documents = YamlLoader::load_from_str(source).map_err(|error| error.to_string())?;
    let root = documents.first().ok_or("empty document")?;
    let list = root["Installers"]
        .as_vec()
        .ok_or("no Installers list")?;

    let root_type = lower(&root["InstallerType"]);
    let root_nested = lower(&root["NestedInstallerType"]);
    let root_scope = lower(&root["Scope"]);

    let mut installers = Vec::new();
    for item in list {
        let Some(url) = text(&item["InstallerUrl"]) else {
            continue;
        };
        installers.push(Installer {
            url,
            sha256: text(&item["InstallerSha256"])
                .unwrap_or_default()
                .to_ascii_uppercase(),
            architecture: lower(&item["Architecture"]),
            installer_type: lower(&item["InstallerType"]).or_else(|| root_type.clone()),
            nested_installer_type: lower(&item["NestedInstallerType"])
                .or_else(|| root_nested.clone()),
            scope: lower(&item["Scope"]).or_else(|| root_scope.clone()),
        });
    }
    Ok(installers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_root_defaults_and_any_key_order() {
        let text = "\u{feff}# comment
PackageIdentifier: Foo.Bar
InstallerType: zip
NestedInstallerType: portable
Scope: user
Installers:
- InstallerSha256: aabb
  Architecture: x64
  InstallerUrl: https://e.com/a-x64.zip # trailing comment
- Architecture: x86
  InstallerType: exe
  Scope: machine
  InstallerUrl: 'https://e.com/a-x86.exe'
  InstallerSha256: CCDD
ManifestType: installer
";
        let found = parse(text).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].url, "https://e.com/a-x64.zip");
        assert_eq!(found[0].sha256, "AABB");
        assert_eq!(found[0].installer_type.as_deref(), Some("zip"));
        assert!(found[0].is_portable());
        assert_eq!(found[0].scope.as_deref(), Some("user"));
        assert_eq!(found[1].installer_type.as_deref(), Some("exe"));
        assert_eq!(found[1].scope.as_deref(), Some("machine"));
        assert_eq!(found[1].architecture.as_deref(), Some("x86"));
    }

    #[test]
    fn invalid_yaml_is_an_error() {
        assert!(parse("Installers: [unclosed").is_err());
        assert!(parse("PackageIdentifier: A.B").is_err());
    }
}

/// Whole-tree comparison of the YAML reader and the line reader.
/// Run: cargo test --release yaml_vs_lines -- --ignored --nocapture
#[cfg(test)]
mod compare {
    use rayon::prelude::*;

    #[test]
    #[ignore]
    fn yaml_vs_lines() {
        let files = crate::filelist::list_files(std::path::Path::new("../winget-pkgs/manifests"), "compare");
        let texts: Vec<(std::path::PathBuf, String)> = files
            .par_iter()
            .map(|(_, _, path)| (path.clone(), std::fs::read_to_string(path).unwrap_or_default()))
            .collect();
        let started = std::time::Instant::now();
        let yaml: Vec<Result<Vec<super::Installer>, String>> =
            texts.par_iter().map(|(_, text)| super::parse(text)).collect();
        let yaml_secs = started.elapsed().as_secs_f64();
        let started = std::time::Instant::now();
        let lines: Vec<Vec<(String, String)>> = texts
            .par_iter()
            .map(|(_, text)| crate::vanity::parse_installers_lines(text))
            .collect();
        let line_secs = started.elapsed().as_secs_f64();
        let (mut failed, mut differ, mut superset, mut lost) = (0, 0, 0, 0);
        let mut samples = Vec::new();
        for (index, result) in yaml.iter().enumerate() {
            match result {
                Err(error) => {
                    failed += 1;
                    if samples.len() < 8 {
                        samples.push(format!("FAIL {}: {error}", texts[index].0.display()));
                    }
                }
                Ok(installers) => {
                    let from_yaml: Vec<(String, String)> = installers
                        .iter()
                        .filter(|i| !i.sha256.is_empty())
                        .map(|i| (i.url.clone(), i.sha256.clone()))
                        .collect();
                    if from_yaml != lines[index] {
                        differ += 1;
                        let yaml_has_all = lines[index].iter().all(|pair| from_yaml.contains(pair));
                        if yaml_has_all { superset += 1; } else { lost += 1; }
                        if yaml_has_all && std::env::var_os("SHOW_ALL").is_none() { continue; }
                        if samples.len() < 20 {
                            samples.push(format!(
                                "DIFF {}\n     yaml={:?}\n    lines={:?}",
                                texts[index].0.display(),
                                from_yaml,
                                lines[index]
                            ));
                        }
                    }
                }
            }
        }
        println!(
            "files={} yaml {yaml_secs:.2}s, lines {line_secs:.2}s, yaml failed={failed}, differ={differ} (yaml has more={superset}, yaml lost entries={lost})",
            texts.len()
        );
        for sample in samples {
            println!("  {sample}");
        }
    }
}
