/// The CPU's view of the outside world: physical memory, I/O ports and the
/// interrupt line.
pub trait Bus {
    fn read8(&mut self, addr: u32) -> u8;
    fn write8(&mut self, addr: u32, value: u8);

    fn read16(&mut self, addr: u32) -> u16 {
        u16::from_le_bytes([self.read8(addr), self.read8(addr.wrapping_add(1))])
    }

    fn read32(&mut self, addr: u32) -> u32 {
        u32::from_le_bytes([self.read8(addr), self.read8(addr.wrapping_add(1)), self.read8(addr.wrapping_add(2)), self.read8(addr.wrapping_add(3))])
    }

    fn write16(&mut self, addr: u32, value: u16) {
        let b = value.to_le_bytes();
        self.write8(addr, b[0]);
        self.write8(addr.wrapping_add(1), b[1]);
    }

    fn write32(&mut self, addr: u32, value: u32) {
        let b = value.to_le_bytes();
        for (i, byte) in b.into_iter().enumerate() {
            self.write8(addr.wrapping_add(i as u32), byte);
        }
    }

    /// `size` is 1, 2 or 4 bytes.
    fn io_read(&mut self, port: u16, size: u8) -> u32;
    fn io_write(&mut self, port: u16, size: u8, value: u32);

    /// True while the interrupt controller asserts INTR.
    fn intr(&mut self) -> bool {
        false
    }

    /// Runs an interrupt-acknowledge cycle and returns the vector.
    fn inta(&mut self) -> u8 {
        0
    }

    /// Reads an MSR that lives outside the CPU core, such as IA32_APIC_BASE.
    fn rdmsr(&mut self, _msr: u32) -> Option<u64> {
        None
    }

    /// Writes an MSR that lives outside the CPU core. False if there is none.
    fn wrmsr(&mut self, _msr: u32, _value: u64) -> bool {
        false
    }

    /// Whether CPUID should report a local APIC.
    fn apic_present(&self) -> bool {
        false
    }

    /// Physical page of the local APIC registers while the APIC is enabled.
    fn apic_page(&self) -> Option<u32> {
        None
    }

    fn apic_tpr(&self) -> u8 {
        0
    }

    /// Sets the APIC TPR without an MMIO access, for a JIT that serves TPR
    /// accesses itself.
    fn set_apic_tpr(&mut self, _tpr: u8) {}

    /// The priority class of the highest interrupt request that only the TPR
    /// holds back, or 0: a TPR below it in class lets the request through.
    fn tpr_threshold(&self) -> u8 {
        0
    }

    /// Asks the bus to report writes to the physical page containing `addr`,
    /// because translated code was made from it.
    fn watch_code_page(&mut self, _addr: u32) {}

    /// Returns (and forgets) the watched pages written since the last call.
    fn take_written_code_pages(&mut self) -> Vec<u32> {
        Vec::new()
    }

    /// The RAM page that a chipset's graphics aperture maps the physical
    /// address `addr` to, when that translation may be cached until
    /// `aperture_epoch` changes. None leaves `addr` to the read and write
    /// methods.
    fn aperture_page(&mut self, _addr: u32) -> Option<u32> {
        None
    }

    /// Changes whenever translations from `aperture_page` may have gone stale.
    fn aperture_epoch(&self) -> u64 {
        0
    }

    /// Takes a pending SMI request.
    fn take_smi(&mut self) -> bool {
        false
    }

    /// Tells the chipset whether the CPU runs in SMM, which decides where
    /// SMRAM accesses go.
    fn set_smm(&mut self, _smm: bool) {}

    /// Whether address line 20 is enabled; when it is not, the read and
    /// write methods wrap physical addresses at 1 MiB.
    fn a20(&self) -> bool {
        true
    }
}
