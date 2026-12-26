//! The interrupt controllers and the lines that lead to them.

use crate::apic::{self, LocalApic};
use crate::ioapic::{self, IoApic};
use crate::pic::Pic;
use crate::pm;

/// The I/O APIC input that ISA IRQ 0 drives. QEMU wires it the same way
/// (hw/intc/ioapic.c), and SeaBIOS's MP table says so with etc/irq0-override.
pub(crate) const IRQ0_PIN: u8 = 2;
/// I/O APIC inputs wired straight to PIRQA..PIRQH.
pub(crate) const PIRQ_PIN: u8 = 16;

pub(crate) struct Interrupts {
    pub pic: Pic,
    pub lapic: Option<LocalApic>,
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
    /// ISA IRQs currently held high by PCI interrupt lines and the SCI.
    pub pci_irqs: u16,
}

impl Interrupts {
    pub fn new(apic: bool) -> Interrupts {
        Interrupts {
            pic: Pic::default(),
            lapic: apic.then(LocalApic::default),
            ioapic: IoApic::default(),
            ioapic_fitted: true,
            lapic_off: false,
            sci: false,
            sci_irq: pm::SCI_IRQ,
            timers_replaced: false,
            pci_changed: false,
            pci_irqs: 0,
        }
    }

    /// Interrupts on a board for a single CPU, without an I/O APIC.
    pub fn without_ioapic(apic: bool) -> Interrupts {
        Interrupts { ioapic_fitted: false, ..Interrupts::new(apic) }
    }

    pub fn with_lapic_off(mut self) -> Interrupts {
        self.lapic_off = true;
        if let Some(l) = self.lapic.as_mut() {
            l.set_msr(l.msr() & !apic::msr::ENABLE);
        }
        self
    }

    pub fn reset_lapic(&mut self) {
        if let Some(l) = self.lapic.as_mut() {
            let stats = std::mem::take(&mut l.stats);
            *l = LocalApic::default();
            l.stats = stats;
            if self.lapic_off {
                l.set_msr(l.msr() & !apic::msr::ENABLE);
            }
        }
    }

    pub fn reset(&mut self) {
        let stats = self.lapic.as_ref().map(|l| l.stats);
        let off = self.lapic_off;
        *self = Interrupts { ioapic_fitted: self.ioapic_fitted, ..Interrupts::new(self.lapic.is_some()) };
        if off {
            *self = std::mem::replace(self, Interrupts::new(false)).with_lapic_off();
        }
        if let (Some(l), Some(stats)) = (self.lapic.as_mut(), stats) {
            l.stats = stats;
        }
    }

    /// Drives ISA interrupt line `irq` into the 8259s and the I/O APIC.
    pub fn set_irq(&mut self, irq: u8, level: bool) {
        self.pic.set_irq(irq, level);
        self.set_gsi(if irq == 0 { IRQ0_PIN } else { irq }, level);
    }

    pub fn pulse_irq(&mut self, irq: u8) {
        self.set_irq(irq, true);
        self.set_irq(irq, false);
    }

    /// Drives an I/O APIC input alone.
    pub fn set_gsi(&mut self, pin: u8, level: bool) {
        if self.lapic.is_some() {
            self.ioapic.set_irq(pin, level);
            self.service_ioapic();
        }
    }

    fn service_ioapic(&mut self) {
        if let Some(l) = self.lapic.as_mut() {
            self.ioapic.service(|m| l.accept(m));
        }
    }

    /// Sets the level of the PCI interrupt lines: `pirqs` as the I/O APIC
    /// sees them, and `irqs` as the chipset routes them to ISA IRQs. The SCI
    /// shares those.
    pub fn set_pci_lines(&mut self, pirqs: u8, irqs: u16) {
        let sci = (self.sci as u32) << self.sci_irq;
        if self.lapic.is_some() {
            let pins = (pirqs as u32) << PIRQ_PIN | sci;
            for pin in PIRQ_PIN..PIRQ_PIN + 8 {
                self.ioapic.set_irq(pin, pins & 1 << pin != 0);
            }
            self.service_ioapic();
        }
        let levels = irqs | sci as u16;
        let changed = levels ^ self.pci_irqs;
        self.pci_irqs = levels;
        for irq in 0..16 {
            if changed & 1 << irq != 0 {
                self.set_irq(irq, levels & 1 << irq != 0);
            }
        }
    }

    /// Delivers a message-signalled interrupt.
    pub fn send_msi(&mut self, addr: u32, data: u16) {
        if let Some(l) = self.lapic.as_mut() {
            l.accept(apic::Message {
                vector: data as u8,
                mode: (data >> 8) as u8 & 7,
                dest: (addr >> 12) as u8,
                logical: addr & 4 != 0,
                level: false,
            });
        }
    }

    /// True while the last timer interrupt still waits to be taken, on
    /// whichever interrupt controller the guest lets it through.
    pub fn irq0_waiting(&self) -> bool {
        let pic_reaches_cpu = self.lapic.as_ref().is_none_or(|l| l.accepts_pic());
        let pic = pic_reaches_cpu && self.pic.requested(0) && self.pic.registers()[0].2 & 1 == 0;
        let e = self.ioapic.entry(IRQ0_PIN as usize);
        let ioapic = e & ioapic::redir::MASKED == 0 && self.lapic.as_ref().is_some_and(|l| l.requested(e as u8));
        pic || ioapic
    }

    /// The APIC register at `addr`, if one of the APICs decodes it.
    #[inline]
    pub fn read(&mut self, addr: u32, now: impl FnOnce() -> u64) -> Option<u32> {
        let l = self.lapic.as_mut()?;
        if l.claims(addr) {
            return Some(l.read(addr - l.base(), now()));
        }
        (self.ioapic_fitted && addr.wrapping_sub(ioapic::BASE) < ioapic::SIZE).then(|| self.ioapic.read(addr - ioapic::BASE))
    }

    /// Writes an APIC register. Only aligned 32-bit writes do anything,
    /// as in QEMU; returns false if no APIC decodes `addr`.
    #[inline]
    pub fn write(&mut self, addr: u32, v: u32, size: u8, now: impl FnOnce() -> u64) -> bool {
        let Some(l) = self.lapic.as_mut() else { return false };
        let aligned = size == 4 && addr & 3 == 0;
        if l.claims(addr) {
            if aligned && let Some(vector) = l.write(addr - l.base(), v, now()) {
                self.ioapic.eoi(vector);
                self.service_ioapic();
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

    pub fn intr(&self) -> bool {
        match &self.lapic {
            Some(l) if l.hw_enabled() => (l.accepts_pic() && self.pic.intr()) || l.pending().is_some(),
            _ => self.pic.intr(),
        }
    }

    /// 8259 interrupts come first, as in QEMU's apic_get_interrupt: ExtINT
    /// ignores the APIC's priorities.
    pub fn inta(&mut self) -> u8 {
        if let Some(l) = self.lapic.as_mut()
            && l.hw_enabled()
            && !(l.accepts_pic() && self.pic.intr())
        {
            return l.ack();
        }
        self.pic.inta()
    }
}
