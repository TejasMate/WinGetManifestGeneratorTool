use clap::{Args, Subcommand};

use crate::engine::commands::token::{remove::RemoveToken, update::UpdateToken};

#[derive(Args)]
#[command(about = "Manage the stored GitHub access token")]
pub struct TokenArgs {
    #[command(subcommand)]
    pub command: TokenCommands,
}
#[derive(Subcommand)]
pub enum TokenCommands {
    Update(UpdateToken),
    Remove(RemoveToken),
}
