//! The Xbox's EEPROM: 256 bytes with the console's settings and its hard
//! disk's key. A part of it is sealed with a key that only the kernel has.
//! Its layout and the sealing follow xemu's `eeprom_generation.c` (Mike
//! Davis, Ryan Wendland), and the kernel's exports nxdk's `xboxkrnl.h`.

use sha1::{Digest, Sha1};
use snapshot::Snap;

use crate::smbus::Chip;

pub(crate) const LEN: usize = 256;
const KEY_LEN: usize = 16;

/// Offsets in the EEPROM.
mod at {
    use std::ops::Range;
    pub const HASH: Range<usize> = 0x00..0x14;
    /// A random number, the hard disk's key and the region.
    pub const SEALED: Range<usize> = 0x14..0x30;
    pub const REGION: usize = 0x2c;
    pub const CHECKSUM: usize = 0x30;
    pub const FACTORY: Range<usize> = 0x34..0x60;
    pub const SERIAL: usize = 0x34;
    pub const MAC: usize = 0x40;
    pub const VIDEO_STANDARD: usize = 0x58;
    pub const USER_CHECKSUM: usize = 0x60;
    pub const USER: Range<usize> = 0x64..0xc0;
}

const NORTH_AMERICA: u32 = 1;
const NTSC_M_60_HZ: u32 = 0x0040_0100;

#[derive(Snap)]
pub(crate) struct Eeprom {
    data: [u8; LEN],
    /// The kernel's key, once it is known and the data is sealed with it.
    key: Option<[u8; KEY_LEN]>,
}

impl Default for Eeprom {
    /// A new console's.
    fn default() -> Eeprom {
        let random = Sha1::digest(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos().to_le_bytes());
        let mut d = [0; LEN];
        d[at::SEALED.start..at::REGION - 4].copy_from_slice(&random);
        d[at::REGION..][..4].copy_from_slice(&NORTH_AMERICA.to_le_bytes());
        for (digit, n) in d[at::SERIAL..][..12].iter_mut().zip(random) {
            *digit = b'0' + n % 10;
        }
        d[at::MAC..][..6].copy_from_slice(&[0x00, 0x50, 0xf2, random[12], random[13], random[14]]);
        d[at::VIDEO_STANDARD..][..4].copy_from_slice(&NTSC_M_60_HZ.to_le_bytes());
        let mut e = Eeprom::new(d);
        e.update_checksums();
        e
    }
}

impl Eeprom {
    /// One with these contents, from a console or from `open`.
    pub fn new(data: [u8; LEN]) -> Eeprom {
        Eeprom { data, key: None }
    }

    pub fn mac(&self) -> [u8; 6] {
        self.data[at::MAC..][..6].try_into().unwrap()
    }

    fn update_checksums(&mut self) {
        for (sum, part) in [(at::CHECKSUM, at::FACTORY), (at::USER_CHECKSUM, at::USER)] {
            let sum_of = checksum(&self.data[part]);
            self.data[sum..sum + 4].copy_from_slice(&sum_of.to_le_bytes());
        }
    }

    fn is_open(&self) -> bool {
        self.data[at::HASH] == [0; 20]
    }

    /// Seals an open EEPROM with the key of the kernel in `ram`, if there is one.
    pub fn seal(&mut self, ram: &[u8]) {
        if !self.is_open() {
            return;
        }
        let Some(key) = kernel_key(ram) else { return };
        let hash = hmac(&key, &self.data[at::SEALED]);
        rc4(&hmac(&key, &hash), &mut self.data[at::SEALED]);
        self.data[at::HASH].copy_from_slice(&hash);
        self.key = Some(key);
    }

    /// The contents without the seal that `seal` made, for a kernel with another key.
    pub fn open(&self) -> Vec<u8> {
        let mut data = self.data.to_vec();
        let Some(key) = &self.key else { return data };
        let hash = hmac(key, &data[at::HASH]);
        rc4(&hash, &mut data[at::SEALED]);
        if hmac(key, &data[at::SEALED])[..] == data[at::HASH] {
            data[at::HASH].fill(0);
            data
        } else {
            self.data.to_vec()
        }
    }
}

impl Chip for Eeprom {
    fn read(&mut self, reg: u8) -> u8 {
        self.data[reg as usize]
    }

    fn write(&mut self, reg: u8, v: u8) {
        self.data[reg as usize] = v;
    }
}

fn checksum(data: &[u8]) -> u32 {
    let sum: u64 = data.as_chunks().0.iter().map(|w| u32::from_le_bytes(*w) as u64).sum();
    !((sum >> 32) as u32).wrapping_add(sum as u32)
}

fn hmac(key: &[u8; KEY_LEN], message: &[u8]) -> [u8; 20] {
    let pad = |with: u8| {
        let mut block = [with; 64];
        block.iter_mut().zip(key).for_each(|(b, k)| *b ^= k);
        block
    };
    let inner = Sha1::new().chain_update(pad(0x36)).chain_update(message).finalize();
    Sha1::new().chain_update(pad(0x5c)).chain_update(inner).finalize().into()
}

fn rc4(key: &[u8], data: &mut [u8]) {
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

/// Where the kernel is in RAM.
const KERNEL_AT: usize = 0x1_0000;
/// The kernel's export `XboxEEPROMKey`.
const EEPROM_KEY_ORDINAL: usize = 321;

/// The kernel's key for the EEPROM, by its export table.
fn kernel_key(ram: &[u8]) -> Option<[u8; KEY_LEN]> {
    let image = ram.get(KERNEL_AT..)?;
    let word = |off: usize| Some(u32::from_le_bytes(image.get(off..off.checked_add(4)?)?.try_into().unwrap()) as usize);
    if image.get(..2)? != b"MZ" {
        return None;
    }
    let header = word(0x3c)?;
    if image.get(header..header.checked_add(4)?)? != b"PE\0\0" {
        return None;
    }
    let exports = word(header + 0x78)?;
    let index = EEPROM_KEY_ORDINAL.checked_sub(word(exports + 0x10)?)?;
    if index >= word(exports + 0x14)? {
        return None;
    }
    let key = word(word(exports + 0x1c)? + 4 * index)?;
    let key: [u8; KEY_LEN] = image.get(key..key.checked_add(KEY_LEN)?)?.try_into().unwrap();
    (key != [0; KEY_LEN]).then_some(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; KEY_LEN] = *b"not a real key!!";

    fn put(ram: &mut [u8], off: usize, v: u32) {
        ram[KERNEL_AT + off..][..4].copy_from_slice(&v.to_le_bytes());
    }

    fn ram_with_kernel(key: &[u8; KEY_LEN]) -> Vec<u8> {
        let mut ram = vec![0; 0x2_0000];
        ram[KERNEL_AT..][..2].copy_from_slice(b"MZ");
        put(&mut ram, 0x3c, 0x80);
        ram[KERNEL_AT + 0x80..][..4].copy_from_slice(b"PE\0\0");
        put(&mut ram, 0x80 + 0x78, 0x1000);
        put(&mut ram, 0x1010, 1);
        put(&mut ram, 0x1014, 366);
        put(&mut ram, 0x101c, 0x2000);
        put(&mut ram, 0x2000 + 4 * 320, 0x3000);
        ram[KERNEL_AT + 0x3000..][..KEY_LEN].copy_from_slice(key);
        ram
    }

    #[test]
    fn the_seal_opens_with_the_kernels_key_and_hides_the_disk_key() {
        let mut e = Eeprom::default();
        let open = e.open();
        e.seal(&ram_with_kernel(&KEY));
        assert_ne!(e.data[at::SEALED], open[at::SEALED]);
        assert_ne!(e.data[at::HASH], [0; 20]);
        assert_eq!(e.data[0x30..], open[0x30..]);
        assert_eq!(e.open(), open);
    }

    #[test]
    fn an_eeprom_from_a_console_keeps_its_own_seal() {
        let mut e = Eeprom::default();
        e.seal(&ram_with_kernel(b"another key here"));
        let console = e.data;
        let mut e = Eeprom::new(console);
        e.seal(&ram_with_kernel(&KEY));
        assert_eq!(e.data, console);
        assert_eq!(e.open(), console);
    }

    #[test]
    fn it_stays_open_until_a_kernel_is_in_memory() {
        let mut e = Eeprom::default();
        e.seal(&vec![0; 0x2_0000]);
        assert!(e.is_open());
        e.seal(&[]);
        assert!(e.is_open());
    }

    #[test]
    fn rc4_and_hmac_give_the_published_results() {
        let mut text = *b"Plaintext";
        rc4(b"Key", &mut text);
        assert_eq!(text, [0xbb, 0xf3, 0x16, 0xe8, 0xd9, 0x40, 0xaf, 0x0a, 0xd3]);
        assert_eq!(hmac(&[0; 16], b"")[..4], [0xfb, 0xdb, 0x1d, 0x1b]);
    }
}
