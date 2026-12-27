//! The Apple System Management Controller as Mac OS X's AppleSMC talks to it:
//! a data port at 0x300, a command and status port at 0x304 and an error
//! port at 0x31E. Keys can be read, listed and, where a Mac allows it,
//! written, but none of them acts. The protocol, status codes and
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
const WRITE: u8 = 0x11;
const KEY_AT_INDEX: u8 = 0x12;
const KEY_INFO: u8 = 0x13;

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
    pub const READ_ONLY: u8 = 0x86;
}

/// A key's name, type and value. Software can write to the ones after `WRITABLE`'s bit in the attributes.
#[derive(Clone, Default, snapshot::Snap)]
struct Key {
    name: [u8; 4],
    kind: [u8; 4],
    attributes: u8,
    data: Vec<u8>,
}

const READABLE: u8 = 0x80;
const WRITABLE: u8 = 0x40;

/// Keys every machine here has.
const COMMON: &[(&[u8; 4], &[u8; 4], &[u8])] = &[(b"NATJ", b"ui8 ", &[0]), (b"MSSP", b"ui8 ", &[0]), (b"MSSD", b"si8 ", &[3])];
const VIRTUAL: &[(&[u8; 4], &[u8; 4], &[u8])] = &[(b"REV ", b"{rev", &[0x01, 0x13, 0x0f, 0x00, 0x00, 0x03])];
/// The iMac4,1's, with SMC version 1.1f5.
#[rustfmt::skip]
const IMAC41: &[(&[u8; 4], &[u8; 4], &[u8])] = &[
    (b"REV ", b"{rev", &[0x01, 0x01, 0x0f, 0x00, 0x00, 0x05]),
    // The board of the model with a 17 inch screen, by which the firmware sets the backlight up.
    (b"RPlt", b"ch8*", b"m38\0\0\0\0\0"),
    (b"FNum", b"ui8 ", &[3]),
    (b"F0Ac", b"fpe2", &rpm(1200)), (b"F0Mn", b"fpe2", &rpm(1200)), (b"F0Mx", b"fpe2", &rpm(4000)),
    (b"F1Ac", b"fpe2", &rpm(1200)), (b"F1Mn", b"fpe2", &rpm(1200)), (b"F1Mx", b"fpe2", &rpm(5500)),
    (b"F2Ac", b"fpe2", &rpm(1200)), (b"F2Mn", b"fpe2", &rpm(1200)), (b"F2Mx", b"fpe2", &rpm(3500)),
    (b"TA0P", b"sp78", &[24, 0]), (b"TC0D", b"sp78", &[45, 0]), (b"TC0P", b"sp78", &[40, 0]), (b"TG0D", b"sp78", &[50, 0]),
    (b"TG0H", b"sp78", &[45, 0]), (b"TG0P", b"sp78", &[45, 0]), (b"TH0P", b"sp78", &[38, 0]), (b"TO0P", b"sp78", &[36, 0]),
    (b"Tm0P", b"sp78", &[40, 0]),
];
#[rustfmt::skip]
const IMAC41_WRITABLE: &[(&[u8; 4], &[u8; 4], &[u8])] = &[
    (b"LSSB", b"{lso", &[0, 0]), (b"LSRB", b"ui8 ", &[0]), (b"LSOO", b"ui8 ", &[0]),
    (b"FS! ", b"ui16", &[0, 0]),
    (b"F0Tg", b"fpe2", &rpm(1200)), (b"F1Tg", b"fpe2", &rpm(1200)), (b"F2Tg", b"fpe2", &rpm(1200)),
];

/// A fan speed with two bits after the point.
const fn rpm(v: u16) -> [u8; 2] {
    (v << 2).to_be_bytes()
}

/// `PCSLOP_SMC_TRACE` logs what software asks for, but no OSK.
fn trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PCSLOP_SMC_TRACE").is_some_and(|v| !v.is_empty()))
}

#[derive(Clone, snapshot::Snap)]
pub struct Smc {
    /// By name.
    keys: Vec<Key>,
    cmd: u8,
    status: u8,
    error: u8,
    /// The name or index that a command starts with, and then the length.
    head: [u8; 5],
    head_pos: u8,
    /// The rest of a command, or its answer.
    data: Vec<u8>,
    data_pos: u8,
    osk_read: bool,
}

impl Smc {
    pub fn new(osk: Option<[u8; OSK_LEN]>) -> Self {
        Smc::with_keys(osk, VIRTUAL, &[])
    }

    pub fn imac41(osk: Option<[u8; OSK_LEN]>) -> Self {
        Smc::with_keys(osk, IMAC41, IMAC41_WRITABLE)
    }

    fn with_keys(osk: Option<[u8; OSK_LEN]>, fixed: &[(&[u8; 4], &[u8; 4], &[u8])], writable: &[(&[u8; 4], &[u8; 4], &[u8])]) -> Self {
        let key = |attributes: u8| move |&(name, kind, data): &(&[u8; 4], &[u8; 4], &[u8])| Key { name: *name, kind: *kind, attributes, data: data.to_vec() };
        let mut keys: Vec<Key> = COMMON.iter().chain(fixed).map(key(READABLE)).chain(writable.iter().map(key(READABLE | WRITABLE))).collect();
        if let Some(osk) = &osk {
            keys.extend([(b"OSK0", b"ch8*", &osk[..32]), (b"OSK1", b"ch8*", &osk[32..])].iter().map(key(READABLE)));
        }
        keys.push(Key { name: *b"#KEY", kind: *b"ui32", attributes: READABLE, data: (keys.len() as u32 + 1).to_be_bytes().to_vec() });
        keys.sort_by_key(|k| k.name);
        Smc { keys, cmd: 0, status: st::CMD_DONE, error: 0, head: [0; 5], head_pos: 0, data: Vec::new(), data_pos: 0, osk_read: false }
    }

    pub fn reset(&mut self) {
        (self.cmd, self.status, self.error, self.head_pos, self.osk_read) = (0, st::CMD_DONE, 0, 0, false);
    }

    fn key(&mut self) -> Option<&mut Key> {
        self.keys.iter_mut().find(|k| k.name == self.head[..4])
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
        if self.status & st::DATA_READY == 0 {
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
        let known = matches!(v, READ | WRITE | KEY_AT_INDEX | KEY_INFO);
        if known && idle {
            self.cmd = v;
            self.status = st::NEW_CMD | st::ACK;
        } else {
            self.status = st::NEW_CMD;
            self.error = if known { err::INTERRUPTED } else { err::BAD_CMD };
        }
        self.head_pos = 0;
        self.data_pos = 0;
        self.data.clear();
    }

    fn write_data(&mut self, v: u8) {
        if !matches!(self.cmd, READ | WRITE | KEY_AT_INDEX | KEY_INFO) {
            self.status = st::CMD_DONE;
            self.error = err::STILL_BAD_CMD;
            return;
        }
        if self.status & 0x0f == st::CMD_DONE {
            return;
        }
        // These two take no length, and ignore one.
        let short = matches!(self.cmd, KEY_AT_INDEX | KEY_INFO);
        if short && self.head_pos == 4 {
            return;
        }
        self.status = st::ACK;
        let at = self.head_pos as usize;
        if at < self.head.len() {
            self.head[at] = v;
            self.head_pos += 1;
        } else {
            self.data.push(v);
        }
        let len = if short { 0 } else { self.head[4] as usize };
        if short && self.head_pos == 4 || self.head_pos as usize == self.head.len() && (self.cmd != WRITE || self.data.len() == len) {
            self.run(len);
        }
    }

    /// Carries out a command that has arrived in full.
    fn run(&mut self, len: usize) {
        let key = self.key().cloned();
        self.osk_read |= self.cmd == READ && self.head.starts_with(b"OSK");
        let answer = match self.cmd {
            KEY_AT_INDEX => {
                let index = u32::from_be_bytes(self.head[..4].try_into().unwrap()) as usize;
                self.keys.get(index).map(|k| k.name.to_vec()).ok_or(err::NO_SUCH_KEY)
            }
            KEY_INFO => key.ok_or(err::NO_SUCH_KEY).map(|k| [&[k.data.len() as u8][..], &k.kind, &[k.attributes]].concat()),
            READ => key.ok_or(err::NO_SUCH_KEY).map(|k| k.data),
            _ => match key {
                None => Err(err::NO_SUCH_KEY),
                Some(k) if k.attributes & WRITABLE == 0 => Err(err::READ_ONLY),
                Some(k) => {
                    let written = std::mem::take(&mut self.data);
                    if let Some(key) = self.key().filter(|_| written.len() == k.data.len()) {
                        key.data = written;
                    }
                    Ok(Vec::new())
                }
            },
        };
        if trace() {
            let name = String::from_utf8_lossy(&self.head[..4]);
            let shown = if name.starts_with("OSK") { "(not shown)".into() } else { format!("{answer:02x?}") };
            eprintln!("smc: {:02x} {name:?} length {len} written {:02x?} -> {shown}", self.cmd, self.data);
        }
        self.data_pos = 0;
        match answer {
            Ok(data) => {
                self.status = if data.is_empty() { st::CMD_DONE } else { st::ACK | st::DATA_READY };
                self.error = 0;
                self.data = data;
            }
            Err(e) => {
                self.status = st::CMD_DONE;
                self.error = e;
            }
        }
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

    fn io_write8(&mut self, at: Io, v: u8, core: &mut Core) {
        self.write(at.off, v);
        core.mac_os_x = self.osk_read;
    }

    fn reset(&mut self, core: &mut Core) {
        Smc::reset(self);
        core.mac_os_x = false;
    }

    fn loaded(&mut self, core: &mut Core) {
        core.mac_os_x = self.osk_read;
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
        let mut s = Smc::new(Some(osk()));
        let both = [read_key(&mut s, b"OSK0", 32).unwrap(), read_key(&mut s, b"OSK1", 32).unwrap()].concat();
        assert_eq!(both, osk());
    }

    #[test]
    fn revision_key_reads_six_bytes() {
        let mut s = Smc::new(Some(osk()));
        assert_eq!(read_key(&mut s, b"REV ", 6).unwrap(), [0x01, 0x13, 0x0f, 0x00, 0x00, 0x03]);
    }

    #[test]
    fn unknown_key_reports_no_such_key_and_no_data() {
        let mut s = Smc::new(Some(osk()));
        assert_eq!(read_key(&mut s, b"ZZZZ", 1), None);
        assert_eq!(s.read(CMD), st::CMD_DONE);
    }

    #[test]
    fn a_read_after_a_missing_key_still_works() {
        let mut s = Smc::new(Some(osk()));
        read_key(&mut s, b"ZZZZ", 1);
        assert_eq!(read_key(&mut s, b"MSSD", 1).unwrap(), [3]);
    }

    #[test]
    fn read_command_is_acknowledged() {
        let mut s = Smc::new(Some(osk()));
        s.write(CMD, READ);
        assert_eq!(s.read(CMD), st::NEW_CMD | st::ACK);
    }

    #[test]
    fn unsupported_command_is_rejected() {
        let mut s = Smc::new(Some(osk()));
        s.write(CMD, 0x14);
        assert_eq!(s.read(ERR), err::BAD_CMD);
        s.write(DATA, b'O');
        assert_eq!(s.read(ERR), err::STILL_BAD_CMD);
    }

    #[test]
    fn a_new_read_in_the_middle_of_one_is_reported_as_interrupted() {
        let mut s = Smc::new(Some(osk()));
        s.write(CMD, READ);
        s.write(DATA, b'O');
        s.write(CMD, READ);
        assert_eq!(s.read(ERR), err::INTERRUPTED);
    }

    #[test]
    fn key_info_comes_right_after_the_name() {
        let mut s = Smc::imac41(None);
        for asks_for_six in [false, true] {
            s.write(CMD, KEY_INFO);
            b"RPlt".iter().for_each(|&b| s.write(DATA, b));
            if asks_for_six {
                s.write(DATA, 6);
            }
            assert_eq!([0; 6].map(|_| s.read(DATA)), *b"\x08ch8*\x80");
            assert_eq!(s.read(CMD), st::CMD_DONE);
        }
    }

    #[test]
    fn keeps_what_is_written_to_a_writable_key() {
        let mut s = Smc::imac41(None);
        for (key, error) in [(b"F0Tg", 0), (b"F0Mx", err::READ_ONLY)] {
            s.write(CMD, WRITE);
            key.iter().chain(&[2, 0x20, 0]).for_each(|&b| s.write(DATA, b));
            assert_eq!(s.read(ERR), error);
        }
        assert_eq!(read_key(&mut s, b"F0Tg", 2).unwrap(), [0x20, 0]);
        assert_eq!(read_key(&mut s, b"F0Mx", 2).unwrap(), rpm(4000));
    }

    #[test]
    fn only_reading_the_osk_marks_mac_os_x() {
        let mut s = Smc::imac41(Some(osk()));
        read_key(&mut s, b"REV ", 6);
        assert!(!s.osk_read, "the firmware reads other keys too");
        read_key(&mut s, b"OSK0", 32);
        assert!(s.osk_read);
        s.reset();
        assert!(!s.osk_read);
    }

    #[test]
    fn reset_keeps_the_osk() {
        let mut s = Smc::new(Some(osk()));
        s.write(CMD, READ);
        s.reset();
        assert_eq!(read_key(&mut s, b"OSK1", 32).unwrap(), osk()[32..]);
    }
}
