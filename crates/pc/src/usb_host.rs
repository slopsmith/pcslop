//! A UHCI or OHCI controller as a PCI function, with what is plugged into its ports.

use snapshot::{Error, Reader, Result, Snap, Writer};

use crate::core::{Core, RamDma};
use crate::device::{Claims, Device, Io, Mmio, floating};
use crate::pci::ConfigSpace;
use crate::pci_bus::PciBus;

const UHCI_BAR: usize = 4;
const OHCI_BAR: usize = 0;
const TABLET_PORT: usize = 0;
const KEYBOARD_PORT: usize = 1;
const IR_RECEIVER_PORT: usize = 0;

/// The ICH's USB legacy support register, through which firmware takes the
/// controller's interrupts as SMIs.
mod legkey {
    pub const REG: usize = 0xc0;
    pub const SMI_ENABLE: u32 = 1 << 4;
    pub const BY_USB: u32 = 1 << 12;
    pub const PIRQ_ENABLE: u32 = 1 << 13;
    pub const WRITABLE: u32 = 0x20bf;
}

enum Controller {
    Uhci(usb::Uhci),
    Ohci(usb::Ohci),
}

/// Runs the same code on either controller.
macro_rules! either {
    ($c:expr, $h:ident => $e:expr) => {
        match $c {
            Controller::Uhci($h) => $e,
            Controller::Ohci($h) => $e,
        }
    };
}

pub(crate) struct UsbHost {
    controller: Controller,
    function: usize,
    /// The controller has the legacy support register.
    legacy_support: bool,
    /// Its interrupts reach INTx.
    pirq: bool,
    /// Where the parallel cable is plugged in.
    cable_port: Option<usize>,
}

impl UsbHost {
    /// A UHCI controller with a tablet on its first port and, on request, a keyboard on its second.
    pub fn new(function: usize, keyboard: bool) -> UsbHost {
        UsbHost::with(Controller::Uhci(usb::Uhci::new()), function).plug_in(keyboard)
    }

    /// A UHCI controller with nothing plugged in.
    pub fn empty(function: usize) -> UsbHost {
        UsbHost::with(Controller::Uhci(usb::Uhci::new()), function)
    }

    /// An OHCI controller with nothing plugged in.
    pub fn empty_ohci(function: usize) -> UsbHost {
        UsbHost::with(Controller::Ohci(usb::Ohci::new()), function)
    }

    /// Like `new`, with an OHCI controller.
    pub fn ohci(function: usize, keyboard: bool) -> UsbHost {
        UsbHost::with(Controller::Ohci(usb::Ohci::new()), function).plug_in(keyboard)
    }

    fn with(controller: Controller, function: usize) -> UsbHost {
        UsbHost { controller, function, legacy_support: false, pirq: true, cable_port: None }
    }

    fn plug_in(mut self, keyboard: bool) -> UsbHost {
        either!(&mut self.controller, c => {
            c.attach(TABLET_PORT, Box::new(usb::Tablet::new()));
            if keyboard {
                c.attach(KEYBOARD_PORT, Box::new(usb::Keyboard::new()));
            }
        });
        self
    }

    pub fn with_ir_receiver(mut self) -> UsbHost {
        either!(&mut self.controller, c => c.attach(IR_RECEIVER_PORT, Box::new(usb::IrReceiver::default())));
        self
    }

    /// Connects `peripheral` through a USB to parallel cable. Returns false if every port is taken.
    pub fn plug_parallel(&mut self, peripheral: Box<dyn parallel::Peripheral>) -> bool {
        let Some(port) = either!(&self.controller, c => c.free_port()) else { return false };
        either!(&mut self.controller, c => c.attach(port, Box::new(usb::ParallelCable::new(peripheral))));
        self.cable_port = Some(port);
        true
    }

    fn cable(&mut self) -> Option<&mut usb::ParallelCable> {
        self.device_mut(self.cable_port?)
    }

    fn irq(&self) -> bool {
        either!(&self.controller, c => c.irq())
    }

    fn running(&self) -> bool {
        either!(&self.controller, c => c.running())
    }

    fn device<T: usb::UsbDevice>(&self, port: usize) -> Option<&T> {
        either!(&self.controller, c => c.device(port))
    }

    fn device_mut<T: usb::UsbDevice>(&mut self, port: usize) -> Option<&mut T> {
        either!(&mut self.controller, c => c.device_mut(port))
    }

    fn request_smi(&self, on: bool, core: &mut Core) {
        let bit = 1 << self.function;
        core.usb_smi = core.usb_smi & !bit | if on { bit } else { 0 };
    }

    pub fn with_legacy_support(mut self) -> UsbHost {
        self.legacy_support = true;
        self
    }

    pub fn add_legacy_support(c: &mut ConfigSpace) {
        c.set16(legkey::REG, legkey::PIRQ_ENABLE as u16);
        c.set_mask32(legkey::REG, legkey::WRITABLE);
    }

    /// Sends the interrupt where the legacy support register says.
    fn route_irq(&mut self, core: &mut Core) {
        core.irq.pci_changed = true;
        if let Controller::Ohci(c) = &self.controller {
            return self.request_smi(c.smi(), core);
        }
        if !self.legacy_support {
            return;
        }
        let irq = self.irq();
        let c = core.pci.cfg_mut(self.function);
        let v = c.read(legkey::REG, 2);
        self.pirq = v & legkey::PIRQ_ENABLE != 0;
        c.set16(legkey::REG, (if irq { v | legkey::BY_USB } else { v & !legkey::BY_USB }) as u16);
        self.request_smi(irq && v & legkey::SMI_ENABLE != 0, core);
    }

    /// Presses or releases a key on the USB keyboard if the guest polls it or it is
    /// the `only` keyboard, and returns whether it took the key.
    pub fn key(&mut self, code: u16, pressed: bool, only: bool) -> bool {
        let running = self.running();
        let Some(k) = self.device_mut::<usb::Keyboard>(KEYBOARD_PORT) else { return false };
        let takes = only || running && k.in_use();
        if takes || !pressed {
            k.key(code, pressed);
        }
        takes
    }

    pub fn tablet(&mut self, x: u16, y: u16, buttons: u8, wheel: i32) {
        if let Some(t) = self.device_mut::<usb::Tablet>(TABLET_PORT) {
            t.input(x, y, buttons, wheel);
        }
    }

    pub fn tablet_in_use(&self) -> bool {
        self.running() && self.device::<usb::Tablet>(TABLET_PORT).is_some_and(|t| t.in_use())
    }
}

fn save_plugged<T: Snap>(w: &mut Writer, dev: Option<&T>) {
    w.put(&dev.is_some());
    if let Some(d) = dev {
        w.put(d);
    }
}

fn load_plugged<T: Snap>(r: &mut Reader<'_>, dev: Option<&mut T>, what: &str) -> Result<()> {
    let mut saved = false;
    r.get(&mut saved)?;
    match dev {
        Some(d) if saved => r.get(d),
        None if !saved => Ok(()),
        _ => Err(Error::new(format!("the snapshot and this machine do not both have a {what}"))),
    }
}

impl Device for UsbHost {
    fn name(&self) -> &'static str {
        match self.controller {
            Controller::Uhci(_) => "UHCI",
            Controller::Ohci(_) => "OHCI",
        }
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        match self.controller {
            Controller::Uhci(_) => c.io_bar(pci, self.function, UHCI_BAR),
            Controller::Ohci(_) => c.mem_bar(pci, self.function, OHCI_BAR),
        }
    }

    fn io_read(&mut self, at: Io, _core: &mut Core) -> Option<u32> {
        match &self.controller {
            Controller::Uhci(c) => Some(c.read(at.off, at.size)),
            Controller::Ohci(_) => None,
        }
    }

    fn io_write(&mut self, at: Io, v: u32, core: &mut Core) -> bool {
        if let Controller::Uhci(c) = &mut self.controller {
            c.write(at.off, at.size, v, core.now_ns());
        }
        self.route_irq(core);
        true
    }

    fn mmio_read(&mut self, at: Mmio, core: &mut Core) -> u32 {
        match &self.controller {
            Controller::Uhci(_) => floating(at.size),
            Controller::Ohci(c) => c.read(at.off & !3, core.now_ns()) >> (8 * (at.off & 3)) & floating(at.size),
        }
    }

    fn mmio_write(&mut self, at: Mmio, v: u32, core: &mut Core) {
        if let Controller::Ohci(c) = &mut self.controller
            && at.size == 4
        {
            c.write(at.off, v, core.now_ns());
        }
        self.route_irq(core);
    }

    fn intx(&self) -> bool {
        self.pirq && self.irq()
    }

    fn config_written(&mut self, core: &mut Core) {
        self.route_irq(core);
    }

    fn loaded(&mut self, core: &mut Core) {
        self.route_irq(core);
    }

    fn ticks(&self) -> bool {
        true
    }

    fn tick(&mut self, now: u64, core: &mut Core) {
        if let Some(c) = self.cable() {
            c.tick(now);
        }
        if core.pci.cfg(self.function).bus_master() {
            let irq = self.irq();
            either!(&mut self.controller, c => c.run(now, &mut RamDma(&mut core.mem)));
            let routed = self.legacy_support || matches!(self.controller, Controller::Ohci(_));
            if routed && self.irq() != irq {
                self.route_irq(core);
            }
        }
    }

    fn next_event_ns(&self, now: u64, _core: &Core) -> Option<u64> {
        either!(&self.controller, c => c.next_frame_ns()).map(|t| t.saturating_sub(now))
    }

    fn reset(&mut self, _core: &mut Core) {
        either!(&mut self.controller, c => c.reset());
        self.pirq = true;
    }

    fn schema(&self) -> u64 {
        let host = match self.controller {
            Controller::Uhci(_) => usb::Uhci::SCHEMA,
            Controller::Ohci(_) => usb::Ohci::SCHEMA,
        };
        snapshot::mix(host, &[usb::Tablet::SCHEMA, usb::Keyboard::SCHEMA, usb::IrReceiver::SCHEMA, usb::ParallelCable::SCHEMA])
    }

    fn save(&mut self, w: &mut Writer) {
        either!(&self.controller, c => w.put(c));
        save_plugged(w, self.device::<usb::Tablet>(TABLET_PORT));
        save_plugged(w, self.device::<usb::Keyboard>(KEYBOARD_PORT));
        save_plugged(w, self.device::<usb::IrReceiver>(IR_RECEIVER_PORT));
        save_plugged(w, self.cable().as_deref());
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        either!(&mut self.controller, c => r.get(c))?;
        load_plugged(r, self.device_mut::<usb::Tablet>(TABLET_PORT), "USB tablet")?;
        load_plugged(r, self.device_mut::<usb::Keyboard>(KEYBOARD_PORT), "USB keyboard")?;
        load_plugged(r, self.device_mut::<usb::IrReceiver>(IR_RECEIVER_PORT), "infrared receiver")?;
        load_plugged(r, self.cable(), "USB printer")
    }
}
