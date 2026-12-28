//! Microsoft's Xbox: a Pentium III with NVIDIA's NV2A and MCPX, whose GPU
//! shares the RAM with the CPU. It runs the console's own boot ROM and BIOS.
//! Its wiring follows xemu's `hw/xbox/xbox.c` (Espen Tveit, Jannik Vogel,
//! Matt Borgerson and the xemu and XQEMU authors).

use x86::cpuid::Model;

use crate::apu;
use crate::board::{Board, Parts, Slots, Sound};
use crate::boards::{self, BoardModel, Config, MemorySlots, SlotKind, Spec};
use crate::chipset::mcpx::{self, Mcpx};
use crate::core::Core;
use crate::device::Devices;
use crate::display;
use crate::interrupts::Interrupts;
use crate::legacy::{SerialPorts, SystemTimer};
use crate::nic;
use crate::pci::Bdf;
use crate::pci_bus::PciBus;
use crate::roms::Rom;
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

/// The boot ROMs that start the BIOS with this hash, the better one first.
pub(crate) fn boot_roms(bios_sha256: &str) -> &'static [Rom] {
    let early = SPEC.roms.iter().any(|r| r.sha256 == bios_sha256 && EARLY.contains(&r.name));
    if early { &[BOOT_ROM_1_0] } else { &[BOOT_ROM_1_1] }
}

/// The kernel gives the Ethernet controller the address from the EEPROM.
const NO_MAC: [u8; 6] = [0; 6];

/// The ROM repeats up to 4 GiB from here on.
const ROM_WINDOW: u32 = 16 << 20;

pub(crate) fn build(cfg: Config) -> Result<Board, String> {
    let interrupts = Interrupts::without_ioapic(cfg.local_apics());
    let boot_rom = cfg.boot_rom.filter(|r| r.len() == 512).ok_or("the Xbox needs its 512-byte boot ROM")?;
    let ram = cfg.memory.iter().sum::<u32>() << 20;
    let mut core = Core::new(ram, cfg.bios, interrupts, PciBus::new(mcpx::wiring(0)));
    core.rom_window = ROM_WINDOW;
    core.flat_ram = true;
    core.clock.pm_timer_hz = mcpx::PM_TIMER_HZ;
    core.clock.pm_timer_mask = u32::MAX;
    let mut d = Devices::default();

    let south = d.len();
    let lpc = core.pci.add(mcpx::LPC, mcpx::lpc(), Some(south));
    let smbus = core.pci.add(mcpx::SMBUS, mcpx::smbus(), Some(south));
    let pm = d.add(Mcpx::new(lpc, smbus, boot_rom));
    core.pci.add(mcpx::HOST, mcpx::host(), None);
    core.pci.add(mcpx::MEMORY, mcpx::memory(), None);
    core.pci.add_bridge(mcpx::AGP_BRIDGE, mcpx::agp_bridge(), mcpx::GRAPHICS_BUS);

    let usb = d.add_pci(&mut core, mcpx::USB[0], mcpx::usb(), UsbHost::xbox);
    d.add_pci(&mut core, mcpx::USB[1], mcpx::usb(), UsbHost::xbox_unused);
    let ide = d.add_pci(&mut core, mcpx::IDE, mcpx::ide(), Ide::new);
    let sound = apu::card(Box::new(sound::NullOut));
    d.add_pci(&mut core, mcpx::APU, mcpx::apu(), |f| apu::apu(&sound, f));
    let ac97 = d.add_pci(&mut core, mcpx::AC97, mcpx::ac97(), |f| apu::ac97(&sound, f));
    d.add_pci(&mut core, Bdf::new(mcpx::GRAPHICS_BUS, 0, 0), stub::nv2a(), |f| stub::Registers::new(f, stub::Kind::Nv2a));

    let timer = d.add(SystemTimer::with_clock(mcpx::PIT_HZ));
    let rtc = d.add(Rtc::ich());
    let serial = d.add(SerialPorts(Vec::new()));
    let (config, make) = display::stdvga(None);
    let nowhere = Bdf::new(mcpx::GRAPHICS_BUS, 31, 0);
    let display = d.add_pci(&mut core, nowhere, config, make);
    core.pci.set_hidden(nowhere, true);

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
            cdrom: cfg.cdrom_drive.then_some(Place { ide, channel: 0, slot: 1 }),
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

mod stub {
    use std::collections::HashMap;

    use crate::core::Core;
    use crate::device::{Claims, Device, Io, Mmio};
    use crate::pci::{BarKind, ConfigSpace, INTERRUPT_PIN};
    use crate::pci_bus::PciBus;

    #[derive(PartialEq)]
    pub enum Kind {
        Plain,
        Nv2a,
    }

    pub struct Registers {
        function: usize,
        kind: Kind,
        words: HashMap<(u8, u32), u32>,
        last: (u32, u32),
    }

    pub fn nv2a() -> ConfigSpace {
        let mut c = ConfigSpace::new(0x10de, 0x02a0, 0x03_00_00, 0xa1, 0);
        c.add_bar(0, BarKind::Mem, 16 << 20);
        c.add_bar(1, BarKind::MemPrefetch, 128 << 20);
        c.data[INTERRUPT_PIN] = 1;
        c
    }

    impl Registers {
        pub fn new(function: usize, kind: Kind) -> Registers {
            Registers { function, kind, words: HashMap::new(), last: (0, 0) }
        }

        fn read(&mut self, bar: u8, off: u32, size: u8, core: &mut Core) -> u32 {
            let mut v = self.words.get(&(bar, off & !3)).copied().unwrap_or(0);
            if self.kind == Kind::Plain && bar == 0 && off & !3 == 0x2_0010 {
                v = 0x80;
            }
            if self.kind == Kind::Nv2a {
                v = match off & !3 {
                    0 => 0x02a0_00a1,
                    0x10_0410 => v & !(1 << 16),
                    0x9400 => (core.now_ns() as u32) & !31,
                    0x9410 => (core.now_ns() >> 32) as u32,
                    0x80_0044 => self.words.get(&(0, 0x80_0040)).copied().unwrap_or(0),
                    0x40_0700 | 0x40_0100 => 0,
                    0x60_0808 => ((core.now_ns() / 16_666_667 * 525) as u32) + (core.now_ns() % 16_666_667 / 31_746) as u32,
                    _ => v,
                };
            }
            if std::env::var_os("PCSLOP_STUB_TRACE").is_some() && self.last != (off, v) {
                self.last = (off, v);
                eprintln!("stub {}: read {bar}:{off:x}.{size} {v:x}", self.function);
            }
            v >> (8 * (off & 3))
        }

        fn write(&mut self, bar: u8, off: u32, size: u8, v: u32) {
            if std::env::var_os("PCSLOP_STUB_TRACE").is_some() {
                eprintln!("stub {}: write {bar}:{off:x}.{size} {v:x}", self.function);
            }
            let w = self.words.entry((bar, off & !3)).or_default();
            let mask = (u32::MAX >> (32 - 8 * size as u32)) << (8 * (off & 3));
            *w = *w & !mask | v << (8 * (off & 3)) & mask;
        }
    }

    impl Device for Registers {
        fn name(&self) -> &'static str {
            "stub"
        }

        fn claims(&self, pci: &PciBus, c: &mut Claims) {
            for bar in 0..3 {
                c.mem_bar(pci, self.function, bar);
                c.io_bar(pci, self.function, bar);
            }
        }

        fn io_read(&mut self, at: Io, core: &mut Core) -> Option<u32> {
            Some(self.read(at.region, at.off as u32, at.size, core))
        }

        fn io_write(&mut self, at: Io, v: u32, _core: &mut Core) -> bool {
            self.write(at.region, at.off as u32, at.size, v);
            true
        }

        fn mmio_read(&mut self, at: Mmio, core: &mut Core) -> u32 {
            if self.kind == Kind::Nv2a && at.region == 1 {
                return (0..at.size as usize).fold(0, |v, i| v | (core.mem.ram.get(at.off as usize + i).copied().unwrap_or(0) as u32) << (8 * i));
            }
            self.read(at.region, at.off, at.size, core)
        }

        fn mmio_write(&mut self, at: Mmio, v: u32, core: &mut Core) {
            if self.kind == Kind::Nv2a && at.region == 1 {
                for i in 0..at.size as usize {
                    if let Some(b) = core.mem.ram.get_mut(at.off as usize + i) {
                        *b = (v >> (8 * i)) as u8;
                    }
                }
                return;
            }
            self.write(at.region, at.off, at.size, v);
        }
    }
}
