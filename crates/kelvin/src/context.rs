//! The state of one channel's Kelvin object.

use crate::Flip;
use crate::methods::METHODS;

/// All drawing state, as PGRAPH keeps it in a channel's context.
#[derive(snapshot::Snap)]
pub struct Context {
    /// The last data of each method, by method number divided by 4.
    pub(crate) regs: Vec<u32>,
    pub flip: Flip,
}

impl Default for Context {
    fn default() -> Self {
        Context { regs: vec![0; METHODS], flip: Flip::default() }
    }
}
