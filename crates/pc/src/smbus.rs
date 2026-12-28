//! The chips on a board's SMBus. The host controller in front of them
//! belongs to the south bridge.

use snapshot::{Error, Reader, Result, Writer};

/// The transaction types in the host controllers' protocol field.
pub(crate) mod protocol {
    pub const QUICK: u8 = 0;
    pub const BYTE: u8 = 1;
    pub const BYTE_DATA: u8 = 2;
    pub const WORD_DATA: u8 = 3;
    pub const BLOCK: u8 = 5;
}

/// A chip on the SMBus with byte registers.
pub(crate) trait Chip {
    fn read(&mut self, reg: u8) -> u8;
    fn write(&mut self, _reg: u8, _v: u8) {}

    /// Bytes a block read returns, on chips that support it.
    fn block_len(&self) -> Option<u8> {
        None
    }

    /// The board's reset signal.
    fn reset(&mut self) {}

    /// The chip switched the board off.
    fn powers_off(&self) -> bool {
        false
    }

    /// The chip pulled the board's reset line.
    fn resets_board(&mut self) -> bool {
        false
    }

    /// The state to save, empty for a chip that has none.
    fn state(&mut self) -> &mut [u8] {
        &mut []
    }

    /// What standby power keeps while the board is off, and the name of the file for it.
    fn standby(&self) -> Option<(&'static str, Vec<u8>)> {
        None
    }

    fn restore_standby(&mut self, _data: &[u8]) {}
}

/// `PCSLOP_SMBUS_TRACE` logs every transaction.
pub(crate) fn trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PCSLOP_SMBUS_TRACE").is_some_and(|v| !v.is_empty()))
}

/// What a host controller's registers say about a transaction.
#[derive(Clone, Copy)]
pub(crate) struct Transaction {
    pub protocol: u8,
    /// 7 bits.
    pub addr: u8,
    pub read: bool,
    pub cmd: u8,
}

/// The chips by their 7-bit addresses.
pub(crate) struct Chips(pub Vec<(u8, Box<dyn Chip>)>);

impl Chips {
    /// The chip at `addr`, as an index that `chip` takes.
    pub fn find(&self, addr: u8) -> Option<usize> {
        self.0.iter().position(|(a, _)| *a == addr)
    }

    pub fn chip(&mut self, index: usize) -> &mut dyn Chip {
        &mut *self.0[index].1
    }

    /// Like `transact` below, on the chip that the address is for.
    pub fn transact(&mut self, t: Transaction, data: &mut [u8; 2]) -> bool {
        self.find(t.addr).is_some_and(|at| transact(self.chip(at), t, data))
    }

    pub fn reset(&mut self) {
        for (_, chip) in &mut self.0 {
            chip.reset();
        }
    }

    pub fn power_off(&self) -> bool {
        self.0.iter().any(|(_, c)| c.powers_off())
    }

    pub fn reset_board(&mut self) -> bool {
        self.0.iter_mut().any(|(_, c)| c.resets_board())
    }

    pub fn standby(&self) -> Option<(&'static str, Vec<u8>)> {
        self.0.iter().find_map(|(_, c)| c.standby())
    }

    pub fn restore_standby(&mut self, data: &[u8]) {
        for (_, chip) in &mut self.0 {
            chip.restore_standby(data);
        }
    }

    pub fn save(&mut self, w: &mut Writer) {
        for (_, chip) in &mut self.0 {
            w.blob(chip.state());
        }
    }

    pub fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        for (addr, chip) in &mut self.0 {
            let (saved, state) = (r.blob()?, chip.state());
            if saved.len() != state.len() {
                return Err(Error::new(format!("the snapshot has another chip at SMBus address {addr:#x}")));
            }
            state.copy_from_slice(saved);
        }
        Ok(())
    }
}

/// Runs any transaction but a block transfer on the two data bytes. False if the chip does not answer.
pub(crate) fn transact(chip: &mut dyn Chip, t: Transaction, data: &mut [u8; 2]) -> bool {
    match (t.protocol, t.read) {
        (protocol::QUICK, _) | (protocol::BYTE, false) => {}
        (protocol::BYTE, true) => data[0] = chip.read(0),
        (protocol::BYTE_DATA, true) => data[0] = chip.read(t.cmd),
        (protocol::BYTE_DATA, false) => chip.write(t.cmd, data[0]),
        (protocol::WORD_DATA, true) => *data = [chip.read(t.cmd), chip.read(t.cmd.wrapping_add(1))],
        (protocol::WORD_DATA, false) => {
            chip.write(t.cmd, data[0]);
            chip.write(t.cmd.wrapping_add(1), data[1]);
        }
        _ => return false,
    }
    true
}

/// A chip that keeps whatever is written to it.
pub(crate) struct Registers(pub [u8; 256]);

impl Chip for Registers {
    fn read(&mut self, reg: u8) -> u8 {
        self.0[reg as usize]
    }

    fn write(&mut self, reg: u8, v: u8) {
        self.0[reg as usize] = v;
    }

    fn state(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

pub(crate) const MIB: u32 = 1 << 20;

/// The size and number of the ranks on a DIMM of `mib`.
pub(crate) fn ranks(mib: u32) -> (u32, u8) {
    if mib > 256 { (mib / 2 * MIB, 2) } else { (mib * MIB, 1) }
}

const FIRST_DIMM: u8 = 0x50;

/// The EEPROM on a DIMM that describes it.
struct Spd([u8; 128]);

impl Chip for Spd {
    fn read(&mut self, reg: u8) -> u8 {
        self.0.get(reg as usize).copied().unwrap_or(0xff)
    }
}

/// SPD bytes of an unbuffered, non-ECC PC133 CL3 SDRAM DIMM with `ranks`
/// ranks of `rank_bytes` each, built from x8 chips with four banks and
/// 1024 columns (JEDEC SPD for SDRAM, revision 1.2).
fn spd_sdram(rank_bytes: u32, ranks: u8) -> [u8; 128] {
    let row_bits = (rank_bytes / (4 * 8 * 1024)).trailing_zeros() as u8;
    let density = (rank_bytes / (4 * MIB)).trailing_zeros();
    let mut s = [0u8; 128];
    #[rustfmt::skip]
    let head = [
        0x80, 0x08, 0x04, row_bits, 10, ranks, 0x40, 0x00, 0x01, 0x75, 0x54, 0x00, 0x80, 0x08, 0x00, 0x01, 0x8f, 0x04, 0x06, 0x01, 0x01,
        0x00, 0x0e, 0xa0, 0x60, 0x00, 0x00, 0x14, 0x0f, 0x14, 0x2d, 1 << density, 0x15, 0x08, 0x15, 0x08,
    ];
    s[..head.len()].copy_from_slice(&head);
    s[62] = 0x12;
    s[126] = 0x64;
    s[127] = 0xc5;
    with_checksum(s)
}

/// SPD bytes of an unbuffered, non-ECC PC3200 CL3 DDR SDRAM DIMM with
/// `ranks` ranks of `rank_bytes` each, built from x8 chips with four banks
/// and 1024 columns (JEDEC SPD for DDR SDRAM, revision 1.0).
fn spd_ddr(rank_bytes: u32, ranks: u8) -> [u8; 128] {
    let row_bits = (rank_bytes / (4 * 8 * 1024)).trailing_zeros() as u8;
    let density = (rank_bytes / (4 * MIB)).trailing_zeros();
    let mut s = [0u8; 128];
    #[rustfmt::skip]
    let head = [
        0x80, 0x08, 0x07, row_bits, 10, ranks, 0x40, 0x00, 0x04, 0x50, 0x65, 0x00, 0x82, 0x08, 0x00, 0x01, 0x0e, 0x04, 0x1c, 0x01, 0x02,
        0x20, 0xc0, 0x60, 0x70, 0x75, 0x75, 0x3c, 0x28, 0x3c, 0x28, 1 << density, 0x60, 0x60, 0x40, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x37, 0x46, 0x30, 0x28, 0x50,
    ];
    s[..head.len()].copy_from_slice(&head);
    with_checksum(s)
}

/// An unbuffered PC2-5300 CL5 DDR2 DIMM of x8 chips with four banks and 1024 columns (JEDEC SPD for DDR2, revision 1.2).
fn spd_ddr2(rank_bytes: u32, ranks: u8) -> [u8; 128] {
    let row_bits = (rank_bytes / (4 * 8 * 1024)).trailing_zeros() as u8;
    // Bit 7 is 512 MiB, and the bits from 0 on are 1 GiB and more.
    let density = ((rank_bytes / (128 * MIB)).trailing_zeros() + 5) % 8;
    let refresh_cycles = match rank_bytes / MIB {
        ..=256 => 0x4b,
        512 => 0x69,
        _ => 0x7f,
    };
    let mut s = [0u8; 128];
    #[rustfmt::skip]
    let head = [
        0x80, 0x08, 0x08, row_bits, 10, 0x60 | (ranks - 1), 0x40, 0x00, 0x05, 0x30, 0x45, 0x00, 0x82, 0x08, 0x00, 0x00, 0x0c, 0x04, 0x38, 0x01, 0x02,
        0x00, 0x07, 0x3d, 0x50, 0x50, 0x60, 0x3c, 0x1e, 0x3c, 0x2d, 1 << density, 0x20, 0x27, 0x10, 0x17, 0x3c, 0x1e, 0x1e, 0x00, 0x00,
        0x3c, refresh_cycles, 0x80, 0x18, 0x22,
    ];
    s[..head.len()].copy_from_slice(&head);
    s[62] = 0x12;
    with_checksum(s)
}

fn with_checksum(mut s: [u8; 128]) -> [u8; 128] {
    s[63] = s[..63].iter().fold(0u8, |a, &b| a.wrapping_add(b));
    s
}

/// The SPD EEPROMs of SDRAM modules of `memory` MiB each, from the first slot on.
pub(crate) fn dimms(memory: &[u32]) -> Vec<(u8, Box<dyn Chip>)> {
    eeproms(memory, spd_sdram, &[0, 1, 2, 3])
}

/// The SPD EEPROMs of DDR modules of `memory` MiB each. `order` lists the
/// slots by their place on the SMBus.
pub(crate) fn ddr_dimms(memory: &[u32], order: &[u8]) -> Vec<(u8, Box<dyn Chip>)> {
    eeproms(memory, spd_ddr, order)
}

/// The SPD EEPROMs of DDR2 modules of `memory` MiB each. `order` lists the
/// slots by their place on the SMBus.
pub(crate) fn ddr2_dimms(memory: &[u32], order: &[u8]) -> Vec<(u8, Box<dyn Chip>)> {
    eeproms(memory, spd_ddr2, order)
}

fn eeproms(memory: &[u32], spd: fn(u32, u8) -> [u8; 128], order: &[u8]) -> Vec<(u8, Box<dyn Chip>)> {
    let eeprom = |(&mib, &slot): (&u32, &u8)| {
        let (rank, count) = ranks(mib);
        (FIRST_DIMM + slot, Box::new(Spd(spd(rank, count))) as Box<dyn Chip>)
    };
    memory.iter().zip(order).map(eeprom).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spd_describes_256_mib_as_one_rank_of_13_row_bits() {
        let s = spd_sdram(256 * MIB, 1);
        assert_eq!((s[2], s[3], s[4], s[5], s[31]), (0x04, 13, 10, 1, 0x40));
        assert_eq!(s[63], s[..63].iter().fold(0u8, |a, &b| a.wrapping_add(b)));
    }

    #[test]
    fn ddr_modules_sit_in_the_slots_the_board_fills_first() {
        let mut chips = ddr_dimms(&[256, 512], &[0, 2, 1, 3]);
        assert_eq!(chips.iter().map(|(a, _)| *a).collect::<Vec<_>>(), [0x50, 0x52]);
        let (_, second) = &mut chips[1];
        assert_eq!([2, 3, 4, 5, 31].map(|r| second.read(r)), [7, 13, 10, 2, 0x40]);
    }

    #[test]
    fn modules_above_256_mib_have_two_ranks() {
        assert_eq!((ranks(512), ranks(128)), ((256 * MIB, 2), (128 * MIB, 1)));
    }
}
