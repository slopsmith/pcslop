//! The display card on the board.

use std::io::Write;
use std::sync::Arc;

use snapshot::{Reader, Result, Snap, Writer};

use crate::agp::{CardBus, Reach, ThreadBus, ThreadBusState};
use crate::core::Core;
use crate::device::{Claims, Device, Io, Mmio, bytes_le, floating};
use crate::pci::{self, ConfigSpace};
use crate::pci_bus::PciBus;
use crate::roms::{self, Rom};
use crate::SlotKind;

#[derive(Default)]
pub enum Gpu {
    /// QEMU's stdvga, running `vgabios`.
    #[default]
    StdVga,
    Card(VideoCard),
}

/// A graphics card that runs its own video BIOS.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GpuModel {
    Radeon9700,
    RadeonX300,
    RadeonX1600,
    GeForce3,
    /// The Xbox's, which is part of its board.
    Nv2a,
}

impl GpuModel {
    pub fn name(self) -> &'static str {
        match self {
            GpuModel::Radeon9700 => "Radeon 9700 Pro",
            GpuModel::RadeonX300 => "Radeon X300",
            GpuModel::RadeonX1600 => "Radeon X1600",
            GpuModel::GeForce3 => "GeForce 3",
            GpuModel::Nv2a => "NV2A",
        }
    }

    /// The video BIOSes the card works with.
    pub fn roms(self) -> &'static [Rom] {
        match self {
            GpuModel::Radeon9700 => roms::RADEON_9700_PRO,
            GpuModel::RadeonX300 => roms::RADEON_X300,
            GpuModel::RadeonX1600 => roms::RADEON_X1600,
            GpuModel::GeForce3 => roms::GEFORCE3,
            GpuModel::Nv2a => &[],
        }
    }

    pub fn fits(self, slot: SlotKind) -> bool {
        match self {
            GpuModel::Radeon9700 | GpuModel::GeForce3 => slot == SlotKind::Agp,
            GpuModel::RadeonX300 => slot == SlotKind::PciExpress,
            GpuModel::RadeonX1600 => matches!(slot, SlotKind::PciExpress | SlotKind::BuiltInX1600),
            GpuModel::Nv2a => slot == SlotKind::BuiltInNv2a,
        }
    }
}

/// A graphics card in its slot.
pub struct VideoCard {
    pub model: GpuModel,
    /// The card's own video BIOS.
    pub rom: Vec<u8>,
    pub trace: Option<Box<dyn Write + Send>>,
    /// Draws 3D through Metal if the Mac supports it, and on the CPU otherwise.
    pub metal: bool,
}

enum Card {
    Std { vga: Box<vga::Vga>, rom: Vec<u8> },
    Radeon(Box<radeon::Card>),
    GeForce(Box<geforce::Card>),
}

/// An access to a card's registers that has to wait until the card's thread lets go of it.
pub enum CardWait {
    Radeon(radeon::CardWait),
    GeForce(geforce::CardWait),
}

/// Keeps the card's thread from going on until the access is done.
pub enum CardTurn {
    Radeon(#[allow(dead_code)] radeon::CardTurn),
    GeForce(#[allow(dead_code)] geforce::CardTurn),
}

impl CardWait {
    pub fn wait(self) -> CardTurn {
        match self {
            CardWait::Radeon(w) => CardTurn::Radeon(w.wait()),
            CardWait::GeForce(w) => CardTurn::GeForce(w.wait()),
        }
    }
}

pub(crate) struct Display {
    card: Card,
    function: usize,
    /// Set while the card runs its command processor on a thread of its own.
    thread_bus: Option<Arc<ThreadBusState>>,
}

const FRAMEBUFFER: u8 = 0;
const RADEON_IO: u8 = 1;
const RADEON_REGS: u8 = 2;
const GEFORCE_REGS: u8 = 0;
const GEFORCE_VRAM: u8 = 1;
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

/// `card` and its configuration space.
pub(crate) fn card(card: VideoCard) -> (ConfigSpace, impl FnOnce(usize) -> Display) {
    let VideoCard { model, rom, trace, metal } = card;
    let radeon = |chip, rom, trace| {
        let mut card = radeon::Card::new(chip, rom);
        if let Some(t) = trace {
            card.set_trace(t);
        }
        if metal && !card.use_metal() {
            eprintln!("radeon: Metal is not available; the 3D engine draws on the CPU");
        }
        Card::Radeon(Box::new(card))
    };
    let (cfg, card) = match model {
        GpuModel::Radeon9700 => (pci::radeon(rom.len()), radeon(radeon::Chip::R300, rom, trace)),
        GpuModel::RadeonX300 => (pci::radeon_express(radeon::Chip::Rv370, &rom), radeon(radeon::Chip::Rv370, rom, trace)),
        GpuModel::RadeonX1600 => (pci::radeon_express(radeon::Chip::Rv530, &rom), radeon(radeon::Chip::Rv530, rom, trace)),
        GpuModel::Nv2a => unreachable!("the Xbox's board has its own"),
        GpuModel::GeForce3 => {
            let cfg = pci::geforce3(&rom);
            let mut card = geforce::Card::new(rom);
            card.set_config(cfg.data);
            if let Some(t) = trace {
                card.set_trace(t);
            }
            if metal && !card.use_metal() {
                eprintln!("geforce: Metal is not available; the 3D engine draws on the CPU");
            }
            (cfg, Card::GeForce(Box::new(card)))
        }
    };
    (cfg, |function| Display { card, function, thread_bus: None })
}

impl Display {
    pub fn with_geforce(card: geforce::Card, function: usize) -> Display {
        Display { card: Card::GeForce(Box::new(card)), function, thread_bus: None }
    }

    /// Changes how long a frame of the NV2A takes, which is up to the video encoder.
    #[allow(dead_code)]
    pub fn set_frame_ns(&mut self, ns: u64) {
        if let Card::GeForce(g) = &mut self.card {
            g.set_frame_ns(ns);
        }
    }

    pub fn with_vga<R>(&mut self, f: impl FnOnce(&mut vga::Vga) -> R) -> R {
        match &mut self.card {
            Card::Std { vga, .. } => f(vga),
            Card::Radeon(r) => r.with_vga(f),
            Card::GeForce(g) => g.with_vga(f),
        }
    }

    pub fn describe(&self) -> Option<String> {
        match &self.card {
            Card::Radeon(card) => Some(card.describe()),
            Card::GeForce(card) => Some(card.describe()),
            Card::Std { .. } => None,
        }
    }

    /// The ROM the stdvga carries.
    pub fn vgabios(&self) -> &[u8] {
        match &self.card {
            Card::Std { rom, .. } => rom,
            Card::Radeon(_) | Card::GeForce(_) => &[],
        }
    }

    pub fn render(&mut self, out: &mut Vec<u32>) -> Option<(u32, u32)> {
        match &mut self.card {
            Card::Std { vga, .. } => vga.render(out),
            Card::Radeon(r) => r.render(out),
            Card::GeForce(g) => g.render(out),
        }
    }

    pub fn render_live(&mut self, out: &mut Vec<u32>) -> Option<(u32, u32)> {
        match &mut self.card {
            Card::Std { vga, .. } => vga.take_changed().then(|| vga.render(out)).flatten(),
            Card::Radeon(r) => r.render_live(out),
            Card::GeForce(g) => g.render_live(out),
        }
    }

    pub fn wait_at(&self, addr: u32, write: bool, pci: &PciBus) -> Option<CardWait> {
        let bar = |n| Some(addr.wrapping_sub(pci.cfg(self.function).mem_bar(n)?));
        match &self.card {
            Card::Std { .. } => None,
            Card::Radeon(r) => {
                let off = bar(RADEON_REGS as usize).filter(|&off| off < radeon::MMIO_SIZE)?;
                r.wait_for(off, write).map(CardWait::Radeon)
            }
            Card::GeForce(g) => {
                let off = bar(GEFORCE_REGS as usize).filter(|&off| off < geforce::MMIO_SIZE)?;
                g.wait_for(off, write).map(CardWait::GeForce)
            }
        }
    }

    pub fn framebuffer(&mut self, pci: &PciBus) -> Option<(u32, *mut u8, usize)> {
        let base = |bar: u8| pci.cfg(self.function).mem_bar(bar as usize);
        match &mut self.card {
            Card::Std { vga, .. } => Some((base(FRAMEBUFFER)?, vga.vram_ptr(), vga::VRAM_SIZE)),
            Card::Radeon(r) => Some((base(FRAMEBUFFER)?, r.vram_ptr(), r.visible_vram())),
            Card::GeForce(g) if g.is_nv2a() => None,
            Card::GeForce(g) => Some((base(GEFORCE_VRAM)?, g.vram_ptr(), geforce::VRAM_SIZE)),
        }
    }

    /// The bank that 0xA0000..0xB0000 shows, if reads and writes go to the same one: its offset in VRAM and where that is.
    pub fn vga_window(&mut self) -> Option<(u32, *mut u8)> {
        let Card::GeForce(g) = &mut self.card else { return None };
        if g.is_nv2a() {
            return None;
        }
        let at = g.with_vga(|vga| vga.plain_bank())?;
        Some((at, unsafe { g.vram_ptr().add(at as usize) }))
    }

    pub fn mark_changed(&mut self) {
        match &mut self.card {
            Card::Std { vga, .. } => vga.mark_changed(),
            Card::Radeon(r) => r.mark_changed(),
            Card::GeForce(g) => g.mark_changed(),
        }
    }

    /// The card's memory, unless that is the machine's.
    pub fn vram_mut(&mut self) -> Option<&mut [u8]> {
        match &mut self.card {
            Card::Std { vga, .. } => Some(vga.vram_mut()),
            Card::Radeon(r) => Some(r.vram_mut()),
            Card::GeForce(g) => (!g.is_nv2a()).then(|| g.vram_mut()),
        }
    }

    pub fn start_thread(&mut self, wake: Box<dyn Fn() + Send + Sync>, core: &mut Core) {
        let st = Arc::new(ThreadBusState::default());
        let bus = Box::new(ThreadBus::new(&mut core.mem, st.clone()));
        match &mut self.card {
            Card::Std { .. } => return,
            Card::Radeon(r) => r.start_thread(bus, wake),
            Card::GeForce(g) => g.start_thread(bus, wake),
        }
        self.thread_bus = Some(st);
    }

    pub fn set_presenter(&mut self, f: radeon::Presenter) {
        match &mut self.card {
            Card::Std { .. } => {}
            Card::Radeon(r) => r.set_presenter(f),
            Card::GeForce(g) => g.set_presenter(f),
        }
    }

    /// Tells the card's thread what it may reach, and takes note of what it wrote.
    fn reach(&self, core: &mut Core) -> Reach {
        let reach = Reach { aperture: core.aperture, master: core.pci.cfg(self.function).bus_master() };
        if let Some(b) = &self.thread_bus {
            b.set(reach);
            b.drain_written(&mut core.mem.watch);
        }
        if let Card::GeForce(g) = &self.card {
            g.take_written(|at| core.mem.watch.note_write(at as u32));
        }
        reach
    }

    /// Runs `f` on the Radeon, letting the card reach memory and raise INTA.
    fn run(&mut self, core: &mut Core, f: impl FnOnce(&mut radeon::Card, &mut CardBus)) {
        let reach = self.reach(core);
        let Card::Radeon(r) = &mut self.card else { return };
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

    /// Runs `f` on the GeForce, letting the card reach memory, raise INTA and
    /// change its configuration space.
    fn run_geforce(&mut self, core: &mut Core, f: impl FnOnce(&mut geforce::Card, &mut CardBus)) {
        let reach = self.reach(core);
        let Card::GeForce(g) = &mut self.card else { return };
        let before = g.irq();
        f(g, &mut CardBus { mem: &mut core.mem, reach });
        g.take_written(|at| core.mem.watch.note_write(at as u32));
        if g.irq() != before || g.take_irq_change() {
            core.irq.pci_changed = true;
        }
        if !g.is_nv2a() {
            core.set_vga_bank(g.with_vga(|vga| vga.plain_bank()));
        }
        let writes = g.take_config_writes();
        if !writes.is_empty() {
            for w in writes {
                core.pci.cfg_mut(self.function).write(w.offset as usize, w.size as usize, w.value);
            }
            core.bars_changed = true;
            self.follow_bars(core);
        }
    }

    /// Keeps the card's view of its BARs and configuration space current.
    fn follow_bars(&mut self, core: &mut Core) {
        if let Card::GeForce(g) = &mut self.card {
            let cfg = core.pci.cfg(self.function);
            g.set_config(cfg.data);
            if g.is_nv2a() {
                core.set_ram_alias(cfg.mem_bar(GEFORCE_VRAM as usize));
            }
        }
        if let Card::Radeon(r) = &mut self.card {
            let c = core.pci.cfg(self.function);
            let bars = radeon::Bars { fb: c.read(0x10, 4) & !0xf, io: (c.read(0x14, 4) & !3) as u16, mmio: c.read(0x18, 4) & !0xf };
            r.set_bars(bars, c.data);
        }
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        match &mut self.card {
            Card::Std { .. } => {}
            Card::Radeon(r) => r.stop_thread(),
            Card::GeForce(g) => g.stop_thread(),
        }
    }
}

impl Device for Display {
    fn name(&self) -> &'static str {
        match self.card {
            Card::Std { .. } => "stdvga",
            Card::Radeon(_) => "radeon",
            Card::GeForce(ref g) if g.is_nv2a() => "nv2a",
            Card::GeForce(_) => "geforce",
        }
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        if matches!(&self.card, Card::GeForce(g) if g.is_nv2a()) {
            c.mem_bar(pci, self.function, GEFORCE_REGS as usize);
            c.mem_bar(pci, self.function, GEFORCE_VRAM as usize);
            return;
        }
        c.ports(LEGACY, 0x1ce..0x1d0);
        c.ports(LEGACY, 0x3b0..0x3e0);
        c.mem_bar(pci, self.function, FRAMEBUFFER as usize);
        match self.card {
            Card::Std { .. } => {}
            Card::Radeon(_) => {
                c.io_bar(pci, self.function, RADEON_IO as usize);
                c.mem_bar(pci, self.function, RADEON_REGS as usize);
            }
            Card::GeForce(_) => c.mem_bar(pci, self.function, GEFORCE_VRAM as usize),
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
            Card::GeForce(g) => {
                g.set_time(now);
                (at.port >= 0x3b0).then(|| g.vga_io_read(at.port, at.size))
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
            Card::GeForce(_) if at.port < 0x3b0 => false,
            Card::GeForce(g) => {
                g.set_time(core.now_ns());
                self.run_geforce(core, |g, bus| g.vga_io_write(at.port, at.size, v, bus));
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
            (Card::GeForce(g), GEFORCE_VRAM) => bytes_le(at.size, |i| g.vram().get(off + i).copied().unwrap_or(0xff)),
            (Card::GeForce(g), GEFORCE_REGS) => {
                g.set_time(core.now_ns());
                g.mmio_read(at.off, at.size)
            }
            (Card::GeForce(g), ROM) => bytes_le(at.size, |i| g.rom().get(off + i).copied().unwrap_or(0xff)),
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
            (Card::GeForce(g), GEFORCE_VRAM) => {
                let end = at.off as usize + at.size as usize;
                if let Some(at) = g.vram_mut().get_mut(at.off as usize..end) {
                    at.copy_from_slice(&v.to_le_bytes()[..at.len()]);
                }
            }
            (Card::GeForce(g), GEFORCE_REGS) => {
                g.set_time(core.now_ns());
                self.run_geforce(core, |g, bus| g.mmio_write(at.off, at.size, v, bus));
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
            Card::GeForce(g) => g.irq(),
        }
    }

    fn ticks(&self) -> bool {
        !matches!(self.card, Card::Std { .. })
    }

    fn tick(&mut self, now: u64, core: &mut Core) {
        let written = self.thread_bus.as_ref().is_some_and(|b| b.any_written());
        match &mut self.card {
            Card::Std { .. } => {}
            Card::Radeon(r) => {
                r.set_time(now);
                if r.wants_poll() || written {
                    self.run(core, |r, bus| r.poll(bus));
                }
            }
            Card::GeForce(g) => {
                g.set_time(now);
                if g.wants_poll() || written || g.any_written() {
                    self.run_geforce(core, |g, bus| g.poll(bus));
                }
            }
        }
    }

    fn next_event_ns(&self, now: u64, _core: &Core) -> Option<u64> {
        match &self.card {
            Card::Std { .. } => None,
            Card::Radeon(r) => r.next_irq_ns().map(|t| t.saturating_sub(now)),
            Card::GeForce(g) => g.next_event_ns().map(|t| t.saturating_sub(now)),
        }
    }

    fn reset(&mut self, core: &mut Core) {
        match &mut self.card {
            Card::Std { .. } => {}
            Card::Radeon(r) => r.reset(),
            Card::GeForce(g) => {
                g.reset();
                if g.is_nv2a() {
                    self.follow_bars(core);
                }
            }
        }
    }

    fn settle(&mut self, core: &mut Core) {
        match self.card {
            Card::Std { .. } => {}
            Card::Radeon(_) => self.run(core, |r, bus| r.finish(bus)),
            Card::GeForce(_) => self.run_geforce(core, |g, bus| g.finish(bus)),
        }
    }

    fn schema(&self) -> u64 {
        match self.card {
            Card::Std { .. } => vga::Vga::SCHEMA,
            Card::Radeon(_) => radeon::Card::SCHEMA,
            Card::GeForce(_) => geforce::Card::SCHEMA,
        }
    }

    fn save(&mut self, w: &mut Writer) {
        match &self.card {
            Card::Std { vga, .. } => w.put(vga.as_ref()),
            Card::Radeon(r) => w.put(r.as_ref()),
            Card::GeForce(g) => w.put(g.as_ref()),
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
            Card::GeForce(card) => r.get(card.as_mut()),
        }
    }

    fn loaded(&mut self, core: &mut Core) {
        self.follow_bars(core);
    }
}
