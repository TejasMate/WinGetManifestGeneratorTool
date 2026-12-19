//! Damaged or hostile installer files must give an error, never a panic.

use std::io::Cursor;
use std::panic::{AssertUnwindSafe, catch_unwind};

use pkgscout_analysis::Analyzer;

/// Small deterministic generator, so a failure can be repeated.
struct Xorshift(u64);

impl Xorshift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn fill(&mut self, buffer: &mut [u8]) {
        for byte in buffer {
            *byte = self.next().to_le_bytes()[0];
        }
    }
}

/// Start of a file with the right magic for its extension, then noise.
fn sample(extension: &str, random: &mut Xorshift, length: usize) -> Vec<u8> {
    let mut data = vec![0u8; length.max(512)];
    random.fill(&mut data);
    match extension {
        "exe" => {
            data[..2].copy_from_slice(b"MZ");
            data[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
            data[0x80..0x84].copy_from_slice(b"PE\0\0");
        }
        "msi" => data[..8].copy_from_slice(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]),
        _ => data[..4].copy_from_slice(&[b'P', b'K', 3, 4]),
    }
    data
}

#[test]
fn garbage_installers_never_panic() {
    let mut random = Xorshift(0x9E37_79B9_7F4A_7C15);
    let mut panics = Vec::new();
    for extension in ["exe", "msi", "msix", "appx", "msixbundle", "zip"] {
        for round in 0..300 {
            let length = (random.next() % 4096) as usize;
            let data = sample(extension, &mut random, length);
            let name = format!("installer.{extension}");
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                let mut reader = Cursor::new(data.clone());
                let _ = Analyzer::new(&mut reader, &name);
            }));
            if outcome.is_err() {
                panics.push(format!("{name} round {round} length {}", data.len()));
            }
        }
    }
    assert!(panics.is_empty(), "panicked on: {panics:#?}");
}

#[test]
fn empty_and_tiny_files_never_panic() {
    for extension in ["exe", "msi", "msix", "appx", "msixbundle", "zip"] {
        for length in 0..64usize {
            let name = format!("installer.{extension}");
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                let mut reader = Cursor::new(vec![0u8; length]);
                let _ = Analyzer::new(&mut reader, &name);
            }));
            assert!(outcome.is_ok(), "{name} of {length} zero bytes panicked");
        }
    }
}
