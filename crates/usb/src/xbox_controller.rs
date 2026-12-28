//! An Xbox controller as the console sees it: a hub with the gamepad on its
//! first port and a slot for a memory unit on each of the other two.

use std::path::Path;

use snapshot::{Reader, Result, Snap, Writer};

use crate::{Gamepad, Hub, MemoryUnit, Pid, Reply, UsbDevice};

pub const SLOTS: usize = 2;
const GAMEPAD_PORT: usize = 0;
const FIRST_SLOT: usize = 1;

pub struct XboxController {
    hub: Hub,
}

impl Default for XboxController {
    fn default() -> XboxController {
        let mut hub = Hub::default();
        hub.attach(GAMEPAD_PORT, Box::new(Gamepad::default()));
        XboxController { hub }
    }
}

impl XboxController {
    pub fn gamepad(&self) -> &Gamepad {
        self.hub.device(GAMEPAD_PORT).expect("the gamepad is soldered in")
    }

    pub fn gamepad_mut(&mut self) -> &mut Gamepad {
        self.hub.device_mut(GAMEPAD_PORT).expect("the gamepad is soldered in")
    }

    /// Puts `unit` in `slot` (0-based) in place of what is there, or takes that out.
    pub fn insert(&mut self, slot: usize, unit: Option<MemoryUnit>) {
        self.hub.detach(FIRST_SLOT + slot);
        if let Some(u) = unit {
            self.hub.attach(FIRST_SLOT + slot, Box::new(u));
        }
    }

    pub fn memory_unit(&self, slot: usize) -> Option<&MemoryUnit> {
        self.hub.device(FIRST_SLOT + slot)
    }
}

impl UsbDevice for XboxController {
    fn reset(&mut self) {
        self.hub.reset();
    }

    fn address(&self) -> u8 {
        self.hub.address()
    }

    fn transact(&mut self, pid: Pid, ep: u8, buf: &mut [u8]) -> Reply {
        self.hub.transact(pid, ep, buf)
    }

    fn downstream(&mut self, addr: u8) -> Option<&mut dyn UsbDevice> {
        self.hub.downstream(addr)
    }

    fn start_frame(&mut self, frame: u64) {
        self.hub.start_frame(frame);
    }

    fn take_wakeup(&mut self) -> bool {
        self.hub.take_wakeup()
    }
}

/// A memory unit whose file is gone by the time of loading was pulled out.
impl Snap for XboxController {
    const SCHEMA: u64 = snapshot::mix(Hub::SCHEMA, &[Gamepad::SCHEMA, MemoryUnit::SCHEMA, SLOTS as u64]);

    fn save(&self, w: &mut Writer) {
        for slot in 0..SLOTS {
            let unit = self.memory_unit(slot);
            w.put(&unit.map(|u| u.path().to_string_lossy().into_owned()));
            let mut state = Writer::new();
            if let Some(u) = unit {
                u.save(&mut state);
            }
            w.blob(&state.buf);
        }
        w.put(&self.hub);
        w.put(self.gamepad());
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        let mut lost = Vec::new();
        for slot in 0..SLOTS {
            let mut path: Option<String> = None;
            r.get(&mut path)?;
            let state = r.blob()?;
            self.insert(slot, None);
            let Some(path) = path else { continue };
            match MemoryUnit::reopen(Path::new(&path)) {
                Ok(mut u) => {
                    u.load(&mut Reader::new(state))?;
                    self.insert(slot, Some(u));
                }
                Err(_) => lost.push(slot),
            }
        }
        r.get(&mut self.hub)?;
        for slot in lost {
            self.hub.pull(FIRST_SLOT + slot);
        }
        r.get(self.gamepad_mut())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GamepadState;
    use crate::at_address;
    use crate::control::request;

    fn enumerate(c: &mut XboxController, port: u16, addr: u16) {
        request(c, 0x23, 3, 4, port, &mut []).unwrap();
        let d = at_address(c, 0).unwrap();
        request(d, 0x00, 5, addr, 0, &mut []).unwrap();
        request(d, 0x00, 9, 1, 0, &mut []).unwrap();
    }

    fn enumerated() -> XboxController {
        let mut c = XboxController::default();
        request(&mut c, 0x00, 5, 1, 0, &mut []).unwrap();
        request(&mut c, 0x00, 9, 1, 0, &mut []).unwrap();
        enumerate(&mut c, 1, 2);
        c
    }

    fn port_status(c: &mut XboxController, port: u16) -> [u8; 4] {
        let mut s = [0; 4];
        request(c, 0xa3, 0, 0, port, &mut s).unwrap();
        s
    }

    #[test]
    fn the_gamepad_reports_through_the_hub() {
        let mut c = enumerated();
        c.gamepad_mut().input(GamepadState { buttons: 1, ..Default::default() });
        let mut r = [0; 32];
        assert_eq!(at_address(&mut c, 2).unwrap().transact(Pid::In, 1, &mut r), Reply::Ack(20));
        assert_eq!(r[2], 1);
    }

    #[test]
    fn a_loaded_controller_goes_on_with_its_memory_unit_or_without_a_lost_one() {
        let path = std::env::temp_dir().join(format!("pcslop-mu-snap-{}.img", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut c = enumerated();
        c.insert(1, Some(MemoryUnit::open(&path).unwrap()));
        enumerate(&mut c, 3, 7);
        let mut w = Writer::new();
        w.put(&c);
        let load = || {
            let mut c = XboxController::default();
            c.load(&mut Reader::new(&w.buf)).unwrap();
            c
        };
        let mut same = load();
        assert_eq!(at_address(&mut same, 7).map(|d| d.address()), Some(7));
        assert_eq!(port_status(&mut same, 3), port_status(&mut c, 3));
        drop(same);
        std::fs::remove_file(&path).unwrap();
        let mut without = load();
        assert!(at_address(&mut without, 7).is_none() && at_address(&mut without, 2).is_some());
        let [low, high, change, _] = port_status(&mut without, 3);
        assert_eq!((low, high, change & 1), (0, 1, 1), "nothing there, and that is news");
        assert!(!path.exists(), "loading makes no new one");
    }
}
