//! Installer analysis: reads an installer file and works out what WinGet
//! needs to know about it (type, architecture, versions, nested files).
//!
//! This crate has no network, GitHub or terminal code. The two things it
//! cannot decide itself, the archive size limit and prompts, are handed in
//! by the program that uses it (see [`limits::set_max_extracted_bytes`]).

mod analyzer;
pub mod extensions;
pub mod installers;
pub mod limits;
pub mod read;
mod r#trait;
pub mod traits;

pub use analyzer::Analyzer;
pub use r#trait::Installers;
