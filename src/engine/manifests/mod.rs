use std::{
    fmt,
    fmt::Display,
    io::{StdoutLock, Write as IoWrite},
};

use anstream::AutoStream;
use owo_colors::OwoColorize;
pub use url::Url;
use winget_types::{
    Manifest, PackageIdentifier, PackageVersion, VersionManifest,
    installer::InstallerManifest,
    locale::{DefaultLocaleManifest, LocaleManifest},
    url::{PackageUrl, ReleaseNotesUrl},
};

use crate::engine::{
    github::{
        client::GitHubValues,
        utils::{
            PackagePath,
            pull_request::{Change, Changes},
        },
    },
    traits::LocaleExt,
};

pub mod manifest;
pub(crate) mod url;

pub struct Manifests {
    pub installer: InstallerManifest,
    pub default_locale: DefaultLocaleManifest,
    pub locales: Vec<LocaleManifest>,
    pub version: VersionManifest,
}

impl Manifests {
    /// Returns the package identifier for this package, retrieved from the
    /// version manifest.
    #[must_use]
    #[inline]
    pub fn package_identifier(&self) -> &PackageIdentifier {
        self.version.package_identifier()
    }

    /// Returns the package version for this package, retrieved from the
    /// version manifest.
    #[must_use]
    #[inline]
    pub fn package_version(&self) -> &PackageVersion {
        self.version.package_version()
    }

    pub fn create(
        &self,
        identifier: &PackageIdentifier,
        version: &PackageVersion,
        created_with: Option<&str>,
    ) -> Changes {
        let package_path = PackagePath::new(identifier, Some(version), None);

        let mut path_content_map = vec![
            Change::new(
                format!("{package_path}/{identifier}.installer.yaml"),
                &self.installer,
                created_with,
            ),
            Change::new(
                format!(
                    "{package_path}/{identifier}.locale.{}.yaml",
                    self.version.default_locale()
                ),
                &self.default_locale,
                created_with,
            ),
        ];

        for locale_manifest in &self.locales {
            path_content_map.push(Change::new(
                format!(
                    "{package_path}/{identifier}.locale.{}.yaml",
                    locale_manifest.package_locale
                ),
                locale_manifest,
                created_with,
            ));
        }

        path_content_map.push(Change::new(
            format!("{package_path}/{identifier}.yaml"),
            &self.version,
            created_with,
        ));

        Changes::new(path_content_map)
    }

    pub fn update(
        &mut self,
        version: &PackageVersion,
        github_values: &mut Option<GitHubValues>,
        release_notes_url: Option<&ReleaseNotesUrl>,
        package_url: Option<&PackageUrl>,
    ) {
        self.default_locale
            .update(version, github_values, release_notes_url, package_url);

        self.locales.iter_mut().for_each(|locale| {
            locale.update(version, github_values, release_notes_url, package_url);
        });

        self.version.update(version);
    }
}

impl Display for Manifests {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} version {}",
            self.package_identifier(),
            self.package_version()
        )
    }
}

pub fn print_changes<I, S>(contents: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut lock = anstream::stdout().lock();

    for content in contents {
        print_manifest(&mut lock, content.as_ref());
        let _ = writeln!(lock);
    }
}

pub fn print_manifest(lock: &mut AutoStream<StdoutLock<'static>>, manifest: &str) {
    for line in manifest.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            let _ = writeln!(lock, "{}", line.bright_black());
        } else if let Some((key, rest)) = line.split_once(':') {
            let _ = writeln!(lock, "{}:{rest}", key.green());
        } else {
            let _ = writeln!(lock, "{line}");
        }
    }
}
