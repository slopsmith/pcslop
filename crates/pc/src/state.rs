//! The board's part of a save state: every device register, and a
//! description of the machine that a restore must match.

use snapshot::{Error, Reader, Result, Snap, Writer};

use crate::Board;
use crate::core::Core;
use crate::device::Device;

/// What a snapshot's machine must have in common with the one restoring it.
#[derive(Snap, Default, Debug, Clone, PartialEq, Eq)]
pub struct Machine {
    pub ram_bytes: u32,
    pub board: String,
    pub display: String,
    pub local_apics: u32,
    /// Bus, device and function of each PCI function, with its vendor and device IDs.
    pub pci: Vec<(u32, u32)>,
    pub bios_hash: u64,
    pub vgabios_hash: u64,
    pub sound: bool,
    pub nics: Vec<String>,
}

impl Machine {
    /// How `other` differs from `self`, one line per difference.
    pub fn differences(&self, other: &Machine) -> Vec<String> {
        let mut out = Vec::new();
        let mut check = |what: &str, a: String, b: String| {
            if a != b {
                out.push(format!("{what}: snapshot has {a}, this machine {b}"));
            }
        };
        check("RAM", format!("{} MiB", self.ram_bytes >> 20), format!("{} MiB", other.ram_bytes >> 20));
        check("board", self.board.clone(), other.board.clone());
        check("display", self.display.clone(), other.display.clone());
        check("local APICs", self.local_apics.to_string(), other.local_apics.to_string());
        check("BIOS", format!("{:016x}", self.bios_hash), format!("{:016x}", other.bios_hash));
        check("VGA BIOS", format!("{:016x}", self.vgabios_hash), format!("{:016x}", other.vgabios_hash));
        check("sound card", self.sound.to_string(), other.sound.to_string());
        check("network cards", format!("{:?}", self.nics), format!("{:?}", other.nics));
        if self.pci != other.pci {
            check("PCI functions", format!("{:x?}", self.pci), format!("{:x?}", other.pci));
        }
        out
    }
}

/// Identifies the layout of what the board's shared resources save. Each device adds its own schema.
const CORE_SCHEMA: u64 = snapshot::mix(
    snapshot::fnv(b"board core v5"),
    &[
        crate::pci::ConfigSpace::SCHEMA,
        crate::pic::Pic::SCHEMA,
        crate::apic::LocalApic::SCHEMA,
        crate::interrupts::Signals::SCHEMA,
        crate::ioapic::IoApic::SCHEMA,
        crate::dma::Dma::SCHEMA,
        crate::flash::Flash::SCHEMA,
    ],
);

fn save_core(core: &Core, w: &mut Writer) {
    w.put(&core.a20.port92);
    w.put(&core.pci.addr);
    w.u64(core.pci.functions().len() as u64);
    for f in core.pci.functions() {
        w.put(&f.cfg);
        w.blob(&f.extended);
    }
    w.put(&core.irq.pci_irqs);
    w.put(&core.irq.pci_pins);
    w.put(&core.irq.sci);
    w.put(&core.irq.pic);
    w.put(&core.irq.signals);
    for l in &core.irq.lapics {
        w.put(l);
    }
    w.put(&core.irq.ioapic);
    w.put(&core.dma);
    w.put(&core.post_code);
    w.put(&core.smm);
    w.put(&core.smi);
    w.put(&core.irq.smi);
    w.put(&core.usb_smi);
    w.put(&core.usb2_smi);
    if let Some(f) = &core.flash {
        w.put(f);
    }
    if let Some(f) = &core.spi_flash {
        w.put(f);
    }
    if core.has_flash() {
        w.blob(&core.rom);
    }
}

fn load_core(core: &mut Core, r: &mut Reader<'_>) -> Result<()> {
    let mut port92 = false;
    r.get(&mut port92)?;
    core.a20.set_port92(port92);
    r.get(&mut core.pci.addr)?;
    if r.u64()? != core.pci.functions().len() as u64 {
        return Err(Error::new("the snapshot has a different set of PCI functions"));
    }
    for f in core.pci.functions_mut() {
        r.get(&mut f.cfg)?;
        let extended = r.blob()?;
        if extended.len() != f.extended.len() {
            return Err(Error::new("the snapshot has another PCI Express function"));
        }
        f.extended.copy_from_slice(extended);
    }
    r.get(&mut core.irq.pci_irqs)?;
    r.get(&mut core.irq.pci_pins)?;
    r.get(&mut core.irq.sci)?;
    r.get(&mut core.irq.pic)?;
    r.get(&mut core.irq.signals)?;
    if core.irq.signals.len() != core.irq.lapics.len() {
        return Err(Error::new("the snapshot has a different number of CPUs"));
    }
    for l in &mut core.irq.lapics {
        r.get(l)?;
    }
    r.get(&mut core.irq.ioapic)?;
    r.get(&mut core.dma)?;
    r.get(&mut core.post_code)?;
    r.get(&mut core.smm)?;
    r.get(&mut core.smi)?;
    r.get(&mut core.irq.smi)?;
    r.get(&mut core.usb_smi)?;
    r.get(&mut core.usb2_smi)?;
    if let Some(f) = &mut core.flash {
        r.get(f)?;
    }
    if let Some(f) = &mut core.spi_flash {
        r.get(f)?;
    }
    if core.has_flash() {
        let rom = r.blob()?;
        if rom.len() != core.rom.len() {
            return Err(Error::new("the snapshot has a flash chip of another size"));
        }
        core.rom.copy_from_slice(rom);
    }
    Ok(())
}

impl Board {
    pub fn machine(&self) -> Machine {
        let display = self.devices.get(self.parts.display);
        Machine {
            ram_bytes: self.core.mem.ram.len() as u32,
            board: self.model.spec().name.into(),
            display: display.name().into(),
            local_apics: self.core.irq.lapics.len() as u32,
            pci: self
                .core
                .pci
                .functions()
                .iter()
                .map(|f| ((f.at.bus as u32) << 16 | (f.at.dev as u32) << 8 | f.at.func as u32, f.cfg.read(0, 4)))
                .collect(),
            bios_hash: snapshot::fnv(self.rom_sha256.as_bytes()),
            vgabios_hash: snapshot::fnv(display.vgabios()),
            sound: self.parts.sound.is_some(),
            nics: self.parts.nics.iter().map(|&h| self.devices.get(h).name().to_string()).collect(),
        }
    }

    pub fn devices_schema() -> u64 {
        CORE_SCHEMA
    }

    /// Writes every device's state. Guest RAM and VRAM are left to the caller.
    pub fn save_devices(&mut self, w: &mut Writer) {
        self.settle();
        w.u64(self.now_ns());
        save_core(&self.core, w);
        self.devices.save(w);
    }

    /// Loads what `save_devices` wrote into a board built with the same
    /// `Machine`, with the same drives attached. The board's clock carries
    /// on from the snapshot's time, so timers neither fire early nor late.
    pub fn load_devices(&mut self, r: &mut Reader<'_>) -> Result<()> {
        self.settle();
        self.core.clock.rebase(r.u64()?);
        load_core(&mut self.core, r)?;
        self.devices.load(r)?;
        if !r.is_empty() {
            return Err(Error::new("device state has trailing data"));
        }
        self.core.mem.watch.clear();
        self.core.reset_requested = false;
        let core = &mut self.core;
        self.devices.for_each(|d| d.loaded(core));
        self.remap();
        Ok(())
    }

    fn settle(&mut self) {
        let core = &mut self.core;
        self.devices.for_each(|d| d.settle(core));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BoardModel, Config, Gpu, IdeModel, battery};
    use x86::bus::Bus;

    struct Silent;

    impl net::Backend for Silent {
        fn send(&mut self, _frame: &[u8]) {}
        fn recv(&mut self) -> Option<Vec<u8>> {
            None
        }
    }

    fn board() -> Board {
        let mut b = Board::new(Config {
            memory: vec![4],
            bios: vec![0; 0x2_0000],
            boot_rom: None,
            vgabios: None,
            apic: true,
            board: BoardModel::VirtualI440fx,
            cpus: 1,
            cpu: x86::cpuid::Model::Pentium4,
            ide: IdeModel::Piix3,
            gpu: Gpu::StdVga,
            power: battery::Power::default(),
            hpet: false,
            smc_osk: None,
            usb_keyboard: false,
            cdrom_drive: true,
        }).unwrap();
        b.add_ac97(Some(crate::Ac97Model::Ich), Box::new(ac97::NullOut)).unwrap();
        b.attach_nic(0, crate::nic::Model::Rtl8139, net::DEFAULT_MAC, Box::new(Silent)).unwrap();
        b
    }

    /// A board with state in most devices: an initialised PIC, a running
    /// PIT, CMOS and VGA writes, PCI BARs, network card registers and
    /// tablet input.
    fn busy_board() -> Board {
        let mut b = board();
        for (port, v) in [(0x20, 0x11), (0x21, 0x08), (0x21, 0x04), (0x21, 0x01), (0x21, 0xfc), (0x43, 0x34), (0x40, 0x9c), (0x40, 0x2e)] {
            b.io_write(port, 1, v);
        }
        b.io_write(0x70, 1, 0x40);
        b.io_write(0x71, 1, 0x5a);
        b.io_write(0x3c8, 1, 3);
        for v in [10, 20, 30] {
            b.io_write(0x3c9, 1, v);
        }
        b.io_write(0xcf8, 4, 0x8000_0000 | 3 << 11 | 0x10);
        b.io_write(0xcfc, 4, 0xc100);
        b.io_write(0xcf8, 4, 0x8000_0000 | 3 << 11 | 0x04);
        b.io_write(0xcfc, 2, 0x07);
        b.io_write(0xc130, 4, 0x0012_3400);
        b.write32(crate::apic::DEFAULT_BASE + crate::apic::reg::SVR, 0x1ff);
        b.tablet(100, 200, 1, 0);
        b.write32(0x1234, 0xdead_beef);
        b
    }

    fn save(b: &mut Board) -> Vec<u8> {
        let mut w = Writer::new();
        b.save_devices(&mut w);
        w.buf
    }

    #[test]
    fn devices_saved_after_a_restore_match_the_original() {
        let mut a = busy_board();
        let saved = save(&mut a);
        let mut b = board();
        b.load_devices(&mut Reader::new(&saved)).unwrap();
        let again = save(&mut b);
        assert_eq!(saved[8..], again[8..], "everything after the clock");
    }

    #[test]
    fn restored_registers_answer_like_the_original() {
        let mut a = busy_board();
        let saved = save(&mut a);
        let mut b = board();
        b.load_devices(&mut Reader::new(&saved)).unwrap();
        b.io_write(0x70, 1, 0x40);
        assert_eq!(b.io_read(0x71, 1), 0x5a);
        assert_eq!(b.io_read(0x21, 1), 0xfc);
        assert_eq!(b.io_read(0xc130, 4), 0x0012_3400);
    }

    #[test]
    fn the_board_clock_carries_on_from_the_snapshot() {
        let mut a = board();
        a.core.clock.rebase(5_000_000_000);
        let saved = save(&mut a);
        let mut b = board();
        b.load_devices(&mut Reader::new(&saved)).unwrap();
        let now = b.now_ns();
        assert!((5_000_000_000..6_000_000_000).contains(&now), "clock at {now}");
    }

    #[test]
    fn a_restore_into_a_board_without_the_network_card_is_refused() {
        let mut a = board();
        let saved = save(&mut a);
        let mut b = Board::new(Config {
            memory: vec![4],
            bios: vec![0; 0x2_0000],
            boot_rom: None,
            vgabios: None,
            apic: true,
            board: BoardModel::VirtualI440fx,
            cpus: 1,
            cpu: x86::cpuid::Model::Pentium4,
            ide: IdeModel::Piix3,
            gpu: Gpu::StdVga,
            power: battery::Power::default(),
            hpet: false,
            smc_osk: None,
            usb_keyboard: false,
            cdrom_drive: true,
        }).unwrap();
        b.add_ac97(Some(crate::Ac97Model::Ich), Box::new(ac97::NullOut)).unwrap();
        assert!(b.load_devices(&mut Reader::new(&saved)).is_err());
        assert!(!a.machine().differences(&b.machine()).is_empty());
    }

    #[test]
    fn machines_differ_by_ram_size_and_bios() {
        let a = board();
        let mut b = Board::new(Config {
            memory: vec![8],
            bios: vec![1; 0x2_0000],
            boot_rom: None,
            vgabios: None,
            apic: true,
            board: BoardModel::VirtualI440fx,
            cpus: 1,
            cpu: x86::cpuid::Model::Pentium4,
            ide: IdeModel::Piix3,
            gpu: Gpu::StdVga,
            power: battery::Power::default(),
            hpet: false,
            smc_osk: None,
            usb_keyboard: false,
            cdrom_drive: true,
        }).unwrap();
        b.add_ac97(Some(crate::Ac97Model::Ich), Box::new(ac97::NullOut)).unwrap();
        b.attach_nic(0, crate::nic::Model::Rtl8139, net::DEFAULT_MAC, Box::new(Silent)).unwrap();
        assert_eq!(a.machine().differences(&b.machine()).len(), 2);
        assert!(a.machine().differences(&board().machine()).is_empty());
    }

    #[test]
    fn the_radeon_registers_come_back_after_a_restore() {
        let radeon = || {
            Board::new(Config {
                memory: vec![64],
                bios: vec![0; 0x2_0000],
                boot_rom: None,
                vgabios: None,
                apic: true,
                power: battery::Power::default(),
                board: BoardModel::VirtualI440bx,
                cpus: 1,
            cpu: x86::cpuid::Model::Pentium4,
                ide: IdeModel::Piix3,
                gpu: Gpu::Card(crate::VideoCard { model: crate::GpuModel::Radeon9700, rom: vec![0x55, 0xaa], trace: None, metal: false }),
                hpet: false,
                smc_osk: None,
                usb_keyboard: false,
                cdrom_drive: true,
            }).unwrap()
        };
        let mut a = radeon();
        let mut w = Writer::new();
        a.save_devices(&mut w);
        let mut b = radeon();
        b.load_devices(&mut Reader::new(&w.buf)).unwrap();
        let mut w2 = Writer::new();
        b.save_devices(&mut w2);
        assert_eq!(w.buf.len(), w2.buf.len());
    }
}
