use std::{
    collections::BTreeSet,
    fmt::{Debug, Display},
    io::{self, BufRead, IsTerminal, Write},
    ops::BitOr,
    str::FromStr,
};

use bitflags::Flags;
use color_eyre::eyre::{Result, bail};
use winget_types::{
    LanguageTag, PackageIdentifier, PackageVersion,
    installer::{
        Command, FileExtension, InstallerReturnCode, PortableCommandAlias, Protocol,
        UpgradeBehavior,
        switches::{CustomSwitch, SilentSwitch, SilentWithProgressSwitch},
    },
    locale::{
        Author, Copyright, Description, License, Moniker, PackageName, Publisher, ShortDescription,
        Tag,
    },
    url::{
        CopyrightUrl, LicenseUrl, PackageUrl, PublisherSupportUrl, PublisherUrl, ReleaseNotesUrl,
    },
};

use crate::engine::{commands::utils::environment::CI, traits::Name};

fn non_interactive_error(context: &str) -> color_eyre::Report {
    color_eyre::eyre::eyre!(
        "non-interactive session (cannot prompt for {context}): pass --submit/--yes, --exit, or provide the required CLI flags"
    )
}

fn ensure_interactive(context: &str) -> Result<()> {
    if *CI || !io::stdin().is_terminal() {
        return Err(non_interactive_error(context));
    }
    Ok(())
}

fn read_line(prompt: &str) -> io::Result<String> {
    if *CI || !io::stdin().is_terminal() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "non-interactive session (cannot prompt for '{prompt}'): pass --submit/--yes, --exit, or provide the required CLI flags"
            ),
        ));
    }
    let mut stderr = io::stderr().lock();
    write!(stderr, "{prompt} ")?;
    stderr.flush()?;
    drop(stderr);
    let mut line = String::new();
    let bytes = io::stdin().lock().read_line(&mut line)?;
    if bytes == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "input stream closed",
        ));
    }
    Ok(line.trim().to_string())
}

pub trait TextPrompt: Name {
    fn help_message() -> Option<&'static str> {
        None
    }

    fn placeholder() -> Option<&'static str> {
        None
    }
}

impl TextPrompt for PackageIdentifier {
    fn help_message() -> Option<&'static str> {
        Some("Package Identifiers are in the format of Publisher.Package")
    }

    fn placeholder() -> Option<&'static str> {
        Some("Publisher.Package")
    }
}

impl TextPrompt for PackageVersion {
    fn help_message() -> Option<&'static str> {
        Some("Example: 1.2.3")
    }
}

impl TextPrompt for Moniker {
    fn help_message() -> Option<&'static str> {
        Some("Example: vscode")
    }
}

impl TextPrompt for Description {}
impl TextPrompt for ShortDescription {}

impl TextPrompt for LanguageTag {
    fn help_message() -> Option<&'static str> {
        Some("Example: en-US")
    }
}

impl TextPrompt for Publisher {
    fn help_message() -> Option<&'static str> {
        Some("Example: Microsoft Corporation")
    }
}

impl TextPrompt for License {
    fn help_message() -> Option<&'static str> {
        Some("Example: MIT, GPL-3.0, Freeware, Proprietary")
    }
}

impl TextPrompt for SilentSwitch {
    fn help_message() -> Option<&'static str> {
        Some("Example: /S, -verysilent, /qn, --silent, /exenoui")
    }
}

impl TextPrompt for SilentWithProgressSwitch {
    fn help_message() -> Option<&'static str> {
        Some("Example: /S, -silent, /qb, /exebasicui")
    }
}

impl TextPrompt for CustomSwitch {
    fn help_message() -> Option<&'static str> {
        Some("Example: /norestart, -norestart")
    }
}

impl TextPrompt for Copyright {
    fn help_message() -> Option<&'static str> {
        Some("Example: Copyright (c) Microsoft Corporation")
    }
}

impl TextPrompt for Author {}
impl TextPrompt for PublisherUrl {}

impl TextPrompt for PackageName {
    fn help_message() -> Option<&'static str> {
        Some("Example: Microsoft Teams")
    }
}

impl TextPrompt for PackageUrl {}
impl TextPrompt for LicenseUrl {}
impl TextPrompt for PublisherSupportUrl {}
impl TextPrompt for CopyrightUrl {}
impl TextPrompt for ReleaseNotesUrl {}
impl TextPrompt for PortableCommandAlias {}

pub fn optional_prompt<T, U>(parameter: Option<T>, default: Option<U>) -> Result<Option<T>>
where
    T: FromStr + TextPrompt,
    <T as FromStr>::Err: Display + Debug + Sync + Send + 'static,
    U: AsRef<str>,
{
    if let Some(value) = parameter {
        return Ok(Some(value));
    }
    ensure_interactive(T::name())?;
    let default_str = default.as_ref().map(U::as_ref);
    if let Some(help) = T::help_message() {
        eprintln!("  ({help})");
    }
    loop {
        let prompt = match default_str {
            Some(def) => format!("{} [{def}]:", T::name()),
            None => format!("{} (optional):", T::name()),
        };
        let input = read_line(&prompt)?;
        let effective = if input.is_empty() {
            default_str.unwrap_or("")
        } else {
            &input
        };
        if effective.is_empty() {
            return Ok(None);
        }
        match effective.parse::<T>() {
            Ok(parsed) => return Ok(Some(parsed)),
            Err(err) => eprintln!("Invalid value: {err}"),
        }
    }
}

pub fn required_prompt<T, U>(parameter: Option<T>, default: Option<U>) -> Result<T>
where
    T: FromStr + TextPrompt,
    <T as FromStr>::Err: Display,
    U: AsRef<str>,
{
    if let Some(value) = parameter {
        return Ok(value);
    }
    ensure_interactive(T::name())?;
    let default_str = default.as_ref().map(U::as_ref);
    if let Some(help) = T::help_message() {
        eprintln!("  ({help})");
    }
    loop {
        let prompt = match (default_str, T::placeholder()) {
            (Some(def), _) => format!("{} [{def}]:", T::name()),
            (None, Some(ph)) => format!("{} ({ph}):", T::name()),
            (None, None) => format!("{}:", T::name()),
        };
        let input = read_line(&prompt)?;
        let effective = if input.is_empty() {
            default_str.unwrap_or("")
        } else {
            &input
        };
        if effective.is_empty() {
            eprintln!("A value is required.");
            continue;
        }
        match effective.parse::<T>() {
            Ok(parsed) => return Ok(parsed),
            Err(err) => eprintln!("Invalid value: {err}"),
        }
    }
}

pub fn confirm_prompt(message: &str) -> Result<bool> {
    ensure_interactive(message)?;
    loop {
        let input = read_line(&format!("{message} [y/N]:"))?;
        match input.to_ascii_lowercase().as_str() {
            "" | "n" | "no" => return Ok(false),
            "y" | "yes" => return Ok(true),
            _ => eprintln!("Please answer y or n."),
        }
    }
}

pub fn text_length_prompt(message: &str, min_len: usize, max_len: usize) -> Result<String> {
    ensure_interactive(message)?;
    loop {
        let input = read_line(&format!("{message}:"))?;
        if input.len() < min_len {
            eprintln!("Input must be at least {min_len} characters.");
            continue;
        }
        if input.len() > max_len {
            eprintln!("Input must be at most {max_len} characters.");
            continue;
        }
        return Ok(input);
    }
}

pub trait ListPrompt: Name {
    const MAX_ITEMS: u16;

    fn plural_name() -> String {
        Self::name().to_string()
    }

    fn help_message() -> &'static str;
}

impl ListPrompt for InstallerReturnCode {
    const MAX_ITEMS: u16 = 16;

    fn plural_name() -> String {
        "Installer return codes".to_owned()
    }

    fn help_message() -> &'static str {
        "List of additional non-zero installer success exit codes other than known default values by winget"
    }
}

impl ListPrompt for Protocol {
    const MAX_ITEMS: u16 = 16;

    fn plural_name() -> String {
        "Protocols".to_owned()
    }

    fn help_message() -> &'static str {
        "List of protocols the package provides a handler for. Example: http, https"
    }
}

impl ListPrompt for FileExtension {
    const MAX_ITEMS: u16 = 512;

    fn plural_name() -> String {
        "File extensions".to_owned()
    }

    fn help_message() -> &'static str {
        "List of file extensions the package could support"
    }
}

impl ListPrompt for Tag {
    const MAX_ITEMS: u16 = 16;

    fn help_message() -> &'static str {
        "Example: zip, c++, photos, OBS"
    }
}

impl ListPrompt for Command {
    const MAX_ITEMS: u16 = 16;

    fn plural_name() -> String {
        "Commands".to_owned()
    }

    fn help_message() -> &'static str {
        "List of commands or aliases to run the package"
    }
}

pub fn list_prompt<T>() -> Result<BTreeSet<T>>
where
    T: FromStr + ListPrompt + Ord,
    <T as FromStr>::Err: Display,
{
    ensure_interactive(&T::plural_name())?;
    const DELIMITERS: [char; 2] = [' ', ','];
    eprintln!("  ({})", T::help_message());
    loop {
        let input = read_line(&format!(
            "{} (comma/space separated, optional):",
            T::plural_name()
        ))?;
        let raw_items: BTreeSet<&str> = input
            .split(|c| DELIMITERS.contains(&c))
            .filter(|s| !s.is_empty())
            .collect();
        if raw_items.len() > T::MAX_ITEMS as usize {
            eprintln!(
                "There is a maximum of {} items. There were {} provided.",
                T::MAX_ITEMS,
                raw_items.len()
            );
            continue;
        }
        let mut parsed = BTreeSet::new();
        let mut invalid = false;
        for item in raw_items {
            match item.parse::<T>() {
                Ok(val) => {
                    parsed.insert(val);
                }
                Err(err) => {
                    eprintln!("{item}: {err}");
                    invalid = true;
                    break;
                }
            }
        }
        if !invalid {
            return Ok(parsed);
        }
    }
}

pub trait AllItems {
    type Item: Display;

    fn all() -> impl IntoIterator<Item = Self::Item>;
}

impl AllItems for UpgradeBehavior {
    type Item = Self;

    fn all() -> impl IntoIterator<Item = Self::Item> {
        [
            Self::Item::Install,
            Self::Item::UninstallPrevious,
            Self::Item::Deny,
        ]
    }
}

pub fn radio_prompt<T>() -> Result<T>
where
    T: Name + AllItems<Item = T> + Display,
{
    let items: Vec<T> = <T as AllItems>::all().into_iter().collect();
    select_prompt(&format!("{}:", T::name()), items)
}

pub fn select_prompt<T: Display>(message: &str, mut options: Vec<T>) -> Result<T> {
    if options.is_empty() {
        bail!("no options available for selection");
    }
    ensure_interactive(message)?;
    eprintln!("{message}");
    for (idx, item) in options.iter().enumerate() {
        eprintln!("  [{}] {item}", idx + 1);
    }
    loop {
        let input = read_line("Enter choice number [1]:")?;
        let idx = if input.is_empty() {
            1usize
        } else if let Ok(n) = input.parse::<usize>() {
            n
        } else {
            eprintln!("Please enter a number between 1 and {}.", options.len());
            continue;
        };
        if (1..=options.len()).contains(&idx) {
            return Ok(options.swap_remove(idx - 1));
        }
        eprintln!("Please enter a number between 1 and {}.", options.len());
    }
}

pub fn check_prompt<T>() -> Result<T>
where
    T: Name + Flags + Display + BitOr<Output = T> + Copy,
{
    let flags: Vec<T> = T::all().iter().collect();
    let chosen = multi_select_prompt(&format!("{}:", T::name()), flags, false, 0)?;
    Ok(chosen.into_iter().fold(T::empty(), |acc, flag| acc | flag))
}

pub fn multi_select_prompt<T: Display>(
    message: &str,
    options: Vec<T>,
    all_by_default: bool,
    min_selected: usize,
) -> Result<Vec<T>> {
    if options.is_empty() {
        return Ok(Vec::new());
    }
    ensure_interactive(message)?;
    eprintln!("{message}");
    for (idx, item) in options.iter().enumerate() {
        eprintln!("  [{}] {item}", idx + 1);
    }
    let default_hint = if all_by_default { "all" } else { "none" };
    loop {
        let input = read_line(&format!(
            "Enter comma-separated numbers, 'all', or empty for {default_hint}:"
        ))?;
        let indices: Vec<usize> = if input.is_empty() {
            if all_by_default {
                (0..options.len()).collect()
            } else {
                Vec::new()
            }
        } else if input.eq_ignore_ascii_case("all") {
            (0..options.len()).collect()
        } else {
            let mut parsed = Vec::new();
            let mut ok = true;
            for part in input
                .split(|c: char| c == ',' || c.is_whitespace())
                .filter(|s| !s.is_empty())
            {
                match part.parse::<usize>() {
                    Ok(n) if (1..=options.len()).contains(&n) => {
                        if !parsed.contains(&(n - 1)) {
                            parsed.push(n - 1);
                        }
                    }
                    _ => {
                        eprintln!(
                            "Invalid selection '{part}'; expected 1..={}.",
                            options.len()
                        );
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                continue;
            }
            parsed
        };
        if indices.len() < min_selected {
            eprintln!("Please select at least {min_selected} item(s).");
            continue;
        }
        let chosen_set: BTreeSet<usize> = indices.into_iter().collect();
        return Ok(options
            .into_iter()
            .enumerate()
            .filter_map(|(i, item)| chosen_set.contains(&i).then_some(item))
            .collect());
    }
}

/// The terminal prompts for a zip archive's nested installer files.
pub trait ZipPrompt {
    fn prompt(&mut self) -> Result<()>;
}

impl<R: std::io::Read + std::io::Seek> ZipPrompt for pkgscout_analysis::installers::zip::Zip<R> {
    fn prompt(&mut self) -> Result<()> {
        self.prompt_with(
            |files| multi_select_prompt("Select the nested files:", files, false, 1),
            || optional_prompt::<PortableCommandAlias, &str>(None, None),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_interactive_error_names_flags() {
        let err = non_interactive_error("Submit").to_string();
        assert!(err.contains("non-interactive session"));
        assert!(err.contains("--submit/--yes"));
    }
}
