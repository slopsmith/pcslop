//! SST's 25VF016B, a 2 MiB flash chip on the Serial Peripheral Interface. A
//! command is one transaction: an opcode, perhaps an address and data. The
//! chip writes single bytes, or a row of words that starts with the first
//! address, and refuses while its block protection bits are set.

use crate::flash;

const JEDEC_ID: [u8; 3] = [0xbf, 0x25, 0x41];

const STATUS_WRITABLE: u8 = 1 << 1;
/// BP0 to BP3, and BPL, which locks them only while a pin is low.
const STATUS_PROTECTION: u8 = 0b1011_1100;
const STATUS_PROTECTED_BLOCKS: u8 = 0b0011_1100;
const STATUS_ROW: u8 = 1 << 6;
const AFTER_POWER_ON: u8 = 0b0001_1100;

#[derive(snapshot::Snap)]
pub(crate) struct SpiFlash {
    status: u8,
    /// The last command allowed a write of the status register.
    status_open: bool,
    /// Where the next word of a row goes.
    row: u32,
}

impl SpiFlash {
    pub fn new() -> SpiFlash {
        SpiFlash { status: AFTER_POWER_ON, status_open: false, row: 0 }
    }

    /// Runs one command with the bytes that follow its opcode, and fills `reply`.
    pub fn command(&mut self, rom: &mut [u8], op: u8, sent: &[u8], reply: &mut [u8]) {
        if flash::trace() && !matches!(op, 0x03 | 0x05 | 0x0b) {
            eprintln!("flash: SPI {op:02x} {sent:02x?}, reads {}", reply.len());
        }
        reply.fill(0xff);
        let status_open = std::mem::take(&mut self.status_open);
        let at = match sent {
            [a, b, c, ..] => u32::from_be_bytes([0, *a, *b, *c]) as usize % rom.len(),
            _ => 0,
        };
        match (op, sent) {
            (0x03 | 0x0b, [_, _, _, ..]) => {
                for (i, b) in reply.iter_mut().enumerate() {
                    *b = rom[(at + i) % rom.len()];
                }
            }
            (0x05, _) => reply.fill(self.status),
            (0x9f, _) => reply.iter_mut().zip(JEDEC_ID.iter().cycle()).for_each(|(r, id)| *r = *id),
            (0x90 | 0xab, _) => {
                let id = [JEDEC_ID[0], JEDEC_ID[2]];
                reply.iter_mut().enumerate().for_each(|(i, r)| *r = id[(at + i) & 1]);
            }
            (0x06, _) => {
                self.status |= STATUS_WRITABLE;
                self.status_open = true;
            }
            (0x50, _) => self.status_open = true,
            (0x04, _) => self.status &= !(STATUS_WRITABLE | STATUS_ROW),
            (0x01, [v, ..]) if status_open => {
                self.status = self.status & !(STATUS_PROTECTION | STATUS_WRITABLE) | v & STATUS_PROTECTION;
            }
            (0xad, [a, b]) if self.status & STATUS_ROW != 0 => self.program_word(rom, self.row as usize, [*a, *b]),
            _ if !self.may_write() => {}
            (0x02, [_, _, _, v, ..]) => {
                rom[at] &= v;
                self.status &= !STATUS_WRITABLE;
            }
            (0xad, [_, _, _, a, b]) => {
                self.status |= STATUS_ROW;
                self.program_word(rom, at & !1, [*a, *b]);
            }
            (0x20, [_, _, _]) => self.erase(rom, at, 0x1000),
            (0x52, [_, _, _]) => self.erase(rom, at, 0x8000),
            (0xd8, [_, _, _]) => self.erase(rom, at, 0x1_0000),
            (0x60 | 0xc7, []) => self.erase(rom, 0, rom.len()),
            _ => {}
        }
    }

    fn may_write(&self) -> bool {
        self.status & STATUS_WRITABLE != 0 && self.status & STATUS_PROTECTED_BLOCKS == 0
    }

    fn program_word(&mut self, rom: &mut [u8], at: usize, word: [u8; 2]) {
        rom[at] &= word[0];
        rom[at + 1] &= word[1];
        self.row = ((at + 2) % rom.len()) as u32;
    }

    fn erase(&mut self, rom: &mut [u8], at: usize, len: usize) {
        let start = at & !(len - 1);
        rom[start..start + len].fill(0xff);
        self.status &= !STATUS_WRITABLE;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn writable() -> (SpiFlash, Vec<u8>) {
        let (mut f, mut rom) = (SpiFlash::new(), vec![0u8; 0x20_0000]);
        f.command(&mut rom, 0x50, &[], &mut []);
        f.command(&mut rom, 0x01, &[0], &mut []);
        (f, rom)
    }

    #[test]
    fn identifies_itself() {
        let mut id = [0; 3];
        SpiFlash::new().command(&mut [0; 16], 0x9f, &[], &mut id);
        assert_eq!(id, JEDEC_ID);
    }

    #[test]
    fn erases_and_programs_after_a_write_enable() {
        let (mut f, mut rom) = writable();
        f.command(&mut rom, 0x20, &[0x1b, 0x02, 0x34], &mut []);
        assert_eq!(rom[0x1b_0000], 0, "without a write enable");
        f.command(&mut rom, 0x06, &[], &mut []);
        f.command(&mut rom, 0x20, &[0x1b, 0x02, 0x34], &mut []);
        assert!(rom[0x1b_0000..0x1b_1000].iter().all(|&b| b == 0xff) && rom[0x1b_1000] == 0);
        f.command(&mut rom, 0x06, &[], &mut []);
        f.command(&mut rom, 0x02, &[0x1b, 0x02, 0x34, 0x5a], &mut []);
        f.command(&mut rom, 0x02, &[0x1b, 0x02, 0x35, 0x5a], &mut []);
        let mut read = [0; 2];
        f.command(&mut rom, 0x03, &[0x1b, 0x02, 0x34], &mut read);
        assert_eq!(read, [0x5a, 0xff], "each byte takes a write enable");
    }

    #[test]
    fn protected_blocks_keep_their_contents() {
        let mut rom = vec![0u8; 0x20_0000];
        let mut f = SpiFlash::new();
        f.command(&mut rom, 0x06, &[], &mut []);
        f.command(&mut rom, 0x20, &[0, 0, 0], &mut []);
        assert_eq!(rom[0], 0);
    }

    #[test]
    fn writes_a_row_of_words() {
        let (mut f, mut rom) = writable();
        rom.fill(0xff);
        f.command(&mut rom, 0x06, &[], &mut []);
        f.command(&mut rom, 0xad, &[0, 0, 0x10, 1, 2], &mut []);
        f.command(&mut rom, 0xad, &[3, 4], &mut []);
        f.command(&mut rom, 0x04, &[], &mut []);
        f.command(&mut rom, 0xad, &[5, 6], &mut []);
        assert_eq!(rom[0x10..0x16], [1, 2, 3, 4, 0xff, 0xff]);
    }
}
