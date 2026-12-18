//! Release asset lookups, used to read installer hashes without downloading the files.

use chrono::NaiveDate;
use reqwest::Method;
use serde::Deserialize;

use super::{
    super::{GitHubError, client::GitHub},
    transport::SendJson,
};

#[derive(Deserialize)]
struct Release {
    published_at: Option<String>,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    digest: Option<String>,
}

/// An installer file attached to a GitHub release, as far as its hash is known.
pub struct AssetDigest {
    /// The lowercase hex SHA-256 of the file, if GitHub recorded one.
    pub sha_256: Option<String>,
    /// The date the release was published.
    pub published: Option<NaiveDate>,
}

impl GitHub {
    /// Looks up a release asset by tag and file name through the public REST API.
    ///
    /// Returns `Ok(None)` when the release has no asset with that name. GitHub only records a
    /// digest for files uploaded since mid-2025, so [`AssetDigest::sha_256`] can be `None`.
    pub async fn get_release_asset_digest(
        &self,
        owner: &str,
        repo: &str,
        tag: &str,
        asset_name: &str,
    ) -> Result<Option<AssetDigest>, GitHubError> {
        let release = self
            .rest(
                Method::GET,
                &format!("repos/{owner}/{repo}/releases/tags/{tag}"),
            )
            .send_json::<Release>()
            .await?;

        let published = release.published_at.as_deref().and_then(parse_date);

        Ok(release
            .assets
            .into_iter()
            .find(|asset| asset.name == asset_name)
            .map(|asset| AssetDigest {
                sha_256: asset.digest.as_deref().and_then(parse_sha_256),
                published,
            }))
    }
}

/// Reads `sha256:<64 hex digits>` and returns the hex digits in lowercase.
fn parse_sha_256(digest: &str) -> Option<String> {
    let hex = digest.strip_prefix("sha256:")?;
    (hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| hex.to_ascii_lowercase())
}

/// Reads the date part of an RFC 3339 timestamp such as `2026-01-31T10:00:00Z`.
fn parse_date(timestamp: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(timestamp.get(..10)?, "%Y-%m-%d").ok()
}

#[cfg(test)]
mod tests {
    use super::{Release, parse_date, parse_sha_256};

    const HASH: &str = "3f79bb7b435b05321651daefd374cdc681dc06faa65e374e38337b88ca046dea";

    #[test]
    fn reads_a_sha256_digest() {
        assert_eq!(
            parse_sha_256(&format!("sha256:{HASH}")).as_deref(),
            Some(HASH)
        );
        assert_eq!(
            parse_sha_256(&format!("sha256:{}", HASH.to_uppercase())).as_deref(),
            Some(HASH)
        );
    }

    #[test]
    fn rejects_other_digests() {
        assert_eq!(parse_sha_256("sha1:abcdef"), None);
        assert_eq!(parse_sha_256("sha256:abc"), None);
        assert_eq!(parse_sha_256(&format!("sha256:{}z", &HASH[1..])), None);
    }

    #[test]
    fn reads_the_date_of_a_timestamp() {
        assert_eq!(
            parse_date("2026-01-31T10:00:00Z").map(|date| date.to_string()),
            Some("2026-01-31".to_owned())
        );
        assert_eq!(parse_date("soon"), None);
    }

    #[test]
    fn parses_a_release_with_and_without_digests() {
        let json = format!(
            r#"{{"published_at":"2026-01-31T10:00:00Z","assets":[
                {{"name":"new.zip","digest":"sha256:{HASH}"}},
                {{"name":"old.zip","digest":null}}]}}"#
        );
        let release = serde_json::from_str::<Release>(&json).unwrap();
        assert_eq!(release.assets.len(), 2);
        assert!(release.assets[0].digest.is_some());
        assert!(release.assets[1].digest.is_none());
    }
}
