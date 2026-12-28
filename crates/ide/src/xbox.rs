//! The Xbox's DVD drive and its discs. Such a disc shows a short video to
//! every drive, and its game partition only after a dialogue with the kernel:
//! challenges from a table in the disc's security sector, which Microsoft has
//! signed and which differs for each title. Its layout follows
//! <https://xboxdevwiki.net/Xbox_Game_Disc>, Mike Melanson's
//! <https://multimedia.cx/eggs/xbox-sphinx-protocol/> and Ryan Wendland's
//! patch for xemu (<https://github.com/xemu-project/xemu/pull/1659>).

use std::io;
use std::path::Path;

use sha1::{Digest, Sha1};

use crate::backend::BlockBackend;

const SECTOR: u64 = 2048;
/// Where the game partition of a whole disc starts.
const GAME_AT: u64 = 0x1830_0000;
/// The volume descriptor in the game partition.
const DESCRIPTOR_AT: u64 = 32 * SECTOR;
const MAGIC: &[u8; 20] = b"MICROSOFT*XBOX*MEDIA";
/// The sectors that a drive shows before the dialogue.
const VIDEO_SECTORS: u64 = 6992;

/// What the drive answers to a request for the security sector.
pub const STRUCTURE_LEN: usize = 0x664;
/// Bytes in front of the sector's contents in that answer.
const HEADER: usize = 4;

/// Offsets in that answer.
mod at {
    use std::ops::Range;
    pub const BOOK: usize = 0x004;
    /// Empty on a disc, but not in every dump.
    pub const FILLER: Range<usize> = 0x014..0x304;
    pub const COUNT: usize = 0x305;
    pub const TABLE: Range<usize> = 0x306..0x403;
    pub const GENERATION: usize = 0x4a2;
    pub const KEY: Range<usize> = 0x4a3..0x4cf;
    pub const HASHED: Range<usize> = 0x004..0x4cf;
    pub const HASH: Range<usize> = 0x4cf..0x4e3;
}

const ENTRY_LEN: usize = 11;
const RC4_KEY_LEN: usize = 7;

/// The security sector of a disc.
pub struct Security {
    structure: Vec<u8>,
    /// Number, value and response.
    challenges: Vec<(u8, [u8; 4], [u8; 4])>,
}

impl Security {
    /// From the sector itself, or from what an Xbox's drive answers.
    pub fn new(dump: &[u8]) -> Result<Security, String> {
        let mut structure = vec![0; STRUCTURE_LEN];
        structure[..2].copy_from_slice(&(STRUCTURE_LEN as u16 - 2).to_be_bytes());
        match dump.len() {
            STRUCTURE_LEN => structure.copy_from_slice(dump),
            2048 => structure[HEADER..].copy_from_slice(&dump[..STRUCTURE_LEN - HEADER]),
            n => return Err(format!("a security sector has 2048 or {STRUCTURE_LEN} bytes, not {n}")),
        }
        if !intact(&structure) {
            structure[at::FILLER].fill(0);
            if !intact(&structure) {
                return Err("the security sector is damaged".into());
            }
        }
        let mut table = structure[at::TABLE].to_vec();
        rc4(&Sha1::digest(&structure[at::KEY])[..RC4_KEY_LEN], &mut table);
        let count = structure[at::COUNT] as usize;
        let challenges = table.as_chunks::<ENTRY_LEN>().0.iter().take(count).map(|&[_, id, a, b, c, d, _, e, f, g, h]| (id, [a, b, c, d], [e, f, g, h])).collect();
        Ok(Security { structure, challenges })
    }

    /// The one that lies next to a disc image: under the image's name with
    /// `.ss` or `.ss.bin` at the end, or as `SS.bin` or `dvd_layout.bin`.
    pub fn beside(image: &Path) -> Result<Option<Security>, String> {
        let stem = image.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
        let names = [format!("{stem}.ss"), format!("{stem}.ss.bin"), format!("{stem}_ss.bin"), "ss.bin".into(), "dvd_layout.bin".into()];
        let folder = image.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let found = std::fs::read_dir(folder)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|file| Some((names.iter().position(|n| *n == file.file_name().to_string_lossy().to_lowercase())?, file.path())))
            .min();
        let Some((_, path)) = found else { return Ok(None) };
        let dump = std::fs::read(&path).map_err(|e| e.to_string());
        dump.and_then(|d| Security::new(&d)).map(Some).map_err(|e| format!("{}: {e}", path.display()))
    }

    fn response(&self, id: u8, value: [u8; 4]) -> Option<[u8; 4]> {
        self.challenges.iter().find(|c| (c.0, c.1) == (id, value)).map(|c| c.2)
    }
}

/// Whether the hash that Microsoft signed is right, made as the kernel makes it.
fn intact(structure: &[u8]) -> bool {
    let len = at::HASHED.len() as u32;
    Sha1::new().chain_update(len.to_le_bytes()).chain_update(&structure[at::HASHED]).finalize()[..] == structure[at::HASH]
}

pub fn rc4(key: &[u8], data: &mut [u8]) {
    let mut s: [u8; 256] = std::array::from_fn(|i| i as u8);
    let mut j = 0u8;
    for i in 0..256 {
        j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
        s.swap(i, j as usize);
    }
    let (mut i, mut j) = (0u8, 0u8);
    for b in data {
        i = i.wrapping_add(1);
        j = j.wrapping_add(s[i as usize]);
        s.swap(i as usize, j as usize);
        *b ^= s[s[i as usize].wrapping_add(s[j as usize]) as usize];
    }
}

/// An Xbox disc in the drive.
pub struct Disc {
    /// Where the game partition is in the image.
    game_at: u64,
    security: Option<Security>,
}

impl Disc {
    /// None if the image is not an Xbox disc's, neither a whole one's nor only its game partition's.
    pub fn new(image: &mut dyn BlockBackend, security: Option<Security>) -> io::Result<Option<Disc>> {
        for game_at in [0, GAME_AT] {
            let mut magic = [0; MAGIC.len()];
            let at = game_at + DESCRIPTOR_AT;
            if at + SECTOR > image.len() {
                break;
            }
            image.read_at(at, &mut magic)?;
            if magic == *MAGIC {
                return Ok(Some(Disc { game_at, security }));
            }
        }
        Ok(None)
    }

    pub fn has_security(&self) -> bool {
        self.security.is_some()
    }

    /// Whether this is a game partition alone on an ordinary disc, which every drive shows at once.
    pub fn is_burned(&self) -> bool {
        self.game_at == 0 && self.security.is_none()
    }
}

/// The page of the MODE commands for the dialogue.
pub const PAGE: u8 = 0x3e;
const PAGE_LEN: usize = 20;
const PARAMETER_HEADER: usize = 8;

/// What the Xbox's drive has and others have not. Its state outlasts a reset
/// of the bus, as the kernel restarts for each game and counts on it.
#[derive(Default, snapshot::Snap)]
pub(crate) struct Drive {
    pub installed: bool,
    #[snap(skip)]
    pub disc: Option<Disc>,
    authenticated: bool,
    game: bool,
    id: u8,
    value: [u8; 4],
}

impl Drive {
    pub fn with(disc: Option<Disc>) -> Drive {
        Drive { installed: true, disc, ..Drive::default() }
    }

    /// Forgets the dialogue, as with every move of the tray.
    pub fn lock(&mut self) {
        (self.authenticated, self.game, self.id, self.value) = (false, false, 0, [0; 4]);
    }

    /// First sector and number of sectors of what the drive shows of an Xbox disc.
    pub fn view(&self, image_sectors: u64) -> Option<View> {
        let d = self.disc.as_ref()?;
        Some(match (self.game, d.game_at) {
            _ if d.is_burned() => View::Image { first: 0, sectors: image_sectors },
            (true, at) => View::Image { first: at / SECTOR, sectors: image_sectors - at / SECTOR },
            (false, 0) => View::Blank { sectors: VIDEO_SECTORS },
            (false, _) => View::Image { first: 0, sectors: VIDEO_SECTORS },
        })
    }

    pub fn structure(&self) -> Option<&[u8]> {
        Some(&self.disc.as_ref()?.security.as_ref()?.structure)
    }

    /// The page, zeros after its length if there is no Xbox disc.
    pub fn page(&self) -> [u8; PAGE_LEN] {
        let mut p = [0; PAGE_LEN];
        (p[0], p[1]) = (PAGE, PAGE_LEN as u8 - 2);
        let Some(security) = self.disc.as_ref().and_then(|d| d.security.as_ref()) else { return p };
        p[2] = self.game as u8;
        p[3] = 1;
        p[4] = self.authenticated as u8;
        p[5] = security.structure[at::BOOK];
        p[6] = if security.structure[at::GENERATION] & 3 == 2 { 3 } else { 2 };
        p[7] = self.id;
        p[8..12].copy_from_slice(&self.value);
        p[12..16].copy_from_slice(&security.response(self.id, self.value).unwrap_or_default());
        p
    }

    /// Takes the parameters of a MODE SELECT.
    pub fn select(&mut self, parameters: &[u8]) {
        let Some(&[PAGE, _, game, _, _, _, _, id, a, b, c, d, ..]) = parameters.get(PARAMETER_HEADER..) else { return };
        let Some(security) = self.disc.as_ref().and_then(|d| d.security.as_ref()) else { return };
        (self.id, self.value) = (id, [a, b, c, d]);
        self.authenticated = security.response(self.id, self.value).is_some();
        self.game = self.authenticated && game != 0;
    }
}

pub(crate) enum View {
    Image { first: u64, sectors: u64 },
    /// The image lacks the video partition.
    Blank { sectors: u64 },
}

impl View {
    pub fn sectors(&self) -> u64 {
        match *self {
            View::Image { sectors, .. } | View::Blank { sectors } => sectors,
        }
    }
}
