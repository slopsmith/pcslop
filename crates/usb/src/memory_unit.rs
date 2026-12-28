//! Microsoft's 8 MB Xbox Memory Unit (045e:0280), whose contents are a file:
//! USB mass storage with the bulk-only transport 1.0 and a few SCSI commands.
//!
//! The descriptors are those in https://xboxdevwiki.net/Xbox_Memory_Unit.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use crate::control::{ControlHandler, ControlPipe, Setup, put};
use crate::{Pid, Reply, UsbDevice};

const IN_ENDPOINT: u8 = 1;
const OUT_ENDPOINT: u8 = 2;
const MAX_PACKET: usize = 64;
const BLOCK: usize = 512;
/// The size of a new memory unit.
const NEW_LEN: u64 = 8 << 20;
/// The longest transfer: 65535 blocks.
const MAX_TRANSFER: usize = 0xffff * BLOCK;

#[rustfmt::skip]
const DEVICE_DESCRIPTOR: [u8; 18] = [
    18, 0x01,
    0x10, 0x01,         // bcdUSB 1.10
    0, 0, 0,            // class, subclass and protocol: per interface
    8,                  // bMaxPacketSize0
    0x5e, 0x04,         // idVendor: Microsoft
    0x80, 0x02,         // idProduct: Xbox Memory Unit
    0x0e, 0x00,         // bcdDevice 0.0e
    0, 0, 0,            // no strings
    1,                  // bNumConfigurations
];

#[rustfmt::skip]
const CONFIG_DESCRIPTOR: [u8; 32] = [
    9, 0x02, 32, 0, 1, 1, 0, 0x80, 30,          // bus powered, 60 mA
    9, 0x04, 0, 0, 2, 0x08, 0x42, 0x50, 0,      // mass storage, bulk-only
    7, 0x05, 0x80 | IN_ENDPOINT, 0x02, MAX_PACKET as u8, 0, 0,
    7, 0x05, OUT_ENDPOINT, 0x02, MAX_PACKET as u8, 0, 0,
];

/// Sense key and additional sense code.
type Sense = (u8, u8);
const WRITE_ERROR: Sense = (0x03, 0x0c);
const READ_ERROR: Sense = (0x03, 0x11);
const BAD_COMMAND: Sense = (0x05, 0x20);
const OUT_OF_RANGE: Sense = (0x05, 0x21);

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug, snapshot::Snap)]
enum Phase {
    #[default]
    Command,
    DataIn,
    DataOut,
    Status,
}

#[derive(Default, snapshot::Snap)]
struct State {
    address: u8,
    config: u8,
    phase: Phase,
    tag: u32,
    /// How many bytes the host wants to move.
    expected: usize,
    /// What goes to the host, or came from it.
    data: Vec<u8>,
    moved: usize,
    write_at: Option<u64>,
    sense: (u8, u8),
    failed: bool,
}

impl ControlHandler for State {
    fn control(&mut self, s: &Setup, data: &mut [u8]) -> Option<usize> {
        let [index, kind] = s.value.to_le_bytes();
        match (s.request_type, s.request) {
            (0x80, 0x06) => match kind {
                0x01 => put(data, &DEVICE_DESCRIPTOR),
                0x02 if index == 0 => put(data, &CONFIG_DESCRIPTOR),
                _ => None,
            },
            (0x00, 0x05) => {
                self.address = (s.value & 0x7f) as u8;
                Some(0)
            }
            (0x80, 0x08) => put(data, &[self.config]),
            (0x00, 0x09) if s.value <= 1 => {
                self.config = s.value as u8;
                self.phase = Phase::Command;
                Some(0)
            }
            (0x80..=0x82, 0x00) => put(data, &[0, 0]),
            (0x02, 0x01 | 0x03) if s.value == 0 => Some(0),
            (0x81, 0x0a) => put(data, &[0]),
            (0x01, 0x0b) if s.value == 0 => Some(0),
            // Bulk-only reset, and the highest unit number.
            (0x21, 0xff) => {
                self.phase = Phase::Command;
                Some(0)
            }
            (0xa1, 0xfe) => put(data, &[0]),
            _ => None,
        }
    }
}

pub struct MemoryUnit {
    pipe: ControlPipe,
    st: State,
    file: File,
    path: PathBuf,
    blocks: u32,
}

/// An empty FATX file system with 16 KiB clusters.
fn format(file: &File) -> io::Result<()> {
    const CLUSTER: usize = 32 * BLOCK;
    const PAGE: usize = 0x1000;
    file.set_len(NEW_LEN)?;
    let mut start = vec![0xff; 2 * PAGE + CLUSTER];
    start[..4].copy_from_slice(b"FATX");
    start[4..8].copy_from_slice(&0x7063_736cu32.to_le_bytes());
    start[8..12].copy_from_slice(&32u32.to_le_bytes());
    start[12..16].copy_from_slice(&1u32.to_le_bytes());
    start[16..18].fill(0);
    let table = &mut start[PAGE..2 * PAGE];
    table.fill(0);
    table[..4].copy_from_slice(&[0xf8, 0xff, 0xff, 0xff]);
    file.write_all_at(&start, 0)
}

impl MemoryUnit {
    /// The memory unit in the file at `path`, which becomes a new, empty one if there is none.
    pub fn open(path: &Path) -> io::Result<MemoryUnit> {
        if !path.try_exists()? {
            format(&File::create_new(path)?)?;
        }
        MemoryUnit::reopen(path)
    }

    pub(crate) fn reopen(path: &Path) -> io::Result<MemoryUnit> {
        let file = File::options().read(true).write(true).open(path)?;
        let blocks = u32::try_from(file.metadata()?.len() / BLOCK as u64).map_err(io::Error::other)?;
        if blocks == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the file is empty"));
        }
        let path = std::path::absolute(path)?;
        Ok(MemoryUnit { pipe: ControlPipe::default(), st: State::default(), file, path, blocks })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn start(&mut self, wrapper: &[u8]) -> Reply {
        if wrapper.len() != 31 || wrapper[..4] != *b"USBC" {
            return Reply::Stall;
        }
        let word = |at: usize| u32::from_le_bytes([wrapper[at], wrapper[at + 1], wrapper[at + 2], wrapper[at + 3]]);
        let to_host = wrapper[12] & 0x80 != 0;
        self.st.tag = word(4);
        self.st.expected = word(8) as usize;
        self.st.moved = 0;
        self.st.write_at = None;
        self.st.data.clear();
        let result = self.command(&wrapper[15..31]);
        self.finish(result);
        self.st.phase = match (self.st.expected, to_host) {
            (0, _) => Phase::Status,
            (_, true) => Phase::DataIn,
            (_, false) => Phase::DataOut,
        };
        let expected = self.st.expected;
        self.st.data.truncate(expected);
        Reply::Ack(wrapper.len())
    }

    fn finish(&mut self, result: Result<(), Sense>) {
        self.st.failed = result.is_err();
        if let Err(sense) = result {
            self.st.sense = sense;
            self.st.data.clear();
        }
    }

    fn command(&mut self, c: &[u8]) -> Result<(), Sense> {
        const TEST_UNIT_READY: u8 = 0x00;
        const REQUEST_SENSE: u8 = 0x03;
        const INQUIRY: u8 = 0x12;
        const MODE_SENSE: u8 = 0x1a;
        const ALLOW_REMOVAL: u8 = 0x1e;
        const READ_CAPACITY: u8 = 0x25;
        const READ: u8 = 0x28;
        const WRITE: u8 = 0x2a;
        const VERIFY: u8 = 0x2f;
        let block = u32::from_be_bytes([c[2], c[3], c[4], c[5]]);
        let count = u16::from_be_bytes([c[7], c[8]]) as usize;
        let range = || match block.checked_add(count as u32).filter(|&end| end <= self.blocks) {
            Some(_) => Ok(block as u64 * BLOCK as u64),
            None => Err(OUT_OF_RANGE),
        };
        match c[0] {
            TEST_UNIT_READY | ALLOW_REMOVAL => {}
            VERIFY => drop(range()?),
            REQUEST_SENSE => {
                let (key, code) = std::mem::take(&mut self.st.sense);
                self.st.data = vec![0x70, 0, key, 0, 0, 0, 0, 10, 0, 0, 0, 0, code, 0, 0, 0, 0, 0];
            }
            INQUIRY => {
                self.st.data = vec![0, 0x80, 2, 2, 31, 0, 0, 0];
                self.st.data.extend(b"XboxMem Memory Unit     1.00");
            }
            MODE_SENSE => self.st.data = vec![3, 0, 0, 0],
            READ_CAPACITY => self.st.data = [(self.blocks - 1).to_be_bytes(), (BLOCK as u32).to_be_bytes()].concat(),
            READ => {
                let at = range()?;
                self.st.data = vec![0; count * BLOCK];
                self.file.read_exact_at(&mut self.st.data, at).map_err(|_| READ_ERROR)?;
            }
            WRITE => self.st.write_at = Some(range()?),
            _ => return Err(BAD_COMMAND),
        }
        Ok(())
    }

    fn data_in(&mut self, buf: &mut [u8]) -> Reply {
        let n = put(buf, &self.st.data[self.st.moved..]).unwrap_or(0);
        self.st.moved += n;
        if n < MAX_PACKET || self.st.moved >= self.st.expected {
            self.st.phase = Phase::Status;
        }
        Reply::Ack(n)
    }

    fn data_out(&mut self, buf: &[u8]) -> Reply {
        self.st.moved += buf.len();
        if self.st.write_at.is_some() && self.st.data.len() + buf.len() <= MAX_TRANSFER {
            self.st.data.extend(buf);
        }
        if buf.len() < MAX_PACKET || self.st.moved >= self.st.expected {
            if let Some(at) = self.st.write_at {
                let end = (self.blocks as u64 * BLOCK as u64).saturating_sub(at) as usize;
                let len = self.st.data.len().min(end);
                let written = self.file.write_all_at(&self.st.data[..len], at).map_err(|_| WRITE_ERROR);
                self.finish(written);
            }
            self.st.phase = Phase::Status;
        }
        Reply::Ack(buf.len())
    }

    fn status(&mut self, buf: &mut [u8]) -> Reply {
        let left = self.st.expected.saturating_sub(self.st.moved) as u32;
        let wrapper = [&b"USBS"[..], &self.st.tag.to_le_bytes(), &left.to_le_bytes(), &[self.st.failed as u8]].concat();
        self.st.phase = Phase::Command;
        Reply::Ack(put(buf, &wrapper).unwrap_or(0))
    }
}

impl UsbDevice for MemoryUnit {
    fn reset(&mut self) {
        self.pipe.reset();
        self.st = State::default();
    }

    fn address(&self) -> u8 {
        self.st.address
    }

    fn transact(&mut self, pid: Pid, ep: u8, buf: &mut [u8]) -> Reply {
        match (ep, pid, self.st.phase) {
            (0, ..) => self.pipe.transact(&mut self.st, pid, buf),
            _ if self.st.config == 0 => Reply::Stall,
            (OUT_ENDPOINT, Pid::Out, Phase::Command) => self.start(buf),
            (OUT_ENDPOINT, Pid::Out, Phase::DataOut) => self.data_out(buf),
            (IN_ENDPOINT, Pid::In, Phase::DataIn) => self.data_in(buf),
            (IN_ENDPOINT, Pid::In, Phase::Status) => self.status(buf),
            (IN_ENDPOINT, Pid::In, _) => Reply::Nak,
            _ => Reply::Stall,
        }
    }
}

/// The contents stay in the file, which a snapshot only names.
impl MemoryUnit {
    pub(crate) const SCHEMA: u64 = snapshot::mix(<ControlPipe as snapshot::Snap>::SCHEMA, &[<State as snapshot::Snap>::SCHEMA]);

    pub(crate) fn save(&self, w: &mut snapshot::Writer) {
        w.put(&self.pipe);
        w.put(&self.st);
    }

    pub(crate) fn load(&mut self, r: &mut snapshot::Reader<'_>) -> snapshot::Result<()> {
        r.get(&mut self.pipe)?;
        r.get(&mut self.st)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::request;

    struct Unit(MemoryUnit);

    impl Drop for Unit {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0.path());
        }
    }

    fn unit(name: &str) -> Unit {
        let path = std::env::temp_dir().join(format!("pcslop-mu-{name}-{}.img", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut m = MemoryUnit::open(&path).unwrap();
        request(&mut m, 0x00, 9, 1, 0, &mut []).unwrap();
        Unit(m)
    }

    /// Runs `command` and returns the status and the residue.
    fn run(m: &mut MemoryUnit, command: &[u8], to_host: bool, data: &mut Vec<u8>) -> (u8, u32) {
        let mut w = [&b"USBCtag!"[..], &(data.len() as u32).to_le_bytes(), &[(to_host as u8) << 7, 0, command.len() as u8], command].concat();
        w.resize(31, 0);
        assert_eq!(m.transact(Pid::Out, OUT_ENDPOINT, &mut w), Reply::Ack(31));
        for packet in data.chunks_mut(MAX_PACKET) {
            let short = match to_host {
                true => m.transact(Pid::In, IN_ENDPOINT, packet) != Reply::Ack(MAX_PACKET),
                false => m.transact(Pid::Out, OUT_ENDPOINT, packet) != Reply::Ack(MAX_PACKET),
            };
            if short {
                break;
            }
        }
        let mut s = [0; 64];
        assert_eq!(m.transact(Pid::In, IN_ENDPOINT, &mut s), Reply::Ack(13));
        assert_eq!(s[..8], *b"USBStag!");
        (s[12], u32::from_le_bytes([s[8], s[9], s[10], s[11]]))
    }

    #[test]
    fn a_new_one_has_8_mb_with_an_empty_file_system() {
        let mut m = unit("new");
        let mut capacity = vec![0; 8];
        assert_eq!(run(&mut m.0, &[0x25], true, &mut capacity), (0, 0));
        assert_eq!(capacity, [0, 0, 0x3f, 0xff, 0, 0, 2, 0]);
        let mut first = vec![0; 512];
        assert_eq!(run(&mut m.0, &[0x28, 0, 0, 0, 0, 0, 0, 0, 1], true, &mut first), (0, 0));
        assert_eq!(first[..4], *b"FATX");
    }

    #[test]
    fn what_was_written_is_in_the_file() {
        let mut m = unit("write");
        let mut out: Vec<u8> = (0..1024u32).map(|i| (i * 7) as u8).collect();
        assert_eq!(run(&mut m.0, &[0x2a, 0, 0, 0, 0x3f, 0xfe, 0, 0, 2], false, &mut out), (0, 0));
        let mut back = vec![0; 1024];
        assert_eq!(run(&mut m.0, &[0x28, 0, 0, 0, 0x3f, 0xfe, 0, 0, 2], true, &mut back), (0, 0));
        assert_eq!(back, out);
        assert_eq!(std::fs::read(m.0.path()).unwrap()[NEW_LEN as usize - 1024..], out);
    }

    #[test]
    fn a_failed_command_says_why_when_asked() {
        let mut m = unit("fail");
        let mut data = vec![0; 1024];
        assert_eq!(run(&mut m.0, &[0x28, 0, 0, 0, 0x3f, 0xff, 0, 0, 2], true, &mut data), (1, 1024));
        let mut sense = vec![0; 18];
        assert_eq!(run(&mut m.0, &[0x03], true, &mut sense), (0, 0));
        assert_eq!((sense[2], sense[12]), OUT_OF_RANGE);
        assert_eq!(run(&mut m.0, &[0x2a, 0, 0, 0, 0x40, 0, 0, 0, 2], false, &mut data), (1, 0));
    }

    #[test]
    fn an_answer_shorter_than_asked_for_leaves_a_residue() {
        let mut m = unit("short");
        assert_eq!(run(&mut m.0, &[0x12], true, &mut vec![0; 255]), (0, 255 - 36));
    }
}
