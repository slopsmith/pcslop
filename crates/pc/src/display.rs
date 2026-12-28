//! The display card on the board.

use std::io::Write;
use std::sync::Arc;

use snapshot::{Reader, Result, Snap, Writer};

use crate::agp::{CardBus, Reach, ThreadBus, ThreadBusState};
use crate::core::Core;
use crate::device::{Claims, Device, Io, Mmio, bytes_le, floating};
use crate::pci::{self, ConfigSpace};
use crate::pci_bus::PciBus;

#[derive(Default)]
pub enum Gpu {
    /// QEMU's stdvga, running `vgabios`.
    #[default]
    StdVga,
    Radeon(RadeonCard),
}

/// An ATI Radeon in the graphics slot.
pub struct RadeonCard {
    pub chip: radeon::Chip,
    /// The card's own video BIOS.
    pub rom: Vec<u8>,
    pub trace: Option<Box<dyn Write + Send>>,
    /// Draws 3D through Metal if the Mac supports it, and on the CPU otherwise.
    pub metal: bool,
}

enum Card {
    Std { vga: Box<vga::Vga>, rom: Vec<u8> },
    Radeon(Box<radeon::Card>),
}

pub(crate) struct Display {
    card: Card,
    function: usize,
    /// Set while the Radeon runs its command processor on a thread of its own.
    thread_bus: Option<Arc<ThreadBusState>>,
}

const FRAMEBUFFER: u8 = 0;
const RADEON_IO: u8 = 1;
const RADEON_REGS: u8 = 2;
const ROM: u8 = 8;
const LEGACY: u8 = 9;

/// QEMU's stdvga at PCI function `function` and its configuration space, with `rom` as its expansion ROM.
pub(crate) fn stdvga(rom: Option<Vec<u8>>) -> (ConfigSpace, impl FnOnce(usize) -> Display) {
    let mut cfg = ConfigSpace::new(vga::PCI_VENDOR, vga::PCI_DEVICE, 0x03_00_00, 0x02, 0x00);
    cfg.set16(0x2c, 0x1af4);
    cfg.set16(0x2e, 0x1100);
    cfg.add_bar(0, pci::BarKind::MemPrefetch, vga::VRAM_SIZE as u32);
    let mut rom = rom.unwrap_or_default();
    if !rom.is_empty() {
        let size = (rom.len() as u32).next_power_of_two().max(0x800);
        cfg.add_rom_bar(size);
        rom.resize(size as usize, 0xff);
    }
    let make = |function| Display { card: Card::Std { vga: Box::new(vga::Vga::new()), rom }, function, thread_bus: None };
    (cfg, make)
}

pub(crate) fn radeon(card: RadeonCard) -> (ConfigSpace, impl FnOnce(usize) -> Display) {
    let RadeonCard { chip, rom, trace, metal } = card;
    let cfg = match chip {
        radeon::Chip::R300 => pci::radeon(rom.len()),
        radeon::Chip::Rv530 => pci::radeon_x1600(&rom),
    };
    let mut card = radeon::Card::new(chip, rom);
    if let Some(t) = trace {
        card.set_trace(t);
    }
    if metal && !card.use_metal() {
        eprintln!("radeon: Metal is not available; the 3D engine draws on the CPU");
    }
    (cfg, |function| Display { card: Card::Radeon(Box::new(card)), function, thread_bus: None })
}

impl Display {
    pub fn with_vga<R>(&mut self, f: impl FnOnce(&mut vga::Vga) -> R) -> R {
        match &mut self.card {
            Card::Std { vga, .. } => f(vga),
            Card::Radeon(r) => r.with_vga(f),
        }
    }

    pub fn describe(&self) -> Option<String> {
        match &self.card {
            Card::Radeon(card) => Some(card.describe()),
            Card::Std { .. } => None,
        }
    }

    /// The ROM the stdvga carries.
    pub fn vgabios(&self) -> &[u8] {
        match &self.card {
            Card::Std { rom, .. } => rom,
            Card::Radeon(_) => &[],
        }
    }

    pub fn render(&mut self, out: &mut Vec<u32>) -> Option<(u32, u32)> {
        match &mut self.card {
            Card::Std { vga, .. } => vga.render(out),
            Card::Radeon(r) => r.render(out),
        }
    }

    pub fn render_live(&mut self, out: &mut Vec<u32>) -> Option<(u32, u32)> {
        match &mut self.card {
            Card::Std { vga, .. } => vga.take_changed().then(|| vga.render(out)).flatten(),
            Card::Radeon(r) => r.render_live(out),
        }
    }

    pub fn wait_at(&self, addr: u32, write: bool, pci: &PciBus) -> Option<radeon::CardWait> {
        let Card::Radeon(r) = &self.card else { return None };
        let off = addr.wrapping_sub(pci.cfg(self.function).mem_bar(2)?);
        (off < radeon::MMIO_SIZE).then(|| r.wait_for(off, write))?
    }

    pub fn framebuffer(&mut self, pci: &PciBus) -> Option<(u32, *mut u8, usize)> {
        let base = pci.cfg(self.function).mem_bar(0)?;
        match &mut self.card {
            Card::Std { vga, .. } => Some((base, vga.vram_ptr(), vga::VRAM_SIZE)),
            Card::Radeon(r) => Some((base, r.vram_ptr(), r.visible_vram())),
        }
    }

    pub fn mark_changed(&mut self) {
        match &mut self.card {
            Card::Std { vga, .. } => vga.mark_changed(),
            Card::Radeon(r) => r.mark_changed(),
        }
    }

    pub fn vram_mut(&mut self) -> &mut [u8] {
        match &mut self.card {
            Card::Std { vga, .. } => vga.vram_mut(),
            Card::Radeon(r) => r.vram_mut(),
        }
    }

    pub fn start_thread(&mut self, wake: Box<dyn Fn() + Send + Sync>, core: &mut Core) {
        let Card::Radeon(r) = &mut self.card else { return };
        let st = Arc::new(ThreadBusState::default());
        r.start_thread(Box::new(ThreadBus::new(&mut core.mem, st.clone())), wake);
        self.thread_bus = Some(st);
    }

    pub fn set_presenter(&mut self, f: radeon::Presenter) {
        if let Card::Radeon(r) = &mut self.card {
            r.set_presenter(f);
        }
    }

    /// Runs `f` on the Radeon, letting the card reach memory and raise INTA.
    fn run(&mut self, core: &mut Core, f: impl FnOnce(&mut radeon::Card, &mut CardBus)) {
        let Card::Radeon(r) = &mut self.card else { return };
        let reach = Reach { aperture: core.aperture, master: core.pci.cfg(self.function).bus_master() };
        if let Some(b) = &self.thread_bus {
            b.set(reach);
            b.drain_written(&mut core.mem.watch);
        }
        let before = r.irq();
        f(r, &mut CardBus { mem: &mut core.mem, reach });
        if r.irq() != before || r.take_irq_change() {
            core.irq.pci_changed = true;
        }
        if r.take_msi_rearm() {
            core.pci.rearm_msi(self.function);
            core.irq.pci_changed = true;
        }
    }

    /// Keeps the Radeon's view of its BARs and configuration space current.
    fn follow_bars(&mut self, core: &Core) {
        if let Card::Radeon(r) = &mut self.card {
            let c = core.pci.cfg(self.function);
            let bars = radeon::Bars { fb: c.read(0x10, 4) & !0xf, io: (c.read(0x14, 4) & !3) as u16, mmio: c.read(0x18, 4) & !0xf };
            r.set_bars(bars, c.data);
        }
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        if let Card::Radeon(r) = &mut self.card {
            r.stop_thread();
        }
    }
}

impl Device for Display {
    fn name(&self) -> &'static str {
        match self.card {
            Card::Std { .. } => "stdvga",
            Card::Radeon(_) => "radeon",
        }
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        c.ports(LEGACY, 0x1ce..0x1d0);
        c.ports(LEGACY, 0x3b0..0x3e0);
        c.mem_bar(pci, self.function, FRAMEBUFFER as usize);
        if let Card::Radeon(_) = self.card {
            c.io_bar(pci, self.function, RADEON_IO as usize);
            c.mem_bar(pci, self.function, RADEON_REGS as usize);
        }
        c.rom_bar(pci, self.function, ROM);
    }

    fn io_read(&mut self, at: Io, core: &mut Core) -> Option<u32> {
        let now = core.now_ns();
        match &mut self.card {
            Card::Std { vga, .. } => vga.io_read(at.port, at.size, now),
            Card::Radeon(r) => {
                r.set_time(now);
                if at.region == RADEON_IO { Some(r.io_read(at.off, at.size)) } else { r.vga_io_read(at.port, at.size) }
            }
        }
    }

    fn io_write(&mut self, at: Io, v: u32, core: &mut Core) -> bool {
        match &mut self.card {
            Card::Std { vga, .. } => vga.io_write(at.port, at.size, v),
            Card::Radeon(r) if at.region == LEGACY => r.vga_io_write(at.port, at.size, v),
            Card::Radeon(r) => {
                r.set_time(core.now_ns());
                self.run(core, |r, bus| r.io_write(at.off, at.size, v, bus));
                true
            }
        }
    }

    fn mmio_read(&mut self, at: Mmio, core: &mut Core) -> u32 {
        let off = at.off as usize;
        match (&mut self.card, at.region) {
            (Card::Std { vga, .. }, FRAMEBUFFER) => bytes_le(at.size, |i| vga.vram().get(off + i).copied().unwrap_or(0xff)),
            (Card::Std { rom, .. }, ROM) => bytes_le(at.size, |i| rom.get(off + i).copied().unwrap_or(0xff)),
            (Card::Radeon(r), FRAMEBUFFER) => {
                let off = r.fb_offset(at.off);
                let vram = r.vram();
                bytes_le(at.size, |i| vram[(off + i) % vram.len()])
            }
            (Card::Radeon(r), RADEON_REGS) => {
                r.set_time(core.now_ns());
                r.mmio_read(at.off, at.size)
            }
            (Card::Radeon(r), ROM) => {
                let rom = r.rom();
                bytes_le(at.size, |i| rom.get(off + i).copied().unwrap_or(0xff))
            }
            _ => floating(at.size),
        }
    }

    fn mmio_write(&mut self, at: Mmio, v: u32, core: &mut Core) {
        match (&mut self.card, at.region) {
            (Card::Std { vga, .. }, FRAMEBUFFER) => {
                let vram = vga.vram_mut();
                for i in 0..at.size as usize {
                    if let Some(b) = vram.get_mut(at.off as usize + i) {
                        *b = (v >> (8 * i)) as u8;
                    }
                }
            }
            (Card::Radeon(r), FRAMEBUFFER) => {
                let off = r.fb_offset(at.off);
                let vram = r.vram_mut();
                let len = vram.len();
                for i in 0..at.size as usize {
                    vram[(off + i) % len] = (v >> (8 * i)) as u8;
                }
            }
            (Card::Radeon(r), RADEON_REGS) => {
                r.set_time(core.now_ns());
                self.run(core, |r, bus| r.mmio_write(at.off, at.size, v, bus));
            }
            _ => {}
        }
    }

    fn config_written(&mut self, core: &mut Core) {
        self.follow_bars(core);
    }

    fn intx(&self) -> bool {
        match &self.card {
            Card::Std { .. } => false,
            Card::Radeon(r) => r.irq(),
        }
    }

    fn ticks(&self) -> bool {
        matches!(self.card, Card::Radeon(_))
    }

    fn tick(&mut self, now: u64, core: &mut Core) {
        let Card::Radeon(r) = &mut self.card else { return };
        r.set_time(now);
        if r.wants_poll() || self.thread_bus.as_ref().is_some_and(|b| b.any_written()) {
            self.run(core, |r, bus| r.poll(bus));
        }
    }

    fn next_event_ns(&self, now: u64, _core: &Core) -> Option<u64> {
        match &self.card {
            Card::Std { .. } => None,
            Card::Radeon(r) => r.next_irq_ns().map(|t| t.saturating_sub(now)),
        }
    }

    fn reset(&mut self, _core: &mut Core) {
        if let Card::Radeon(r) = &mut self.card {
            r.reset();
        }
    }

    fn settle(&mut self, core: &mut Core) {
        self.run(core, |r, bus| r.finish(bus));
    }

    fn schema(&self) -> u64 {
        match self.card {
            Card::Std { .. } => vga::Vga::SCHEMA,
            Card::Radeon(_) => radeon::Card::SCHEMA,
        }
    }

    fn save(&mut self, w: &mut Writer) {
        match &self.card {
            Card::Std { vga, .. } => w.put(vga.as_ref()),
            Card::Radeon(r) => w.put(r.as_ref()),
        }
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        match &mut self.card {
            Card::Std { vga, .. } => {
                r.get(vga.as_mut())?;
                vga.mark_changed();
                Ok(())
            }
            Card::Radeon(card) => r.get(card.as_mut()),
        }
    }

    fn loaded(&mut self, core: &mut Core) {
        self.follow_bars(core);
    }
}
