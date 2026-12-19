//! Size cap for files copied out of an archive, so a corrupted or hostile
//! archive cannot fill the disk. The cap is `download.max_download_mb` in
//! the program that uses this crate.

use std::io::{self, Read, Write};
use std::sync::OnceLock;

/// Where the limit comes from. The program sets this once at start; the
/// default is 4 GiB.
static LIMIT_SOURCE: OnceLock<fn() -> Option<u64>> = OnceLock::new();

const DEFAULT_LIMIT: u64 = 4096 * 1024 * 1024;

/// Set the function that gives the largest file taken out of an archive, in
/// bytes (`None` for no limit). Only the first call counts.
pub fn set_max_extracted_bytes(source: fn() -> Option<u64>) {
    let _ = LIMIT_SOURCE.set(source);
}

/// The largest file taken out of an archive, in bytes; `None` when the
/// limit is turned off.
pub fn max_extracted_bytes() -> Option<u64> {
    LIMIT_SOURCE
        .get()
        .map_or(Some(DEFAULT_LIMIT), |source| source())
}

/// A safe `Vec::with_capacity` size for a length read from a file: sizes in
/// installer headers are not trusted, so the vector grows with the data that
/// really arrives instead of reserving what the header claims.
pub fn capped_capacity(len: u64) -> usize {
    usize::try_from(len.min(1 << 20)).unwrap_or(1 << 20)
}

/// Read exactly `len` bytes. The buffer grows with the bytes that arrive, so a
/// header that claims gigabytes cannot reserve them, and a claim above the
/// archive limit is refused.
pub fn read_vec<R: Read>(reader: &mut R, len: u64) -> io::Result<Vec<u8>> {
    if max_extracted_bytes().is_some_and(|limit| len > limit) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("a length of {len} bytes in the file is larger than the limit"),
        ));
    }
    let mut data = Vec::with_capacity(capped_capacity(len));
    reader.take(len).read_to_end(&mut data)?;
    if data.len() as u64 != len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(data)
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

/// A byte budget shared by every entry taken out of one archive, so many
/// entries cannot together write more than the limit.
#[derive(Debug)]
pub struct ExtractBudget {
    remaining: Option<u64>,
}

impl ExtractBudget {
    /// A budget of `limit` bytes; `None` is unlimited.
    pub const fn new(limit: Option<u64>) -> Self {
        Self { remaining: limit }
    }

    /// A budget of the configured limit (`download.max_download_mb`).
    pub fn configured() -> Self {
        Self::new(max_extracted_bytes())
    }

    /// Copy one entry, charging its size to the budget.
    pub fn copy<R: Read, W: Write>(&mut self, reader: &mut R, writer: &mut W) -> io::Result<u64> {
        let copied = copy_capped(reader, writer, self.remaining).map_err(|error| {
            if error.kind() == io::ErrorKind::InvalidData {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the archive's entries together are larger than the limit (download.max_download_mb)",
                )
            } else {
                error
            }
        })?;
        if let Some(remaining) = &mut self.remaining {
            *remaining -= copied;
        }
        Ok(copied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_vec_does_not_reserve_what_a_header_claims() {
        let mut short: &[u8] = &[1, 2, 3];
        let error = read_vec(&mut short, u32::MAX.into()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        let mut exact: &[u8] = &[1, 2, 3];
        assert_eq!(read_vec(&mut exact, 3).unwrap(), vec![1, 2, 3]);
        assert!(capped_capacity(u64::MAX) <= 1 << 20);
    }

    #[test]
    fn budget_is_shared_across_entries() {
        let mut budget = ExtractBudget::new(Some(25));
        let mut out = Vec::new();
        assert_eq!(budget.copy(&mut &[1u8; 10][..], &mut out).unwrap(), 10);
        assert_eq!(budget.copy(&mut &[1u8; 10][..], &mut out).unwrap(), 10);
        let error = budget.copy(&mut &[1u8; 10][..], &mut out).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("together"), "{error}");
    }

    #[test]
    fn unlimited_budget_never_fails() {
        let mut budget = ExtractBudget::new(None);
        let mut out = Vec::new();
        for _ in 0..3 {
            budget.copy(&mut &[1u8; 10][..], &mut out).unwrap();
        }
    }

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
