//! The network cards a board can carry, behind one interface.

use net::yukon2::CONFIG_WINDOW;
use snapshot::{Reader, Result, Snap, Writer};

use crate::core::{Core, NoDma, RamDma};
use crate::device::{Claims, Device, Io, Mmio};
use crate::pci::{self, ConfigSpace};
use crate::pci_bus::PciBus;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Model {
    #[default]
    Rtl8139,
    /// QEMU's name for the RTL8029, an NE2000 on PCI.
    Ne2kPci,
    /// The Marvell 88E8053, which is only ever built in.
    Yukon2,
    /// The Xbox's Ethernet controller in NVIDIA's MCPX, only ever built in as well.
    Nvnet,
}

impl Model {
    /// Whether it comes as a card for a PCI slot.
    pub fn is_pci_card(self) -> bool {
        !matches!(self, Model::Yukon2 | Model::Nvnet)
    }

    pub fn name(self) -> &'static str {
        match self {
            Model::Rtl8139 => "rtl8139",
            Model::Ne2kPci => "ne2k_pci",
            Model::Yukon2 => "yukon2",
            Model::Nvnet => "nvnet",
        }
    }

    pub fn parse(s: &str) -> std::result::Result<Model, String> {
        match s {
            "rtl8139" => Ok(Model::Rtl8139),
            "ne2k_pci" => Ok(Model::Ne2kPci),
            "yukon2" => Ok(Model::Yukon2),
            "nvnet" => Ok(Model::Nvnet),
            _ => Err(format!("unknown network card {s:?}; expected rtl8139, ne2k_pci, yukon2 or nvnet")),
        }
    }
}

pub enum Nic {
    Rtl8139(Box<net::Rtl8139>),
    Ne2000(net::Ne2000),
    Yukon2(Box<net::Yukon2>),
    Nvnet(Box<net::Nvnet>),
}

impl Nic {
    pub fn new(model: Model, mac: [u8; 6], backend: Box<dyn net::Backend>) -> Nic {
        match model {
            Model::Rtl8139 => Nic::Rtl8139(Box::new(net::Rtl8139::new(mac, backend))),
            Model::Ne2kPci => Nic::Ne2000(net::Ne2000::new(mac, backend)),
            Model::Yukon2 => Nic::Yukon2(Box::new(net::Yukon2::new(mac, backend))),
            Model::Nvnet => Nic::Nvnet(Box::new(net::Nvnet::new(mac, backend))),
        }
    }

    pub fn config_space(model: Model) -> ConfigSpace {
        match model {
            Model::Rtl8139 => {
                use net::rtl8139 as r;
                let mut c = ConfigSpace::new(r::PCI_VENDOR, r::PCI_DEVICE, r::PCI_CLASS_CODE, r::PCI_REVISION, 0);
                c.set16(0x2c, 0x1af4);
                c.set16(0x2e, 0x1100);
                c.add_bar(0, pci::BarKind::Io, r::REGS_SIZE);
                c.add_bar(1, pci::BarKind::Mem, r::REGS_SIZE);
                c.data[pci::INTERRUPT_PIN] = 1;
                // Linux's 8139cp gives up on a card whose cache line size it cannot set.
                c.writable[0x0c] = 0xff;
                c
            }
            Model::Ne2kPci => {
                use net::ne2000 as n;
                let mut c = ConfigSpace::new(n::PCI_VENDOR, n::PCI_DEVICE, n::PCI_CLASS_CODE, n::PCI_REVISION, 0);
                c.add_bar(0, pci::BarKind::Io, n::REGS_SIZE);
                c.data[pci::INTERRUPT_PIN] = 1;
                c
            }
            Model::Yukon2 => yukon2_config(),
            Model::Nvnet => {
                use net::nvnet as n;
                let mut c = ConfigSpace::new(n::PCI_VENDOR, n::PCI_DEVICE, n::PCI_CLASS_CODE, n::PCI_REVISION, 0);
                c.add_bar(0, pci::BarKind::Mem, n::REGS_SIZE);
                c.add_bar(1, pci::BarKind::Io, n::IO_SIZE);
                c.data[pci::INTERRUPT_PIN] = 1;
                c
            }
        }
    }

    pub fn model(&self) -> Model {
        match self {
            Nic::Rtl8139(_) => Model::Rtl8139,
            Nic::Ne2000(_) => Model::Ne2kPci,
            Nic::Yukon2(_) => Model::Yukon2,
            Nic::Nvnet(_) => Model::Nvnet,
        }
    }

    pub fn read(&mut self, off: u16, size: u8, now: u64) -> u32 {
        match self {
            Nic::Rtl8139(n) => n.read(off as u8, size, now),
            Nic::Ne2000(n) => n.read(off as u8, size, now),
            Nic::Yukon2(n) => n.read(off, size, now),
            Nic::Nvnet(n) => n.read(off, size, now),
        }
    }

    pub fn write(&mut self, off: u16, size: u8, v: u32, now: u64, dma: &mut dyn net::DmaMemory) {
        match self {
            Nic::Rtl8139(n) => n.write(off as u8, size, v, now, dma),
            Nic::Ne2000(n) => n.write(off as u8, size, v, now),
            Nic::Yukon2(n) => n.write(off, size, v, now, dma),
            Nic::Nvnet(n) => n.write(off, size, v, now, dma),
        }
    }

    pub fn poll(&mut self, now: u64, dma: &mut dyn net::DmaMemory) {
        match self {
            Nic::Rtl8139(n) => n.poll(now, dma),
            Nic::Ne2000(n) => n.poll(now),
            Nic::Yukon2(n) => n.poll(now, dma),
            Nic::Nvnet(n) => n.poll(now, dma),
        }
    }

    pub fn irq(&self) -> bool {
        match self {
            Nic::Rtl8139(n) => n.irq(),
            Nic::Ne2000(n) => n.irq(),
            Nic::Yukon2(n) => n.irq(),
            Nic::Nvnet(n) => n.irq(),
        }
    }

    pub fn reset(&mut self) {
        match self {
            Nic::Rtl8139(n) => n.reset(),
            Nic::Ne2000(n) => n.reset(),
            Nic::Yukon2(n) => n.reset(),
            Nic::Nvnet(n) => n.reset(),
        }
    }

    pub fn next_event_ns(&self) -> Option<u64> {
        match self {
            Nic::Rtl8139(n) => n.next_event_ns(),
            Nic::Ne2000(n) => n.next_event_ns(),
            Nic::Yukon2(n) => n.next_event_ns(),
            Nic::Nvnet(n) => n.next_event_ns(),
        }
    }

    pub fn set_backend(&mut self, backend: Box<dyn net::Backend>) {
        match self {
            Nic::Rtl8139(n) => n.set_backend(backend),
            Nic::Ne2000(n) => n.set_backend(backend),
            Nic::Yukon2(n) => n.set_backend(backend),
            Nic::Nvnet(n) => n.set_backend(backend),
        }
    }

    pub fn stats(&self) -> net::Stats {
        match self {
            Nic::Rtl8139(n) => n.stats,
            Nic::Ne2000(n) => n.stats,
            Nic::Yukon2(n) => n.stats,
            Nic::Nvnet(n) => n.stats,
        }
    }
}

/// The 88E8053's function: 16 KiB of registers in a 64-bit BAR, a window to
/// them in I/O space, and capabilities where the chip has them.
fn yukon2_config() -> ConfigSpace {
    use net::yukon2 as y;
    const LEGACY_ENDPOINT_V1: u16 = 0x0011;
    const GEN1_X1: u16 = 0x0011;
    let mut c = ConfigSpace::new(y::PCI_VENDOR, y::PCI_DEVICE, y::PCI_CLASS_CODE, y::PCI_REVISION, 0);
    c.set16(pci::SUBSYSTEM, y::PCI_VENDOR);
    c.set16(pci::SUBSYSTEM + 2, y::PCI_SUBSYSTEM);
    c.add_bar(0, pci::BarKind::Mem, y::REGS_SIZE);
    c.data[0x10] |= BAR_64BIT;
    c.set_mask32(0x14, u32::MAX);
    c.add_bar(2, pci::BarKind::Io, y::IO_SIZE);
    c.data[pci::INTERRUPT_PIN] = 1;
    c.writable[0x0c] = 0xff;
    pci::add_express_function(&mut c, 0xe0, LEGACY_ENDPOINT_V1, GEN1_X1);
    c.add_msi(0x5c);
    let pm = c.add_capability(0x48, pci::CAP_PM);
    c.set16(pm + 2, 0xfe02);
    c.lock(pm, 8);
    c.writable[pm + 4] = 0x03;
    c.writable[pm + 5] = 0x01;
    c
}

const BAR_64BIT: u8 = 0x04;

/// `PCSLOP_NIC_TRACE` logs the registers of the built-in controllers as the guest reads and writes them.
fn trace_register(what: &str, off: u16, size: u8, v: u32) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("PCSLOP_NIC_TRACE").is_some_and(|v| !v.is_empty())) {
        eprintln!("nic: {what} {off:04x}.{size} {v:x}");
    }
}

/// A network card on the PCI bus.
pub(crate) struct Card {
    pub nic: Nic,
    function: usize,
}

impl Card {
    pub fn new(nic: Nic, function: usize) -> Card {
        Card { nic, function }
    }

    fn read(&mut self, off: u16, size: u8, core: &mut Core) -> u32 {
        if let Nic::Nvnet(n) = &mut self.nic {
            let v = n.read(off, size, core.now_ns());
            trace_register("read", off, size, v);
            return v;
        }
        let Nic::Yukon2(n) = &mut self.nic else { return self.nic.read(off, size, core.now_ns()) };
        let before = n.irq();
        let v = match off.checked_sub(CONFIG_WINDOW.start) {
            Some(at) if CONFIG_WINDOW.contains(&off) => core.pci.read_config(self.function, at as usize, size as usize),
            _ => n.read(off, size, core.now_ns()),
        };
        core.irq.pci_changed |= n.irq() != before;
        trace_register("read", off, size, v);
        v
    }

    fn write(&mut self, off: u16, size: u8, v: u32, core: &mut Core) {
        if let Nic::Yukon2(n) = &self.nic {
            trace_register("write", off, size, v);
            if CONFIG_WINDOW.contains(&off) {
                if n.config_writable() {
                    core.pci.write_config(self.function, (off - CONFIG_WINDOW.start) as usize, size as usize, v);
                }
                return;
            }
        }
        if let Nic::Nvnet(_) = &self.nic {
            trace_register("write", off, size, v);
        }
        let now = core.now_ns();
        if core.pci.cfg(self.function).bus_master() {
            self.nic.write(off, size, v, now, &mut RamDma(&mut core.mem));
        } else {
            self.nic.write(off, size, v, now, &mut NoDma);
        }
        core.irq.pci_changed = true;
    }

    /// The register that offset `off` of the I/O BAR reaches.
    fn io_register(&self, off: u16) -> u16 {
        match &self.nic {
            Nic::Yukon2(n) => n.io_register(off),
            // What the nForce has behind its I/O ports is unknown.
            Nic::Nvnet(_) => net::nvnet::REGS_SIZE as u16,
            _ => off,
        }
    }
}

impl Device for Card {
    fn name(&self) -> &'static str {
        self.nic.model().name()
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        match self.nic {
            Nic::Rtl8139(_) => {
                c.io_bar(pci, self.function, 0);
                c.mem_bar(pci, self.function, 1);
            }
            Nic::Ne2000(_) => c.io_bar(pci, self.function, 0),
            Nic::Yukon2(_) => {
                c.io_bar(pci, self.function, 2);
                let above_4g = pci.cfg(self.function).read(0x14, 4) != 0;
                if !above_4g {
                    c.mem_bar(pci, self.function, 0);
                }
            }
            Nic::Nvnet(_) => {
                c.mem_bar(pci, self.function, 0);
                c.io_bar(pci, self.function, 1);
            }
        }
    }

    fn io_read(&mut self, at: Io, core: &mut Core) -> Option<u32> {
        Some(self.read(self.io_register(at.off), at.size, core))
    }

    fn io_write(&mut self, at: Io, v: u32, core: &mut Core) -> bool {
        self.write(self.io_register(at.off), at.size, v, core);
        true
    }

    fn mmio_read(&mut self, at: Mmio, core: &mut Core) -> u32 {
        self.read(at.off as u16, at.size, core)
    }

    fn mmio_write(&mut self, at: Mmio, v: u32, core: &mut Core) {
        self.write(at.off as u16, at.size, v, core);
    }

    fn intx(&self) -> bool {
        self.nic.irq()
    }

    fn ticks(&self) -> bool {
        true
    }

    fn tick(&mut self, now: u64, core: &mut Core) {
        if core.pci.cfg(self.function).bus_master() {
            self.nic.poll(now, &mut RamDma(&mut core.mem));
        } else {
            self.nic.poll(now, &mut NoDma);
        }
    }

    fn next_event_ns(&self, now: u64, _core: &Core) -> Option<u64> {
        self.nic.next_event_ns().map(|t| t.saturating_sub(now))
    }

    fn reset(&mut self, _core: &mut Core) {
        self.nic.reset();
    }

    fn schema(&self) -> u64 {
        match self.nic {
            Nic::Rtl8139(_) => net::Rtl8139::SCHEMA,
            Nic::Ne2000(_) => net::Ne2000::SCHEMA,
            Nic::Yukon2(_) => net::Yukon2::SCHEMA,
            Nic::Nvnet(_) => net::Nvnet::SCHEMA,
        }
    }

    fn save(&mut self, w: &mut Writer) {
        match &self.nic {
            Nic::Rtl8139(n) => w.put(n.as_ref()),
            Nic::Ne2000(n) => w.put(n),
            Nic::Yukon2(n) => w.put(n.as_ref()),
            Nic::Nvnet(n) => w.put(n.as_ref()),
        }
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        match &mut self.nic {
            Nic::Rtl8139(n) => r.get(n.as_mut()),
            Nic::Ne2000(n) => r.get(n),
            Nic::Yukon2(n) => r.get(n.as_mut()),
            Nic::Nvnet(n) => r.get(n.as_mut()),
        }
    }
}
