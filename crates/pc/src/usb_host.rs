//! A UHCI controller as a PCI function, with what is plugged into its ports.

use snapshot::{Error, Reader, Result, Snap, Writer};

use crate::core::{Core, RamDma};
use crate::device::{Claims, Device, Io};
use crate::pci_bus::PciBus;

const BAR: usize = 4;
const TABLET_PORT: usize = 0;
const KEYBOARD_PORT: usize = 1;

pub(crate) struct UsbHost {
    uhci: usb::Uhci,
    function: usize,
}

impl UsbHost {
    /// A controller with a tablet on its first port and, on request, a keyboard on its second.
    pub fn new(function: usize, keyboard: bool) -> UsbHost {
        let mut uhci = usb::Uhci::new();
        uhci.attach(TABLET_PORT, Box::new(usb::Tablet::new()));
        if keyboard {
            uhci.attach(KEYBOARD_PORT, Box::new(usb::Keyboard::new()));
        }
        UsbHost { uhci, function }
    }

    /// Presses or releases a key if the guest polls a USB keyboard.
    pub fn key(&mut self, code: u16, pressed: bool) -> bool {
        if !self.uhci.running() {
            return false;
        }
        match self.uhci.device_mut::<usb::Keyboard>(KEYBOARD_PORT).filter(|k| k.in_use()) {
            Some(k) => {
                k.key(code, pressed);
                true
            }
            None => false,
        }
    }

    pub fn tablet(&mut self, x: u16, y: u16, buttons: u8, wheel: i32) {
        if let Some(t) = self.uhci.device_mut::<usb::Tablet>(TABLET_PORT) {
            t.input(x, y, buttons, wheel);
        }
    }

    pub fn tablet_in_use(&self) -> bool {
        self.uhci.running() && self.uhci.device::<usb::Tablet>(TABLET_PORT).is_some_and(|t| t.in_use())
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
        "UHCI"
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        c.io_bar(pci, self.function, BAR);
    }

    fn io_read(&mut self, at: Io, _core: &mut Core) -> Option<u32> {
        Some(self.uhci.read(at.off, at.size))
    }

    fn io_write(&mut self, at: Io, v: u32, core: &mut Core) -> bool {
        self.uhci.write(at.off, at.size, v, core.now_ns());
        core.irq.pci_changed = true;
        true
    }

    fn intx(&self) -> bool {
        self.uhci.irq()
    }

    fn ticks(&self) -> bool {
        true
    }

    fn tick(&mut self, now: u64, core: &mut Core) {
        if core.pci.cfg(self.function).bus_master() {
            self.uhci.run(now, &mut RamDma(&mut core.mem));
        }
    }

    fn next_event_ns(&self, now: u64, _core: &Core) -> Option<u64> {
        self.uhci.next_frame_ns().map(|t| t.saturating_sub(now))
    }

    fn reset(&mut self, _core: &mut Core) {
        self.uhci.reset();
    }

    fn schema(&self) -> u64 {
        snapshot::mix(usb::Uhci::SCHEMA, &[usb::Tablet::SCHEMA, usb::Keyboard::SCHEMA])
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(&self.uhci);
        save_plugged(w, self.uhci.device::<usb::Tablet>(TABLET_PORT));
        save_plugged(w, self.uhci.device::<usb::Keyboard>(KEYBOARD_PORT));
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(&mut self.uhci)?;
        load_plugged(r, self.uhci.device_mut::<usb::Tablet>(TABLET_PORT), "USB tablet")?;
        load_plugged(r, self.uhci.device_mut::<usb::Keyboard>(KEYBOARD_PORT), "USB keyboard")
    }
}
