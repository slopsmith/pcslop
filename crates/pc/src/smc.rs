//! The Apple System Management Controller as Mac OS X's AppleSMC talks to it:
//! a data port at 0x300, a command and status port at 0x304 and an error
//! port at 0x31E. It answers key reads only. The protocol, status codes and
//! key set follow QEMU's `hw/misc/applesmc.c` (Alexander Graf, Gabriel L.
//! Somlo, the QEMU authors). Like QEMU, it holds no OSK of its own: Dont Steal
//! Mac OS X decrypts the system with the 64 bytes the user passes in.

use snapshot::{Reader, Result, Snap, Writer};

use crate::core::Core;
use crate::device::{Claims, Device, Io};
use crate::pci_bus::PciBus;

pub const BASE: u16 = 0x300;
pub const PORTS: u16 = 0x20;
pub const OSK_LEN: usize = 64;
/// The IRQ the DSDT declares. The SMC never raises it.
pub const IRQ: u8 = 3;

const DATA: u16 = 0x00;
const CMD: u16 = 0x04;
const ERR: u16 = 0x1e;

const READ: u8 = 0x10;

mod st {
    pub const CMD_DONE: u8 = 0x00;
    pub const DATA_READY: u8 = 0x01;
    pub const ACK: u8 = 0x04;
    pub const NEW_CMD: u8 = 0x08;
}

mod err {
    pub const INTERRUPTED: u8 = 0x80;
    pub const STILL_BAD_CMD: u8 = 0x81;
    pub const BAD_CMD: u8 = 0x82;
    pub const NO_SUCH_KEY: u8 = 0x84;
}

#[derive(Clone, snapshot::Snap)]
pub struct Smc {
    osk: Vec<u8>,
    cmd: u8,
    status: u8,
    error: u8,
    key: [u8; 4],
    key_pos: u8,
    data: Vec<u8>,
    data_pos: u8,
}

impl Smc {
    pub fn new(osk: [u8; OSK_LEN]) -> Self {
        Smc { osk: osk.to_vec(), cmd: 0, status: st::CMD_DONE, error: 0, key: [0; 4], key_pos: 0, data: Vec::new(), data_pos: 0 }
    }

    pub fn reset(&mut self) {
        *self = Smc::new(self.osk.as_slice().try_into().unwrap());
    }

    fn lookup(&self, key: &[u8; 4]) -> Option<Vec<u8>> {
        Some(match key {
            b"REV " => vec![0x01, 0x13, 0x0f, 0x00, 0x00, 0x03],
            b"OSK0" => self.osk[..32].to_vec(),
            b"OSK1" => self.osk[32..].to_vec(),
            b"NATJ" | b"MSSP" => vec![0],
            b"MSSD" => vec![3],
            _ => return None,
        })
    }

    pub fn read(&mut self, port: u16) -> u8 {
        match port {
            DATA => self.read_data(),
            CMD => self.status,
            ERR => self.error,
            _ => 0xff,
        }
    }

    fn read_data(&mut self) -> u8 {
        if self.cmd != READ || self.status & st::DATA_READY == 0 {
            return 0;
        }
        let Some(&v) = self.data.get(self.data_pos as usize) else { return 0 };
        self.data_pos += 1;
        self.status = if self.data_pos as usize == self.data.len() { st::CMD_DONE } else { st::ACK | st::DATA_READY };
        v
    }

    pub fn write(&mut self, port: u16, v: u8) {
        match port {
            DATA => self.write_data(v),
            CMD => self.write_cmd(v),
            _ => {}
        }
    }

    fn write_cmd(&mut self, v: u8) {
        let idle = matches!(self.status & 0x0f, st::CMD_DONE | st::NEW_CMD);
        if v == READ && idle {
            self.cmd = v;
            self.status = st::NEW_CMD | st::ACK;
        } else {
            self.status = st::NEW_CMD;
            self.error = if v == READ { err::INTERRUPTED } else { err::BAD_CMD };
        }
        self.key_pos = 0;
        self.data_pos = 0;
    }

    fn write_data(&mut self, v: u8) {
        if self.cmd != READ {
            self.status = st::CMD_DONE;
            self.error = err::STILL_BAD_CMD;
            return;
        }
        if self.status & 0x0f == st::CMD_DONE {
            return;
        }
        match self.key_pos {
            0..4 => {
                self.key[self.key_pos as usize] = v;
                self.status = st::ACK;
            }
            4 => match self.lookup(&self.key) {
                Some(d) => {
                    self.data = d;
                    self.data_pos = 0;
                    self.status = st::ACK | st::DATA_READY;
                    self.error = 0;
                }
                None => {
                    self.status = st::CMD_DONE;
                    self.error = err::NO_SUCH_KEY;
                }
            },
            _ => {}
        }
        self.key_pos = self.key_pos.saturating_add(1);
    }
}

impl Device for Smc {
    fn name(&self) -> &'static str {
        "Apple SMC"
    }

    fn claims(&self, _pci: &PciBus, c: &mut Claims) {
        c.ports(0, BASE..BASE + PORTS);
    }

    fn io_read8(&mut self, at: Io, _core: &mut Core) -> u8 {
        self.read(at.off)
    }

    fn io_write8(&mut self, at: Io, v: u8, _core: &mut Core) {
        self.write(at.off, v)
    }

    fn reset(&mut self, _core: &mut Core) {
        Smc::reset(self);
    }

    fn schema(&self) -> u64 {
        <Self as Snap>::SCHEMA
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(self)
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn osk() -> [u8; OSK_LEN] {
        std::array::from_fn(|i| b'a' + (i % 26) as u8)
    }

    /// Reads a key the way AppleSMC does: command, four key bytes, the
    /// length, then data bytes while the status says they are ready.
    fn read_key(s: &mut Smc, key: &[u8; 4], len: u8) -> Option<Vec<u8>> {
        s.write(CMD, READ);
        for &b in key {
            s.write(DATA, b);
        }
        s.write(DATA, len);
        let mut out = Vec::new();
        while s.read(CMD) & st::DATA_READY != 0 {
            out.push(s.read(DATA));
        }
        (s.read(ERR) != err::NO_SUCH_KEY).then_some(out)
    }

    #[test]
    fn osk_halves_come_back_as_given() {
        let mut s = Smc::new(osk());
        let both = [read_key(&mut s, b"OSK0", 32).unwrap(), read_key(&mut s, b"OSK1", 32).unwrap()].concat();
        assert_eq!(both, osk());
    }

    #[test]
    fn revision_key_reads_six_bytes() {
        let mut s = Smc::new(osk());
        assert_eq!(read_key(&mut s, b"REV ", 6).unwrap(), [0x01, 0x13, 0x0f, 0x00, 0x00, 0x03]);
    }

    #[test]
    fn unknown_key_reports_no_such_key_and_no_data() {
        let mut s = Smc::new(osk());
        assert_eq!(read_key(&mut s, b"ZZZZ", 1), None);
        assert_eq!(s.read(CMD), st::CMD_DONE);
    }

    #[test]
    fn a_read_after_a_missing_key_still_works() {
        let mut s = Smc::new(osk());
        read_key(&mut s, b"ZZZZ", 1);
        assert_eq!(read_key(&mut s, b"MSSD", 1).unwrap(), [3]);
    }

    #[test]
    fn read_command_is_acknowledged() {
        let mut s = Smc::new(osk());
        s.write(CMD, READ);
        assert_eq!(s.read(CMD), st::NEW_CMD | st::ACK);
    }

    #[test]
    fn unsupported_command_is_rejected() {
        let mut s = Smc::new(osk());
        s.write(CMD, 0x11);
        assert_eq!(s.read(ERR), err::BAD_CMD);
        s.write(DATA, b'O');
        assert_eq!(s.read(ERR), err::STILL_BAD_CMD);
    }

    #[test]
    fn a_new_read_in_the_middle_of_one_is_reported_as_interrupted() {
        let mut s = Smc::new(osk());
        s.write(CMD, READ);
        s.write(DATA, b'O');
        s.write(CMD, READ);
        assert_eq!(s.read(ERR), err::INTERRUPTED);
    }

    #[test]
    fn reset_keeps_the_osk() {
        let mut s = Smc::new(osk());
        s.write(CMD, READ);
        s.reset();
        assert_eq!(read_key(&mut s, b"OSK1", 32).unwrap(), osk()[32..]);
    }
}
