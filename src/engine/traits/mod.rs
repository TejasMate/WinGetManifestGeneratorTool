pub mod name;
pub use pkgscout_analysis::traits::path;

use std::{mem, sync::LazyLock};

use html2text::render::{TaggedLine, TextDecorator};
pub use name::Name;
use regex::Regex;
use winget_types::{
    Manifest, PackageVersion,
    locale::{DefaultLocaleManifest, LocaleManifest, ReleaseNotes},
    url::{PackageUrl, ReleaseNotesUrl},
};

use super::github::{client::GitHubValues, graphql::types::Html};

struct GitHubHtmlDecorator;

impl TextDecorator for GitHubHtmlDecorator {
    type Annotation = ();

    fn decorate_link_start(&mut self, _url: &str) -> (String, Self::Annotation) {
        (String::new(), ())
    }

    fn decorate_link_end(&mut self) -> String {
        String::new()
    }

    fn decorate_em_start(&self) -> (String, Self::Annotation) {
        (String::new(), ())
    }

    fn decorate_em_end(&self) -> String {
        String::new()
    }

    fn decorate_strong_start(&self) -> (String, Self::Annotation) {
        (String::new(), ())
    }

    fn decorate_strong_end(&self) -> String {
        String::new()
    }

    fn decorate_strikeout_start(&self) -> (String, Self::Annotation) {
        (String::new(), ())
    }

    fn decorate_strikeout_end(&self) -> String {
        String::new()
    }

    fn decorate_code_start(&self) -> (String, Self::Annotation) {
        (String::new(), ())
    }

    fn decorate_code_end(&self) -> String {
        String::new()
    }

    fn decorate_preformat_first(&self) -> Self::Annotation {}

    fn decorate_preformat_cont(&self) -> Self::Annotation {}

    fn decorate_image(&mut self, _src: &str, title: &str) -> (String, Self::Annotation) {
        (title.to_string(), ())
    }

    fn header_prefix(&self, _level: usize) -> String {
        String::new()
    }

    fn quote_prefix(&self) -> String {
        String::from("> ")
    }

    fn unordered_item_prefix(&self) -> String {
        String::from("- ")
    }

    fn ordered_item_prefix(&self, i: i64) -> String {
        format!("{i}. ")
    }

    fn make_subblock_decorator(&self) -> Self {
        Self
    }

    fn finalise(&mut self, _links: Vec<String>) -> Vec<TaggedLine<()>> {
        Vec::new()
    }
}

pub trait FromHtml {
    fn from_html(html: &Html) -> Option<Self>
    where
        Self: Sized;
}

impl FromHtml for ReleaseNotes {
    fn from_html(html: &Html) -> Option<Self> {
        // Strings that have whitespace before newlines get escaped and treated as literal strings
        // in YAML so this regex identifies any amount of whitespace and duplicate newlines
        static NEWLINE_REGEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+\n").unwrap());

        html2text::from_read_with_decorator(html.as_bytes(), usize::MAX, GitHubHtmlDecorator)
            .ok()
            .and_then(|text| Self::new(NEWLINE_REGEX.replace_all(&text, "\n")).ok())
    }
}

pub trait LocaleExt {
    fn update(
        &mut self,
        package_version: &PackageVersion,
        github_values: &mut Option<GitHubValues>,
        release_notes_url: Option<&ReleaseNotesUrl>,
        package_url: Option<&PackageUrl>,
    );
}

impl LocaleExt for LocaleManifest {
    fn update(
        &mut self,
        package_version: &PackageVersion,
        github_values: &mut Option<GitHubValues>,
        release_notes_url: Option<&ReleaseNotesUrl>,
        package_url: Option<&PackageUrl>,
    ) {
        self.package_version.clone_from(package_version);
        if let Some(package_url) = package_url {
            self.package_url = Some(package_url.clone());
        }
        self.release_notes_url = release_notes_url
            .or_else(|| github_values.as_ref()?.release_notes_url())
            .cloned();
        self.manifest_type = Self::TYPE;
        self.update_manifest_version();
    }
}

impl LocaleExt for DefaultLocaleManifest {
    fn update(
        &mut self,
        package_version: &PackageVersion,
        github_values: &mut Option<GitHubValues>,
        release_notes_url: Option<&ReleaseNotesUrl>,
        package_url: Option<&PackageUrl>,
    ) {
        self.package_version.clone_from(package_version);
        if let Some(package_url) = package_url {
            self.package_url = Some(package_url.clone());
        }
        if self.publisher_url.is_none() {
            self.publisher_url = github_values
                .as_mut()
                .map(|values| mem::take(&mut values.publisher_url));
        }
        if self.publisher_support_url.is_none() {
            self.publisher_support_url = github_values
                .as_mut()
                .and_then(|values| values.issues_url.take());
        }
        if self.package_url.is_none() {
            self.package_url = github_values
                .as_ref()
                .map(|values| values.package_url.clone());
        }
        if self.license_url.is_none() {
            self.license_url = github_values
                .as_mut()
                .and_then(|values| values.license_url.take());
        }
        if self.tags.is_empty() {
            self.tags = github_values
                .as_mut()
                .map(|values| mem::take(&mut values.topics))
                .unwrap_or_default();
        }
        self.release_notes_url = release_notes_url
            .or_else(|| github_values.as_ref()?.release_notes_url())
            .cloned();
        self.release_notes = github_values
            .as_mut()
            .and_then(|values| values.release_notes.take());
        self.manifest_type = Self::TYPE;
        self.update_manifest_version();
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use winget_types::{
        PackageVersion,
        locale::{DefaultLocaleManifest, LocaleManifest},
        url::PackageUrl,
    };

    use super::LocaleExt;

    const OLD_URL: &str = "https://github.com/microsoft/terminal";
    const NEW_URL: &str = "https://microsoft.com/";

    fn package_url(url: &str) -> PackageUrl {
        PackageUrl::from_str(url).unwrap()
    }

    fn default_locale() -> DefaultLocaleManifest {
        DefaultLocaleManifest {
            package_url: Some(package_url(OLD_URL)),
            ..DefaultLocaleManifest::default()
        }
    }

    fn locale() -> LocaleManifest {
        LocaleManifest {
            package_url: Some(package_url(OLD_URL)),
            ..LocaleManifest::default()
        }
    }

    #[test]
    fn default_locale_replaces_package_url_when_one_is_given() {
        let mut manifest = default_locale();
        let version = PackageVersion::from_str("1.0.0").unwrap();
        manifest.update(&version, &mut None, None, Some(&package_url(NEW_URL)));
        assert_eq!(manifest.package_url, Some(package_url(NEW_URL)));
    }

    #[test]
    fn locale_replaces_package_url_when_one_is_given() {
        let mut manifest = locale();
        let version = PackageVersion::from_str("1.0.0").unwrap();
        manifest.update(&version, &mut None, None, Some(&package_url(NEW_URL)));
        assert_eq!(manifest.package_url, Some(package_url(NEW_URL)));
    }

    #[test]
    fn default_locale_keeps_package_url_when_none_is_given() {
        let mut manifest = default_locale();
        let version = PackageVersion::from_str("1.0.0").unwrap();
        manifest.update(&version, &mut None, None, None);
        assert_eq!(manifest.package_url, Some(package_url(OLD_URL)));
    }

    #[test]
    fn locale_keeps_package_url_when_none_is_given() {
        let mut manifest = locale();
        let version = PackageVersion::from_str("1.0.0").unwrap();
        manifest.update(&version, &mut None, None, None);
        assert_eq!(manifest.package_url, Some(package_url(OLD_URL)));
    }
}
