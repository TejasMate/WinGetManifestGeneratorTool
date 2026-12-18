use std::{fmt, path::Path, process::Command};

use color_eyre::{Result, eyre::bail};
use winget_types::{
    DefaultLocaleManifest, InstallerManifest, LocaleManifest, ManifestType, PackageIdentifier,
    PackageVersion, VersionManifest, utils::GenericManifest,
};

use crate::engine::{
    github::utils::pull_request::{Change, Changes},
    manifests::print_changes,
    prompts::select_prompt,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubmitOption {
    Submit,
    Edit,
    Exit,
}

impl SubmitOption {
    pub fn prompt(
        changes: &mut Changes,
        identifier: &PackageIdentifier,
        version: &PackageVersion,
        submit: bool,
        exit: bool,
        edit: bool,
    ) -> Result<Self> {
        if edit {
            edit_changes_in_editor(changes)?;
        }

        print_changes(changes.iter().map(Change::manifest));

        if submit {
            return Ok(Self::Submit);
        }
        if exit {
            return Ok(Self::Exit);
        }

        loop {
            let choice = select_prompt(
                &format!("What would you like to do with {identifier} {version}?"),
                Self::all().into(),
            )?;
            if choice == Self::Edit {
                if let Err(err) = edit_changes_in_editor(changes) {
                    eprintln!("Editor error: {err}");
                } else {
                    print_changes(changes.iter().map(Change::manifest));
                }
                continue;
            }
            return Ok(choice);
        }
    }

    /// Returns `true` if the submit option is submit.
    #[expect(unused)]
    #[inline]
    pub const fn is_submit(self) -> bool {
        matches!(self, Self::Submit)
    }

    /// Returns `true` if the submit option is exit.
    #[inline]
    pub const fn is_exit(self) -> bool {
        matches!(self, Self::Exit)
    }

    /// Returns an array of all the submit options.
    #[inline]
    pub const fn all() -> [Self; 3] {
        [Self::Submit, Self::Edit, Self::Exit]
    }

    /// Returns the label shown in the prompt.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Submit => "Submit",
            Self::Edit => "Edit in $EDITOR",
            Self::Exit => "Exit",
        }
    }
}

impl fmt::Display for SubmitOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

fn resolve_editor_command(visual: Option<&str>, editor: Option<&str>) -> (String, Vec<String>) {
    let raw = visual
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| editor.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or(if cfg!(windows) { "notepad" } else { "vi" });
    let mut parts = raw.split_whitespace().map(str::to_owned);
    let program = parts.next().unwrap_or_else(|| {
        if cfg!(windows) {
            "notepad".to_owned()
        } else {
            "vi".to_owned()
        }
    });
    (program, parts.collect())
}

fn validate_manifest_yaml(file_name: &str, content: &str) -> Result<()> {
    let generic: GenericManifest = serde_yaml::from_str(content)
        .map_err(|err| color_eyre::eyre::eyre!("{file_name}: invalid YAML manifest: {err}"))?;
    match generic.r#type {
        ManifestType::Installer => {
            serde_yaml::from_str::<InstallerManifest>(content).map_err(|err| {
                color_eyre::eyre::eyre!("{file_name}: invalid installer manifest: {err}")
            })?;
        }
        ManifestType::DefaultLocale => {
            serde_yaml::from_str::<DefaultLocaleManifest>(content).map_err(|err| {
                color_eyre::eyre::eyre!("{file_name}: invalid defaultLocale manifest: {err}")
            })?;
        }
        ManifestType::Locale => {
            serde_yaml::from_str::<LocaleManifest>(content).map_err(|err| {
                color_eyre::eyre::eyre!("{file_name}: invalid locale manifest: {err}")
            })?;
        }
        ManifestType::Version => {
            serde_yaml::from_str::<VersionManifest>(content).map_err(|err| {
                color_eyre::eyre::eyre!("{file_name}: invalid version manifest: {err}")
            })?;
        }
    }
    Ok(())
}

fn edit_changes_in_editor(changes: &mut Changes) -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let mut paths = Vec::new();
    for (index, change) in changes.iter().enumerate() {
        let name = Path::new(change.path())
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("manifest-{index}.yaml"));
        let file_path = temp_dir.path().join(&name);
        std::fs::write(&file_path, change.manifest())?;
        paths.push((name, file_path));
    }

    let visual = std::env::var("VISUAL").ok();
    let editor = std::env::var("EDITOR").ok();
    let (program, extra_args) = resolve_editor_command(visual.as_deref(), editor.as_deref());

    let status = Command::new(&program)
        .args(&extra_args)
        .args(paths.iter().map(|(_, path)| path))
        .status()
        .map_err(|err| color_eyre::eyre::eyre!("failed to launch editor '{program}': {err}"))?;
    if !status.success() {
        bail!("editor '{program}' exited with status {status}");
    }

    let mut updated = Vec::with_capacity(paths.len());
    for (name, file_path) in &paths {
        let edited = std::fs::read_to_string(file_path)?;
        validate_manifest_yaml(name, &edited)?;
        updated.push(edited);
    }

    for (change, edited) in changes.iter_mut().zip(updated) {
        change.set_manifest(&edited);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_editor_with_arguments() {
        let (prog, args) = resolve_editor_command(Some("code --wait"), Some("vim"));
        assert_eq!(prog, "code");
        assert_eq!(args, vec!["--wait".to_string()]);

        let (prog2, args2) = resolve_editor_command(Some("  "), Some("nvim -p"));
        assert_eq!(prog2, "nvim");
        assert_eq!(args2, vec!["-p".to_string()]);
    }

    #[test]
    fn validates_version_manifest_and_rejects_broken_yaml() {
        let valid = "\
PackageIdentifier: Foo.Bar
PackageVersion: 1.2.3
DefaultLocale: en-US
ManifestType: version
ManifestVersion: 1.10.0
";
        assert!(validate_manifest_yaml("Foo.Bar.yaml", valid).is_ok());
        assert!(validate_manifest_yaml("Foo.Bar.yaml", "ManifestType: [broken").is_err());
    }
}
