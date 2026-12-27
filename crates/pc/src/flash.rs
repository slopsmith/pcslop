//! A JEDEC flash chip with SST's software data protection sequences: AA/55 unlock cycles at 0x5555 and 0x2AAA, then
//! a command. Firmware reprograms it to keep ESCD and its own records. Winbond's W29C020 takes the same commands but
//! writes a page of 128 bytes at a time, which it erases by itself.

const SECTOR: usize = 0x1000;
const BLOCK: usize = 0x1_0000;
const PAGE: usize = 0x80;
const SST: u8 = 0xbf;
const WINBOND: u8 = 0xda;

/// The device ID bytes of the chips on the boards.
pub(crate) const SST_49LF002A: u8 = 0x57;
pub(crate) const SST_49LF004A: u8 = 0x60;
pub(crate) const SST_39SF020: u8 = 0xb6;
pub(crate) const WINBOND_W29C020: u8 = 0x45;

#[derive(snapshot::Snap)]
pub(crate) struct Flash {
    #[snap(skip)]
    device: u8,
    state: State,
    id_mode: bool,
}

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug, snapshot::Snap)]
enum State {
    #[default]
    Read,
    Unlock1,
    Unlock2,
    Program,
    /// The rest of a page, from its address on, and how many bytes are still to come.
    Page { start: u32, left: u8 },
    EraseSetup,
    EraseUnlock1,
    EraseUnlock2,
}

/// `PCSLOP_FLASH_TRACE` logs every write to the chip.
pub(crate) fn trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PCSLOP_FLASH_TRACE").is_some_and(|v| !v.is_empty()))
}

impl Flash {
    pub fn new(device: u8) -> Flash {
        Flash { device, state: State::Read, id_mode: false }
    }

    pub fn reset(&mut self) {
        *self = Flash::new(self.device);
    }

    /// What the chip answers at `off` instead of its contents.
    pub fn id_byte(&self, off: usize) -> Option<u8> {
        match off & (BLOCK - 1) {
            0 if self.id_mode => Some(if self.device == WINBOND_W29C020 { WINBOND } else { SST }),
            1 if self.id_mode => Some(self.device),
            _ => None,
        }
    }

    pub fn write(&mut self, rom: &mut [u8], off: usize, v: u8) {
        use State::*;
        if trace() {
            eprintln!("flash: write {off:05x} <- {v:02x} in {:?}", self.state);
        }
        if let Page { start, left } = self.state {
            if off & !(PAGE - 1) == start as usize && left > 0 {
                rom[off] = v;
                self.state = Page { start, left: left - 1 };
                return;
            }
            self.state = Read;
        }
        let mut erase = |len: usize| {
            let start = off & !(len - 1);
            rom[start..start + len].fill(0xff);
            Read
        };
        self.state = match (self.state, off & 0x7fff, v) {
            (Program, _, _) if self.device == WINBOND_W29C020 => {
                erase(PAGE);
                rom[off] = v;
                Page { start: (off & !(PAGE - 1)) as u32, left: (PAGE - 1) as u8 }
            }
            (Program, _, _) => {
                rom[off] &= v;
                Read
            }
            (_, _, 0xf0) => {
                self.id_mode = false;
                Read
            }
            (Read, 0x5555, 0xaa) => Unlock1,
            (Unlock1, 0x2aaa, 0x55) => Unlock2,
            (Unlock2, 0x5555, 0xa0) => Program,
            (Unlock2, 0x5555, 0x80) => EraseSetup,
            (Unlock2, 0x5555, 0x90) => {
                self.id_mode = true;
                Read
            }
            (EraseSetup, 0x5555, 0xaa) => EraseUnlock1,
            (EraseUnlock1, 0x2aaa, 0x55) => EraseUnlock2,
            (EraseUnlock2, 0x5555, 0x10) => {
                rom.fill(0xff);
                Read
            }
            (EraseUnlock2, _, 0x30) => erase(SECTOR),
            (EraseUnlock2, _, 0x50) => erase(BLOCK),
            _ => Read,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(f: &mut Flash, rom: &mut [u8], c: u8) {
        f.write(rom, 0x5555, 0xaa);
        f.write(rom, 0x2aaa, 0x55);
        f.write(rom, 0x5555, c);
    }

    #[test]
    fn programs_and_erases_through_the_unlock_sequences() {
        let mut rom = vec![0xffu8; 0x4_0000];
        let mut f = Flash::new(SST_49LF002A);
        command(&mut f, &mut rom, 0xa0);
        f.write(&mut rom, 0x1_2345, 0x5a);
        assert_eq!(rom[0x1_2345], 0x5a);
        command(&mut f, &mut rom, 0x80);
        f.write(&mut rom, 0x5555, 0xaa);
        f.write(&mut rom, 0x2aaa, 0x55);
        f.write(&mut rom, 0x1_2000, 0x30);
        assert_eq!(rom[0x1_2345], 0xff);
    }

    #[test]
    fn writes_without_the_unlock_sequence_change_nothing() {
        let mut rom = vec![0x5au8; 0x4_0000];
        let mut f = Flash::new(SST_49LF002A);
        f.write(&mut rom, 0x1_2345, 0);
        f.write(&mut rom, 0x5555, 0xaa);
        f.write(&mut rom, 0x1_2345, 0);
        assert!(rom.iter().all(|&b| b == 0x5a));
    }

    #[test]
    fn a_winbond_chip_replaces_whole_pages() {
        let mut rom = vec![0u8; 0x4_0000];
        let mut f = Flash::new(WINBOND_W29C020);
        for page in [0x5500, 0x5580] {
            command(&mut f, &mut rom, 0xa0);
            (0..PAGE).for_each(|i| f.write(&mut rom, page + i, i as u8));
        }
        assert!((0..2 * PAGE).all(|i| rom[0x5500 + i] == (i % PAGE) as u8));
        command(&mut f, &mut rom, 0xa0);
        f.write(&mut rom, 0x5501, 0x77);
        assert_eq!(rom[0x5500..0x5504], [0xff, 0x77, 0xff, 0xff], "bytes that are not loaded get erased");
    }

    #[test]
    fn identifies_itself_until_told_to_go_back_to_reading() {
        let mut rom = vec![0xffu8; 0x4_0000];
        let mut f = Flash::new(SST_49LF002A);
        command(&mut f, &mut rom, 0x90);
        assert_eq!((f.id_byte(0), f.id_byte(1), f.id_byte(2)), (Some(SST), Some(SST_49LF002A), None));
        f.write(&mut rom, 0, 0xf0);
        assert_eq!(f.id_byte(0), None);
    }
}
