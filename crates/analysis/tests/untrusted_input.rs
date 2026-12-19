//! Damaged or hostile installer files must give an error, never a panic.

use std::io::Cursor;
use std::panic::{AssertUnwindSafe, catch_unwind};

use pkgscout_analysis::Analyzer;
use pkgscout_analysis::installers::pe::PE;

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

/// A minimal valid 64-bit PE file with the given sections, so mutated copies
/// get past the header checks and into the installer detectors.
fn pe_with_sections(sections: &[(&str, &[u8])]) -> Vec<u8> {
    const FILE_ALIGN: usize = 0x200;
    let headers_end = 0x80 + 4 + 20 + 240 + sections.len() * 40;
    let mut data_start = headers_end.next_multiple_of(FILE_ALIGN);
    let mut out = vec![0u8; data_start];
    out[..2].copy_from_slice(b"MZ");
    out[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
    out[0x80..0x84].copy_from_slice(b"PE\0\0");
    let coff = 0x84;
    out[coff..coff + 2].copy_from_slice(&0x8664u16.to_le_bytes()); // AMD64
    out[coff + 2..coff + 4].copy_from_slice(&(sections.len() as u16).to_le_bytes());
    out[coff + 16..coff + 18].copy_from_slice(&240u16.to_le_bytes()); // optional header size
    out[coff + 18..coff + 20].copy_from_slice(&0x0022u16.to_le_bytes());
    let opt = coff + 20;
    out[opt..opt + 2].copy_from_slice(&0x20bu16.to_le_bytes()); // PE32+
    out[opt + 32..opt + 36].copy_from_slice(&0x1000u32.to_le_bytes()); // section alignment
    out[opt + 36..opt + 40].copy_from_slice(&(FILE_ALIGN as u32).to_le_bytes());
    out[opt + 56..opt + 60].copy_from_slice(&0x10000u32.to_le_bytes()); // size of image
    out[opt + 60..opt + 64]
        .copy_from_slice(&(headers_end.next_multiple_of(FILE_ALIGN) as u32).to_le_bytes());
    out[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes()); // data directories
    let table = opt + 240;
    for (index, (name, body)) in sections.iter().enumerate() {
        let entry = table + index * 40;
        out[entry..entry + name.len().min(8)]
            .copy_from_slice(&name.as_bytes()[..name.len().min(8)]);
        let size = body.len().next_multiple_of(FILE_ALIGN);
        out[entry + 8..entry + 12].copy_from_slice(&(body.len() as u32).to_le_bytes()); // virtual size
        out[entry + 12..entry + 16].copy_from_slice(&(0x1000 * (index as u32 + 1)).to_le_bytes());
        out[entry + 16..entry + 20].copy_from_slice(&(size as u32).to_le_bytes());
        out[entry + 20..entry + 24].copy_from_slice(&(data_start as u32).to_le_bytes());
        let mut padded = body.to_vec();
        padded.resize(size, 0);
        out.extend_from_slice(&padded);
        data_start += size;
    }
    out
}

#[test]
fn the_stub_pe_is_valid() {
    let stub = pe_with_sections(&[(".text", b"code"), (".wixburn", &[0u8; 64])]);
    let mut reader = Cursor::new(stub);
    assert!(
        PE::read_from(&mut reader).is_ok(),
        "the test stub must parse as a PE"
    );
}

#[test]
fn mutated_installer_stubs_never_panic() {
    let overlays: [&[u8]; 4] = [
        b"\xEF\xBE\xAD\xDENullsoftInst\0\0\0\0\0\0\0\0\0\0\0\0",
        b"Inno Setup Setup Data (6.2.0)\0\0\0\0\0\0\0\0\0\0\0\0",
        b"ADVINSTSFX\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
        b"7z\xBC\xAF\x27\x1C\0\x04\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
    ];
    // `UNTRUSTED_CASES` and `UNTRUSTED_SEED` allow a longer local run.
    let env_number = |name: &str, default: u64| {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(default)
    };
    let mut random = Xorshift(env_number("UNTRUSTED_SEED", 0xD1B5_4A32_D192_ED03));
    let mut panics = Vec::new();
    for case in 0..env_number("UNTRUSTED_CASES", 800) as usize {
        let mut noise = vec![0u8; 256 + (random.next() % 1024) as usize];
        random.fill(&mut noise);
        let overlay = overlays[case % overlays.len()];
        noise[..overlay.len()].copy_from_slice(overlay);
        let sections: Vec<(&str, &[u8])> = if case % 2 == 0 {
            vec![
                (".text", &noise[..64]),
                (".wixburn", &noise),
                (".rsrc", &noise[..128]),
            ]
        } else {
            vec![
                (".text", &noise[..64]),
                (".data", &noise),
                (".rsrc", &noise[64..192]),
            ]
        };
        let mut data = pe_with_sections(&sections);
        // Flip a few bytes anywhere, then sometimes cut the file short.
        for _ in 0..(random.next() % 8) {
            let at = (random.next() as usize) % data.len();
            data[at] = data[at].wrapping_add(1 + (random.next() % 255) as u8);
        }
        if case % 3 == 0 {
            let keep = (random.next() as usize) % data.len();
            data.truncate(keep);
        }
        if std::env::var_os("UNTRUSTED_TRACE").is_some() {
            eprintln!(
                "case {case} overlay {} len {}",
                case % overlays.len(),
                data.len()
            );
        }
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let mut reader = Cursor::new(data.clone());
            let _ = Analyzer::new(&mut reader, "setup.exe");
        }));
        if outcome.is_err() {
            panics.push(format!("case {case}, {} bytes", data.len()));
        }
    }
    assert!(panics.is_empty(), "panicked on: {panics:#?}");
}
