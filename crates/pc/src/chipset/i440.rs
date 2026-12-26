//! The host bridges of the 440FX and the 440BX. Their PAM registers have
//! the same layout.

use crate::agp::Aperture;
use crate::core::{Core, Shadow};
use crate::device::Device;
use crate::pci::{self, PAM0, bx};

const PAM_REGISTERS: usize = 7;

pub(crate) struct HostBridge {
    function: usize,
    agp: bool,
    /// The AGP card that power-on leaves enabled, as a 440BX board's firmware would.
    agp_card: Option<usize>,
}

impl HostBridge {
    pub fn i440fx(function: usize) -> HostBridge {
        HostBridge { function, agp: false, agp_card: None }
    }

    pub fn i440bx(function: usize) -> HostBridge {
        HostBridge { function, agp: true, agp_card: None }
    }

    /// Has the bridge set up AGP with the card at PCI function `card`, now and after each reset.
    pub fn enable_agp_with(&mut self, card: usize, core: &mut Core) {
        self.agp_card = Some(card);
        self.enable_agp(core);
    }

    fn enable_agp(&self, core: &mut Core) {
        if let Some(card) = self.agp_card {
            let (host, card) = core.pci.cfg_pair_mut(self.function, card);
            pci::enable_agp(host, card);
        }
    }

    fn follow_registers(&self, core: &mut Core) {
        let host = core.pci.cfg(self.function);
        let shadow = |bits: u8| Shadow { read_ram: bits & 1 != 0, write_ram: bits & 2 != 0 };
        let shadow = std::array::from_fn(|chunk| match chunk {
            12.. => shadow(host.data[PAM0] >> 4),
            c => shadow(host.data[PAM0 + 1 + c / 2] >> (4 * (c & 1))),
        });
        if self.agp {
            // The 82443BX caches GATT entries in its GTLB and only rereads them once
            // software clears AGPCTRL.GTLB_EN (datasheet 3.3.34). Linux's intel-agp
            // does that after every GATT update (intel_tlbflush), so translations
            // stay valid until the next host bridge configuration write, and while
            // the GTLB is off nothing may be cached at all.
            let gtlb = host.read(bx::AGPCTRL, 4) & bx::GTLB_ENABLE != 0;
            let attbase = host.read(bx::ATTBASE, 4) & !0xfff;
            core.aperture = pci::i440bx_aperture(host).map(|(base, size)| Aperture { base, size, attbase });
            core.gtlb = gtlb;
            core.gtlb_epoch += 1;
        }
        core.shadow = shadow;
    }
}

impl Device for HostBridge {
    fn name(&self) -> &'static str {
        "host bridge"
    }

    fn config_written(&mut self, core: &mut Core) {
        if self.agp {
            pci::i440bx_update(core.pci.cfg_mut(self.function));
        }
        self.follow_registers(core);
    }

    fn reset(&mut self, core: &mut Core) {
        core.pci.cfg_mut(self.function).data[PAM0..PAM0 + PAM_REGISTERS].fill(0);
        self.enable_agp(core);
        self.follow_registers(core);
    }

    fn loaded(&mut self, core: &mut Core) {
        self.follow_registers(core);
    }
}
