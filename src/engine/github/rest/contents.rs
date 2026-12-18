//! Reading a directory's files through public endpoints, which need no token.

use reqwest::Method;
use serde::Deserialize;

use super::{
    super::{
        GitHubError,
        client::{GitHub, GitHubFile},
        utils::PackagePath,
    },
    transport::SendJson,
};

#[derive(Deserialize)]
struct ContentEntry {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    download_url: Option<String>,
}

impl GitHub {
    /// Returns the name and text of every file directly inside `path`.
    ///
    /// Uses the REST contents endpoint for the listing and the raw download URLs for the text, so
    /// it works without a token (subject to GitHub's lower anonymous rate limit).
    pub async fn get_directory_texts_public(
        &self,
        owner: &str,
        repo: &str,
        path: &PackagePath,
    ) -> Result<Vec<GitHubFile>, GitHubError> {
        let entries = self
            .rest(
                Method::GET,
                &format!("repos/{owner}/{repo}/contents/{path}"),
            )
            .send_json::<Vec<ContentEntry>>()
            .await?;

        let mut files = Vec::new();
        for entry in entries {
            let (true, Some(url)) = (entry.kind == "file", entry.download_url) else {
                continue;
            };
            let text = self
                .0
                .get(url)
                .send()
                .await?
                .error_for_status()?
                .text()
                .await?;
            files.push(GitHubFile::new(entry.name, text));
        }
        Ok(files)
    }
}

#[cfg(test)]
mod tests {
    use super::ContentEntry;

    #[test]
    fn parses_a_contents_listing() {
        let json = r#"[
            {"name":"Microsoft.PowerToys.installer.yaml","type":"file","download_url":"https://raw.githubusercontent.com/microsoft/winget-pkgs/master/a.yaml"},
            {"name":"sub","type":"dir","download_url":null}
        ]"#;
        let entries = serde_json::from_str::<Vec<ContentEntry>>(json).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].kind, "file");
        assert!(entries[0].download_url.is_some());
        assert_eq!(entries[1].kind, "dir");
        assert!(entries[1].download_url.is_none());
    }
}
