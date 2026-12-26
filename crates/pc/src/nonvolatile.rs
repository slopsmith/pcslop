//! What a board keeps while it is off, as files in a directory: the CMOS,
//! the flash chip with the BIOS, and what standby power preserves.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Result};
use std::path::{Path, PathBuf};

use crate::Board;

pub(crate) struct Store {
    dir: PathBuf,
    /// The contents of each file, as last read or written.
    files: BTreeMap<String, Vec<u8>>,
}

impl Store {
    fn read(&mut self, name: &str) -> Result<Option<Vec<u8>>> {
        match std::fs::read(self.dir.join(name)) {
            Ok(data) => {
                self.files.insert(name.into(), data.clone());
                Ok(Some(data))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn write(&mut self, name: &str, data: &[u8]) -> Result<()> {
        if self.files.get(name).is_some_and(|d| d == data) {
            return Ok(());
        }
        let part = self.dir.join(format!("{name}.part"));
        std::fs::write(&part, data)?;
        std::fs::rename(&part, self.dir.join(name))?;
        self.files.insert(name.into(), data.to_vec());
        Ok(())
    }
}

impl Board {
    /// The flash chip's file. It carries the hash of the image the chip
    /// left the factory with, so another BIOS version starts afresh.
    fn flash_file(&self) -> String {
        format!("flash-{}.bin", &self.rom_sha256[..16])
    }

    /// Loads what an earlier run kept in `dir`, and keeps it there from now
    /// on. Call it before the guest starts.
    pub fn keep_nonvolatile(&mut self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        let mut store = Store { dir: dir.into(), files: BTreeMap::new() };
        for i in 0..self.devices.len() {
            if let Some((name, _)) = self.devices.at(i).nonvolatile()
                && let Some(data) = store.read(name)?
            {
                self.devices.at_mut(i).restore_nonvolatile(&data);
            }
        }
        if self.core.flash.is_some() {
            // An untouched chip needs no file.
            let name = self.flash_file();
            store.files.insert(name.clone(), self.core.rom.clone());
            if let Some(data) = store.read(&name)?.filter(|d| d.len() == self.core.rom.len()) {
                self.core.rom = data;
            }
        }
        self.nonvolatile = Some(store);
        Ok(())
    }

    /// Writes what changed since the last call.
    pub fn save_nonvolatile(&mut self) -> Result<()> {
        let flash = self.flash_file();
        let Some(store) = &mut self.nonvolatile else { return Ok(()) };
        for (name, data) in self.devices.iter().filter_map(|d| d.nonvolatile()) {
            store.write(name, &data)?;
        }
        if self.core.flash.is_some() {
            store.write(&flash, &self.core.rom)?;
        }
        Ok(())
    }

    /// Stops keeping it, for a machine that runs on from a snapshot: its
    /// changes are as temporary as the ones to its disk.
    pub fn forget_nonvolatile(&mut self) {
        self.nonvolatile = None;
    }
}
