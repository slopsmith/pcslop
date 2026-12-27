//! The Intel 82801EB I/O controller hub (ICH5), by its datasheet (252516).
//! It is an ICH2 with two more UHCI controllers and an EHCI one, all on a
//! device of their own, a Serial ATA controller, and longer power management
//! and GPIO register blocks.

use crate::chipset::ich2::{self, Hub};
use crate::pci::{BarKind, Bdf, CAP_MSI, CAP_PM, ConfigSpace};

pub(crate) const DEVICE: u8 = ich2::DEVICE;
pub(crate) const USB_DEVICE: u8 = 0x1d;

pub(crate) const LPC: u8 = 0;
pub(crate) const IDE: u8 = 1;
pub(crate) const SATA: u8 = 2;
pub(crate) const SMBUS: u8 = 3;
pub(crate) const AC97: u8 = 5;
/// The EHCI controller's function. The UHCI controllers are functions 0 to 3.
pub(crate) const EHCI: u8 = 7;

pub(crate) const ICH5: Hub = Hub {
    func_dis: &[
        (1, on_hub(IDE)),
        (2, on_hub(SATA)),
        (3, on_hub(SMBUS)),
        (5, on_hub(AC97)),
        (8, usb(0)),
        (9, usb(1)),
        (10, usb(2)),
        (11, usb(3)),
        (15, usb(EHCI)),
    ],
    gpio: &[
        (0x00, 0x1a00_3180),
        (0x04, 0x0000_ffff),
        (0x0c, 0x1f1f_0000),
        (0x14, 0x0663_0000),
        (0x30, 0x0000_0007),
        (0x34, 0x0000_0300),
        (0x38, 0x0003_0207),
    ],
    // GPE0_STS, SMI_STS, ALT_GP_SMI_STS, DEVACT_STS, TCO1_STS and TCO2_STS.
    write_one_to_clear: |off| matches!(off, 0x28..=0x2b | 0x34..=0x37 | 0x3a..=0x3b | 0x44..=0x45 | 0x64..=0x67),
    registers: ich2::ICH2_REGISTERS,
};

pub(crate) const fn on_hub(func: u8) -> Bdf {
    Bdf::new(0, DEVICE, func)
}

pub(crate) const fn usb(func: u8) -> Bdf {
    Bdf::new(0, USB_DEVICE, func)
}

/// The PIRQ line of the hub's own functions (sections 5.8.4 and 12.1.14).
pub(crate) fn own_pirq(at: Bdf, pin: u8) -> usize {
    match (at.dev, at.func) {
        (USB_DEVICE, 1) => 3,
        (USB_DEVICE, EHCI) => 7,
        (DEVICE, IDE | SATA) => 2,
        _ => (pin as usize - 1) & 3,
    }
}

const REVISION: u8 = 0x02;

fn with_id(mut c: ConfigSpace, device: u16) -> ConfigSpace {
    c.set16(0x02, device);
    c.data[0x08] = REVISION;
    c.writable[0x2c..0x30].fill(0xff);
    c
}

/// The LPC bridge, 8086:24D0.
pub(crate) fn lpc() -> ConfigSpace {
    let mut c = with_id(ich2::lpc(), 0x24d0);
    c.set32(0xd0, 0x0000_0004);
    c.set32(0xd4, 0x0000_0f00);
    c.data[0xa8] = 0x0d;
    c.set16(0xee, 0x4567);
    c
}

/// The hub interface to PCI bridge, 8086:244E.
pub(crate) fn hub_bridge() -> ConfigSpace {
    let mut c = ich2::hub_bridge();
    c.data[0x08] = 0xc0 | REVISION;
    c
}

/// Class code of an IDE controller with two channels on the legacy ports,
/// which can also move them (PI bits 3 and 1). Here they stay.
const IDE_CLASS: u32 = 0x01_01_8a;

/// The parallel ATA controller, 8086:24DB.
pub(crate) fn ide() -> ConfigSpace {
    with_id(ich2::function(0x24db, IDE_CLASS, 16, 1), 0x24db)
}

/// The Serial ATA controller, 8086:24D1.
pub(crate) fn sata() -> ConfigSpace {
    let mut c = with_id(ich2::function(0x24d1, IDE_CLASS, 16, 1), 0x24d1);
    c.set16(0x06, 0x02a0);
    // Bits 2 and 0 move the channels to the BARs.
    c.writable[0x09] = 0x05;
    for (bar, len) in [(0, 8), (1, 4), (2, 8), (3, 4)] {
        c.add_bar(bar, BarKind::Io, len);
    }
    c.add_msi(0x80);
    debug_assert_eq!(c.data[0x80], CAP_MSI);
    c.add_capability(0x70, CAP_PM);
    c.data[0x72] = 0x02;
    // The BIOS looks at the port status here. Both ports stay empty.
    c.writable[0x92] = 0x03;
    c.writable[0x93] = 0;
    c
}

/// UHCI controllers 1 to 4: 8086:24D2, 24D4, 24D7 and 24DE.
pub(crate) const UHCI: [fn() -> ConfigSpace; 4] = [
    || {
        let mut c = uhci(0x24d2, 1);
        c.data[0x0e] = 0x80;
        c
    },
    || uhci(0x24d4, 2),
    || uhci(0x24d7, 3),
    || uhci(0x24de, 1),
];

fn uhci(device: u16, pin: u8) -> ConfigSpace {
    with_id(ich2::uhci(device, pin), device)
}

/// The SMBus controller, 8086:24D3.
pub(crate) fn smbus() -> ConfigSpace {
    let mut c = with_id(ich2::smbus(), 0x24d3);
    c.add_bar(4, BarKind::Io, 32);
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pci::INTERRUPT_PIN;

    #[test]
    fn each_function_reaches_the_pirq_line_the_datasheet_names() {
        let line = |c: ConfigSpace, at| own_pirq(at, c.data[INTERRUPT_PIN]);
        let uhci: Vec<usize> = (0..4).map(|i| line(UHCI[i as usize](), usb(i))).collect();
        assert_eq!(uhci, [0, 3, 2, 0]);
        assert_eq!((line(ide(), on_hub(IDE)), line(sata(), on_hub(SATA)), line(smbus(), on_hub(SMBUS))), (2, 2, 1));
    }
}
