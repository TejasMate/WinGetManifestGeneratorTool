#[cfg(all(feature = "openssl", feature = "rustls"))]
compile_error!("`openssl` and `rustls` are mutually exclusive. Please enable only one.");

pub use pkgscout_analysis as analysis;
pub mod commands;
pub mod download;
pub mod github;
pub mod limits;
pub mod manifests;
pub mod prompts;
pub mod terminal;
pub mod token;
pub mod traits;
pub mod update_state;
