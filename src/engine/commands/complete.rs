use clap::{CommandFactory, Parser};
use clap_complete::{Shell, generate};
use color_eyre::{Result, Section, eyre::eyre};

use crate::Cli;

#[derive(Parser)]
#[command(
    about = "Outputs an autocompletion script for the given shell",
    long_about = "Outputs an autocompletion script for the given shell. Example usage:\n\n\
        Bash: echo \"source <(pkgscout complete bash)\" >> ~/.bashrc\n\
        Elvish: echo \"eval (pkgscout complete elvish | slurp)\" >> ~/.elvish/rc.elv\n\
        Fish: echo \"source (pkgscout complete fish | psub)\" >> ~/.config/fish/config.fish\n\
        PowerShell: echo \"pkgscout complete powershell | Out-String | Invoke-Expression\" >> $PROFILE\n\
        Zsh: echo \"source <(pkgscout complete zsh)\" >> ~/.zshrc"
)]
#[clap(visible_alias = "autocomplete")]
pub struct Complete {
    #[arg(
        help = "Specifies the shell for which to generate the completion script",
        long_help = "Specifies the shell for which to generate the completion script.\n\nIf not provided, the shell will be inferred based on the current environment."
    )]
    shell: Option<Shell>,
}

impl Complete {
    pub fn run(self) -> Result<()> {
        use std::io::Write;

        let Some(shell) = self.shell.or_else(Shell::from_env) else {
            return Err(
                eyre!("Unable to determine the current shell from the environment")
                    .suggestion("Specify shell explicitly"),
            );
        };

        let mut command = Cli::command();
        let command_name = command.get_name().to_owned();
        let mut buffer = Vec::new();
        generate(shell, &mut command, command_name, &mut buffer);
        if let Err(err) = anstream::stdout().write_all(&buffer)
            && err.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(err.into());
        }

        Ok(())
    }
}
