use anstream::println;
use bitflags::bitflags;
use clap::Parser;
use color_eyre::Result;
use futures_util::TryFutureExt;
use indicatif::ProgressBar;
use secrecy::SecretString;

use crate::engine::{
    commands::utils::SPINNER_TICK_RATE, github::client::GitHub, prompts::multi_select_prompt,
    terminal::success, token::TokenManager,
};

#[derive(Parser)]
#[command(
    about = "Finds branches from the fork of the upstream repository that have had a merged or closed pull request to the upstream repository from them, prompting for which ones to delete"
)]
#[clap(visible_alias = "clean")]
pub struct Cleanup {
    #[arg(long, help = "Only delete merged branches")]
    only_merged: bool,

    #[arg(long, help = "Only delete closed branches")]
    only_closed: bool,

    #[arg(
        short,
        long,
        env = "CI",
        help = "Automatically delete all relevant branches"
    )]
    all: bool,

    #[arg(
        short,
        long,
        env = "GITHUB_TOKEN",
        hide_env_values = true,
        help = "GitHub personal access token with the `public_repo` scope"
    )]
    token: Option<SecretString>,
}

impl Cleanup {
    pub async fn run(self) -> Result<()> {
        let token_manager = TokenManager::handle(self.token).await?;
        let github = GitHub::new(token_manager)?;

        let merge_state = MergeState::from((self.only_merged, self.only_closed));

        let pb = ProgressBar::new_spinner().with_message(format!(
            "Retrieving branches that have a {} pull request associated with them",
            merge_state.label()
        ));
        pb.enable_steady_tick(SPINNER_TICK_RATE);

        // Get all fork branches with an associated pull request to the upstream repository
        let (pr_branch_map, repository_id) = github
            .get_username()
            .and_then(|username| github.get_branches(username, merge_state))
            .await?;

        pb.finish_and_clear();

        // Exit if there are no branches to delete
        if pr_branch_map.is_empty() {
            println!(
                "There are no {} pull requests with branches that can be deleted",
                merge_state.label()
            );
            return Ok(());
        }

        let chosen_pr_branches = if self.all {
            pr_branch_map.keys().collect()
        } else {
            // Show a multi-selection prompt for which branches to delete, with all options pre-selected
            multi_select_prompt(
                "Please select branches to delete:",
                pr_branch_map.keys().collect(),
                true,
                0,
            )?
        };

        if chosen_pr_branches.is_empty() {
            println!("No branches have been deleted");
            return Ok(());
        }

        // Get branch names from chosen pull requests
        let branches_to_delete = chosen_pr_branches
            .into_iter()
            .filter_map(|pull_request| pr_branch_map.get(pull_request).map(String::as_str))
            .collect::<Vec<_>>();

        pb.reset();
        let branches_count = branches_to_delete.len();
        let branch_word = if branches_count == 1 {
            "branch"
        } else {
            "branches"
        };
        pb.set_message(format!("Deleting {branches_count} selected {branch_word}"));
        pb.enable_steady_tick(SPINNER_TICK_RATE);

        github
            .delete_branches(&repository_id, branches_to_delete)
            .await?;

        pb.finish_and_clear();

        println!(
            "{} deleted {branches_count} selected {branch_word}",
            success()
        );

        Ok(())
    }
}

// Using bitflags instead of an enum to allow combining multiple states (MERGED, CLOSED)
bitflags! {
    #[derive(Copy, Clone, PartialEq, Eq)]
    pub struct MergeState: u8 {
        const MERGED = 1 << 0;
        const CLOSED = 1 << 1;
    }
}

impl MergeState {
    const fn label(self) -> &'static str {
        match self {
            Self::MERGED => "merged",
            Self::CLOSED => "closed",
            _ => "merged or closed",
        }
    }
}

impl From<(bool, bool)> for MergeState {
    fn from((only_merged, only_closed): (bool, bool)) -> Self {
        match (only_merged, only_closed) {
            (true, false) => Self::MERGED,
            (false, true) => Self::CLOSED,
            _ => Self::all(),
        }
    }
}
