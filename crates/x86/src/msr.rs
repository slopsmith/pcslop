//! Model-specific registers that keep what is written to them, with nothing
//! acting on it: the MTRRs, machine check banks, performance counters, the
//! P6's L2 cache interface and the Pentium 4's thermal monitor.

use crate::cpuid::Model;

const EBL_CR_POWERON: u32 = 0x2a;
const MTRR_CAP: u32 = 0xfe;
/// Eight variable ranges, fixed ranges and write-combining.
const MTRR_CAP_VALUE: u64 = 0x508;
const BBL_CR_CTL: u32 = 0x119;
/// BBL_CR_CTL: the processor serial number is off until the next reset.
const PSN_OFF: u64 = 1 << 21;
const MCG_CAP: u32 = 0x179;
/// EBL_CR_POWERON on a P6: the bus ratio and frequency, which the board straps.
const STRAPS: u64 = 0x0bcc_0000;

/// First and last register of each block, by who has it.
const EVERY_MODEL: &[(u32, u32)] = &[(0x200, 0x20f), (0x250, 0x250), (0x258, 0x259), (0x268, 0x26f), (0x2ff, 0x2ff)];
const PENTIUM4: &[(u32, u32)] = &[(EBL_CR_POWERON, EBL_CR_POWERON), (0x19a, 0x19b)];
const P6: &[(u32, u32)] = &[
    (EBL_CR_POWERON, EBL_CR_POWERON),
    (0x88, 0x8a),
    (0xc1, 0xc2),
    (0x116, 0x11b),
    (0x11e, 0x11e),
    (0x17a, 0x17b),
    (0x186, 0x187),
    (0x1e0, 0x1e0),
    (0x400, 0x413),
];

const STORED: usize = 80;

fn slot(model: Model, msr: u32) -> Option<usize> {
    let own = match model {
        Model::Pentium4 | Model::Pentium4Fsb400 => PENTIUM4,
        Model::PentiumII | Model::PentiumIII => P6,
        Model::Core2 => &[],
    };
    let mut at = 0;
    for &(first, last) in EVERY_MODEL.iter().chain(own) {
        if (first..=last).contains(&msr) {
            return Some(at + (msr - first) as usize);
        }
        at += (last - first + 1) as usize;
    }
    None
}

#[derive(Clone, Debug, snapshot::Snap)]
pub struct Msrs([u64; STORED]);

impl Default for Msrs {
    fn default() -> Msrs {
        Msrs([0; STORED])
    }
}

impl Msrs {
    pub fn read(&self, model: Model, msr: u32) -> Option<u64> {
        match msr {
            MTRR_CAP => Some(MTRR_CAP_VALUE),
            MCG_CAP => Some(model.mcg_cap()),
            _ => {
                let v = self.0[slot(model, msr)?];
                Some(if msr == EBL_CR_POWERON { v & !STRAPS | model.bus_straps() } else { v })
            }
        }
    }

    /// False for a register the model does not have, or one that cannot be written.
    pub fn write(&mut self, model: Model, msr: u32, v: u64) -> bool {
        let slot = slot(model, msr);
        if let Some(i) = slot {
            self.0[i] = v;
        }
        slot.is_some()
    }

    pub fn serial_number_off(&self, model: Model) -> bool {
        self.read(model, BBL_CR_CTL).is_some_and(|v| v & PSN_OFF != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_register_of_every_model_has_its_own_place() {
        for model in [Model::Pentium4, Model::Pentium4Fsb400, Model::PentiumII, Model::PentiumIII, Model::Core2] {
            let slots: Vec<usize> = (0..0x1000).filter_map(|m| slot(model, m)).collect();
            let mut unique = slots.clone();
            unique.sort_unstable();
            unique.dedup();
            assert_eq!(unique.len(), slots.len());
            assert!(unique.last().is_some_and(|&s| s < STORED), "{model:?}");
        }
    }

    #[test]
    fn the_strapped_bus_ratio_survives_writes() {
        let mut m = Msrs::default();
        assert!(m.write(Model::PentiumIII, EBL_CR_POWERON, u64::MAX));
        let v = m.read(Model::PentiumIII, EBL_CR_POWERON).unwrap();
        assert_eq!(v & STRAPS, Model::PentiumIII.bus_straps());
        assert_ne!(v & !STRAPS, 0);
    }

    #[test]
    fn a_model_has_only_its_own_registers() {
        let mut m = Msrs::default();
        assert!(!m.write(Model::Pentium4, 0x11e, 0));
        assert_eq!(m.read(Model::PentiumII, 0x19a), None);
        assert!(m.write(Model::Pentium4, 0x200, 6));
        assert_eq!(m.read(Model::Pentium4, 0x200), Some(6));
    }
}
