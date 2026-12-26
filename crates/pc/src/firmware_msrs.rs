//! MSRs that a Pentium 4 board's firmware programs and the CPU core does not
//! model: the microcode update trigger, EBL_CR_POWERON, the MTRRs and the
//! thermal monitor. They keep what is written, and nothing acts on them.

use std::collections::BTreeMap;

const MTRR_CAP: u32 = 0xfe;
/// Eight variable ranges, fixed ranges and write-combining.
const MTRR_CAP_VALUE: u64 = 0x508;

#[derive(Default)]
pub(crate) struct FirmwareMsrs(BTreeMap<u32, u64>);

fn known(msr: u32) -> bool {
    matches!(msr, 0x2a | 0x79 | MTRR_CAP | 0x19a..=0x19b | 0x200..=0x20f | 0x250 | 0x258 | 0x259 | 0x268..=0x26f | 0x2ff)
}

impl FirmwareMsrs {
    pub fn read(&self, msr: u32) -> Option<u64> {
        known(msr).then(|| if msr == MTRR_CAP { MTRR_CAP_VALUE } else { self.0.get(&msr).copied().unwrap_or(0) })
    }

    pub fn write(&mut self, msr: u32, v: u64) -> bool {
        if known(msr) && msr != MTRR_CAP {
            self.0.insert(msr, v);
        }
        known(msr)
    }

    pub fn reset(&mut self) {
        self.0.clear();
    }

    pub fn values(&self) -> Vec<(u32, u64)> {
        self.0.iter().map(|(&k, &v)| (k, v)).collect()
    }

    pub fn set_values(&mut self, values: Vec<(u32, u64)>) {
        self.0 = values.into_iter().collect();
    }
}
