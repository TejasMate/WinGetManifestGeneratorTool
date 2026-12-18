//! Size cap for files copied out of an archive, so a corrupted or hostile
//! archive cannot fill the disk. The cap is `download.max_download_mb`.

use std::io::{self, Read, Write};

/// The largest file taken out of an archive, in bytes; `None` when the
/// limit is turned off (`max_download_mb = 0`).
pub fn max_extracted_bytes() -> Option<u64> {
    let mb = crate::settings().download.max_download_mb;
    (mb > 0).then(|| mb.saturating_mul(1024 * 1024))
}

/// Copy `reader` to `writer`, failing once more than `limit` bytes were read.
pub fn copy_capped<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    limit: Option<u64>,
) -> io::Result<u64> {
    let Some(limit) = limit else {
        return io::copy(reader, writer);
    };
    let copied = io::copy(&mut reader.by_ref().take(limit.saturating_add(1)), writer)?;
    if copied > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "an archive entry is larger than the limit of {limit} bytes (download.max_download_mb)"
            ),
        ));
    }
    Ok(copied)
}

/// [`copy_capped`] with the configured limit.
pub fn copy_extracted<R: Read, W: Write>(reader: &mut R, writer: &mut W) -> io::Result<u64> {
    copy_capped(reader, writer, max_extracted_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_up_to_the_limit() {
        let mut out = Vec::new();
        assert_eq!(
            copy_capped(&mut &[1u8; 10][..], &mut out, Some(10)).unwrap(),
            10
        );
        assert_eq!(out.len(), 10);
    }

    #[test]
    fn fails_past_the_limit() {
        let mut out = Vec::new();
        let error = copy_capped(&mut &[1u8; 11][..], &mut out, Some(10)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(out.len() <= 11, "stops reading soon after the limit");
    }

    #[test]
    fn no_limit_copies_everything() {
        let mut out = Vec::new();
        assert_eq!(
            copy_capped(&mut &[1u8; 50][..], &mut out, None).unwrap(),
            50
        );
    }
}
