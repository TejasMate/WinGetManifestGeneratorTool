//! Archive size limits live in the analysis crate; this registers the
//! configured cap (`download.max_download_mb`) with it.

pub use pkgscout_analysis::limits::*;

/// Hand the configured limit to the analysis crate. Call once at start.
pub fn register() {
    set_max_extracted_bytes(|| {
        let mb = crate::settings().download.max_download_mb;
        (mb > 0).then(|| mb.saturating_mul(1024 * 1024))
    });
}
