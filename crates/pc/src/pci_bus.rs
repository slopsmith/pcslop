//! The PCI functions of a board, how their buses hang together and how
//! their interrupt pins are wired.

use crate::pci::{Bdf, CAP_MSI, ConfigSpace, INTERRUPT_PIN, SECONDARY_BUS};

const ENABLE: u32 = 0x8000_0000;

pub(crate) struct Function {
    pub at: Bdf,
    pub cfg: ConfigSpace,
    /// Index of the device behind the function.
    pub owner: Option<usize>,
    has_msi: bool,
    /// The chipset hides the function's configuration space.
    pub hidden: bool,
    /// Whether the interrupt was raised when last looked at, for MSI's edges.
    msi_raised: bool,
}

/// How a board and its chipset connect PCI interrupts.
pub(crate) struct Wiring {
    /// The PIRQ line (0 = PIRQA) that INTx `pin` (1 = INTA#) of the function is
    /// wired to, or None behind a bridge that passes the pins on to its own bus.
    pub pirq: fn(at: Bdf, pin: u8) -> Option<usize>,
    /// Index of the function with the PIRQ routing registers.
    pub router: usize,
    /// The ISA IRQ that function routes a PIRQ line to.
    pub route: fn(router: &ConfigSpace, pirq: usize) -> Option<u8>,
}

pub(crate) struct PciBus {
    functions: Vec<Function>,
    /// The bus behind each bridge, by the `Bdf` bus of the devices on it,
    /// and the bridge's index in `functions`.
    bridges: Vec<(u8, usize)>,
    /// The CONFIG_ADDRESS register.
    pub addr: u32,
    wiring: Wiring,
}

/// What the PCI interrupt pins ask for.
#[derive(Default)]
pub(crate) struct Lines {
    pub pirqs: u8,
    pub irqs: u16,
    pub msis: Vec<(u32, u16)>,
}

impl PciBus {
    pub fn new(wiring: Wiring) -> PciBus {
        PciBus { functions: Vec::new(), bridges: Vec::new(), addr: 0, wiring }
    }

    pub fn add(&mut self, at: Bdf, cfg: ConfigSpace, owner: Option<usize>) -> usize {
        let has_msi = cfg.capability(CAP_MSI).is_some();
        self.functions.push(Function { at, cfg, owner, has_msi, hidden: false, msi_raised: false });
        self.functions.len() - 1
    }

    /// Adds a bridge that leads to the devices whose `Bdf` names `bus`.
    pub fn add_bridge(&mut self, at: Bdf, cfg: ConfigSpace, bus: u8) -> usize {
        let f = self.add(at, cfg, None);
        self.bridges.push((bus, f));
        f
    }

    pub fn cfg(&self, f: usize) -> &ConfigSpace {
        &self.functions[f].cfg
    }

    pub fn cfg_mut(&mut self, f: usize) -> &mut ConfigSpace {
        &mut self.functions[f].cfg
    }

    pub fn cfg_pair_mut(&mut self, a: usize, b: usize) -> (&mut ConfigSpace, &mut ConfigSpace) {
        let [a, b] = self.functions.get_disjoint_mut([a, b]).expect("two different functions");
        (&mut a.cfg, &mut b.cfg)
    }

    pub fn owner(&self, f: usize) -> Option<usize> {
        self.functions[f].owner
    }

    pub fn functions(&self) -> &[Function] {
        &self.functions
    }

    pub fn functions_mut(&mut self) -> &mut [Function] {
        &mut self.functions
    }

    /// The function that CONFIG_ADDRESS selects.
    pub fn selected(&self) -> Option<usize> {
        if self.addr & ENABLE == 0 {
            return None;
        }
        let bus = match (self.addr >> 16) as u8 {
            0 => 0,
            n => self.bridges.iter().find(|(_, f)| self.cfg(*f).data[SECONDARY_BUS] == n)?.0,
        };
        let at = Bdf::new(bus, (self.addr >> 11) as u8 & 0x1f, (self.addr >> 8) as u8 & 7);
        self.functions.iter().position(|f| f.at == at && !f.hidden)
    }

    /// Hides the configuration space of the function at `at`, or shows it again.
    pub fn set_hidden(&mut self, at: Bdf, hidden: bool) {
        for f in self.functions.iter_mut().filter(|f| f.at == at) {
            f.hidden = hidden;
        }
    }

    /// The PIRQ line that `pin` of the function at `at` reaches. Bridges
    /// that pass the pins on rotate them by the device number.
    fn pirq(&self, at: Bdf, pin: u8) -> usize {
        let (mut at, mut pin) = (at, pin);
        loop {
            if let Some(pirq) = (self.wiring.pirq)(at, pin) {
                return pirq;
            }
            pin = (pin - 1 + at.dev) % 4 + 1;
            let bridge = self.bridges.iter().find(|(bus, _)| *bus == at.bus).expect("a board wires every pin on bus 0").1;
            at = self.functions[bridge].at;
        }
    }

    /// Collects the interrupts of the functions whose owner `raised` says
    /// holds its line. PCI interrupts are level-triggered and may share an IRQ.
    pub fn interrupt_lines(&mut self, raised: impl Fn(usize) -> bool) -> Lines {
        let mut lines = Lines::default();
        for i in 0..self.functions.len() {
            let f = &mut self.functions[i];
            let pin = f.cfg.data[INTERRUPT_PIN];
            let Some(owner) = f.owner.filter(|_| pin != 0) else { continue };
            let level = raised(owner);
            if f.has_msi
                && let Some(msi) = f.cfg.msi()
            {
                if level && !f.msi_raised {
                    lines.msis.push(msi);
                }
                f.msi_raised = level;
                continue;
            }
            if !level {
                continue;
            }
            let at = f.at;
            let pirq = self.pirq(at, pin);
            lines.pirqs |= 1 << pirq;
            if let Some(irq) = (self.wiring.route)(self.cfg(self.wiring.router), pirq) {
                lines.irqs |= 1 << irq;
            }
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROUTER: usize = 0;

    fn function(pin: u8) -> ConfigSpace {
        let mut c = ConfigSpace::new(0x1234, 0x5678, 0x020000, 0, 0);
        c.data[INTERRUPT_PIN] = pin;
        c
    }

    /// A router, a bridge in slot 1 of bus 0 and another behind it in slot 2.
    fn bus() -> PciBus {
        let mut b = PciBus::new(Wiring {
            pirq: |at, pin| (at.bus == 0).then_some((at.dev + pin - 1) as usize % 4),
            router: ROUTER,
            route: |_, pirq| Some(8 + pirq as u8),
        });
        b.add(Bdf::new(0, 0, 0), function(0), None);
        b.add_bridge(Bdf::new(0, 1, 0), function(0), 1);
        b.add_bridge(Bdf::new(1, 2, 0), function(0), 2);
        b
    }

    #[test]
    fn each_bridge_rotates_the_interrupt_pins_by_the_device_number() {
        for (at, pin, pirq) in [
            (Bdf::new(0, 3, 0), 1, 3),
            (Bdf::new(1, 0, 0), 1, 1),
            (Bdf::new(1, 3, 0), 1, 0),
            (Bdf::new(1, 3, 0), 2, 1),
            (Bdf::new(2, 0, 0), 1, 3),
            (Bdf::new(2, 1, 0), 4, 3),
        ] {
            let mut b = bus();
            b.add(at, function(pin), Some(0));
            let lines = b.interrupt_lines(|_| true);
            assert_eq!((lines.pirqs, lines.irqs), (1 << pirq, 0x100 << pirq), "{at:?} pin {pin}");
        }
    }

    #[test]
    fn functions_behind_a_bridge_answer_at_the_bus_number_the_guest_gave_it() {
        let mut b = bus();
        let card = b.add(Bdf::new(2, 5, 0), function(1), Some(0));
        let address = |bus: u32| 0x8000_0000 | bus << 16 | 5 << 11;
        b.addr = address(7);
        assert_eq!(b.selected(), None);
        b.cfg_mut(2).data[SECONDARY_BUS] = 7;
        assert_eq!(b.selected(), Some(card));
        b.addr = address(2);
        assert_eq!(b.selected(), None);
    }
}
