/// Where a CPU that decides this by itself sends accesses to
/// 0xA0000..0x100000, with a bit for each 4 KiB page from the lowest up.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Routing {
    /// Reads reach RAM instead of the bus.
    pub read_ram: u128,
    pub write_ram: u128,
}

/// What the CPU itself decides about memory below 1 MiB.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct LegacyMemory {
    /// None leaves the choice to the chipset.
    pub routing: Option<Routing>,
    /// 0xA0000..0xC0000 is RAM in SMM and the bus outside it.
    pub smram: bool,
}

/// The CPU's view of the outside world: physical memory, I/O ports and the
/// interrupt line.
pub trait Bus {
    fn read8(&mut self, addr: u32) -> u8;
    fn write8(&mut self, addr: u32, value: u8);

    /// The 16 bytes at `addr` if all of them are plain RAM, for fetching code.
    fn code_bytes(&mut self, _addr: u32) -> Option<u128> {
        None
    }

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

    fn read64(&mut self, addr: u32) -> u64 {
        self.read32(addr) as u64 | (self.read32(addr.wrapping_add(4)) as u64) << 32
    }

    fn write64(&mut self, addr: u32, value: u64) {
        self.write32(addr, value as u32);
        self.write32(addr.wrapping_add(4), (value >> 32) as u32);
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

    /// Whether the local APIC has no interrupt requested or in service, so
    /// that all of IRR and ISR reads as zero.
    fn apic_quiet(&self) -> bool {
        false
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

    /// Copies into `out` what the next `size`-byte reads of `port` give, as far
    /// as they do nothing but move on through the data, and returns the
    /// length. Whoever hands that out calls `port_data_taken` afterwards.
    fn port_data(&mut self, _port: u16, _size: u8, _out: &mut [u8]) -> usize {
        0
    }

    fn port_data_taken(&mut self, _port: u16, _size: u8, _bytes: usize) {}

    /// An instruction took real time, which the devices may have to catch up with.
    fn time_passed(&mut self) {}

    /// Whether an SMI waits for this CPU.
    fn smi_due(&self) -> bool {
        false
    }

    /// Takes a pending SMI request.
    fn take_smi(&mut self) -> bool {
        false
    }

    /// Tells the chipset whether the CPU runs in SMM, which decides where
    /// SMRAM accesses go.
    fn set_smm(&mut self, _smm: bool) {}

    /// Tells the bus what the CPU's own registers say about memory below 1 MiB.
    fn set_legacy_memory(&mut self, _m: LegacyMemory) {}

    /// Whether RAM and ROM traded places since the last call, so that a JIT
    /// has to map them again.
    fn take_remapped(&mut self) -> bool {
        false
    }

    /// Whether physical addresses reach RAM where a JIT maps it. While they
    /// do not, all code has to run in the interpreter.
    fn ram_in_place(&self) -> bool {
        true
    }

    /// Whether address line 20 is enabled; when it is not, the read and
    /// write methods wrap physical addresses at 1 MiB.
    fn a20(&self) -> bool {
        true
    }

    /// Lets the other CPUs on this bus use it while this one runs translated
    /// code, until `acquire`.
    fn release(&mut self) {}

    fn acquire(&mut self) {}

    /// Waits until the device at `addr` takes an access. Other CPUs may use
    /// the bus in the meantime.
    fn wait_for_device(&mut self, _addr: u32, _write: bool) {}

    /// Keeps the other CPUs from memory until this one releases the bus, for a
    /// LOCKed instruction.
    fn lock(&mut self) {}

    /// Writes `new` to `addr`, which held `old` when the caller read it. False
    /// if another CPU changed it since then.
    fn replace32(&mut self, addr: u32, _old: u32, new: u32) -> bool {
        self.write32(addr, new);
        true
    }
}
