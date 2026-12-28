//! A device on a parallel port, seen as bytes: whatever it is plugged into does
//! the strobe, busy and acknowledge lines and the IEEE 1284 modes itself.

use snapshot::{Reader, Result, Writer};

/// The status lines of the connector, true when they mean what they are named after.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Status {
    pub paper_out: bool,
    pub selected: bool,
    pub error: bool,
    /// `write` would take nothing now.
    pub busy: bool,
}

pub trait Peripheral: Send {
    /// Takes bytes from the host and returns how many: fewer than all when it gets busy.
    fn write(&mut self, data: &[u8]) -> usize;

    /// Hands out bytes for the host and returns how many.
    fn read(&mut self, buf: &mut [u8]) -> usize;

    /// Whether `read` has something to hand out.
    fn has_data(&self) -> bool;

    fn status(&self) -> Status;

    /// The IEEE 1284 device ID, without its length bytes.
    fn device_id(&self) -> &str;

    /// The host pulsed nInit.
    fn reset(&mut self);

    /// Called now and then with the machine's clock.
    fn tick(&mut self, now_ns: u64);

    fn schema(&self) -> u64;
    fn save(&self, w: &mut Writer);
    fn load(&mut self, r: &mut Reader<'_>) -> Result<()>;
}
