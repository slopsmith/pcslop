//! Finds ROM images by their contents, so that files in a ROM folder may
//! have any name.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// A ROM image a board or card is known to run.
#[derive(Debug, PartialEq, Eq)]
pub struct Rom {
    pub name: &'static str,
    pub len: u64,
    /// In lower-case hex.
    pub sha256: &'static str,
}

/// The Radeon 9700 Pro video BIOSes the display works with.
pub const RADEON_9700_PRO: &[Rom] = &[Rom {
    name: "ATI 9700 Pro 128 MB, 2002-12-16",
    len: 53248,
    sha256: "b5f2cc06a65df77736deabc7a4266c40aaf45b8cf5eb9730945ed347f2c6d514",
}];

/// The Radeon X300 video BIOSes the display works with.
pub const RADEON_X300: &[Rom] = &[Rom {
    name: "ATI X300 128 MB, 2005-08-08",
    len: 53248,
    sha256: "37570861fa2a334839a7e8cc7dedf972f910a11452ee5dd802abb27d9b46992b",
}];

/// The Radeon X1600 video BIOSes the display works with.
pub const RADEON_X1600: &[Rom] = &[
    Rom {
        name: "Sapphire X1600 Pro 256 MB, 2006-01-12",
        len: 62464,
        sha256: "50cf8f81052d289476d24c5d744b84ff5f3f4a615d265ce81fe7cd52b7b7b54a",
    },
    Rom {
        name: "ATI Mobility X1600 128 MB, iMac, 2006",
        len: 63488,
        sha256: "1f95fb2e96bc66ca6c8bf421ada68a107cf7352698ff01f2be63a0256c51418d",
    },
    Rom {
        name: "ATI Mobility X1600 128 MB, iMac, 2006 (second panel)",
        len: 63488,
        sha256: "196274394d0285c0a5338e380f9650a023fb1694336f4b99a5e6724b701b2c0e",
    },
];

/// The GeForce 3 video BIOSes the display works with.
pub const GEFORCE3: &[Rom] = &[Rom {
    name: "VisionTek GeForce 3 64 MB, 3.20.00.10.02",
    len: 47104,
    sha256: "3d87adf924e694769696f874503256845d5ed214f74c920e994dff618b6a630c",
}];

pub fn sha256(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

pub struct Found {
    pub rom: &'static Rom,
    pub path: PathBuf,
    pub data: Vec<u8>,
}

/// Looks through `dirs` and their subdirectories for one of `wanted`, which
/// lists the preferred image first.
pub fn find(dirs: &[PathBuf], wanted: &'static [Rom]) -> Option<Found> {
    let mut best: Option<(usize, Found)> = None;
    for dir in dirs {
        search(dir, wanted, &mut best);
    }
    best.map(|(_, f)| f)
}

fn search(dir: &Path, wanted: &'static [Rom], best: &mut Option<(usize, Found)>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let (path, Ok(kind)) = (e.path(), e.file_type()) else { continue };
        if e.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        if kind.is_dir() {
            search(&path, wanted, best);
            continue;
        }
        let Ok(len) = std::fs::metadata(&path).map(|m| m.len()) else { continue };
        let better = best.as_ref().map_or(wanted.len(), |(rank, _)| *rank);
        if !wanted[..better].iter().any(|r| r.len == len) {
            continue;
        }
        let Ok(data) = std::fs::read(&path) else { continue };
        let hash = sha256(&data);
        if let Some(rank) = wanted[..better].iter().position(|r| r.sha256 == hash) {
            *best = Some((rank, Found { rom: &wanted[rank], path, data }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WANTED: &[Rom] = &[
        Rom { name: "new", len: 3, sha256: "96e31900cc68fc888c1780af22244926f630f384f956d03c71d042eedea86127" },
        Rom { name: "old", len: 3, sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad" },
    ];

    #[test]
    fn images_are_found_by_contents_with_the_preferred_one_first() {
        let dir = std::env::temp_dir().join(format!("pcslop-roms-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("boards/some board")).unwrap();
        let dirs = [dir.clone()];
        std::fs::write(dir.join("new.bin"), "xyz").unwrap();
        assert!(find(&dirs, WANTED).is_none(), "a file with a promising name but other contents is no match");
        std::fs::write(dir.join("a.bin"), "abc").unwrap();
        assert_eq!(find(&dirs, WANTED).unwrap().rom.name, "old");
        std::fs::write(dir.join("boards/some board/b.bin"), "bca").unwrap();
        let preferred = find(&dirs, WANTED).map(|f| f.rom.name);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(preferred, Some("new"));
    }
}
