use anstream::println;
use clap::Parser;
use color_eyre::eyre::Result;
use owo_colors::OwoColorize;

use crate::engine::{prompts::confirm_prompt, terminal::success, token::TokenManager};

#[derive(Parser)]
#[command(about = "Remove the stored token")]
#[clap(visible_alias = "delete")]
pub struct RemoveToken {
    #[arg(
        short = 'y',
        long = "yes",
        help = "Skip the confirmation prompt to delete the token"
    )]
    skip_prompt: bool,
}

impl RemoveToken {
    pub fn run(self) -> Result<()> {
        let credential = TokenManager::credential()?;

        if matches!(
            credential.get_password().err(),
            Some(keyring_core::Error::NoEntry)
        ) {
            println!("No token is currently stored in the platform's secure storage");
        }

        let confirm = self.skip_prompt
            || confirm_prompt("Would you like to remove the currently stored token?")?;

        if confirm {
            credential.delete_credential()?;
            println!(
                "{} deleted the stored token from the platform's secure storage",
                success()
            );
        } else {
            println!("{}", "No token was deleted".cyan());
        }

        Ok(())
    }
}
