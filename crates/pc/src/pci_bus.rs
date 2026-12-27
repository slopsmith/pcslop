//! The PCI functions of a board, how their buses hang together and how
//! their interrupt pins are wired.

use crate::interrupts::PIRQ_PIN;
use crate::pci::{Bdf, CAP_MSI, ConfigSpace, INTERRUPT_PIN, SECONDARY_BUS};

const ENABLE: u32 = 0x8000_0000;
/// Bytes that the CONFIG_ADDRESS ports reach.
const CONFIG_LEN: usize = 0x100;
pub(crate) const EXTENDED_LEN: usize = 0x1000 - CONFIG_LEN;

pub(crate) struct Function {
    pub at: Bdf,
    pub cfg: ConfigSpace,
    after_reset: ConfigSpace,
    /// Index of the device behind the function.
    pub owner: Option<usize>,
    has_msi: bool,
    /// The chipset hides the function's configuration space.
    pub hidden: bool,
    /// Another chip answers at its device number for now.
    pub covered: bool,
    /// The configuration space from 0x100 on, empty on a function that has none.
    pub extended: Vec<u8>,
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
    pub inputs: Inputs,
}

/// How PIRQ lines reach the I/O APIC.
pub(crate) enum Inputs {
    /// PIRQA to PIRQH have inputs of their own, besides those of the ISA IRQs they are routed to.
    Own,
    /// The routing registers pick one of the inputs above the ISA IRQs, or that of the ISA IRQ.
    Routed(fn(router: &ConfigSpace, pirq: usize) -> Option<u8>),
}

pub(crate) struct PciBus {
    functions: Vec<Function>,
    /// The bus behind each bridge, by the `Bdf` bus of the devices on it,
    /// and the bridge's index in `functions`.
    bridges: Vec<(u8, usize)>,
    /// The CONFIG_ADDRESS register.
    pub addr: u32,
    /// Where the chipset maps the configuration space of every function, and how many bytes.
    pub window: Option<(u32, u32)>,
    /// The PIRQ line, in four bits each, that chipset registers give to INTA# to
    /// INTD# of a device on bus 0. They go before the board's wiring.
    pub routes: Vec<(u8, u16)>,
    wiring: Wiring,
}

/// What the PCI interrupt pins ask for.
#[derive(Default)]
pub(crate) struct Lines {
    /// Inputs of the I/O APIC.
    pub pins: u32,
    /// Inputs of the 8259s.
    pub irqs: u16,
    pub msis: Vec<(u32, u16)>,
}

impl PciBus {
    pub fn new(wiring: Wiring) -> PciBus {
        PciBus { functions: Vec::new(), bridges: Vec::new(), addr: 0, window: None, routes: Vec::new(), wiring }
    }

    pub fn add(&mut self, at: Bdf, cfg: ConfigSpace, owner: Option<usize>) -> usize {
        let has_msi = cfg.capability(CAP_MSI).is_some();
        self.functions.push(Function { at, after_reset: cfg.clone(), cfg, owner, has_msi, hidden: false, covered: false, extended: Vec::new(), msi_raised: false });
        self.functions.len() - 1
    }

    /// The board's reset signal, which also reaches the cards.
    pub fn reset(&mut self) {
        self.addr = 0;
        for f in &mut self.functions {
            f.cfg = f.after_reset.clone();
        }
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
        self.numbered(self.addr >> 8)
    }

    /// The function whose bus number as the guest has it, device and function make up `id`.
    fn numbered(&self, id: u32) -> Option<usize> {
        let bus = match (id >> 8) as u8 {
            0 => 0,
            n => self.bridges.iter().find(|(_, f)| self.cfg(*f).data[SECONDARY_BUS] == n)?.0,
        };
        let at = Bdf::new(bus, (id >> 3) as u8 & 0x1f, id as u8 & 7);
        self.functions.iter().position(|f| f.at == at && !f.hidden && !f.covered)
    }

    /// The function and offset that the memory address `addr` leads to, if it is in the window.
    #[inline]
    pub fn mapped(&self, addr: u32) -> Option<(Option<usize>, usize)> {
        let (base, len) = self.window?;
        let off = addr.wrapping_sub(base);
        (off < len).then(|| (self.numbered(off >> 12), off as usize & 0xfff))
    }

    pub fn read_config(&self, f: usize, off: usize, size: usize) -> u32 {
        let f = &self.functions[f];
        match off.checked_sub(CONFIG_LEN) {
            None => f.cfg.read(off, size),
            Some(off) => (0..size).fold(0, |v, i| v | (f.extended.get(off + i).copied().unwrap_or(0) as u32) << (8 * i)),
        }
    }

    pub fn write_config(&mut self, f: usize, off: usize, size: usize, v: u32) {
        let f = &mut self.functions[f];
        match off.checked_sub(CONFIG_LEN) {
            None => f.cfg.write(off, size, v),
            Some(off) => f.extended.iter_mut().skip(off).take(size).enumerate().for_each(|(i, b)| *b = (v >> (8 * i)) as u8),
        }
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
            if let Some(&(_, route)) = self.routes.iter().find(|&&(dev, _)| at.bus == 0 && at.dev == dev) {
                return (route >> (4 * (pin - 1)) & 7) as usize;
            }
            if let Some(pirq) = (self.wiring.pirq)(at, pin) {
                return pirq;
            }
            pin = (pin - 1 + at.dev) % 4 + 1;
            let bridge = self.bridges.iter().find(|(bus, _)| *bus == at.bus).expect("a board wires every pin on bus 0").1;
            at = self.functions[bridge].at;
            // PCI Express root ports are functions of one device, and each one starts at another pin.
            pin = (pin - 1 + at.func) % 4 + 1;
        }
    }

    /// The functions that hold their interrupt line, with the PIRQ it is wired
    /// to and the command register.
    pub fn describe_interrupts(&self, raised: impl Fn(usize) -> bool) -> String {
        let mut out = String::new();
        for f in &self.functions {
            let pin = f.cfg.data[INTERRUPT_PIN];
            if pin == 0 || !f.owner.is_some_and(&raised) {
                continue;
            }
            let (at, pirq) = (f.at, self.pirq(f.at, pin));
            let irq = (self.wiring.route)(self.cfg(self.wiring.router), pirq);
            out += &format!(" {:02x}:{:02x}.{} pirq {pirq} irq {irq:?} command {:04x}", at.bus, at.dev, at.func, f.cfg.read(0x04, 2));
        }
        out
    }

    /// Lets `function` send its MSI again although its interrupt stayed raised.
    pub fn rearm_msi(&mut self, function: usize) {
        self.functions[function].msi_raised = false;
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
            let router = self.cfg(self.wiring.router);
            let irq = (self.wiring.route)(router, pirq).map_or(0, |irq| 1 << irq);
            lines.irqs |= irq;
            lines.pins |= match self.wiring.inputs {
                Inputs::Own => 1 << (PIRQ_PIN as usize + pirq) | irq as u32,
                Inputs::Routed(pin) => pin(router, pirq).map_or(irq as u32, |pin| 1 << pin),
            };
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
            inputs: Inputs::Own,
        });
        b.add(Bdf::new(0, 0, 0), function(0), None);
        b.add_bridge(Bdf::new(0, 1, 0), function(0), 1);
        b.add_bridge(Bdf::new(1, 2, 0), function(0), 2);
        b
    }

    #[test]
    fn a_raised_msi_is_sent_once_until_it_is_rearmed() {
        let mut b = bus();
        let mut c = function(1);
        c.add_msi(0x60);
        c.write(0x64, 4, 0xfee0_1000);
        c.write(0x6c, 2, 0x4041);
        c.write(0x62, 2, 1);
        let f = b.add(Bdf::new(0, 3, 0), c, Some(0));
        let sent = |b: &mut PciBus| b.interrupt_lines(|_| true).msis.len();
        assert_eq!((sent(&mut b), sent(&mut b)), (1, 0));
        b.rearm_msi(f);
        assert_eq!((sent(&mut b), sent(&mut b)), (1, 0));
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
            assert_eq!((lines.pins, lines.irqs), (0x1_0100 << pirq, 0x100 << pirq), "{at:?} pin {pin}");
        }
    }

    #[test]
    fn chipset_routes_go_before_the_wiring_and_each_root_port_rotates_the_pins() {
        let mut b = bus();
        b.add_bridge(Bdf::new(0, 0x1c, 1), function(0), 3);
        b.add(Bdf::new(3, 0, 0), function(1), Some(0));
        b.routes = vec![(0x1c, 0x7065)];
        assert_eq!(b.interrupt_lines(|_| true).pins, 0x1_0100 << 6);
    }

    #[test]
    fn a_routing_register_can_pick_the_io_apic_input() {
        let mut b = bus();
        b.wiring.inputs = Inputs::Routed(|_, pirq| (pirq == 3).then_some(23));
        b.add(Bdf::new(0, 3, 0), function(1), Some(0));
        assert_eq!(b.interrupt_lines(|_| true).pins, 1 << 23);
        b.add(Bdf::new(0, 2, 0), function(1), Some(0));
        let lines = b.interrupt_lines(|_| true);
        assert_eq!((lines.pins, lines.irqs), (1 << 23 | 1 << 10, 1 << 11 | 1 << 10));
    }

    #[test]
    fn the_window_reaches_every_function_and_its_extended_registers() {
        let mut b = bus();
        b.cfg_mut(1).data[SECONDARY_BUS] = 4;
        b.functions_mut()[2].extended = vec![0; EXTENDED_LEN];
        b.window = Some((0xe000_0000, 0x1000_0000));
        assert_eq!(b.mapped(0xdfff_ffff), None);
        assert_eq!(b.mapped(0xe000_8002), Some((Some(1), 2)));
        assert_eq!(b.mapped(0xe041_0104), Some((Some(2), 0x104)));
        assert_eq!(b.mapped(0xe050_0000), Some((None, 0)));
        b.write_config(2, 0x104, 4, 0x1234_5678);
        assert_eq!((b.read_config(2, 0x106, 2), b.read_config(1, 0x104, 4)), (0x1234, 0));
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
