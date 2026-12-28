//! The interface between a board and the devices on it.

use std::any::Any;
use std::marker::PhantomData;
use std::ops::Range;

use snapshot::{Error, Reader, Result, Writer};

use crate::core::Core;
use crate::pci::{Bdf, ConfigSpace};
use crate::pci_bus::PciBus;

/// An I/O port access that reached a device.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Io {
    pub port: u16,
    /// Bytes from the start of the claimed range.
    pub off: u16,
    /// The region number the device claimed the range with.
    pub region: u8,
    /// 1, 2 or 4 bytes.
    pub size: u8,
}

/// A memory access that reached a device.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Mmio {
    pub off: u32,
    pub region: u8,
    pub size: u8,
}

/// All ones, as wide as an access: what a bus without a device returns.
pub(crate) fn floating(size: u8) -> u32 {
    u32::MAX >> (32 - 8 * size as u32)
}

pub(crate) fn bytes_le(size: u8, mut byte: impl FnMut(usize) -> u8) -> u32 {
    (0..size as usize).fold(0, |v, i| v | (byte(i) as u32) << (8 * i))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Claim {
    pub dev: u16,
    pub region: u8,
    /// Follows a PCI register, so it wins over a fixed range.
    pub movable: bool,
    pub base: u32,
    pub len: u32,
}

/// The address ranges devices decode at the moment.
#[derive(Default, PartialEq, Eq)]
pub(crate) struct Claims {
    pub dev: u16,
    pub ports: Vec<Claim>,
    pub mem: Vec<Claim>,
}

impl Claims {
    fn claim(&self, region: u8, movable: bool, base: u32, len: u32) -> Claim {
        Claim { dev: self.dev, region, movable, base, len }
    }

    pub fn ports(&mut self, region: u8, r: Range<u16>) {
        let c = self.claim(region, false, r.start as u32, r.len() as u32);
        self.ports.push(c);
    }

    pub fn mem(&mut self, region: u8, base: u32, len: u32) {
        let c = self.claim(region, false, base, len);
        self.mem.push(c);
    }

    /// Ports at a base the guest picks, while `base` is set.
    pub fn movable_ports(&mut self, region: u8, base: Option<u16>, len: u16) {
        if let Some(base) = base {
            let c = self.claim(region, true, base as u32, len as u32);
            self.ports.push(c);
        }
    }

    /// I/O BAR `bar` of PCI function `f`, as region `bar`.
    pub fn io_bar(&mut self, pci: &PciBus, f: usize, bar: usize) {
        let cfg = pci.cfg(f);
        self.movable_ports(bar as u8, cfg.io_bar(bar), cfg.bar_size(bar) as u16);
    }

    /// Memory BAR `bar` of PCI function `f`, as region `bar`.
    pub fn mem_bar(&mut self, pci: &PciBus, f: usize, bar: usize) {
        let cfg = pci.cfg(f);
        if let Some(base) = cfg.mem_bar(bar) {
            let c = self.claim(bar as u8, true, base, cfg.bar_size(bar));
            self.mem.push(c);
        }
    }

    pub fn rom_bar(&mut self, pci: &PciBus, f: usize, region: u8) {
        let cfg = pci.cfg(f);
        if let Some(base) = cfg.rom_bar() {
            let c = self.claim(region, true, base, cfg.rom_size());
            self.mem.push(c);
        }
    }
}

/// A part on a board. The board calls it for the addresses it claims and
/// hands it the shared resources in `core`.
///
/// Port accesses go to `io_read` and `io_write` first. A device that leaves
/// one alone gets it again as single bytes through `io_read8` and
/// `io_write8`, as an 8-bit ISA device would.
pub(crate) trait Device: Any {
    /// Identifies the device in snapshots.
    fn name(&self) -> &'static str;

    fn claims(&self, _pci: &PciBus, _claims: &mut Claims) {}

    fn io_read(&mut self, _at: Io, _core: &mut Core) -> Option<u32> {
        None
    }

    /// False leaves the write to `io_write8`.
    fn io_write(&mut self, _at: Io, _v: u32, _core: &mut Core) -> bool {
        false
    }

    /// See `Bus::port_data`.
    fn port_data(&self, _at: Io, _out: &mut [u8]) -> usize {
        0
    }

    fn port_data_taken(&mut self, _at: Io, _bytes: usize) {}

    fn io_read8(&mut self, _at: Io, _core: &mut Core) -> u8 {
        0xff
    }

    fn io_write8(&mut self, _at: Io, _v: u8, _core: &mut Core) {}

    fn mmio_read(&mut self, at: Mmio, _core: &mut Core) -> u32 {
        floating(at.size)
    }

    fn mmio_write(&mut self, _at: Mmio, _v: u32, _core: &mut Core) {}

    /// The guest wrote the configuration space of one of the device's PCI functions.
    fn config_written(&mut self, _core: &mut Core) {}

    /// Level of the PCI function's INTx line.
    fn intx(&self) -> bool {
        false
    }

    /// Whether the board has to call `tick`.
    fn ticks(&self) -> bool {
        false
    }

    /// Catches up with the clock.
    fn tick(&mut self, _now: u64, _core: &mut Core) {}

    /// Nanoseconds from `now` until the device next needs a tick.
    fn next_event_ns(&self, _now: u64, _core: &Core) -> Option<u64> {
        None
    }

    fn reset(&mut self, _core: &mut Core) {}

    /// The power button was pressed.
    fn power_button(&mut self, _core: &mut Core) {}

    /// A disc was put into the CD-ROM or DVD drive, or taken out.
    fn disc_changed(&mut self, _present: bool, _core: &mut Core) {}

    /// The ACPI PM timer's port, on the device that has it, while it decodes.
    fn pm_timer_port(&self, _pci: &PciBus) -> Option<u16> {
        None
    }

    /// What the device keeps without power, and the name of the file for it.
    fn nonvolatile(&self) -> Option<(&'static str, Vec<u8>)> {
        None
    }

    /// Takes back what `nonvolatile` returned in an earlier run.
    fn restore_nonvolatile(&mut self, _data: &[u8]) {}

    /// Finishes work in flight, so that the device can be saved.
    fn settle(&mut self, _core: &mut Core) {}

    /// Identifies the layout that `save` writes.
    fn schema(&self) -> u64 {
        0
    }

    fn save(&mut self, _w: &mut Writer) {}

    /// Loads what `save` wrote.
    fn load(&mut self, _r: &mut Reader<'_>) -> Result<()> {
        Ok(())
    }

    /// Called once the whole board has been loaded, to bring `core` in line.
    fn loaded(&mut self, _core: &mut Core) {}
}

/// A device's place on its board, with its type.
pub(crate) struct Handle<T> {
    index: usize,
    kind: PhantomData<fn() -> T>,
}

impl<T> Clone for Handle<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Handle<T> {}

impl<T> Handle<T> {
    pub fn index(self) -> usize {
        self.index
    }
}

#[derive(Default)]
pub(crate) struct Devices {
    list: Vec<Box<dyn Device>>,
    ticking: Vec<usize>,
}

impl Devices {
    pub fn add<T: Device>(&mut self, dev: T) -> Handle<T> {
        let index = self.list.len();
        if dev.ticks() {
            self.ticking.push(index);
        }
        self.list.push(Box::new(dev));
        Handle { index, kind: PhantomData }
    }

    /// Adds the device behind the PCI function at `at`. `make` gets the function's index on the bus.
    pub fn add_pci<T: Device>(&mut self, core: &mut Core, at: Bdf, cfg: ConfigSpace, make: impl FnOnce(usize) -> T) -> Handle<T> {
        let function = core.pci.add(at, cfg, Some(self.list.len()));
        self.add(make(function))
    }

    pub fn get<T: Device>(&self, h: Handle<T>) -> &T {
        let d: &dyn Any = &*self.list[h.index];
        d.downcast_ref().expect("a handle names a device of its type")
    }

    pub fn get_mut<T: Device>(&mut self, h: Handle<T>) -> &mut T {
        let d: &mut dyn Any = &mut *self.list[h.index];
        d.downcast_mut().expect("a handle names a device of its type")
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn at(&self, index: usize) -> &dyn Device {
        &*self.list[index]
    }

    pub fn at_mut(&mut self, index: usize) -> &mut dyn Device {
        &mut *self.list[index]
    }

    pub fn iter(&self) -> impl Iterator<Item = &dyn Device> {
        self.list.iter().map(|d| &**d)
    }

    pub fn for_each(&mut self, mut f: impl FnMut(&mut dyn Device)) {
        for d in &mut self.list {
            f(&mut **d);
        }
    }

    pub fn tick(&mut self, now: u64, core: &mut Core) {
        for &i in &self.ticking {
            self.list[i].tick(now, core);
        }
    }

    pub fn claims(&self, pci: &PciBus) -> Claims {
        let mut c = Claims::default();
        for (i, d) in self.list.iter().enumerate() {
            c.dev = i as u16;
            d.claims(pci, &mut c);
        }
        c
    }

    pub fn save(&mut self, w: &mut Writer) {
        w.u64(self.list.len() as u64);
        for d in &mut self.list {
            w.blob(d.name().as_bytes());
            w.u64(d.schema());
            let mut state = Writer::new();
            d.save(&mut state);
            w.blob(&state.buf);
        }
    }

    pub fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        if r.u64()? != self.list.len() as u64 {
            return Err(Error::new("the snapshot has a different set of devices"));
        }
        for d in &mut self.list {
            let name = String::from_utf8_lossy(r.blob()?).into_owned();
            if name != d.name() {
                return Err(Error::new(format!("the snapshot has a {name} where this machine has a {}", d.name())));
            }
            if r.u64()? != d.schema() {
                return Err(Error::new(format!("the snapshot's {name} is from another build")));
            }
            let mut state = Reader::new(r.blob()?);
            d.load(&mut state)?;
            if !state.is_empty() {
                return Err(Error::new(format!("the snapshot's {name} has trailing data")));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Part {
        name: &'static str,
        schema: u64,
        state: Vec<u8>,
    }

    impl Device for Part {
        fn name(&self) -> &'static str {
            self.name
        }

        fn schema(&self) -> u64 {
            self.schema
        }

        fn save(&mut self, w: &mut Writer) {
            self.state.iter().for_each(|b| w.put(b));
        }

        fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
            self.state.iter_mut().try_for_each(|b| r.get(b))
        }
    }

    fn devices(parts: &[(&'static str, u64, &[u8])]) -> Devices {
        let mut d = Devices::default();
        for &(name, schema, state) in parts {
            d.add(Part { name, schema, state: state.to_vec() });
        }
        d
    }

    fn load(from: &[(&'static str, u64, &[u8])], into: &[(&'static str, u64, &[u8])]) -> std::result::Result<Devices, String> {
        let mut w = Writer::new();
        devices(from).save(&mut w);
        let mut d = devices(into);
        d.load(&mut Reader::new(&w.buf)).map(|()| d).map_err(|e| e.0)
    }

    #[test]
    fn snapshots_only_load_into_the_same_devices() {
        let saved: &[(&'static str, u64, &[u8])] = &[("pit", 1, &[1, 2]), ("rtc", 2, &[3])];
        let mut d = load(saved, &[("pit", 1, &[0, 0]), ("rtc", 2, &[0])]).unwrap();
        let mut again = Writer::new();
        d.save(&mut again);
        let mut w = Writer::new();
        devices(saved).save(&mut w);
        assert_eq!(again.buf, w.buf);

        for (into, error) in [
            (&[("pit", 1, &[0, 0][..])][..], "different set of devices"),
            (&[("pit", 1, &[0, 0]), ("hpet", 2, &[0])], "a rtc where this machine has a hpet"),
            (&[("pit", 9, &[0, 0]), ("rtc", 2, &[0])], "pit is from another build"),
            (&[("pit", 1, &[0]), ("rtc", 2, &[0])], "pit has trailing data"),
        ] {
            let e = load(saved, into).err().unwrap();
            assert!(e.contains(error), "{e}");
        }
    }
}
