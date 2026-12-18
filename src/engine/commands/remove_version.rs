use std::num::NonZeroU32;

use anstream::println;
use clap::Parser;
use color_eyre::eyre::{Result, bail};
use futures_util::TryFutureExt;
use owo_colors::OwoColorize;
use secrecy::SecretString;
use tokio::try_join;
use winget_types::{PackageIdentifier, PackageVersion};

use crate::engine::{
    github::{client::GitHub, upstream},
    prompts::{confirm_prompt, text_length_prompt},
    token::TokenManager,
};

#[derive(Parser)]
#[command(
    about = "Remove a version from the upstream repository (microsoft/winget-pkgs by default)",
    long_about = "Remove a version from the upstream repository (microsoft/winget-pkgs by default)\n\nTo remove a package, all versions of that package must be removed"
)]
pub struct RemoveVersion {
    #[arg(
        value_name = "PACKAGE_IDENTIFIER",
        help = "The package's unique identifier"
    )]
    package_identifier: PackageIdentifier,

    #[arg(short = 'v', long = "version", help = "The package's version")]
    package_version: PackageVersion,

    #[arg(short = 'r', long = "reason")]
    deletion_reason: Option<String>,

    #[arg(long, help = "List of issues that removing this version would resolve")]
    resolves: Vec<NonZeroU32>,

    #[arg(short, long)]
    submit: bool,

    #[arg(long, help = "Don't show the package removal warning")]
    no_warning: bool,

    #[arg(long, env = "OPEN_PR", help = "Open pull request link automatically")]
    open_pr: bool,

    #[arg(
        short,
        long,
        env = "GITHUB_TOKEN",
        hide_env_values = true,
        help = "GitHub personal access token with the `public_repo` scope"
    )]
    token: Option<SecretString>,
}

impl RemoveVersion {
    const MIN_REASON_LENGTH: usize = 4;
    const MAX_REASON_LENGTH: usize = 1000;

    /// Constructs a non-interactive removal request for in-process dead-URL removal.
    pub fn for_apply(package_id: &str, version: &str, reason: String) -> Result<Self> {
        let trimmed: String = reason.chars().take(Self::MAX_REASON_LENGTH).collect();
        Ok(Self {
            package_identifier: package_id.parse()?,
            package_version: version.parse()?,
            deletion_reason: Some(trimmed),
            resolves: Vec::new(),
            submit: true,
            no_warning: true,
            open_pr: false,
            token: None,
        })
    }

    /// Checks whether the target version still exists in upstream `winget-pkgs`.
    pub async fn verify_exists(&self, github: &GitHub) -> Result<bool> {
        let versions = github.get_versions(&self.package_identifier).await?;
        Ok(versions.contains(&self.package_version))
    }

    /// Submits the removal pull request to GitHub and returns its URL.
    pub async fn submit_removal(&self, github: &GitHub, reason: &str) -> Result<String> {
        let (fork, winget_pkgs, versions) = try_join!(
            github
                .get_username()
                .and_then(|current_user| github.get_winget_pkgs().owner(current_user).send()),
            github.get_winget_pkgs().send(),
            github.get_versions(&self.package_identifier)
        )?;

        if !versions.contains(&self.package_version) {
            bail!(
                "{} version {} does not exist in {}",
                self.package_identifier,
                self.package_version,
                upstream()
            );
        }

        let pull_request = github
            .remove_version()
            .identifier(&self.package_identifier)
            .version(&self.package_version)
            .reason(reason)
            .fork(&fork)
            .winget_pkgs(&winget_pkgs)
            .issue_resolves(&self.resolves)
            .send()
            .await?;

        Ok(pull_request.url().to_string())
    }

    /// Returns the stored deletion reason if already supplied.
    pub fn reason(&self) -> Option<&str> {
        self.deletion_reason.as_deref()
    }

    pub async fn run(self) -> Result<()> {
        let token_manager = TokenManager::handle(self.token.clone()).await?;

        if !self.no_warning {
            println!(
                "{}",
                "Packages should only be removed when necessary".yellow()
            );
        }

        let github = GitHub::new(&token_manager)?;
        let versions = github.get_versions(&self.package_identifier).await?;

        if !versions.contains(&self.package_version) {
            bail!(
                "{} version {} does not exist in {}",
                self.package_identifier,
                self.package_version,
                upstream()
            );
        }

        let latest_version = versions.last().unwrap_or_else(|| unreachable!());
        println!(
            "Latest version of {}: {}",
            self.package_identifier, latest_version
        );
        let deletion_reason = match self.deletion_reason.clone() {
            Some(reason) => reason,
            None => text_length_prompt(
                &format!(
                    "Give a reason for removing {} version {}",
                    self.package_identifier, self.package_version
                ),
                Self::MIN_REASON_LENGTH,
                Self::MAX_REASON_LENGTH,
            )?,
        };
        let should_remove_manifest = self.submit
            || confirm_prompt(&format!(
                "Would you like to make a pull request to remove {} {}?",
                self.package_identifier, self.package_version
            ))?;

        if !should_remove_manifest {
            return Ok(());
        }

        let pr_url = self.submit_removal(&github, &deletion_reason).await?;

        if self.open_pr {
            open::that(&pr_url)?;
        }

        Ok(())
    }
}
