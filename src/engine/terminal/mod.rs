mod hyperlink;

pub use hyperlink::{Hyperlinkable, SUPPORTS_HYPERLINKS};
use owo_colors::OwoColorize;

/// Returns "Successfully" highlighted in green, for messages that report success
pub fn success() -> String {
    "Successfully".green().to_string()
}
