//! Microsoft's Xbox: a Pentium III with NVIDIA's NV2A and MCPX, whose GPU
//! shares the RAM with the CPU. It runs the console's own boot ROM and BIOS.
//! Its wiring follows xemu's `hw/xbox/xbox.c` (Espen Tveit, Jannik Vogel,
//! Matt Borgerson and the xemu and XQEMU authors).

use std::ops::Range;

use ide::xbox::rc4;
use x86::cpuid::Model;

use crate::apu;
use crate::board::{Board, Parts, Slots, Sound};
use crate::boards::{self, BoardModel, Config, MemorySlots, SlotKind, Spec};
use crate::chipset::mcpx::{self, Mcpx, Revision};
use crate::core::Core;
use crate::device::Devices;
use crate::display::Gpu;
use crate::interrupts::Interrupts;
use crate::legacy::{SerialPorts, SystemTimer};
use crate::nic;
use crate::nv2a;
use crate::pci::Bdf;
use crate::pci_bus::PciBus;
use crate::roms::{self, Rom};
use crate::rtc::Rtc;
use crate::storage::{Drives, Ide, Place};
use crate::usb_host::UsbHost;

const BOOT_ROM_1_0: Rom = Rom { name: "MCPX 1.0", len: 512, sha256: "e99e3a772bf5f5d262786aee895664eb96136196e37732fe66e14ae062f20335" };
const BOOT_ROM_1_1: Rom = Rom { name: "MCPX 1.1", len: 512, sha256: "c5824ad228be6513b252fb25822cbacb45faad97fef628febfa1f81fb003c4f6" };

const BIOS_LEN: u64 = 0x4_0000;
const EARLY_BIOS_LEN: u64 = 0x10_0000;

pub(crate) const SPEC: Spec = Spec {
    id: "microsoft-xbox",
    short: "xbox",
    name: "Microsoft Xbox",
    chipset: "NVIDIA NV2A and MCPX",
    roms: &[
        Rom { name: "5838", len: BIOS_LEN, sha256: "148d279bdaa85f54f823722d55ea50eece78fc8a537e7d1efeea653b5201481f" },
        Rom { name: "5713", len: BIOS_LEN, sha256: "fcde15fdefeb8b585758e8068626ef7fcb4fff3d44b5bcc9c7e7c6bae2df800a" },
        Rom { name: "5530", len: BIOS_LEN, sha256: "d4873903998fa997307bba3183a2f408558ec11c1f9da9a78bee021082d5c9b5" },
        Rom { name: "5101", len: BIOS_LEN, sha256: "f8b77144401dd403d79a2cb370c141a69db47c5eddf28ab63414e538f03310b6" },
        Rom { name: "4817", len: EARLY_BIOS_LEN, sha256: "db0587bce6f4708fdc2a07757470495652f85da7e12cc772db1bf45627cf5099" },
        Rom { name: "4034", len: EARLY_BIOS_LEN, sha256: "6053cec50eea1f246ae830c31a4d0ddc75a0fcc1530c168e125a8995433b65fa" },
        Rom { name: "3944", len: EARLY_BIOS_LEN, sha256: "2bda1753b6e535af95fa9d7f7c6b1ce746f4de3f470856814e63a72d94bcb3b8" },
    ],
    cpus: &[Model::XboxPentiumIII],
    sockets: 1,
    memory: MemorySlots::Dimms { count: 1, smallest: 64, largest: 128 },
    slots: &[boards::slot("graphics", "Graphics", SlotKind::BuiltInNv2a), boards::slot("lan", "Ethernet", SlotKind::Lan(nic::Model::Nvnet))],
    serial_ports: 0,
    onboard_sound: true,
    free_usb_ports: 0,
};

/// BIOSes that boot ROM 1.0 decrypts.
const EARLY: [&str; 2] = ["3944", "4034"];

/// The boot ROMs that may start the BIOS with this hash. A BIOS that is not
/// Microsoft's can need either.
pub(crate) fn boot_roms(bios_sha256: &str) -> &'static [Rom] {
    match SPEC.roms.iter().find(|r| r.sha256 == bios_sha256) {
        Some(r) if EARLY.contains(&r.name) => &[BOOT_ROM_1_0],
        Some(_) => &[BOOT_ROM_1_1],
        None => &[BOOT_ROM_1_0, BOOT_ROM_1_1],
    }
}

/// Where boot ROM 1.0 has the key of the second boot loader.
const LOADER_KEY: Range<usize> = 0x1a5..0x1b5;
/// The loader lies right below the boot ROM.
const LOADER_LEN: usize = 0x6000;
const LOADER_MARK_AT: usize = 0x5fe4;
const LOADER_MARK: [u8; 4] = [0x4a, 0x79, 0x54, 0x78];

/// Whether boot ROM 1.0 finds its mark in the second boot loader of `bios`.
pub(crate) fn decrypts(boot_rom: &[u8], bios: &[u8]) -> bool {
    let Some(end) = bios.len().checked_sub(boot_rom.len()).filter(|&end| end >= LOADER_LEN) else { return false };
    let Some(key) = boot_rom.get(LOADER_KEY) else { return false };
    let mut loader = bios[end - LOADER_LEN..end].to_vec();
    rc4(key, &mut loader);
    loader[LOADER_MARK_AT..].starts_with(&LOADER_MARK)
}

/// The kernel gives the Ethernet controller the address from the EEPROM.
const NO_MAC: [u8; 6] = [0; 6];

/// The ROM repeats up to 4 GiB from here on.
const ROM_WINDOW: u32 = 16 << 20;

pub(crate) fn build(cfg: Config) -> Result<Board, String> {
    let interrupts = Interrupts::without_ioapic(cfg.local_apics());
    let boot_rom = cfg.boot_rom.filter(|r| r.len() == 512).ok_or("the Xbox needs its 512-byte boot ROM")?;
    let first = roms::sha256(&boot_rom) == BOOT_ROM_1_0.sha256;
    let ram = cfg.memory.iter().sum::<u32>() << 20;
    let mut core = Core::new(ram, cfg.bios, interrupts, PciBus::new(mcpx::wiring(0)));
    core.rom_window = ROM_WINDOW;
    core.flat_ram = true;
    core.clock.pm_timer_hz = mcpx::PM_TIMER_HZ;
    core.clock.pm_timer_mask = u32::MAX;
    let mut d = Devices::default();

    let south = d.len();
    let lpc = core.pci.add(mcpx::LPC, mcpx::lpc(if first { Revision::B2 } else { Revision::D4 }), Some(south));
    let smbus = core.pci.add(mcpx::SMBUS, mcpx::smbus(), Some(south));
    let pm = d.add(Mcpx::new(lpc, smbus, boot_rom));
    core.pci.add(mcpx::HOST, mcpx::host(), None);
    core.pci.add(mcpx::MEMORY, mcpx::memory(), None);
    core.pci.add_bridge(mcpx::AGP_BRIDGE, mcpx::agp_bridge(), mcpx::GRAPHICS_BUS);

    let usb = d.add_pci(&mut core, mcpx::USB[0], mcpx::usb(), if first { UsbHost::xbox_with_hub } else { UsbHost::xbox });
    d.add_pci(&mut core, mcpx::USB[1], mcpx::usb(), UsbHost::xbox_unused);
    let ide = d.add_pci(&mut core, mcpx::IDE, mcpx::ide(), Ide::new);
    let sound = apu::card(Box::new(sound::NullOut));
    d.add_pci(&mut core, mcpx::APU, mcpx::apu(), |f| apu::apu(&sound, f));
    let ac97 = d.add_pci(&mut core, mcpx::AC97, mcpx::ac97(), |f| apu::ac97(&sound, f));

    let timer = d.add(SystemTimer::with_clock(mcpx::PIT_HZ));
    let rtc = d.add(Rtc::mcpx());
    let serial = d.add(SerialPorts(Vec::new()));
    let (trace, metal) = match cfg.gpu {
        Gpu::Card(card) => (card.trace, card.metal),
        Gpu::StdVga => (None, false),
    };
    let (config, make) = nv2a::nv2a(&mut core, trace, metal);
    let display = d.add_pci(&mut core, Bdf::new(mcpx::GRAPHICS_BUS, 0, 0), config, make);

    let parts = Parts {
        timer,
        rtc,
        floppies: None,
        serial,
        keyboard: None,
        battery: None,
        drives: Drives {
            controllers: vec![ide],
            disks: [Place { ide, channel: 0, slot: 0 }, Place { ide, channel: 1, slot: 0 }],
            cdrom: Some(Place { ide, channel: 0, slot: 1 }),
        },
        usb,
        printer_usb: usb,
        pm: pm.index(),
        display,
        sound: None,
        nics: Vec::new(),
        watchdog: false,
    };
    let mut board = Board::assemble(BoardModel::Xbox, d, core, parts, Slots { sound: Sound::Xbox(ac97), pci: &[mcpx::NETWORK] }, None);
    board.add_onboard_lan(mcpx::NETWORK, nic::Model::Nvnet, NO_MAC);
    board.plug_gamepad(0)?;
    board.reset();
    Ok(board)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_modified_bios_gets_the_boot_rom_that_decrypts_it() {
        let boot_rom: Vec<u8> = (0..512).map(|i| i as u8).collect();
        let mut loader = vec![0; LOADER_LEN];
        loader[LOADER_MARK_AT..][..4].copy_from_slice(&LOADER_MARK);
        rc4(&boot_rom[LOADER_KEY], &mut loader);
        let mut bios = vec![0xff; BIOS_LEN as usize];
        let end = bios.len() - 512;
        bios[end - LOADER_LEN..end].copy_from_slice(&loader);
        assert!(decrypts(&boot_rom, &bios));
        assert!(!decrypts(&[0; 512], &bios) && !decrypts(&boot_rom, &[0xff; 1024]));
        assert_eq!(boot_roms(&roms::sha256(&bios)).len(), 2);
    }
}
