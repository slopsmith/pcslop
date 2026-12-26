//! QEMU's firmware configuration interface, as SeaBIOS expects it: a 16-bit
//! selector at port 0x510 and a byte-wide data port at 0x511. The layout
//! follows QEMU's `docs/specs/fw_cfg.rst`; DMA is not offered.

use snapshot::{Reader, Result, Snap, Writer};

use crate::core::Core;
use crate::device::{Claims, Device, Io};
use crate::pci_bus::PciBus;
use std::collections::BTreeMap;

pub const PORT_SELECTOR: u16 = 0x510;
pub const PORT_DATA: u16 = 0x511;

pub mod key {
    pub const SIGNATURE: u16 = 0x00;
    pub const ID: u16 = 0x01;
    pub const RAM_SIZE: u16 = 0x03;
    pub const NOGRAPHIC: u16 = 0x04;
    pub const NB_CPUS: u16 = 0x05;
    pub const BOOT_MENU: u16 = 0x0e;
    pub const MAX_CPUS: u16 = 0x0f;
    pub const FILE_DIR: u16 = 0x19;
    pub const FILE_FIRST: u16 = 0x20;
    pub const SMBIOS_ENTRIES: u16 = 0x8001;
}

#[derive(Default, snapshot::Snap)]
pub struct FwCfg {
    #[snap(skip)]
    items: BTreeMap<u16, Vec<u8>>,
    #[snap(skip)]
    files: Vec<(String, u16)>,
    selected: u16,
    offset: usize,
}

impl FwCfg {
    pub fn new() -> Self {
        let mut f = FwCfg::default();
        f.set(key::SIGNATURE, b"QEMU".to_vec());
        f.set(key::ID, 1u32.to_le_bytes().to_vec());
        f.set(key::NOGRAPHIC, 0u16.to_le_bytes().to_vec());
        f.set(key::NB_CPUS, 1u16.to_le_bytes().to_vec());
        f.set(key::MAX_CPUS, 1u16.to_le_bytes().to_vec());
        f.rebuild_dir();
        f
    }

    pub fn set(&mut self, key: u16, data: Vec<u8>) {
        self.items.insert(key, data);
    }

    /// Adds a file, or replaces the contents of the one with this name.
    pub fn add_file(&mut self, name: &str, data: Vec<u8>) {
        let key = match self.files.iter().find(|(n, _)| n == name) {
            Some(&(_, key)) => key,
            None => {
                let key = key::FILE_FIRST + self.files.len() as u16;
                self.files.push((name.to_string(), key));
                key
            }
        };
        self.set(key, data);
        self.rebuild_dir();
    }

    fn rebuild_dir(&mut self) {
        let mut dir = (self.files.len() as u32).to_be_bytes().to_vec();
        for (name, key) in &self.files {
            let size = self.items[key].len() as u32;
            dir.extend(size.to_be_bytes());
            dir.extend(key.to_be_bytes());
            dir.extend(0u16.to_be_bytes());
            let mut n = [0u8; 56];
            n[..name.len()].copy_from_slice(name.as_bytes());
            dir.extend(n);
        }
        self.items.insert(key::FILE_DIR, dir);
    }

    pub fn write_selector(&mut self, v: u16) {
        self.selected = v;
        self.offset = 0;
    }

    pub fn read_data(&mut self) -> u8 {
        let b = self.items.get(&self.selected).and_then(|d| d.get(self.offset)).copied().unwrap_or(0);
        self.offset += 1;
        b
    }
}

/// Builds the `etc/e820` file: 20-byte little-endian entries of base, length and type.
pub fn e820(entries: &[(u64, u64, u32)]) -> Vec<u8> {
    let mut out = Vec::new();
    for &(base, len, typ) in entries {
        out.extend(base.to_le_bytes());
        out.extend(len.to_le_bytes());
        out.extend(typ.to_le_bytes());
    }
    out
}

/// Builds QEMU's legacy SMBIOS entry list, one string override per field:
/// (structure type, byte offset of the field in the structure, string).
/// SeaBIOS reads it in `qemu_cfg_legacy` (`src/fw/paravirt.c`, Kevin O'Connor
/// and the SeaBIOS authors); the layout matches QEMU's `hw/smbios/smbios.c`.
pub fn smbios_fields(fields: &[(u8, u16, &str)]) -> Vec<u8> {
    let mut out = (fields.len() as u16).to_le_bytes().to_vec();
    for &(table, offset, text) in fields {
        out.extend((6 + text.len() as u16 + 1).to_le_bytes());
        out.extend([0, table]);
        out.extend(offset.to_le_bytes());
        out.extend(text.as_bytes());
        out.push(0);
    }
    out
}

impl Device for FwCfg {
    fn name(&self) -> &'static str {
        "fw_cfg"
    }

    fn claims(&self, _pci: &PciBus, c: &mut Claims) {
        c.ports(0, PORT_SELECTOR..PORT_DATA + 1);
    }

    fn io_write(&mut self, at: Io, v: u32, _core: &mut Core) -> bool {
        let select = at.port == PORT_SELECTOR && at.size == 2;
        if select {
            self.write_selector(v as u16);
        }
        select
    }

    fn io_read8(&mut self, at: Io, _core: &mut Core) -> u8 {
        if at.port == PORT_DATA { self.read_data() } else { 0 }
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
