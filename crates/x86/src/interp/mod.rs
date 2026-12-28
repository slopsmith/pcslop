//! Reference interpreter. It favours clarity over speed: it is the correctness
//! oracle for the JIT and the fallback for rare instructions and modes.

mod alu;
mod mem;
mod ops;
mod simd;
mod string;
mod system;
mod x87;

pub use ops::bad_lock;
pub use simd::three_d_now_op;

use crate::bus::Bus;
use crate::cpu::{Cpu, flags};
use crate::decode::Insn;

pub mod vector {
    pub const DE: u8 = 0;
    pub const DB: u8 = 1;
    pub const NMI: u8 = 2;
    pub const BP: u8 = 3;
    pub const OF: u8 = 4;
    pub const BR: u8 = 5;
    pub const UD: u8 = 6;
    pub const NM: u8 = 7;
    pub const DF: u8 = 8;
    pub const TS: u8 = 10;
    pub const NP: u8 = 11;
    pub const SS: u8 = 12;
    pub const GP: u8 = 13;
    pub const PF: u8 = 14;
    pub const MF: u8 = 16;
    pub const AC: u8 = 17;
    pub const XM: u8 = 19;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exception {
    pub vector: u8,
    pub error: Option<u32>,
}

impl Exception {
    pub const fn new(vector: u8) -> Self {
        Exception { vector, error: None }
    }

    pub const fn with_error(vector: u8, error: u32) -> Self {
        Exception { vector, error: Some(error) }
    }

    fn contributory(&self) -> bool {
        matches!(self.vector, vector::DE | vector::TS | vector::NP | vector::SS | vector::GP)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Trap {
    Fault(Exception),
    Unimplemented(String),
    /// `step_cold` does not run this instruction.
    Left,
}

impl From<Exception> for Trap {
    fn from(e: Exception) -> Self {
        Trap::Fault(e)
    }
}

pub(crate) type Res<T> = Result<T, Trap>;

pub(crate) fn ud<T>() -> Res<T> {
    Err(Exception::new(vector::UD).into())
}

pub(crate) fn gp<T>(error: u32) -> Res<T> {
    Err(Exception::with_error(vector::GP, error).into())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exit {
    /// One instruction (or interrupt delivery) completed.
    Continue,
    /// The CPU is halted and no interrupt is pending.
    Halted,
    /// Triple fault.
    Shutdown,
    /// The interpreter hit something it does not implement yet.
    Unimplemented { eip: u64, what: String },
}

pub(crate) struct Ctx<'a, B: Bus> {
    pub cpu: &'a mut Cpu,
    pub bus: &'a mut B,
    pub insn: Insn,
    /// EIP of the instruction being executed.
    pub start_eip: u64,
    /// What an SMI reports about this instruction's port access.
    pub port_access: u32,
    /// What `step_cold` leaves alone, if this is one.
    pub leave: Option<Leave>,
}

/// The instructions `step_cold` does not run, besides long string operations.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Leave {
    Strings,
    /// Also those that hold up other CPUs.
    Locked,
}

/// Repetitions of a string instruction that `step_cold` still runs.
const SHORT_REP: u64 = 32;

/// Executes one instruction, or delivers one pending interrupt.
pub fn step<B: Bus>(cpu: &mut Cpu, bus: &mut B) -> Exit {
    let mut ctx = Ctx { cpu, bus, insn: Insn::default(), start_eip: 0, port_access: 0, leave: None };
    ctx.step()
}

/// `step` for code that may get translated instead: None, with nothing done,
/// for an instruction that would take much longer here than there.
pub fn step_cold<B: Bus>(cpu: &mut Cpu, bus: &mut B, leave: Leave) -> Option<Exit> {
    let mut ctx = Ctx { cpu, bus, insn: Insn::default(), start_eip: 0, port_access: 0, leave: Some(leave) };
    let e = ctx.step();
    ctx.leave.is_some().then_some(e)
}

/// Executes the instruction at EIP and returns the exception it raises, without
/// delivering it.
pub fn raised_by<B: Bus>(cpu: &mut Cpu, bus: &mut B) -> Option<Exception> {
    let start_eip = cpu.eip;
    let mut ctx = Ctx { cpu, bus, insn: Insn::default(), start_eip, port_access: 0, leave: None };
    match ctx.exec() {
        Err(Trap::Fault(e)) => Some(e),
        _ => None,
    }
}

/// Translates `lin` for an access at the current privilege level, setting the
/// Accessed and Dirty bits as the CPU would. A failed translation sets CR2 and
/// returns the page fault to deliver.
pub fn translate<B: Bus>(cpu: &mut Cpu, bus: &mut B, lin: impl Into<u64>, write: bool) -> Result<u32, Exception> {
    translate_global(cpu, bus, lin, write).map(|(p, _)| p)
}

/// Like `translate`, for the instruction at `lin`.
pub fn translate_code<B: Bus>(cpu: &mut Cpu, bus: &mut B, lin: impl Into<u64>) -> Result<u32, Exception> {
    translate_for(cpu, bus, lin.into(), mem::Access::Fetch).map(|(p, _)| p)
}

/// Like `translate`, also reporting whether the mapping is global.
pub fn translate_global<B: Bus>(cpu: &mut Cpu, bus: &mut B, lin: impl Into<u64>, write: bool) -> Result<(u32, bool), Exception> {
    translate_for(cpu, bus, lin.into(), if write { mem::Access::Write } else { mem::Access::Read })
}

fn translate_for<B: Bus>(cpu: &mut Cpu, bus: &mut B, lin: u64, acc: mem::Access) -> Result<(u32, bool), Exception> {
    let mut ctx = Ctx { cpu, bus, insn: Insn::default(), start_eip: 0, port_access: 0, leave: None };
    let user = ctx.cpu.cpl() == 3;
    match ctx.translate_full(lin, acc, user) {
        Ok((p, perms)) => Ok((p, perms & crate::cpu::tlb_perm::GLOBAL != 0)),
        Err(Trap::Fault(e)) => Err(e),
        Err(Trap::Unimplemented(_) | Trap::Left) => unreachable!("page walks are fully implemented"),
    }
}

/// What follows the STI in the Xbox kernel's idle loop: nop; nop; cli; cmp ebp, [ebp]; je.
pub const XBOX_IDLE_LOOP: [u8; 8] = [0x90, 0x90, 0xfa, 0x3b, 0x6d, 0x00, 0x74, 0x0c];

/// Loads data segment register `seg` with `sel` as MOV would, reading the descriptor.
pub fn load_segment<B: Bus>(cpu: &mut Cpu, bus: &mut B, seg: usize, sel: u16) -> bool {
    let mut ctx = Ctx { cpu, bus, insn: Insn::default(), start_eip: 0, port_access: 0, leave: None };
    ctx.load_seg(seg, sel).is_ok()
}

/// Delivers `e` as a fault raised by the instruction at `cpu.eip`.
pub fn deliver_fault<B: Bus>(cpu: &mut Cpu, bus: &mut B, e: Exception) -> Exit {
    let mut ctx = Ctx { cpu, bus, insn: Insn::default(), start_eip: 0, port_access: 0, leave: None };
    ctx.start_eip = ctx.cpu.eip;
    ctx.deliver(e, Source::Fault)
}

impl<B: Bus> Ctx<'_, B> {
    fn step(&mut self) -> Exit {
        if !self.cpu.smm && self.bus.take_smi() {
            crate::smm::enter(self.cpu, self.bus, 0);
            return Exit::Continue;
        }
        if self.cpu.interrupt_shadow {
            self.cpu.interrupt_shadow = false;
        } else if self.cpu.flag(flags::IF) && self.bus.intr() {
            let vec = self.bus.inta();
            self.cpu.halted = false;
            self.cpu.monitor = None;
            self.start_eip = self.cpu.eip;
            return self.deliver(Exception::new(vec), Source::External);
        }
        if self.cpu.halted {
            let interrupted = self.cpu.monitor.is_some_and(|m| m.masked_interrupts) && self.bus.intr();
            if !interrupted && !self.monitored_line_written() {
                return Exit::Halted;
            }
            self.cpu.halted = false;
            self.cpu.monitor = None;
        }

        self.start_eip = self.cpu.eip;
        if let Some((lo, hi)) = exec_trace() {
            let lin = self.cpu.segs[1].base.wrapping_add(self.cpu.eip);
            if (lo..hi).contains(&lin) {
                let stack: Vec<String> =
                    (0..12).map_while(|i| self.peek(4 * i, 4).ok()).map(|v| format!("{v:08x}")).collect();
                let c = &*self.cpu;
                let [eax, ecx, edx, ebx, esp, ebp, esi, edi, ..] = c.regs;
                eprintln!(
                    "exec {:04x}:{:04x} eax {eax:08x} ebx {ebx:08x} ecx {ecx:08x} edx {edx:08x} esi {esi:08x} edi {edi:08x} ebp {ebp:08x} esp {esp:08x} fl {:04x} stack {}",
                    c.segs[1].selector, c.eip, c.eflags & 0xfff, stack.join(" ")
                );
            }
        }
        if self.cpu.long_mode {
            // RF holds for one instruction; a fault in it sets the flag again.
            self.cpu.eflags &= !flags::RF;
        }
        let single_step = self.cpu.flag(flags::TF);
        match self.exec() {
            Ok(()) => {
                // Port writes raise SMIs, and firmware relies on the handler having run by the next instruction.
                if !self.cpu.smm && self.bus.take_smi() {
                    crate::smm::enter(self.cpu, self.bus, self.port_access);
                    return Exit::Continue;
                }
                // INT clears TF, and with it the trap. SYSCALL and SYSRET go by the flag that they load.
                let single_step = match self.insn.op {
                    0xcc..=0xce | 0xf1 => single_step && self.cpu.flag(flags::TF),
                    0x105 | 0x107 => self.cpu.flag(flags::TF),
                    _ => single_step,
                };
                if single_step {
                    self.cpu.dr[6] |= 1 << 14;
                    return self.deliver(Exception::new(vector::DB), Source::External);
                }
                Exit::Continue
            }
            Err(Trap::Fault(e)) => {
                self.cpu.eip = self.start_eip;
                self.deliver(e, Source::Fault)
            }
            Err(Trap::Unimplemented(what)) => {
                self.cpu.eip = self.start_eip;
                Exit::Unimplemented { eip: self.start_eip, what }
            }
            Err(Trap::Left) => {
                self.cpu.eip = self.start_eip;
                self.leave = None;
                Exit::Continue
            }
        }
    }

    fn line(&mut self, at: u32) -> [u32; 16] {
        std::array::from_fn(|i| self.bus.read32(at + 4 * i as u32))
    }

    fn monitored_line_written(&mut self) -> bool {
        self.cpu.monitor.is_some_and(|m| self.line(m.line) != m.seen)
    }

    fn deliver(&mut self, e: Exception, source: Source) -> Exit {
        let (mut e, mut source) = (e, source);
        loop {
            let second = match self.raise(e, source) {
                Ok(()) => return Exit::Continue,
                Err(Trap::Unimplemented(what)) => return Exit::Unimplemented { eip: self.cpu.eip, what },
                Err(Trap::Fault(second)) => second,
                Err(Trap::Left) => unreachable!("only instructions are left alone"),
            };
            if e.vector == vector::DF {
                return Exit::Shutdown;
            }
            let second_bad = second.contributory() || second.vector == vector::PF;
            let double = (e.contributory() && second.contributory()) || (e.vector == vector::PF && second_bad);
            e = if double { Exception::with_error(vector::DF, 0) } else { second };
            source = Source::Fault;
        }
    }
}

fn trace_modes() -> (u8, bool) {
    static MODES: std::sync::OnceLock<(u8, bool)> = std::sync::OnceLock::new();
    *MODES.get_or_init(|| {
        let faults = match std::env::var("PCSLOP_TRACE_FAULTS").as_deref() {
            Ok("all") => 2,
            Ok(_) => 1,
            Err(_) => 0,
        };
        (faults, std::env::var_os("PCSLOP_TRACE_INTS").is_some())
    })
}

/// `PCSLOP_TRACE_EXEC=LO-HI` (hex linear addresses) logs every instruction
/// that runs in that range.
fn exec_trace() -> Option<(u64, u64)> {
    static RANGE: std::sync::OnceLock<Option<(u64, u64)>> = std::sync::OnceLock::new();
    *RANGE.get_or_init(|| {
        let v = std::env::var("PCSLOP_TRACE_EXEC").ok()?;
        let (lo, hi) = v.split_once('-')?;
        Some((u64::from_str_radix(lo, 16).ok()?, u64::from_str_radix(hi, 16).ok()?))
    })
}

/// Whether the interpreter must run the instruction at `lin` so that it gets
/// logged.
pub fn tracing_exec(lin: impl Into<u64>) -> bool {
    let lin = lin.into();
    exec_trace().is_some_and(|(lo, hi)| (lo..hi).contains(&lin))
}

/// Whether `tracing_exec` holds anywhere.
pub fn tracing_any_exec() -> bool {
    exec_trace().is_some()
}

/// Whether page faults must reach the interpreter so that they get logged.
pub fn tracing_page_faults() -> bool {
    trace_modes().0 == 2
}

/// Whether `INT n` must reach the interpreter so that it gets logged.
pub fn tracing_ints() -> bool {
    trace_modes().1
}

impl<B: Bus> Ctx<'_, B> {
    /// `PCSLOP_TRACE_FAULTS=1` logs every fault but page faults, `=all` page faults too.
    /// `PCSLOP_TRACE_INTS=1` logs external interrupts and `INT n`.
    pub(super) fn trace_raise(&self, e: Exception, source: Source) {
        let (faults, ints) = trace_modes();
        let c = &*self.cpu;
        let (kind, at) = match source {
            Source::Fault if faults == 2 || (faults == 1 && e.vector != vector::PF) => ("fault", self.start_eip),
            Source::External if ints => ("irq", c.eip),
            Source::Software if ints => ("int", self.start_eip),
            _ => return,
        };
        eprintln!(
            "{kind} {:#x} err {:?} at {:04x}:{:08x} cr2 {:08x} eax {:08x} ecx {:08x} edx {:08x} ebx {:08x} esp {:08x} ebp {:08x} esi {:08x} edi {:08x} ss {:04x} ds {:04x} es {:04x}",
            e.vector,
            e.error,
            c.segs[1].selector,
            at,
            c.cr2,
            c.regs[0],
            c.regs[1],
            c.regs[2],
            c.regs[3],
            c.regs[4],
            c.regs[5],
            c.regs[6],
            c.regs[7],
            c.segs[2].selector,
            c.segs[3].selector,
            c.segs[0].selector
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    /// A fault: the saved EIP is the faulting instruction.
    Fault,
    /// An external interrupt, or a trap that already advanced EIP.
    External,
    /// `INT n`, `INT3` or `INTO`: subject to gate DPL and V86 IOPL checks.
    Software,
}

#[cfg(test)]
mod long_tests;
#[cfg(test)]
mod tests;
