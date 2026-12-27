//! The interrupt controllers and the lines that lead to them.

use crate::apic::{self, Audience, Effect, LocalApic, Message, mode};
use crate::ioapic::{self, IoApic};
use crate::pic::Pic;
use crate::pm;

/// The I/O APIC input that ISA IRQ 0 drives. QEMU wires it the same way
/// (hw/intc/ioapic.c), and SeaBIOS's MP table says so with etc/irq0-override.
pub(crate) const IRQ0_PIN: u8 = 2;
/// I/O APIC inputs wired straight to PIRQA..PIRQH.
pub(crate) const PIRQ_PIN: u8 = 16;

/// What other CPUs and the chipset asked a CPU to do.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug, snapshot::Snap)]
pub struct Signals {
    /// Reset, and wait for a STARTUP message unless this is CPU 0.
    pub init: bool,
    /// Start at this page of memory.
    pub startup: Option<u32>,
}

pub(crate) struct Interrupts {
    pub pic: Pic,
    /// One for each CPU, or none on a machine without APICs.
    pub lapics: Vec<LocalApic>,
    pub signals: Vec<Signals>,
    /// The CPU whose accesses the board is serving.
    pub cpu: usize,
    /// CPUs that have something new to look at, by number, but may be asleep or busy.
    pub wake: u32,
    /// CPUs that run code or are about to.
    pub busy: u32,
    /// CPUs that an SMI waits for.
    pub smi: u32,
    pub ioapic: IoApic,
    /// The board has an I/O APIC to go with the CPU's local one.
    ioapic_fitted: bool,
    /// A reset leaves the local APIC disabled in IA32_APIC_BASE.
    lapic_off: bool,
    /// Level of the ACPI system control interrupt.
    pub sci: bool,
    /// The interrupt the SCI goes to: an ISA IRQ, or an I/O APIC input above those.
    pub sci_irq: u8,
    /// The HPET took over IRQ 0 and IRQ 8 from the PIT and the RTC.
    pub timers_replaced: bool,
    /// A device changed its PCI interrupt line, and the board has to look.
    pub pci_changed: bool,
    /// Inputs of the 8259s and of the I/O APIC that PCI interrupt lines and the SCI hold high.
    pub pci_irqs: u16,
    pub pci_pins: u32,
}

/// Hands `m` to the local APICs it is for, and notes in `wake` which got it.
fn deliver(lapics: &mut [LocalApic], wake: &mut u32, m: Message) -> bool {
    if m.mode != mode::LOWEST {
        return lapics.iter_mut().enumerate().fold(false, |taken, (n, l)| {
            let accepted = l.accept(m);
            *wake |= (accepted as u32) << n;
            taken | accepted
        });
    }
    let candidates = lapics.iter().enumerate().filter(|(_, l)| l.hw_enabled() && l.matches(m.dest, m.logical));
    let Some(n) = candidates.min_by_key(|(_, l)| l.ppr() >> 4).map(|(n, _)| n) else { return false };
    *wake |= 1 << n;
    lapics[n].accept(m)
}

impl Interrupts {
    /// Interrupts for `cpus` CPUs with local APICs, or for one without when `cpus` is 0.
    pub fn new(cpus: usize) -> Interrupts {
        Interrupts {
            pic: Pic::default(),
            lapics: (0..cpus).map(|n| LocalApic::new(n as u8)).collect(),
            signals: vec![Signals::default(); cpus],
            cpu: 0,
            wake: 0,
            busy: 1,
            smi: 0,
            ioapic: IoApic::default(),
            ioapic_fitted: true,
            lapic_off: false,
            sci: false,
            sci_irq: pm::SCI_IRQ,
            timers_replaced: false,
            pci_changed: false,
            pci_irqs: 0,
            pci_pins: 0,
        }
    }

    /// Interrupts on a board for a single CPU, without an I/O APIC.
    pub fn without_ioapic(cpus: usize) -> Interrupts {
        Interrupts { ioapic_fitted: false, ..Interrupts::new(cpus) }
    }

    pub fn with_lapic_off(mut self) -> Interrupts {
        self.lapic_off = true;
        for l in &mut self.lapics {
            l.set_msr(l.msr() & !apic::msr::ENABLE);
        }
        self
    }

    /// The local APIC of the CPU the board is serving.
    #[inline]
    pub fn lapic(&self) -> Option<&LocalApic> {
        self.lapics.get(self.cpu)
    }

    #[inline]
    pub fn lapic_mut(&mut self) -> Option<&mut LocalApic> {
        self.lapics.get_mut(self.cpu)
    }

    /// Does what the reset pin of the CPUs does here.
    pub fn reset_cpus(&mut self) {
        for (n, l) in self.lapics.iter_mut().enumerate() {
            let stats = std::mem::take(&mut l.stats);
            *l = LocalApic::new(n as u8);
            l.stats = stats;
            if self.lapic_off {
                l.set_msr(l.msr() & !apic::msr::ENABLE);
            }
        }
        self.signals.fill(Signals::default());
        self.busy = 1;
        self.smi = 0;
    }

    pub fn reset(&mut self) {
        let old = std::mem::replace(self, Interrupts::new(0));
        *self = Interrupts { ioapic_fitted: old.ioapic_fitted, cpu: old.cpu, ..Interrupts::new(old.lapics.len()) };
        if old.lapic_off {
            *self = std::mem::replace(self, Interrupts::new(0)).with_lapic_off();
        }
        for (l, old) in self.lapics.iter_mut().zip(&old.lapics) {
            l.stats = old.stats;
        }
        for (n, s) in self.signals.iter_mut().enumerate().filter(|(n, _)| *n != old.cpu) {
            s.init = true;
            self.wake |= 1 << n;
        }
    }

    /// Sends an IPI from the CPU the board is serving.
    fn send_ipi(&mut self, m: Message, audience: Audience) {
        if audience == Audience::Destination && !matches!(m.mode, mode::SMI | mode::INIT | mode::STARTUP) {
            deliver(&mut self.lapics, &mut self.wake, m);
            return;
        }
        for n in 0..self.lapics.len() {
            let l = &mut self.lapics[n];
            let addressed = match audience {
                Audience::Destination => l.matches(m.dest, m.logical),
                Audience::All => true,
                Audience::Others => n != self.cpu,
            };
            if !addressed {
                continue;
            }
            match m.mode {
                mode::SMI => self.raise_smi(1 << n),
                mode::INIT => {
                    l.reset_registers();
                    self.signals[n] = Signals { init: true, startup: None };
                }
                mode::STARTUP => {
                    self.signals[n].startup = Some((m.vector as u32) << 12);
                    self.busy |= 1 << n;
                }
                _ => {
                    l.accept(Message { dest: 0xff, ..m });
                }
            }
            self.wake |= 1 << n;
        }
    }

    /// Whether one of `cpus` has a STARTUP to take.
    pub fn starting(&self, cpus: u32) -> bool {
        self.signals.iter().enumerate().any(|(n, s)| cpus >> n & 1 != 0 && s.startup.is_some())
    }

    /// Pulls SMI# of the CPUs in `cpus`.
    pub fn raise_smi(&mut self, cpus: u32) {
        self.smi |= cpus;
        self.wake |= cpus;
        self.busy |= cpus;
    }

    /// Takes the SMI that waits for the CPU the board is serving.
    pub fn take_smi(&mut self) -> bool {
        let due = self.smi >> self.cpu & 1 != 0;
        self.smi &= !(1 << self.cpu);
        due
    }

    /// Drives ISA interrupt line `irq` into the 8259s and the I/O APIC.
    pub fn set_irq(&mut self, irq: u8, level: bool) {
        self.set_pic_irq(irq, level);
        self.set_gsi(if irq == 0 { IRQ0_PIN } else { irq }, level);
    }

    fn set_pic_irq(&mut self, irq: u8, level: bool) {
        self.pic.set_irq(irq, level);
        if level && self.cpu != 0 {
            self.wake |= 1;
        }
    }

    pub fn pulse_irq(&mut self, irq: u8) {
        self.set_irq(irq, true);
        self.set_irq(irq, false);
    }

    /// Drives an I/O APIC input alone.
    pub fn set_gsi(&mut self, pin: u8, level: bool) {
        if !self.lapics.is_empty() {
            self.ioapic.set_irq(pin, level);
            self.service_ioapic();
        }
    }

    fn service_ioapic(&mut self) {
        if !self.lapics.is_empty() {
            self.ioapic.service(|m| deliver(&mut self.lapics, &mut self.wake, m));
        }
    }

    /// Sets which inputs of the I/O APIC (`pins`) and of the 8259s (`irqs`)
    /// PCI interrupt lines hold high. The SCI shares them.
    pub fn set_pci_lines(&mut self, pins: u32, irqs: u16) {
        let sci = (self.sci as u32) << self.sci_irq;
        let (pins, irqs) = (pins | sci, irqs | sci as u16);
        let changed_pins = pins ^ std::mem::replace(&mut self.pci_pins, pins);
        let changed_irqs = irqs ^ std::mem::replace(&mut self.pci_irqs, irqs);
        for pin in (0..32).filter(|pin| changed_pins >> pin & 1 != 0) {
            self.set_gsi(pin, pins >> pin & 1 != 0);
        }
        for irq in (0..16).filter(|irq| changed_irqs >> irq & 1 != 0) {
            self.set_pic_irq(irq, irqs >> irq & 1 != 0);
        }
    }

    /// Delivers a message-signalled interrupt.
    pub fn send_msi(&mut self, addr: u32, data: u16) {
        let m = Message { vector: data as u8, mode: (data >> 8) as u8 & 7, dest: (addr >> 12) as u8, logical: addr & 4 != 0, level: false };
        deliver(&mut self.lapics, &mut self.wake, m);
    }

    /// Raises the interrupts of every local APIC timer that ran out, and those the I/O APIC held back.
    pub fn poll_timers(&mut self, now: u64) {
        for (n, l) in self.lapics.iter_mut().enumerate() {
            self.wake |= (l.poll(now) as u32) << n;
        }
        if self.ioapic.poll(now) {
            self.service_ioapic();
        }
    }

    /// True while the last timer interrupt still waits to be taken, on
    /// whichever interrupt controller the guest lets it through.
    pub fn irq0_waiting(&self) -> bool {
        let pic_reaches_cpu = self.lapics.first().is_none_or(|l| l.accepts_pic());
        let pic = pic_reaches_cpu && self.pic.requested(0) && self.pic.registers()[0].2 & 1 == 0;
        let e = self.ioapic.entry(IRQ0_PIN as usize);
        let ioapic = e & ioapic::redir::MASKED == 0 && self.lapics.iter().any(|l| l.requested(e as u8));
        pic || ioapic
    }

    /// The APIC register at `addr`, if one of the APICs decodes it.
    #[inline]
    pub fn read(&mut self, addr: u32, now: impl FnOnce() -> u64) -> Option<u32> {
        let l = self.lapics.get_mut(self.cpu)?;
        if l.claims(addr) {
            return Some(l.read(addr - l.base(), now()));
        }
        (self.ioapic_fitted && addr.wrapping_sub(ioapic::BASE) < ioapic::SIZE).then(|| self.ioapic.read(addr - ioapic::BASE))
    }

    /// Writes an APIC register. Only aligned 32-bit writes do anything,
    /// as in QEMU; returns false if no APIC decodes `addr`.
    #[inline]
    pub fn write(&mut self, addr: u32, v: u32, size: u8, now: impl FnOnce() -> u64) -> bool {
        let Some(l) = self.lapics.get_mut(self.cpu) else { return false };
        let aligned = size == 4 && addr & 3 == 0;
        if l.claims(addr) {
            let now = now();
            match aligned.then(|| l.write(addr - l.base(), v, now)).flatten() {
                Some(Effect::Eoi(vector)) => {
                    self.ioapic.eoi(vector, now);
                    self.service_ioapic();
                }
                Some(Effect::Ipi(m, audience)) => self.send_ipi(m, audience),
                None => {}
            }
            return true;
        }
        if self.ioapic_fitted && addr.wrapping_sub(ioapic::BASE) < ioapic::SIZE {
            if aligned {
                self.ioapic.write(addr - ioapic::BASE, v);
                self.service_ioapic();
            }
            return true;
        }
        false
    }

    /// Whether the 8259s' output reaches the CPU the board is serving: it goes to CPU 0.
    fn pic_intr(&self) -> bool {
        self.cpu == 0 && self.pic.intr()
    }

    pub fn intr(&self) -> bool {
        match self.lapic() {
            Some(l) if l.hw_enabled() => (l.accepts_pic() && self.pic_intr()) || l.pending().is_some(),
            _ => self.pic_intr(),
        }
    }

    /// 8259 interrupts come first, as in QEMU's apic_get_interrupt: ExtINT
    /// ignores the APIC's priorities.
    pub fn inta(&mut self) -> u8 {
        let pic = self.pic_intr();
        if let Some(l) = self.lapic_mut()
            && l.hw_enabled()
            && !(l.accepts_pic() && pic)
        {
            return l.ack();
        }
        self.pic.inta()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use apic::{DEFAULT_BASE, reg};

    fn two() -> Interrupts {
        let mut i = Interrupts::new(2);
        for n in 0..2 {
            i.cpu = n;
            apic(&mut i, reg::SVR, 0x1ff);
            apic(&mut i, reg::LDR, 0x0100_0000 << n);
        }
        i.cpu = 0;
        i.wake = 0;
        i
    }

    fn apic(i: &mut Interrupts, r: u32, v: u32) {
        assert!(i.write(DEFAULT_BASE + r, v, 4, || 0));
    }

    fn pending(i: &Interrupts) -> [Option<u8>; 2] {
        [i.lapics[0].pending(), i.lapics[1].pending()]
    }

    #[test]
    fn each_cpu_has_its_own_apic_at_the_same_address() {
        let mut i = two();
        apic(&mut i, reg::TPR, 0x20);
        assert_eq!(i.read(DEFAULT_BASE + reg::ID, || 0), Some(0));
        i.cpu = 1;
        assert_eq!(i.read(DEFAULT_BASE + reg::ID, || 0), Some(1 << 24));
        assert_eq!(i.read(DEFAULT_BASE + reg::TPR, || 0), Some(0));
        assert_eq!(i.lapics[1].msr() & apic::msr::BSP, 0);
    }

    #[test]
    fn a_cpu_can_send_an_smi_to_itself_alone() {
        let mut i = two();
        i.cpu = 1;
        apic(&mut i, reg::ICR_HI, 0x0100_0000);
        apic(&mut i, reg::ICR_LO, 0x4200);
        i.cpu = 0;
        assert!(!i.take_smi());
        i.cpu = 1;
        assert!(i.take_smi());
        assert!(!i.take_smi());
    }

    #[test]
    fn ipis_reach_the_cpus_they_name() {
        let mut i = two();
        apic(&mut i, reg::ICR_HI, 1 << 24);
        apic(&mut i, reg::ICR_LO, 0x41);
        assert_eq!((pending(&i), i.wake), ([None, Some(0x41)], 2));
        apic(&mut i, reg::ICR_LO, 3 << 18 | 0x52);
        assert_eq!(pending(&i), [None, Some(0x52)]);
        apic(&mut i, reg::ICR_LO, 2 << 18 | 0x63);
        assert_eq!(pending(&i), [Some(0x63), Some(0x63)]);
        apic(&mut i, reg::ICR_HI, 1 << 24);
        apic(&mut i, reg::ICR_LO, 1 << 11 | 0x74);
        assert_eq!(pending(&i), [Some(0x74), Some(0x63)], "a logical destination");
    }

    #[test]
    fn init_and_startup_become_signals() {
        let mut i = two();
        apic(&mut i, reg::ICR_LO, 3 << 18 | 1 << 14 | 0x500);
        assert_eq!(i.signals, [Signals::default(), Signals { init: true, startup: None }]);
        assert_eq!(i.lapics[1].pending(), None);
        i.signals[1] = Signals::default();
        apic(&mut i, reg::ICR_LO, 3 << 18 | 1 << 15 | 0x500);
        assert_eq!(i.signals[1], Signals::default(), "a de-assert starts nothing");
        apic(&mut i, reg::ICR_LO, 3 << 18 | 0x500);
        assert!(i.signals[1].init, "the P4P800's BIOS leaves the level bit out of an edge");
        apic(&mut i, reg::ICR_LO, 3 << 18 | 0x69f);
        assert_eq!(i.signals[1].startup, Some(0x9_f000));
    }

    #[test]
    fn lowest_priority_goes_to_the_least_busy_cpu() {
        let mut i = two();
        let m = Message { vector: 0x50, mode: mode::LOWEST, dest: 3, logical: true, level: false };
        apic(&mut i, reg::TPR, 0x40);
        assert!(deliver(&mut i.lapics, &mut i.wake, m));
        assert_eq!((pending(&i), i.wake), ([None, Some(0x50)], 2));
        assert!(!deliver(&mut i.lapics, &mut i.wake, Message { dest: 4, ..m }));
    }

    #[test]
    fn the_8259_interrupts_only_the_first_cpu() {
        let mut i = two();
        for n in 0..2 {
            i.cpu = n;
            apic(&mut i, reg::LVT_LINT0, 0x700);
        }
        i.pic.io_write(0x20, 0x11);
        for v in [0x08, 0x04, 0x01, 0xfe] {
            i.pic.io_write(0x21, v);
        }
        i.set_irq(0, true);
        assert!(!i.intr());
        assert_eq!(i.wake & 1, 1, "CPU 1 raised it, so CPU 0 has to look");
        i.cpu = 0;
        assert!(i.intr());
        assert_eq!(i.inta(), 8);
    }

    #[test]
    fn a_reset_sends_the_other_cpus_back_to_waiting() {
        let mut i = two();
        i.reset();
        assert_eq!(i.signals.iter().map(|s| s.init).collect::<Vec<_>>(), [false, true]);
        assert_eq!(i.wake, 2);
    }
}
