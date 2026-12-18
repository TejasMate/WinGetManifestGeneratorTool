use std::io::Write;

use clap::{Args, Parser};
use color_eyre::Result;
use secrecy::SecretString;
use winget_types::PackageIdentifier;

use crate::engine::{github::client::GitHub, token::TokenManager};

#[derive(Parser)]
#[command(about = "Lists all versions for a given package")]
#[clap(visible_alias = "list-versions")]
pub struct ListVersions {
    #[arg()]
    package_identifier: PackageIdentifier,

    #[command(flatten)]
    output_type: OutputType,

    #[arg(long, help = "Output the number of versions the package has")]
    count: bool,

    #[arg(
        short,
        long,
        env = "GITHUB_TOKEN",
        hide_env_values = true,
        help = "GitHub personal access token with the `public_repo` scope"
    )]
    token: Option<SecretString>,
}

#[derive(Args)]
#[group(multiple = false)]
struct OutputType {
    #[arg(long, help = "Output the versions as JSON")]
    json: bool,

    #[arg(long, help = "Output the versions as prettified JSON")]
    pretty_json: bool,

    #[arg(long, help = "Output the versions as YAML")]
    yaml: bool,
}

impl ListVersions {
    pub async fn run(self) -> Result<()> {
        let token_manager = TokenManager::handle(self.token).await?;
        let github = GitHub::new(token_manager)?;

        let versions = github.get_versions(&self.package_identifier).await?;

        let mut stdout_lock = anstream::stdout().lock();
        match self.output_type {
            OutputType {
                pretty_json: true, ..
            } => serde_json::to_writer_pretty(&mut stdout_lock, &versions)?,
            OutputType { json: true, .. } => serde_json::to_writer(&mut stdout_lock, &versions)?,
            OutputType { yaml: true, .. } => serde_yaml::to_writer(&mut stdout_lock, &versions)?,
            _ => {
                for version in &versions {
                    writeln!(&mut stdout_lock, "{version}")?;
                }
            }
        }

        if self.count {
            let count = versions.len();
            if count == 1 {
                writeln!(stdout_lock, "There is {count} version")?;
            } else {
                writeln!(stdout_lock, "There are {count} versions")?;
            }
        }

        Ok(())
    }
}
