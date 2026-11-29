//! The network cards a board can carry, behind one interface.

use crate::pci::{self, ConfigSpace};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Model {
    #[default]
    Rtl8139,
}

impl Model {
    pub fn name(self) -> &'static str {
        match self {
            Model::Rtl8139 => "rtl8139",
        }
    }

    pub fn parse(s: &str) -> Result<Model, String> {
        match s {
            "rtl8139" => Ok(Model::Rtl8139),
            _ => Err(format!("unknown network card {s:?}; expected rtl8139")),
        }
    }
}

pub enum Nic {
    Rtl8139(net::Rtl8139),
}

impl Nic {
    pub fn new(model: Model, mac: [u8; 6], backend: Box<dyn net::Backend>) -> Nic {
        match model {
            Model::Rtl8139 => Nic::Rtl8139(net::Rtl8139::new(mac, backend)),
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
        }
    }

    pub fn model(&self) -> Model {
        match self {
            Nic::Rtl8139(_) => Model::Rtl8139,
        }
    }

    /// The register window's offset for `port`, if the card's I/O BAR covers it.
    pub fn port_offset(&self, cfg: &ConfigSpace, port: u16) -> Option<u8> {
        let off = port.wrapping_sub(cfg.io_bar(0)?);
        (u32::from(off) < self.regs_size()).then_some(off as u8)
    }

    /// The register window's offset for `addr`, if the card's memory BAR covers it.
    pub fn mmio_offset(&self, cfg: &ConfigSpace, addr: u32) -> Option<u8> {
        let bar = match self {
            Nic::Rtl8139(_) => cfg.mem_bar(1)?,
        };
        let off = addr.wrapping_sub(bar);
        (off < self.regs_size()).then_some(off as u8)
    }

    fn regs_size(&self) -> u32 {
        match self {
            Nic::Rtl8139(_) => net::rtl8139::REGS_SIZE,
        }
    }

    pub fn read(&mut self, off: u8, size: u8, now: u64) -> u32 {
        match self {
            Nic::Rtl8139(n) => n.read(off, size, now),
        }
    }

    pub fn write(&mut self, off: u8, size: u8, v: u32, now: u64, dma: &mut dyn net::DmaMemory) {
        match self {
            Nic::Rtl8139(n) => n.write(off, size, v, now, dma),
        }
    }

    pub fn poll(&mut self, now: u64, dma: &mut dyn net::DmaMemory) {
        match self {
            Nic::Rtl8139(n) => n.poll(now, dma),
        }
    }

    pub fn irq(&self) -> bool {
        match self {
            Nic::Rtl8139(n) => n.irq(),
        }
    }

    pub fn reset(&mut self) {
        match self {
            Nic::Rtl8139(n) => n.reset(),
        }
    }

    pub fn next_event_ns(&self) -> Option<u64> {
        match self {
            Nic::Rtl8139(n) => n.next_event_ns(),
        }
    }

    pub fn set_backend(&mut self, backend: Box<dyn net::Backend>) {
        match self {
            Nic::Rtl8139(n) => n.set_backend(backend),
        }
    }

    pub fn stats(&self) -> net::Stats {
        match self {
            Nic::Rtl8139(n) => n.stats,
        }
    }

    pub fn save(&self, w: &mut snapshot::Writer) {
        match self {
            Nic::Rtl8139(n) => w.put(n),
        }
    }

    pub fn load(&mut self, r: &mut snapshot::Reader<'_>) -> snapshot::Result<()> {
        match self {
            Nic::Rtl8139(n) => r.get(n),
        }
    }
}
