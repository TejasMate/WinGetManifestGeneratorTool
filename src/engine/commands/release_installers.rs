//! Building installer entries without downloading the files.
//!
//! This only works when the previous version's installers are portable or zip files hosted in
//! GitHub releases: nothing in them depends on the file's contents beyond its hash, so the previous
//! entries stay valid once the URL and hash are replaced. Anything else needs the real download.

use color_eyre::eyre::{Result, bail, eyre};
use winget_types::{
    Sha256String,
    installer::{Installer, InstallerManifest, InstallerType},
};

use crate::engine::{github::client::GitHub, manifests::url::Url};

/// A GitHub release asset URL split into its parts.
struct ReleaseAsset<'a> {
    owner: &'a str,
    repo: &'a str,
    tag: String,
    file_name: &'a str,
}

fn parse_release_asset(url: &Url) -> Result<ReleaseAsset<'_>> {
    let mut segments = url
        .path_segments()
        .ok_or_else(|| eyre!("{url} is not a GitHub release asset URL"))?;
    let (owner, repo, releases, download) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    );
    let rest = segments.collect::<Vec<_>>();
    match (
        url.host_str(),
        owner,
        repo,
        releases,
        download,
        rest.as_slice(),
    ) {
        (
            Some("github.com"),
            Some(owner),
            Some(repo),
            Some("releases"),
            Some("download"),
            [tag @ .., file_name],
        ) if !tag.is_empty() => Ok(ReleaseAsset {
            owner,
            repo,
            tag: tag.join("/"),
            file_name,
        }),
        _ => bail!("{url} is not a GitHub release asset URL"),
    }
}

/// Pairs every new URL with the previous installer it replaces.
///
/// A pair is made only when the previous installer's URL, with the previous version replaced by the
/// new one, is exactly the new URL. Every previous installer must be used exactly once.
fn pair_with_previous<'a>(
    previous: &'a InstallerManifest,
    urls: &[Url],
    previous_version: &str,
    new_version: &str,
) -> Result<Vec<&'a Installer>> {
    if previous.installers.is_empty() {
        bail!("the previous version has no installers to carry over");
    }
    for installer in &previous.installers {
        let installer_type = installer.r#type.or(previous.r#type);
        if !matches!(
            installer_type,
            Some(InstallerType::Portable | InstallerType::Zip)
        ) {
            bail!(
                "the previous installer {} is {installer_type:?}, not portable or zip, so it has to be downloaded",
                installer.url
            );
        }
        if installer.product_code.is_some()
            || installer
                .apps_and_features_entries
                .iter()
                .any(|entry| entry.display_version().is_some() || entry.product_code().is_some())
        {
            bail!(
                "the previous installer {} records a version or product code, so it has to be downloaded",
                installer.url
            );
        }
    }
    if urls.len() != previous.installers.len() {
        bail!(
            "{} URLs were given but the previous version has {} installers; every installer must be replaced, so it has to be downloaded",
            urls.len(),
            previous.installers.len()
        );
    }

    let mut taken = vec![false; previous.installers.len()];
    let mut paired = Vec::with_capacity(urls.len());
    for url in urls {
        let position = previous
            .installers
            .iter()
            .enumerate()
            .position(|(index, installer)| {
                !taken[index]
                    && installer.url.as_str().contains(previous_version)
                    && installer
                        .url
                        .as_str()
                        .replace(previous_version, new_version)
                        == url.as_str()
                    && url
                        .override_architecture()
                        .is_none_or(|architecture| architecture == installer.architecture)
            });
        let Some(position) = position else {
            bail!(
                "{url} does not match any previous installer URL with the version changed, so it has to be downloaded"
            );
        };
        taken[position] = true;
        paired.push(&previous.installers[position]);
    }
    Ok(paired)
}

/// Builds the new installer entries from the previous ones and the hashes GitHub records.
pub async fn installers_from_releases(
    github: &GitHub,
    previous: &InstallerManifest,
    urls: &[Url],
    previous_version: &str,
    new_version: &str,
) -> Result<Vec<Installer>> {
    let paired = pair_with_previous(previous, urls, previous_version, new_version)?;

    let mut installers = Vec::with_capacity(urls.len());
    for (url, previous_installer) in urls.iter().zip(paired) {
        let asset = parse_release_asset(url)?;
        let digest = github
            .get_release_asset_digest(asset.owner, asset.repo, &asset.tag, asset.file_name)
            .await?
            .ok_or_else(|| {
                eyre!(
                    "release {} of {}/{} has no file named {}",
                    asset.tag,
                    asset.owner,
                    asset.repo,
                    asset.file_name
                )
            })?;
        let Some(sha_256) = digest.sha_256 else {
            bail!(
                "GitHub has no checksum for {} (it only records them for files uploaded since mid-2025), so it has to be downloaded",
                asset.file_name
            );
        };

        let mut installer = previous_installer.clone();
        installer.url = url.inner().clone();
        installer.sha_256 =
            serde_json::from_value::<Sha256String>(upper_case_hash(&sha_256).into())?;
        installer.release_date = digest.published.or(installer.release_date);
        installers.push(installer);
    }
    Ok(installers)
}

/// winget-pkgs writes hashes in upper case; GitHub reports them in lower case.
fn upper_case_hash(hash: &str) -> String {
    hash.trim().to_ascii_uppercase()
}

#[cfg(test)]
mod tests {
    #[test]
    fn github_hashes_are_written_in_upper_case() {
        assert_eq!(
            super::upper_case_hash(
                "f418ae83e63046a94a7b5f3a44bf3a169f66e689164856ecee02547131c73931"
            ),
            "F418AE83E63046A94A7B5F3A44BF3A169F66E689164856ECEE02547131C73931"
        );
    }

    use indoc::indoc;

    use super::{pair_with_previous, parse_release_asset};
    use crate::engine::manifests::url::Url;
    use winget_types::installer::InstallerManifest;

    fn manifest(installer_type: &str) -> InstallerManifest {
        serde_yaml::from_str(&format!(
            indoc! {"
                PackageIdentifier: Microsoft.PowerToys
                PackageVersion: 0.80.0
                InstallerType: {}
                Installers:
                - Architecture: x64
                  InstallerUrl: https://github.com/microsoft/PowerToys/releases/download/v0.80.0/PowerToys-x64.zip
                  InstallerSha256: 3F79BB7B435B05321651DAEFD374CDC681DC06FAA65E374E38337B88CA046DEA
                - Architecture: arm64
                  InstallerUrl: https://github.com/microsoft/PowerToys/releases/download/v0.80.0/PowerToys-arm64.zip
                  InstallerSha256: 3F79BB7B435B05321651DAEFD374CDC681DC06FAA65E374E38337B88CA046DEA
                ManifestType: installer
                ManifestVersion: 1.10.0
            "},
            installer_type
        ))
        .unwrap()
    }

    fn url(value: &str) -> Url {
        value.parse().unwrap()
    }

    const X64: &str =
        "https://github.com/microsoft/PowerToys/releases/download/v0.81.0/PowerToys-x64.zip";
    const ARM64: &str =
        "https://github.com/microsoft/PowerToys/releases/download/v0.81.0/PowerToys-arm64.zip";

    #[test]
    fn pairs_each_url_in_any_order() {
        let previous = manifest("zip");
        let paired =
            pair_with_previous(&previous, &[url(ARM64), url(X64)], "0.80.0", "0.81.0").unwrap();
        assert_eq!(paired[0].architecture.to_string(), "arm64");
        assert_eq!(paired[1].architecture.to_string(), "x64");
    }

    #[test]
    fn accepts_portable_installers() {
        assert!(
            pair_with_previous(
                &manifest("portable"),
                &[url(X64), url(ARM64)],
                "0.80.0",
                "0.81.0"
            )
            .is_ok()
        );
    }

    #[test]
    fn rejects_installers_that_need_the_file() {
        let error = pair_with_previous(
            &manifest("inno"),
            &[url(X64), url(ARM64)],
            "0.80.0",
            "0.81.0",
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("has to be downloaded"),
            "{error}"
        );
    }

    #[test]
    fn rejects_a_different_number_of_urls() {
        let error =
            pair_with_previous(&manifest("zip"), &[url(X64)], "0.80.0", "0.81.0").unwrap_err();
        assert!(error.to_string().contains("1 URLs were given"), "{error}");
    }

    #[test]
    fn rejects_a_url_that_is_not_the_previous_one_with_the_new_version() {
        let other = "https://github.com/microsoft/PowerToys/releases/download/v0.81.0/PowerToys-renamed.zip";
        assert!(
            pair_with_previous(
                &manifest("zip"),
                &[url(X64), url(other)],
                "0.80.0",
                "0.81.0"
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_the_same_url_twice() {
        assert!(
            pair_with_previous(&manifest("zip"), &[url(X64), url(X64)], "0.80.0", "0.81.0")
                .is_err()
        );
    }

    #[test]
    fn splits_a_release_asset_url() {
        let url = url(X64);
        let asset = parse_release_asset(&url).unwrap();
        assert_eq!((asset.owner, asset.repo), ("microsoft", "PowerToys"));
        assert_eq!(
            (asset.tag.as_str(), asset.file_name),
            ("v0.81.0", "PowerToys-x64.zip")
        );
    }

    #[test]
    fn rejects_urls_outside_github_releases() {
        assert!(
            parse_release_asset(&url(
                "https://dl.google.com/chrome/install/latest/chrome_installer.exe"
            ))
            .is_err()
        );
        assert!(
            parse_release_asset(&url(
                "https://github.com/microsoft/terminal/archive/refs/heads/main.zip"
            ))
            .is_err()
        );
    }
}
