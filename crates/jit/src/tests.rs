
use super::*;

mod coverage;
mod forms;
mod moving;
mod page_faults;
mod segments;
mod spaces;
use std::sync::atomic::{AtomicU32, Ordering};

use x86::bus::ApicImage;
use x86::cpu::{Segment, attr, cr0};

const RAM: usize = 4 << 20;

/// Hypervisor.framework allows one VM per process.
static VM_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct FlatBus {
    ram: GuestMemory,
    gart: Option<Gart>,
    a20: bool,
    /// Page numbers `take_written_code_pages` reports.
    written_code: Vec<u32>,
}

/// A graphics aperture at `APERTURE` translated through a GATT in RAM, as on
/// the 440BX with its GTLB on. An OUT to `GTLB_FLUSH` flushes the GTLB.
struct Gart {
    gatt: u32,
    epoch: u64,
}

const APERTURE: u32 = 0xe000_0000;
const GTLB_FLUSH: u16 = 0xcfc;
const PORT92: u16 = 0x92;

impl FlatBus {
    fn resolve(&self, addr: u32) -> Option<u32> {
        let addr = if self.a20 { addr } else { addr & !(1 << 20) };
        let Some(g) = &self.gart else { return Some(addr) };
        let off = addr.wrapping_sub(APERTURE);
        if off >= 16 << 20 {
            return Some(addr);
        }
        let at = (g.gatt + (off >> 12) * 4) as usize;
        let entry = u32::from_le_bytes(self.ram.as_slice()[at..at + 4].try_into().unwrap());
        (entry & 1 != 0).then_some((entry & !0xfff) | (off & 0xfff))
    }
}

impl Bus for FlatBus {
    fn read8(&mut self, addr: u32) -> u8 {
        self.resolve(addr).and_then(|a| self.ram.as_slice().get(a as usize).copied()).unwrap_or(0xff)
    }

    fn write8(&mut self, addr: u32, value: u8) {
        if let Some(b) = self.resolve(addr).and_then(|a| self.ram.as_mut_slice().get_mut(a as usize)) {
            *b = value;
        }
    }

    fn io_read(&mut self, _port: u16, _size: u8) -> u32 {
        0xffff_ffff
    }

    fn io_write(&mut self, port: u16, _size: u8, value: u32) {
        if port == PORT92 {
            self.a20 = value & 2 != 0;
        }
        if port == GTLB_FLUSH
            && let Some(g) = &mut self.gart
        {
            g.epoch += 1;
        }
    }

    fn aperture_page(&mut self, addr: u32) -> Option<u32> {
        let page = self.resolve(addr & !0xfff).filter(|_| addr.wrapping_sub(APERTURE) < 16 << 20)?;
        ((page as usize) < RAM).then_some(page)
    }

    fn a20(&self) -> bool {
        self.a20
    }

    fn take_written_code_pages(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.written_code)
    }

    fn aperture_epoch(&self) -> u64 {
        self.gart.as_ref().map_or(0, |g| g.epoch)
    }
}

fn flat_cpu(eip: u32, esp: u32) -> Cpu {
    let mut cpu = Cpu::new();
    cpu.model = x86::cpuid::Model::Core2;
    cpu.cr0 = cr0::PE | cr0::ET;
    let data = Segment { selector: 0x10, attr: attr::P | attr::S | attr::RW | attr::ACCESSED | attr::DB | attr::G, base: 0, limit: 0xffff_ffff };
    cpu.segs = [data; 6];
    cpu.segs[CS] = Segment { selector: 0x08, attr: data.attr | attr::CODE, ..data };
    cpu.eip = eip as u64;
    cpu.regs[4] = esp as u64;
    cpu
}

fn bus_with(code_at: u32, code: &[u8]) -> FlatBus {
    let mut bus = FlatBus { ram: GuestMemory::new(RAM).unwrap(), gart: None, a20: true, written_code: Vec::new() };
    bus.ram.as_mut_slice()[code_at as usize..code_at as usize + code.len()].copy_from_slice(code);
    bus
}

fn run_interp(cpu: &mut Cpu, bus: &mut FlatBus) {
    for _ in 0..1_000_000 {
        if interp::step(cpu, bus) != interp::Exit::Continue || cpu.halted {
            return;
        }
    }
    panic!("interpreter did not halt");
}

thread_local! {
    /// Set by the tier-2 variants of tests: every block goes through tier 2 first.
    static TIER2: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn in_tier2(test: fn()) {
    TIER2.with(|t| t.set(true));
    test();
}

thread_local! {
    /// Set by the variants of tests that run in the address space for 64-bit guests.
    static FULL48: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// Set by tests of boards whose RAM has no hole below 1 MiB.
    static FLAT_RAM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn in_full48(test: fn()) {
    FULL48.with(|f| f.set(true));
    test();
}

#[test]
fn random_programs_match_the_interpreter_in_48_bit_space() {
    in_full48(random_programs_match_the_interpreter);
    in_full48(random_calls_match_the_interpreter);
}

#[test]
fn random_programs_with_paging_match_the_interpreter_in_48_bit_space() {
    in_full48(random_programs_match_the_interpreter_with_paging);
}

#[test]
fn random_programs_match_the_interpreter_in_tier_2_in_48_bit_space() {
    in_full48(random_programs_match_the_interpreter_in_tier_2);
}

#[test]
fn random_programs_match_the_interpreter_in_tier_2() {
    in_tier2(random_programs_match_the_interpreter);
}

#[test]
fn random_programs_with_forward_branches_match_the_interpreter_in_tier_2() {
    in_tier2(random_programs_with_forward_branches_match_the_interpreter);
}

#[test]
fn random_programs_with_paging_match_the_interpreter_in_tier_2() {
    in_tier2(random_programs_match_the_interpreter_with_paging);
}

#[test]
fn displacements_any_access_width_cannot_encode_match_the_interpreter_in_tier_2() {
    fn test() {
        let code = [
            0x8b, 0x83, 0x1d, 0x01, 0, 0, // mov eax, [ebx+0x11d]
            0x66, 0x8b, 0x8b, 0x01, 0x01, 0, 0, // mov cx, [ebx+0x101]
            0x89, 0x83, 0x3f, 0x01, 0, 0, // mov [ebx+0x13f], eax
            0x8b, 0x53, 0xfd, // mov edx, [ebx-3]
            0xf4, // hlt
        ];
        compare(&code, |c| c.regs[3] = 0x3000);
    }
    in_tier2(test);
}

#[test]
fn large_displacements_and_scaled_adds_match_the_interpreter_in_tier_2() {
    fn test() {
        let code = [
            0xc7, 0x83, 0x44, 0x23, 0x01, 0, 0x44, 0x33, 0x22, 0x11, // mov dword [ebx+0x12344], 0x11223344
            0xc7, 0x83, 0x48, 0x23, 0x01, 0, 0x88, 0x77, 0x66, 0x55, // mov dword [ebx+0x12348], 0x55667788
            0xc6, 0x83, 0x35, 0x12, 0, 0, 0x99, // mov byte [ebx+0x1235], 0x99
            0x8b, 0x83, 0x44, 0x23, 0x01, 0, // mov eax, [ebx+0x12344]
            0x66, 0x8b, 0x8b, 0x46, 0x23, 0x01, 0, // mov cx, [ebx+0x12346]
            0x8a, 0x93, 0x35, 0x12, 0, 0, // mov dl, [ebx+0x1235]
            0x89, 0x04, 0xbd, 0x20, 0x00, 0x01, 0, // mov [edi*4+0x10020], eax
            0x8d, 0x89, 0x45, 0x23, 0x01, 0, // lea ecx, [ecx+0x12345]
            0x8d, 0x92, 0xbb, 0xdc, 0xfe, 0xff, // lea edx, [edx-0x12345]
            0x8d, 0x34, 0xf7, // lea esi, [edi+esi*8]
            0xf4, // hlt
        ];
        compare(&code, |c| {
            c.regs[3] = 0x3000;
            c.regs[6] = 0x111;
            c.regs[7] = 0x40;
        });
    }
    in_tier2(test);
}

#[test]
fn multiplies_and_byte_tests_match_the_interpreter_in_tier_2() {
    fn test() {
        let code = [
            0xb9, 0x05, 0, 0, 0, // mov ecx, 5
            0x89, 0xd8, // loop: mov eax, ebx
            0xf7, 0xee, // imul esi
            0x0f, 0x90, 0xc0, // seto al
            0x01, 0xc7, // add edi, eax
            0x01, 0xd7, // add edi, edx
            0x89, 0xd8, // mov eax, ebx
            0xf7, 0xe6, // mul esi
            0x0f, 0x92, 0xc0, // setc al
            0x01, 0xc7, // add edi, eax
            0x31, 0xd7, // xor edi, edx
            0x0f, 0xaf, 0xde, // imul ebx, esi
            0x0f, 0x92, 0xc0, // setc al
            0x01, 0xc7, // add edi, eax
            0x6b, 0xf6, 0xfd, // imul esi, esi, -3
            0x0f, 0x90, 0xc0, // seto al
            0x01, 0xc7, // add edi, eax
            0x69, 0xed, 0x01, 0x00, 0x01, 0x00, // imul ebp, ebp, 0x10001
            0x0f, 0x98, 0xc0, // sets al
            0x01, 0xc7, // add edi, eax
            0xf6, 0xc3, 0x80, // test bl, 0x80
            0x0f, 0x94, 0xc0, // setz al
            0x01, 0xc7, // add edi, eax
            0x49, // dec ecx
            0x75, 0xc4, // jnz loop
            0xf4, // hlt
        ];
        for (b, s) in [(0x8000_0001u32, 0xffff_fffd), (7, 0x7fff_ffff), (0xffff_ff00, 3)] {
            let stats = compare(&code, |c| {
                c.regs[3] = b as u64;
                c.regs[6] = s;
                c.regs[5] = 0x1234;
            });
            assert!(stats.tier2_regions > 0, "the loop never reached tier 2: {stats:?}");
        }
    }
    in_tier2(test);
}

#[test]
fn a_repeated_compare_sets_its_flags_again_in_tier_2() {
    fn test() {
        let code = [
            0x80, 0xfa, 0x09, // cmp dl, 9
            0x0f, 0x96, 0xc0, // setbe al
            0x80, 0xf9, 0x2e, // cmp cl, '.'
            0x0f, 0x94, 0xc3, // sete bl
            0x80, 0xfa, 0x09, // cmp dl, 9
            0x0f, 0x97, 0xc4, // seta ah
            0xf4, // hlt
        ];
        let stats = compare(&code, |c| {
            c.regs[2] = 6;
            c.regs[1] = 0x36;
        });
        assert!(stats.tier2_regions > 0, "the code never reached tier 2, so this tests nothing: {stats:?}");
    }
    in_tier2(test);
}

#[test]
fn an_addition_done_early_leaves_the_carry_to_an_adc_in_tier_2() {
    fn test() {
        let code = [
            0x39, 0xf7, // cmp edi, esi
            0x8d, 0x04, 0x0b, // lea eax, [ebx+ecx]
            0x11, 0xf2, // adc edx, esi
            0x01, 0xcb, // add ebx, ecx
            0x0f, 0x92, 0xc0, // setc al
            0xf4, // hlt
        ];
        for (edi, ebx) in [(0, 5), (9, 0xffff_fff0)] {
            let stats = compare(&code, |c| {
                let esp = c.regs[4];
                c.regs[..8].copy_from_slice(&[0, 0x20, 0x100, ebx, esp, 0, 3, edi]);
            });
            assert!(stats.tier2_regions > 0, "the code never reached tier 2, so this tests nothing: {stats:?}");
        }
    }
    in_tier2(test);
}

/// Few distinct operands, so that tier 2 finds the same compare or
/// arithmetic several times with other flags set in between.
#[test]
fn random_repeated_compares_match_the_interpreter_in_tier_2() {
    fn test() {
        let mut rng = Rng(0xc0_4a2e);
        for round in 0..600 {
            let mut code = Vec::new();
            for _ in 0..60 {
                let (a, b) = (1 + rng.below(3) as u8, 1 + rng.below(3) as u8);
                let cc = rng.below(16) as u8;
                // EAX, ESI and EDI take results; ECX, EDX and EBX seldom change.
                let to = [0, 6, 7][rng.below(3) as usize];
                match rng.below(20) {
                    18 => code.extend([0x66, 0x0f, 0x40 + cc, modrm_rr(to, a)]),
                    0 | 1 => code.extend([0x39, modrm_rr(a, b)]),
                    2 => code.extend([0x38, modrm_rr(a, b)]),
                    3 | 4 => code.extend([0x80, modrm_rr(7, a), 9]),
                    5 => code.extend([0x83, modrm_rr(7, a), 9]),
                    6 => code.extend([0x85, modrm_rr(a, b)]),
                    7 => code.extend([0x89, modrm_rr(a, to), [0x29, 0x01, 0x21][rng.below(3) as usize], modrm_rr(b, to)]),
                    8 => code.extend([0x89, modrm_rr(a, to), 0xff, modrm_rr(rng.below(2) as u8, to)]),
                    9 => code.extend([0x89, modrm_rr(a, to), 0xc1, modrm_rr([4, 5, 7][rng.below(3) as usize], to), 1 + rng.below(4) as u8]),
                    10 => code.extend([0x0f, 0x40 + cc, modrm_rr(to, a)]),
                    11 => code.extend([[0x11, 0x19][rng.below(2) as usize], modrm_rr(a, to)]),
                    12 => code.extend([0x0f, 0x90 + cc, 0x45, rng.below(32) as u8]),
                    13 => code.extend([0x89, modrm_rr(a, to), 0xd3, modrm_rr([4, 5, 7][rng.below(3) as usize], to)]),
                    14 => code.extend([0x89, modrm_rr(a, to), 0xc1, modrm_rr(rng.below(2) as u8, to), rng.below(33) as u8]),
                    15 => code.extend([0x66, 0xc1, modrm_rr([4, 5, 7][rng.below(3) as usize], to), rng.below(18) as u8]),
                    16 => code.extend([0xc0, modrm_rr([4, 5, 7][rng.below(3) as usize], rng.below(8) as u8), rng.below(10) as u8]),
                    17 => code.extend([0x8d, modrm_rr(to, 4) & 0x3f, b << 3 | a, 0x11 + 8 * rng.below(2) as u8, modrm_rr(a, 7), 0x01, modrm_rr(b, a)]),
                    _ => code.extend([0x0f, 0x90 + cc, modrm_rr(0, rng.below(8) as u8)]),
                }
            }
            code.push(0xf4);
            let seed: Vec<u32> = (0..8).map(|_| if rng.below(2) == 0 { rng.below(12) } else { rng.next() }).collect();
            let run = || {
                compare(&code, |c| {
                    for i in [0, 1, 2, 3, 6, 7] {
                        c.regs[i] = seed[i] as u64;
                    }
                    c.regs[5] = 0x6000;
                })
            };
            if let Err(e) = std::panic::catch_unwind(run) {
                panic!("round {round} differs: {:?}\ncode: {code:02x?}", e.downcast_ref::<String>());
            }
        }
    }
    in_tier2(test);
}

#[test]
fn mixed_code_matches_the_interpreter_in_tier_2() {
    in_tier2(random_mmx_programs_match_the_interpreter);
    in_tier2(random_sse_programs_match_the_interpreter);
    in_tier2(random_sse3_and_ssse3_programs_match_the_interpreter);
    in_tier2(sysenter_sysexit_and_fs_loads_match_the_interpreter);
    in_tier2(loop_with_memory_and_stack);
}

thread_local! {
    /// Bytes of code cache, where a test does not want the usual size.
    static CODE_CACHE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// Translate to where no branch reaches the runtime.
    static FAR_CODE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// `Jit::warmup`, where a test does not want the usual count.
    static WARMUP: std::cell::Cell<Option<u8>> = const { std::cell::Cell::new(None) };
}

fn sized(vm: SharedVm) -> SharedVm {
    match CODE_CACHE.with(|c| c.get()) {
        Some(bytes) => vm.with_code_cache(bytes),
        None => vm,
    }
}

fn run_jit(cpu: &mut Cpu, bus: &mut FlatBus) -> Stats {
    run_jit_with(cpu, bus, |_| {}, |_| {})
}

fn run_jit_with(cpu: &mut Cpu, bus: &mut FlatBus, before: impl FnOnce(&mut Jit), after: impl FnOnce(&mut Jit)) -> Stats {
    let _vm = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let vm = unsafe { SharedVm::new(bus.ram.as_ptr(), RAM, if SMP.with(|s| s.get()) { 2 } else { 1 }).unwrap() };
    let vm = if FLAT_RAM.with(|f| f.get()) { vm.with_flat_ram().unwrap() } else { vm };
    let vm = sized(vm);
    let space = if FULL48.with(|f| f.get()) { Space::Full48 } else { default_space() };
    let mut jit = Jit::with_space(vm.into(), 0, space).unwrap();
    jit.vm_fill = true;
    jit.tier2_eager |= TIER2.with(|t| t.get());
    jit.warmup = WARMUP.with(|w| w.get()).or(jit.warmup);
    if FAR_CODE.with(|f| f.get()) {
        if cpu.long_mode {
            jit.set_long(true);
        }
        while jit.cache.current().start < super::BRANCH_REACH + (4 << 20) {
            jit.cache.advance();
        }
        jit.open_chunk();
    }
    before(&mut jit);
    let kicker = jit.kicker();
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = done.clone();
    let kicks = std::thread::spawn(move || {
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(1));
            kicker.kick();
        }
    });
    let _join = scopeguard(move || {
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = kicks.join();
    });
    for _ in 0..1000 {
        if !supported(cpu) || cpu.halted {
            break;
        }
        match jit.run(cpu, bus).unwrap() {
            RunExit::Interp(_) if cpu.halted => break,
            RunExit::Interp(e) if std::env::var_os("DBG").is_some() => {
                eprintln!("exit {e:?} eip {:#x} cr2 {:#x} esp {:#x} cs {:#x}", cpu.eip, cpu.cr2, cpu.regs[4], cpu.segs[1].selector)
            }
            _ => {}
        }
    }
    assert!(cpu.halted, "JIT run did not reach HLT; eip {:#x} {:?}", cpu.eip, jit.stats);
    after(&mut jit);
    jit.stats
}

/// Runs `f` when dropped, also while unwinding.
fn scopeguard(f: impl FnOnce()) -> impl Drop {
    struct Guard<F: FnOnce()>(Option<F>);
    impl<F: FnOnce()> Drop for Guard<F> {
        fn drop(&mut self) {
            if let Some(f) = self.0.take() {
                f();
            }
        }
    }
    Guard(Some(f))
}

thread_local! {
    /// Translate for a guest with several CPUs.
    static SMP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn compare_smp(code: &[u8], setup: impl Fn(&mut Cpu)) -> Stats {
    SMP.with(|s| s.set(true));
    let _reset = scopeguard(|| SMP.with(|s| s.set(false)));
    compare(code, setup)
}

const ARITH_MASK: u32 = x86::cpu::flags::ARITH | x86::cpu::flags::IF;

fn compare(code: &[u8], setup: impl Fn(&mut Cpu)) -> Stats {
    let mut a = flat_cpu(0x1000, 0x8000);
    setup(&mut a);
    let mut b = a.clone();
    let mut bus_a = bus_with(0x1000, code);
    let mut bus_b = bus_with(0x1000, code);
    if moving::on() {
        moving::set_up(&mut a, &mut bus_a);
        moving::set_up(&mut b, &mut bus_b);
    }
    run_interp(&mut a, &mut bus_a);
    let stats = run_jit(&mut b, &mut bus_b);
    assert_eq!(a.regs, b.regs, "registers");
    assert_eq!(a.eip, b.eip);
    assert_eq!(a.eflags & ARITH_MASK, b.eflags & ARITH_MASK, "flags {:#x} vs {:#x}", a.eflags, b.eflags);
    let (ma, mb) = (bus_a.ram.as_slice(), bus_b.ram.as_slice());
    if let Some(i) = (0..RAM).find(|&i| ma[i] != mb[i]) {
        panic!("memory differs at {i:#x}: interp {:#04x} jit {:#04x}", ma[i], mb[i]);
    }
    stats
}

#[test]
fn execution_counters_count_block_entries_and_exits() {
    let code = [
        0xb9, 0x0a, 0, 0, 0,    // mov ecx, 10
        0x49, // dec ecx
        0x75, 0xfd, // jnz 0x1005
        0xf4, // hlt
    ];
    let mut cpu = flat_cpu(0x1000, 0x8000);
    let mut bus = bus_with(0x1000, &code);
    let mut counts = Vec::new();
    run_jit_with(&mut cpu, &mut bus, |j| j.counting = true, |j| counts = j.block_counts());
    assert_eq!(cpu.regs[1], 0);
    let first = counts.iter().find(|c| c.0 == 0x1000).expect("the first block was not counted");
    let looped = counts.iter().find(|c| c.0 == 0x1005).expect("the loop block was not counted");
    assert_eq!(first.1, 1, "block entries are miscounted, so profiles rank blocks wrongly: {counts:x?}");
    let taken = |c: &(u32, u64, Vec<(u32, u64)>)| c.2.iter().find(|e| e.0 == 0x1005).map(|e| e.1);
    assert_eq!(taken(first), Some(1), "a side exit is miscounted, so branch profiles lie: {counts:x?}");
    assert_eq!(looped.1, 9, "loop entries are miscounted, so profiles rank blocks wrongly: {counts:x?}");
    assert_eq!(taken(looped), Some(8), "a back edge is miscounted, so branch profiles lie: {counts:x?}");
}

#[test]
fn xlat_looks_up_al_in_the_table_at_ebx() {
    let code = [
        0xbb, 0x00, 0x30, 0, 0, // mov ebx, 0x3000
        0xb0, 0x05, // mov al, 5
        0xd7, // xlat
        0x88, 0xc1, // mov cl, al
        0xb8, 0xff, 0x12, 0x34, 0x56, // mov eax, 0x563412ff
        0xd7, // xlat: AL 0xff, upper bits kept
        0xf4, // hlt
    ];
    let stats = compare(&code, |_| {});
    assert_eq!(stats.interp_exits, 1, "XLAT left translated code: {stats:?}");
}

#[test]
fn fprem_sets_the_quotient_bits_and_remainder_sign() {
    let code = [
        0xdd, 0x05, 0x00, 0x30, 0, 0, // fld qword [0x3000]: 2
        0xdd, 0x05, 0x08, 0x30, 0, 0, // fld qword [0x3008]: 13, or -4
        0xd9, 0xf8, // fprem
        0xdf, 0xe0, // fnstsw ax
        0xdd, 0x1d, 0x10, 0x30, 0, 0, // fstp qword [0x3010]
        0xdd, 0xd8, // fstp st0
        0xf4, // hlt
    ];
    for x in [13.0f64, -4.0, 7.5, -0.75] {
        let mut a = flat_cpu(0x1000, 0x8000);
        let mut b = a.clone();
        let mut bus_a = bus_with(0x1000, &code);
        let mut bus_b = bus_with(0x1000, &code);
        for bus in [&mut bus_a, &mut bus_b] {
            let m = bus.ram.as_mut_slice();
            m[0x3000..0x3008].copy_from_slice(&2.0f64.to_le_bytes());
            m[0x3008..0x3010].copy_from_slice(&x.to_le_bytes());
        }
        run_interp(&mut a, &mut bus_a);
        let stats = run_jit(&mut b, &mut bus_b);
        assert_eq!(a.regs[0] & 0xffff, b.regs[0] & 0xffff, "FPREM of {x} reports a different quotient");
        assert_eq!(bus_a.ram.as_slice()[0x3010..0x3018], bus_b.ram.as_slice()[0x3010..0x3018], "FPREM of {x} leaves a different remainder");
        assert!(stats.interp_exits <= 1, "FPREM left translated code: {stats:?}");
    }
}

#[test]
fn integer_stores_of_nans_infinities_and_huge_values_match_the_interpreter() {
    let pad = [0x42u8; 16]; // inc edx: more than an interpreter run takes after an exit
    let mut code = Vec::new();
    code.extend([0xdb, 0x2d, 0x00, 0x30, 0, 0]); // fld tbyte [0x3000]
    code.extend([0xdd, 0x15, 0x10, 0x30, 0, 0]); // fst qword [0x3010]
    code.extend(pad);
    code.extend([0xdb, 0x1d, 0x20, 0x30, 0, 0]); // fistp dword [0x3020]
    code.extend(pad);
    code.extend([0xdb, 0x2d, 0x00, 0x30, 0, 0]); // fld tbyte [0x3000]
    code.extend([0xdf, 0x1d, 0x24, 0x30, 0, 0]); // fistp word [0x3024]
    code.extend(pad);
    code.extend([0xdb, 0x2d, 0x00, 0x30, 0, 0]); // fld tbyte [0x3000]
    code.extend([0xdf, 0x3d, 0x28, 0x30, 0, 0]); // fistp qword [0x3028]
    code.extend(pad);
    code.extend([0xdf, 0xe0, 0xf4]); // fnstsw ax; hlt
    let qnan = x86::fpu::F80 { mant: 0xc000_0000_0000_1800, se: 0x7fff };
    let neg_inf = x86::fpu::F80 { mant: 1 << 63, se: 0xffff };
    let huge = x86::fpu::F80 { mant: 0xffff_ffff_ffff_ffff, se: 0x7ffe };
    let two_63 = x86::fpu::F80 { mant: 1 << 63, se: 0xc03e };
    for (name, v) in [
        ("QNaN", qnan),
        ("-inf", neg_inf),
        ("1e30", x86::fpu::F80::from_f64(1e30)),
        ("-70000.5", x86::fpu::F80::from_f64(-70000.5)),
        ("the largest finite value", huge),
        ("-2^63", two_63),
    ] {
        let mut a = flat_cpu(0x1000, 0x8000);
        let mut b = a.clone();
        let mut bus_a = bus_with(0x1000, &code);
        let mut bus_b = bus_with(0x1000, &code);
        for bus in [&mut bus_a, &mut bus_b] {
            let m = bus.ram.as_mut_slice();
            m[0x3000..0x3008].copy_from_slice(&v.mant.to_le_bytes());
            m[0x3008..0x300a].copy_from_slice(&v.se.to_le_bytes());
        }
        run_interp(&mut a, &mut bus_a);
        let stats = run_jit(&mut b, &mut bus_b);
        assert_eq!(bus_a.ram.as_slice()[0x3010..0x3030], bus_b.ram.as_slice()[0x3010..0x3030], "stores of {name} differ from the interpreter's");
        assert_eq!(a.regs[0] & 0xffff, b.regs[0] & 0xffff, "status word after storing {name}");
        // FST m64 overflows past the double range, and FISTP m64 of -2^63 is exact; the interpreter does both.
        if !matches!(name, "the largest finite value" | "-2^63") {
            assert!(stats.interp_exits <= 1, "storing {name} left translated code: {stats:?}");
        }
    }
}

#[test]
fn compares_and_integer_stores_of_nans_and_huge_values_match_the_interpreter_in_tier_2() {
    TIER2.with(|t| t.set(true));
    let mut code = Vec::new();
    for (k, y) in [0x3000u32, 0x3008].into_iter().enumerate() {
        let out = 0x3020 + 0x20 * k as u32;
        mem_abs(&mut code, 0xdd, 0, 0x3000); // fld qword [0x3000]
        mem_abs(&mut code, 0xdd, 0, 0x3008); // fld qword [0x3008]
        code.extend([0xd8, 0xd1, 0xdf, 0xe0, 0x0f, 0xb7, 0xd8]); // fcom st1; fnstsw ax; movzx ebx, ax
        mem_abs(&mut code, 0xdc, 2, y); // fcom qword [y]
        code.extend([0xdf, 0xe0, 0x0f, 0xb7, 0xc8]); // fnstsw ax; movzx ecx, ax
        mem_abs(&mut code, 0xdb, 2, out); // fist dword [out]
        mem_abs(&mut code, 0xdf, 3, out + 4); // fistp word [out+4]
        code.extend([0xdd, 0xd8]); // fstp st0
        code.extend([0x89, 0x1d]); // mov [out+8], ebx
        code.extend((out + 8).to_le_bytes());
        code.extend([0x89, 0x0d]); // mov [out+12], ecx
        code.extend((out + 12).to_le_bytes());
    }
    code.push(0xf4);
    let values = [f64::NAN, -f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e30, -1e10, -2147483648.0, 2147483647.5, 40000.0, -32768.0, 0.0, 1.5];
    for x in values {
        for y in values {
            let mut a = flat_cpu(0x1000, 0x8000);
            let mut b = a.clone();
            let mut bus_a = bus_with(0x1000, &code);
            let mut bus_b = bus_with(0x1000, &code);
            for bus in [&mut bus_a, &mut bus_b] {
                let m = bus.ram.as_mut_slice();
                m[0x3000..0x3008].copy_from_slice(&x.to_le_bytes());
                m[0x3008..0x3010].copy_from_slice(&y.to_le_bytes());
            }
            run_interp(&mut a, &mut bus_a);
            let stats = run_jit(&mut b, &mut bus_b);
            assert!(stats.tier2_regions > 0, "the code never reached tier 2, so this tests nothing: {stats:?}");
            for out in [0x3020, 0x3040] {
                let at = |bus: &FlatBus| {
                    let mut v: Vec<u8> = bus.ram.as_slice()[out..out + 16].to_vec();
                    // Tier 2 leaves the exception bits and C1 out.
                    for sw in [8, 12] {
                        v[sw] = 0;
                        v[sw + 1] &= !2;
                    }
                    v
                };
                assert_eq!(at(&bus_a), at(&bus_b), "stores and status words for {x} and {y}");
            }
        }
    }
}

#[test]
fn loads_of_nans_and_infinities_match_the_interpreter() {
    let pad = [0x42u8; 16]; // inc edx: more than an interpreter run takes after an exit
    let mut code = Vec::new();
    code.extend([0xdd, 0x05, 0x00, 0x30, 0, 0]); // fld qword [0x3000]
    code.extend([0xd9, 0x05, 0x08, 0x30, 0, 0]); // fld dword [0x3008]
    code.extend([0xdf, 0xe0, 0x89, 0xc3]); // fnstsw ax; mov ebx, eax
    code.extend(pad);
    code.extend([0xd9, 0x15, 0x1c, 0x30, 0, 0]); // fst dword [0x301c]
    code.extend(pad);
    code.extend([0xdd, 0x1d, 0x10, 0x30, 0, 0]); // fstp qword [0x3010]
    code.extend(pad);
    code.extend([0xd9, 0x1d, 0x18, 0x30, 0, 0]); // fstp dword [0x3018]
    code.extend(pad);
    code.extend([0xdd, 0x05, 0x00, 0x30, 0, 0]); // fld qword [0x3000]
    code.extend([0xdb, 0x1d, 0x20, 0x30, 0, 0]); // fistp dword [0x3020]
    code.extend(pad);
    code.extend([0xdf, 0xe0, 0xf4]); // fnstsw ax; hlt
    let cases: [(&str, u64, u32); 4] = [
        ("quiet NaNs", 0xfff8_0000_0000_1234, 0x7fc0_0042),
        ("infinities", 0x7ff0_0000_0000_0000, 0xff80_0000),
        ("signaling NaNs", 0x7ff0_0000_0000_0001, 0x7f80_0001),
        ("a NaN and a number", 0x7ff8_0000_0000_0000, 0x4040_0000),
    ];
    for (name, double, float) in cases {
        let mut a = flat_cpu(0x1000, 0x8000);
        a.fpu.sw |= 0x200;
        let mut b = a.clone();
        let mut bus_a = bus_with(0x1000, &code);
        let mut bus_b = bus_with(0x1000, &code);
        for bus in [&mut bus_a, &mut bus_b] {
            let m = bus.ram.as_mut_slice();
            m[0x3000..0x3008].copy_from_slice(&double.to_le_bytes());
            m[0x3008..0x300c].copy_from_slice(&float.to_le_bytes());
        }
        run_interp(&mut a, &mut bus_a);
        let stats = run_jit(&mut b, &mut bus_b);
        assert_eq!(
            bus_a.ram.as_slice()[0x3010..0x3024],
            bus_b.ram.as_slice()[0x3010..0x3024],
            "stores after loading {name} differ from the interpreter's"
        );
        assert_eq!(a.regs[3] & 0xffff, b.regs[3] & 0xffff, "status word right after loading {name}");
        assert_eq!(a.regs[0] & 0xffff, b.regs[0] & 0xffff, "status word after storing {name}");
        assert_eq!((a.fpu.sw, a.fpu.tags), (b.fpu.sw, b.fpu.tags), "x87 stack after loading {name}");
        if name != "signaling NaNs" {
            assert!(stats.interp_exits <= 1, "loading {name} left translated code: {stats:?}");
        }
    }
}

#[test]
fn fldcw_inside_a_block_takes_effect_for_the_x87_code_after_it() {
    let code = [
        0xdd, 0x05, 0x00, 0x30, 0, 0, // fld qword [0x3000]
        0xd9, 0xfe, // fsin
        0xd9, 0x2d, 0x42, 0x30, 0, 0, // fldcw [0x3042]: single precision
        0xdc, 0x0d, 0x08, 0x30, 0, 0, // fmul qword [0x3008]
        0xdd, 0x1d, 0x18, 0x30, 0, 0, // fstp qword [0x3018]
        0xd9, 0x2d, 0x40, 0x30, 0, 0, // fldcw [0x3040]: chop
        0xdd, 0x05, 0x00, 0x30, 0, 0, // fld qword [0x3000]
        0xdc, 0x0d, 0x08, 0x30, 0, 0, // fmul qword [0x3008]
        0xd9, 0xfe, // fsin
        0xdd, 0x1d, 0x10, 0x30, 0, 0,    // fstp qword [0x3010]
        0xf4, // hlt
    ];
    for x in [0.3f64, 0.7, 1.1, 2.9, -0.45, 1.3, 0.123, 2.2] {
        let mut a = flat_cpu(0x1000, 0x8000);
        let mut b = a.clone();
        let mut bus_a = bus_with(0x1000, &code);
        let mut bus_b = bus_with(0x1000, &code);
        for bus in [&mut bus_a, &mut bus_b] {
            let m = bus.ram.as_mut_slice();
            m[0x3000..0x3008].copy_from_slice(&x.to_le_bytes());
            m[0x3008..0x3010].copy_from_slice(&(1.0f64 / 3.0).to_le_bytes());
            m[0x3040..0x3042].copy_from_slice(&0x0f7fu16.to_le_bytes());
            m[0x3042..0x3044].copy_from_slice(&0x007fu16.to_le_bytes());
        }
        run_interp(&mut a, &mut bus_a);
        run_jit(&mut b, &mut bus_b);
        let at = |bus: &FlatBus, o: usize| f64::from_le_bytes(bus.ram.as_slice()[o..o + 8].try_into().unwrap());
        assert_eq!(at(&bus_a, 0x3010).to_bits(), at(&bus_b, 0x3010).to_bits(), "FMUL and FSIN of {x} ignored the chop RC loaded in the same block");
        assert_eq!(
            at(&bus_a, 0x3018).to_bits(),
            at(&bus_b, 0x3018).to_bits(),
            "FMUL after {x} ignored the single precision loaded in the same block"
        );
        assert_eq!(a.fpu.sw, b.fpu.sw, "status words differ for {x}");
    }
}

#[test]
fn single_precision_results_past_the_float_range_keep_their_exponent() {
    let mut code = vec![0xb9, 0x14, 0, 0, 0]; // mov ecx, 20
    code.extend([
        0xdd, 0x05, 0x00, 0x30, 0, 0, // loop: fld qword [0x3000]
        0xdc, 0x0d, 0x08, 0x30, 0, 0, // fmul qword [0x3008]
        0xdd, 0x1d, 0x10, 0x30, 0, 0, // fstp qword [0x3010]
        0xdd, 0x05, 0x18, 0x30, 0, 0, // fld qword [0x3018]
        0xdc, 0x0d, 0x08, 0x30, 0, 0, // fmul qword [0x3008]
        0xdd, 0x1d, 0x20, 0x30, 0, 0, // fstp qword [0x3020]
        0xdd, 0x05, 0x00, 0x30, 0, 0, // fld qword [0x3000]
        0xdc, 0x0d, 0x08, 0x30, 0, 0, // fmul qword [0x3008]
        0xd9, 0x1d, 0x28, 0x30, 0, 0, // fstp dword [0x3028]
    ]);
    // More integer work than an interpreter run takes after an exit.
    code.extend([0x42; 16]); // inc edx
    code.extend([0x49, 0x75, (-(54i8 + 16 + 3)) as u8, 0xf4]); // dec ecx; jnz loop; hlt
    for (rc, big, factor) in [(0, 3e38, 1.0 / 3.0 + 7.0), (0, -1e300, 1.1), (0xc00, 5e38, 3.3), (0x400, 1e39, 1.7), (0x800, -1e39, 1.7)] {
        let mut a = flat_cpu(0x1000, 0x8000);
        a.fpu.cw = 0x7f | rc;
        let mut b = a.clone();
        let mut bus_a = bus_with(0x1000, &code);
        let mut bus_b = bus_with(0x1000, &code);
        for bus in [&mut bus_a, &mut bus_b] {
            let m = bus.ram.as_mut_slice();
            m[0x3000..0x3008].copy_from_slice(&f64::to_le_bytes(big));
            m[0x3008..0x3010].copy_from_slice(&f64::to_le_bytes(factor));
            m[0x3018..0x3020].copy_from_slice(&f64::to_le_bytes(1e-41 / big));
        }
        run_interp(&mut a, &mut bus_a);
        let stats = run_jit(&mut b, &mut bus_b);
        let result = |bus: &FlatBus, at: usize| f64::from_le_bytes(bus.ram.as_slice()[at..at + 8].try_into().unwrap());
        assert!(result(&bus_a, 0x3010).is_finite(), "{big} * {factor} overflowed, though precision control keeps the exponent range");
        assert_eq!(result(&bus_a, 0x3010).to_bits(), result(&bus_b, 0x3010).to_bits(), "{big} * {factor} under RC {rc:#x}");
        assert_eq!(result(&bus_a, 0x3020).to_bits(), result(&bus_b, 0x3020).to_bits(), "tiny * {factor} under RC {rc:#x}");
        assert_eq!(bus_a.ram.as_slice()[0x3028..0x302c], bus_b.ram.as_slice()[0x3028..0x302c], "{big} * {factor} stored as a float under RC {rc:#x}");
        assert_eq!(a.fpu.sw, b.fpu.sw, "status words differ under RC {rc:#x}");
        if rc == 0 {
            assert!(stats.interp_exits <= 1, "results past the float range left translated code: {stats:?}");
        }
    }
}

#[test]
fn loop_with_memory_and_stack() {
    let code = [
        0xb8, 0x05, 0, 0, 0, // mov eax, 5
        0xbb, 0x07, 0, 0, 0, // mov ebx, 7
        0x01, 0xd8, // add eax, ebx
        0xb9, 0x0a, 0, 0, 0, // mov ecx, 10
        0x01, 0xca, // loop: add edx, ecx
        0x49, // dec ecx
        0x75, 0xfb, // jnz loop
        0x50, // push eax
        0x5e, // pop esi
        0x89, 0x35, 0x00, 0x20, 0, 0, // mov [0x2000], esi
        0x8b, 0x3d, 0x00, 0x20, 0, 0, // mov edi, [0x2000]
        0x83, 0xff, 0x0c, // cmp edi, 12
        0x0f, 0x94, 0xc0, // sete al
        0xf4, // hlt
    ];
    let stats = compare(&code, |_| {});
    assert!(stats.blocks >= 2);
    assert_eq!(stats.interp_exits, 1);
}

#[test]
fn flags_from_8bit_and_carry_chains() {
    let code = [
        0xb0, 0xf0, // mov al, 0xf0
        0x04, 0x20, // add al, 0x20
        0x0f, 0x92, 0xc3, // setb bl
        0x80, 0xfc, 0x01, // cmp ah, 1
        0x0f, 0x97, 0xc7, // seta bh
        0xb9, 0xff, 0xff, 0xff, 0xff, // mov ecx, -1
        0x83, 0xc1, 0x01, // add ecx, 1
        0x11, 0xca, // adc edx, ecx
        0x19, 0xf6, // sbb esi, esi
        0x41, // inc ecx (keeps CF)
        0xd1, 0xe7, // shl edi, 1
        0xc1, 0xef, 0x03, // shr edi, 3
        0x0f, 0xaf, 0xc1, // imul eax, ecx
        0x84, 0xc0, // test al, al
        0xf4,
    ];
    compare(&code, |c| {
        c.regs[7] = 0x8000_0001;
        c.regs[2] = 0x7fff_ffff;
    });
}

#[test]
fn call_and_return() {
    let code = [
        0xe8, 0x06, 0, 0, 0, // call +6
        0x89, 0xc3, // mov ebx, eax
        0xf4, // hlt
        0x90, 0x90, 0x90, // padding
        0xb8, 0x2a, 0, 0, 0,    // mov eax, 42
        0xc3, // ret
    ];
    compare(&code, |_| {});
}

#[test]
fn returns_deeper_than_the_prediction_ring_or_to_a_changed_address() {
    let mut code = vec![
        0xb9, 100, 0, 0, 0, // mov ecx, 100
        0xe8, 0x16, 0, 0, 0, // call f
        0x89, 0xc3, // mov ebx, eax
        0xe8, 0x2f, 0, 0, 0,    // call g
        0x46, // inc esi, skipped by g
        0xf4, // hlt
    ];
    code.resize(0x20, 0x90);
    code.extend([
        0x40, // f: inc eax
        0x49, // dec ecx
        0x74, 0x05, // jz +5
        0xe8, 0xf7, 0xff, 0xff, 0xff, // call f
        0x01, 0xc2, // add edx, eax
        0xc3, // ret
    ]);
    code.resize(0x40, 0x90);
    code.extend([
        0x83, 0x04, 0x24, 0x01, // g: add dword [esp], 1
        0xc3, // ret
    ]);
    compare(&code, |_| {});
}

#[test]
fn a_return_after_its_caller_was_rewritten_runs_the_new_code() {
    let mut code = vec![
        0xe8, 0xfb, 0x0f, 0, 0, // call 0x2000
        0xb8, 0x01, 0, 0, 0,    // mov eax, 1, which the callee turns into mov eax, 2
        0xf4, // hlt
    ];
    code.resize(0x1000, 0x90);
    code.extend([
        0xc6, 0x05, 0x06, 0x10, 0, 0, 0x02, // mov byte [0x1006], 2
        0xc3, // ret
    ]);
    compare(&code, |_| {});
}

#[test]
fn a_caller_rewritten_and_put_back_during_the_call_goes_on_as_before() {
    let mut code = vec![
        0xb9, 0x05, 0, 0, 0, // mov ecx, 5
        0xe8, 0xf6, 0x0f, 0, 0, // call 0x2000
        0x05, 0x01, 0, 0, 0,    // add eax, 1
        0x49, // dec ecx
        0x75, 0xf3, // jnz 0x1005
        0xf4, // hlt
    ];
    code.resize(0x1000, 0x90);
    code.extend([
        0x01, 0xc3, // add ebx, eax
        0xf6, 0xc1, 0x01, // test cl, 1
        0x74, 0x0e, // jz ret
        0xc6, 0x05, 0x0b, 0x10, 0, 0, 0x02, // mov byte [0x100b], 2
        0xc6, 0x05, 0x0b, 0x10, 0, 0, 0x01, // mov byte [0x100b], 1
        0xc3, // ret
    ]);
    compare(&code, |_| {});
}

#[test]
fn returns_into_rewritten_callers_match_the_interpreter_in_tier_2() {
    in_tier2(a_return_after_its_caller_was_rewritten_runs_the_new_code);
    in_tier2(a_caller_rewritten_and_put_back_during_the_call_goes_on_as_before);
    in_tier2(returns_deeper_than_the_prediction_ring_or_to_a_changed_address);
    in_tier2(calls_and_returns_with_x87_values_in_registers);
}

#[test]
fn random_calls_match_the_interpreter() {
    const FUNCS: u32 = 8;
    const TABLE: u32 = 0x3800;
    let mut rng = Rng(0xca11_0f0e);
    let place = |i: u32| if i < 5 { 0x1200 + i * 0x2a0 } else { 0x2000 + (i - 5) * 0x2a0 };
    for round in 0..150 {
        let mut code = vec![0x90; 0x2000];
        // Every function calls only later ones, so the program ends.
        let body = |rng: &mut Rng, at: u32, next: u32, len: u32| {
            let mut out: Vec<u8> = Vec::new();
            for _ in 0..len {
                if next < FUNCS && rng.below(4) == 0 {
                    let to = next + rng.below(FUNCS - next);
                    out.push(0x68);
                    out.extend(rng.next().to_le_bytes());
                    match rng.below(3) {
                        0 => {
                            out.extend([0xff, 0x15]);
                            out.extend((TABLE + to * 4).to_le_bytes());
                        }
                        1 => {
                            out.extend([0xbf, to as u8, 0, 0, 0, 0xff, 0x14, 0xbd]);
                            out.extend(TABLE.to_le_bytes());
                        }
                        _ => {
                            out.push(0xe8);
                            out.extend(place(to).wrapping_sub(at + out.len() as u32 + 4).to_le_bytes());
                        }
                    }
                } else {
                    let mut one = Vec::new();
                    random_insn(rng, &mut one);
                    if rng.below(3) == 0 {
                        out.extend([0x70 + rng.below(16) as u8, one.len() as u8]);
                    }
                    out.extend(one);
                }
            }
            out
        };
        for i in 0..FUNCS {
            let len = 1 + rng.below(9);
            // A frame, as some random instructions move ESP.
            let saved = (0x3a00 + i * 4).to_le_bytes();
            let mut f = vec![0x89, 0x25];
            f.extend(saved);
            f.extend([0x83, 0xec, 0x40]);
            f.extend(body(&mut rng, place(i) + f.len() as u32, i + 1, len));
            f.extend([0x8b, 0x25]);
            f.extend(saved);
            // Each caller pushed one argument.
            f.extend([0xc2, 4, 0]);
            assert!(f.len() <= 0x2a0, "function {i} runs into the next one");
            let at = (place(i) - 0x1000) as usize;
            code[at..at + f.len()].copy_from_slice(&f);
        }
        let mut main = Vec::new();
        for i in 0..FUNCS {
            main.extend([0xc7, 0x05]);
            main.extend((TABLE + i * 4).to_le_bytes());
            main.extend(place(i).to_le_bytes());
        }
        main.extend([0xc7, 0x05, 0x00, 0x39, 0, 0, 3, 0, 0, 0]);
        let top = main.len();
        let calls = body(&mut rng, 0x1000 + top as u32, 0, 8);
        main.extend(calls);
        main.extend([0xff, 0x0d, 0x00, 0x39, 0, 0, 0x0f, 0x85]);
        main.extend((top as u32).wrapping_sub(main.len() as u32 + 4).to_le_bytes());
        main.push(0xf4);
        assert!(main.len() <= 0x200, "the main program runs into the first function");
        code[..main.len()].copy_from_slice(&main);
        let regs: Vec<u32> = (0..8).map(|_| rng.next()).collect();
        let run = || {
            compare(&code, |c| {
                for (i, v) in regs.iter().enumerate().filter(|(i, _)| *i != 4) {
                    c.regs[i] = (*v).into();
                }
                c.cr4 |= x86::cpu::cr4::OSFXSR;
            })
        };
        if let Err(e) = std::panic::catch_unwind(run) {
            panic!("round {round} differs: {:?}\nmain: {main:02x?}", e.downcast_ref::<String>());
        }
    }
}

#[test]
fn random_calls_match_the_interpreter_in_tier_2() {
    in_tier2(random_calls_match_the_interpreter);
}

#[test]
fn x87_loops_keep_values_in_registers_and_check_the_stack_on_entry() {
    let mut code = vec![
        0xd9, 0xe8, // fld1
        0xd9, 0xee, // fldz
        0xb9, 50, 0, 0, 0, // mov ecx, 50
        0xe8, 0xf7, 0, 0, 0, // call 0x1105
        0xd9, 0x1d, 0x00, 0x30, 0, 0, // fstp dword [0x3000]
        0xd9, 0x1d, 0x04, 0x30, 0, 0, // fstp dword [0x3004]
        0xd9, 0xee, // fldz, leaving ST(1) empty for the loop
        0xb9, 3, 0, 0, 0, // mov ecx, 3
        0xe8, 0xdf, 0, 0, 0, // call 0x1105
        0xd9, 0x1d, 0x08, 0x30, 0, 0,    // fstp dword [0x3008]
        0xf4, // hlt
    ];
    code.resize(0x105, 0x90);
    code.extend([
        0xd8, 0xc1, // fadd st0, st1
        0xd9, 0xc0, // fld st0
        0xd8, 0xc8, // fmul st0, st0
        0xdd, 0xd8, // fstp st0
        0x49, // dec ecx
        0x75, 0xf5, // jnz 0x1105
        0xc3, // ret
    ]);
    let stats = compare(&code, |_| {});
    assert!(stats.x87_loops >= 1, "the loop flushed its x87 registers every iteration: {stats:?}");
}

#[test]
fn calls_and_returns_with_x87_values_in_registers() {
    let mut code = vec![
        0xb8, 0x20, 0x10, 0, 0, // mov eax, 0x1020
        0xd9, 0xe8, // fld1
        0xff, 0xd0, // call eax
        0xd9, 0x1d, 0x00, 0x30, 0, 0, // fstp dword [0x3000]
        0xd9, 0x1d, 0x04, 0x30, 0, 0,    // fstp dword [0x3004]
        0xf4, // hlt
    ];
    code.resize(0x20, 0x90);
    code.extend([
        0xd9, 0xeb, // fldpi
        0xc3, // ret
    ]);
    compare(&code, |_| {});
}

#[test]
fn folded_addresses_that_wrap_around_4_gib_match_the_interpreter() {
    let code = [
        0xbb, 0xf0, 0xff, 0xff, 0xff, // mov ebx, 0xfffffff0
        0xbe, 0x10, 0x30, 0, 0, // mov esi, 0x3010
        0x8b, 0x83, 0x10, 0x30, 0, 0, // mov eax, [ebx+0x3010]: 0x3000
        0x01, 0x83, 0x14, 0x30, 0, 0, // add [ebx+0x3014], eax
        0x8b, 0x0c, 0x33, // mov ecx, [ebx+esi]: 0x3000
        0x89, 0x4b, 0x7f, // mov [ebx+0x7f], ecx: 0x6f
        0xb9, 0xfc, 0xff, 0xff, 0xff, // mov ecx, -4
        0x8b, 0x14, 0x8e, // mov edx, [esi+ecx*4]: an index counting up to 0
        0xbf, 0x10, 0x30, 0, 0, // mov edi, 0x3010
        0x8b, 0x57, 0xf0, // mov edx, [edi-0x10]: no wrap
        0x8d, 0x47, 0x00, // lea eax, [edi]
        0x0f, 0xc1, 0x40, 0x04, // xadd [eax+4], eax: the store uses the old EAX
        0x87, 0x47, 0x08, // xchg [edi+8], eax
        0xf4, // hlt
    ];
    let stats = compare(&code, |_| {});
    assert!(stats.wrapped_accesses >= 1, "the wrapping accesses never took the folded path: {stats:?}");
}

#[test]
fn an_instruction_across_a_page_does_not_reuse_the_folded_operand_before_it() {
    let mut code = vec![0x90; 0xff9];
    code.extend([
        0x8b, 0x44, 0x24, 0x0c, // mov eax, [esp+0xc]
        0x68, 0xc0, 0x99, 0x8b, 0x08, // push 0x088b99c0, ending on the next page
        0x5b, // pop ebx
        0xf4, // hlt
    ]);
    compare(&code, |_| {});
}

#[test]
fn bulk_rep_movs_and_stos_match_the_interpreter_with_overlaps() {
    let ops: [&[u8]; 6] = [&[0xf3, 0xa4], &[0xf3, 0x66, 0xa5], &[0xf3, 0xa5], &[0xf3, 0xaa], &[0xf3, 0x66, 0xab], &[0xf3, 0xab]];
    for (op, df) in ops.iter().flat_map(|op| [(op, false), (op, true)]) {
        for count in [0u32, 1, 3, 4, 15, 16, 17, 33, 100] {
            for gap in [-40i32, -17, -16, -15, -8, -1, 1, 4, 15, 16, 17, 64, 400] {
                let mut code = op.to_vec();
                code.push(0xf4);
                let src = 0x3000u32;
                let dst = (src as i32 + gap) as u32;
                let mut a = flat_cpu(0x1000, 0x8000);
                (a.regs[6], a.regs[7], a.regs[1], a.regs[0]) = (src as u64, dst as u64, count as u64, 0x1234_56a5);
                if df {
                    a.eflags |= x86::cpu::flags::DF;
                }
                let mut b = a.clone();
                let mut bus_a = bus_with(0x1000, &code);
                let mut bus_b = bus_with(0x1000, &code);
                for (i, byte) in bus_a.ram.as_mut_slice()[0x2c00..0x3800].iter_mut().enumerate() {
                    *byte = (i * 7 + 3) as u8;
                }
                bus_b.ram.as_mut_slice()[0x2c00..0x3800].copy_from_slice(&bus_a.ram.as_slice()[0x2c00..0x3800]);
                run_interp(&mut a, &mut bus_a);
                run_jit(&mut b, &mut bus_b);
                assert_eq!(a.regs, b.regs, "{op:02x?} df {df} count {count} gap {gap}: registers");
                assert!(bus_a.ram.as_slice() == bus_b.ram.as_slice(), "{op:02x?} df {df} count {count} gap {gap}: memory");
            }
        }
    }
}

#[test]
fn an_overlapping_rep_movs_survives_a_page_fault_in_the_middle() {
    let ops: [&[u8]; 3] = [&[0xf3, 0xa4], &[0xf3, 0x66, 0xa5], &[0xf3, 0xa5]];
    let handler = [
        0x80, 0x0d, 0x10, 0x10, 0x01, 0, 2, // or byte [0x1_1010], 2: page 0x4000 becomes writable
        0x0f, 0x01, 0x3d, 0, 0x40, 0, 0, // invlpg [0x4000]
        0x83, 0xc4, 0x04, // add esp, 4
        0xcf, // iretd
    ];
    for ((op, count), df) in ops.iter().zip([48, 24, 12]).flat_map(|op| [(op, false), (op, true)]) {
        for gap in [-16i32, -15, -12, -8, -4, 4, 8, 12, 15, 16] {
            for start in [0, 1, 4, 8, 11, 12, 15] {
                let dst = if df { 0x4000 + start } else { 0x4000 - 16 - start };
                let mut code = vec![0u8; 0x140];
                code[..op.len()].copy_from_slice(op);
                code[op.len()] = 0xf4;
                code[0x40..0x40 + handler.len()].copy_from_slice(&handler);
                code[0x88..0x98].copy_from_slice(&[0xff, 0xff, 0, 0, 0, 0x9a, 0xcf, 0, 0xff, 0xff, 0, 0, 0, 0x92, 0xcf, 0]);
                code[0x130..0x138].copy_from_slice(&[0x40, 0x10, 0x08, 0, 0, 0x8e, 0, 0]);
                let mut a = flat_cpu(0x1000, 0x8000);
                (a.gdtr.base, a.gdtr.limit) = (0x1080, 0x17);
                (a.idtr.base, a.idtr.limit) = (0x10c0, 0x7f);
                (a.regs[6], a.regs[7], a.regs[1]) = ((dst - gap) as u32 as u64, dst as u64, count as u64);
                if df {
                    a.eflags |= x86::cpu::flags::DF;
                }
                let mut b = a.clone();
                let (mut bus_a, mut bus_b) = (bus_with(0x1000, &code), bus_with(0x1000, &code));
                for (cpu, bus) in [(&mut a, &mut bus_a), (&mut b, &mut bus_b)] {
                    paged(cpu, bus, false);
                    let ram = bus.ram.as_mut_slice();
                    ram[0x1_1010..0x1_1014].copy_from_slice(&0x4005u32.to_le_bytes());
                    for (i, byte) in ram[0x3c00..0x4400].iter_mut().enumerate() {
                        *byte = (i * 7 + 3) as u8;
                    }
                }
                run_interp(&mut a, &mut bus_a);
                run_jit(&mut b, &mut bus_b);
                let case = format!("{op:02x?} df {df} gap {gap} start {start}");
                assert_eq!(a.cr2 & !0xfff, 0x4000, "{case}: the copy must fault");
                assert_eq!(a.regs, b.regs, "{case}: registers");
                let copied = |bus: &FlatBus| bus.ram.as_slice()[0x3c00..0x4400].to_vec();
                assert!(copied(&bus_a) == copied(&bus_b), "{case}: memory");
            }
        }
    }
}

#[test]
fn enter_faults_when_its_final_stack_pointer_is_not_writable() {
    let mut code = vec![0u8; 0x140];
    code[..5].copy_from_slice(&[0xc8, 0x40, 0, 0, 0xf4]); // enter 0x40, 0; hlt
    code[0x40] = 0xf4;
    code[0x88..0x98].copy_from_slice(&[0xff, 0xff, 0, 0, 0, 0x9a, 0xcf, 0, 0xff, 0xff, 0, 0, 0, 0x92, 0xcf, 0]);
    code[0x130..0x138].copy_from_slice(&[0x40, 0x10, 0x08, 0, 0, 0x8e, 0, 0]);
    let mut a = flat_cpu(0x1000, 0x8040);
    (a.gdtr.base, a.gdtr.limit) = (0x1080, 0x17);
    (a.idtr.base, a.idtr.limit) = (0x10c0, 0x7f);
    let mut b = a.clone();
    let (mut bus_a, mut bus_b) = (bus_with(0x1000, &code), bus_with(0x1000, &code));
    for (cpu, bus) in [(&mut a, &mut bus_a), (&mut b, &mut bus_b)] {
        paged(cpu, bus, false);
        bus.ram.as_mut_slice()[0x1101c..0x11020].copy_from_slice(&0x7005u32.to_le_bytes());
    }
    run_interp(&mut a, &mut bus_a);
    run_jit(&mut b, &mut bus_b);
    for cpu in [&a, &b] {
        assert_eq!((cpu.cr2, cpu.eip, cpu.regs[4]), (0x7ffc, 0x1041, 0x8040 - 16));
    }
}

#[test]
fn lazy_fpu_switches_of_cr0_ts_stay_translated() {
    let code = [
        0x0f, 0x20, 0xc0, // mov eax, cr0
        0x83, 0xc8, 0x0a, // or eax, 0xa: TS and MP, as XP's context switch sets them
        0x0f, 0x22, 0xc0, // mov cr0, eax
        0x0f, 0x20, 0xc3, // mov ebx, cr0
        0x0f, 0x06, // clts
        0x0f, 0x20, 0xc1, // mov ecx, cr0
        0xd9, 0xe8, // fld1
        0xd9, 0x1d, 0x00, 0x30, 0, 0,    // fstp dword [0x3000]
        0xf4, // hlt
    ];
    let stats = compare(&code, |_| {});
    assert!(stats.interp_exits <= 1, "TS changes or the x87 code after CLTS left translated code: {stats:?}");
}

#[test]
fn setting_cr0_ts_between_sse_instructions_of_one_block_faults_the_second() {
    sse_after_setting_ts(&[0x0f, 0x29, 0x05, 0x00, 0x30, 0, 0]); // movaps [0x3000], xmm0
}

#[test]
fn sse_arithmetic_faults_once_cr0_ts_is_set() {
    sse_after_setting_ts(&[0x0f, 0x58, 0xc1]); // addps xmm0, xmm1
    in_tier2(|| sse_after_setting_ts(&[0xeb, 0x00, 0x0f, 0x58, 0xc1])); // jmp to the next instruction first
}

#[test]
fn sse_arithmetic_stays_translated_after_clts() {
    let code = [
        0x0f, 0x20, 0xc0, // mov eax, cr0
        0x83, 0xc8, 0x08, // or eax, 8: TS
        0x0f, 0x22, 0xc0, // mov cr0, eax
        0x0f, 0x06, // clts
        0x0f, 0x58, 0xc0, // addps xmm0, xmm0
        0xf4, // hlt
    ];
    let stats = compare(&code, |c| c.cr4 |= x86::cpu::cr4::OSFXSR);
    assert!(stats.interp_exits <= 1, "arithmetic after CLTS left translated code: {stats:?}");
}

/// Runs `sse`, which must raise #NM, after SSE code and a MOV CR0 that sets TS.
fn sse_after_setting_ts(sse: &[u8]) {
    let mut code = vec![0u8; 0x100];
    let set_ts = [
        0x0f, 0x28, 0xc1, // movaps xmm0, xmm1
        0x0f, 0x20, 0xc0, // mov eax, cr0
        0x83, 0xc8, 0x08, // or eax, 8: TS
        0x0f, 0x22, 0xc0, // mov cr0, eax
    ];
    let program = [&set_ts[..], sse, &[0x43, 0xf4]].concat(); // inc ebx; hlt
    code[..program.len()].copy_from_slice(&program);
    code[0x40] = 0xf4;
    code[0x88..0x98].copy_from_slice(&[0xff, 0xff, 0, 0, 0, 0x9a, 0xcf, 0, 0xff, 0xff, 0, 0, 0, 0x92, 0xcf, 0]);
    code[0xf8..0x100].copy_from_slice(&[0x40, 0x10, 0x08, 0, 0, 0x8e, 0, 0]);
    compare(&code, |c| {
        c.cr4 |= x86::cpu::cr4::OSFXSR;
        c.xmm[1] = 0x1234_5678_9abc_def0_0fed_cba9_8765_4321;
        c.gdtr.base = 0x1080;
        c.gdtr.limit = 0x17;
        c.idtr.base = 0x10c0;
        c.idtr.limit = 0x3f;
    });
}

#[test]
fn a_run_of_sse_instructions_checks_once_and_keeps_xmm_in_registers() {
    let mut code = Vec::new();
    for i in 0..8 {
        code.extend([0x0f, 0x58, 0xc1]); // addps xmm0, xmm1
        if i == 3 {
            code.extend([0xf3, 0x0f, 0x11, 0x05, 0x00, 0x30, 0, 0]); // movss [0x3000], xmm0
        }
    }
    code.push(0xf4);
    let (_, entries) = runtime::build(runtime::Board { smp: false, hole: true }, Space::Low32);
    let c = translate::compile(
        0x1000,
        x86::cpuid::Model::Core2.isa(),
        &mut code::Code::new(&mut Default::default(), 0x1000, |a: u64| code.get(a.wrapping_sub(0x1000) as usize).copied()),
        0x4010_0000,
        0x4000_0000,
        &entries,
        true,
        true,
        false,
        false,
        None,
        None,
    );
    let (first, last) = (c.boundaries[0].0 as usize, c.boundaries[8].0 as usize);
    let words = &c.code[first..last];
    let ldr_state = |off: usize| 0xb940_0000 | ((off / 4) as u32) << 10 | 28 << 5;
    let sse_checks = words.iter().filter(|&&w| w & !0x1f == ldr_state(state::SSE_FP_OK)).count();
    let fpcr_reads = words.iter().filter(|&&w| w & !0x1f == 0xd53b_4400).count();
    let xmm_stores = words
        .iter()
        .filter(|&&w| w & 0xffc0_03e0 == 0x3d80_0000 | 28 << 5 && (state::XMM..state::XMM + 128).contains(&((((w >> 10) & 0xfff) * 16) as usize)))
        .count();
    assert!(sse_checks <= 1, "{sse_checks} SSE_FP_OK checks: each SSE instruction must not check the state again");
    assert!(fpcr_reads <= 1, "{fpcr_reads} FPCR reads: leaving x87 mode must happen once per run of SSE code");
    assert_eq!(xmm_stores, 0, "XMM results must stay in registers between SSE instructions");
}

#[test]
fn sse_code_between_x87_instructions_keeps_the_x87_state_in_registers() {
    let code = [
        0xd9, 0x05, 0x00, 0x30, 0, 0, // fld dword [0x3000]
        0x0f, 0x58, 0xc1, // addps xmm0, xmm1
        0xd9, 0x05, 0x04, 0x30, 0, 0, // fld dword [0x3004]
        0x0f, 0x59, 0xc1, // mulps xmm0, xmm1
        0xde, 0xc1, // faddp
        0xd9, 0x1d, 0x08, 0x30, 0, 0,    // fstp dword [0x3008]
        0xf4, // hlt
    ];
    let (_, entries) = runtime::build(runtime::Board { smp: false, hole: true }, Space::Low32);
    let c = translate::compile(
        0x1000,
        x86::cpuid::Model::Core2.isa(),
        &mut code::Code::new(&mut Default::default(), 0x1000, |a: u64| code.get(a.wrapping_sub(0x1000) as usize).copied()),
        0x4010_0000,
        0x4000_0000,
        &entries,
        true,
        true,
        false,
        false,
        None,
        None,
    );
    let (first, last) = (c.boundaries[0].0 as usize, c.boundaries[6].0 as usize);
    let x87_entries = c.code[first..last].iter().filter(|&&w| w & !0x1f == 0xb940_0000 | ((state::X87_OK / 4) as u32) << 10 | 28 << 5).count();
    assert_eq!(x87_entries, 1, "SSE instructions must not make the x87 code after them enter x87 mode again");
    compare(&code, |c| {
        c.cr4 |= x86::cpu::cr4::OSFXSR;
        c.xmm[1] = 0x3f80_0000_4000_0000_4040_0000_4080_0000;
    });
}

#[test]
fn rep_ret_runs_translated() {
    let code = [
        0xb9, 0x40, 0, 0, 0, // mov ecx, 64
        0xe8, 0x04, 0, 0, 0,    // call +4
        0x49, // dec ecx
        0x75, 0xf8, // jnz -8
        0xf4, // hlt
        0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, // inc eax, past the interpreter's tail
        0xf3, 0xc3, // repz ret
    ];
    let stats = compare(&code, |_| {});
    assert!(stats.interp_exits < 8, "glibc returns with repz ret, so each one leaving translated code is slow: {stats:?}");
}

#[test]
fn prefixed_branches_and_parity_conditions_run_translated() {
    let mut code = vec![
        0xb9, 0x40, 0, 0, 0, // mov ecx, 64
        0x89, 0xc8, // loop: mov eax, ecx
        0x83, 0xe0, 0x07, // and eax, 7
        0x0f, 0x9a, 0xc3, // setp bl
        0x0f, 0x9b, 0xc7, // setnp bh
        0x01, 0xde, // add esi, ebx
        0x0f, 0x4a, 0xf9, // cmovp edi, ecx
        0x0f, 0x4b, 0xd1, // cmovnp edx, ecx
        0x83, 0xf8, 0x03, // cmp eax, 3
        0xf2, 0x7a, 0x01, // bnd jp +1
        0x45, // inc ebp
        0xf3, 0x7b, 0x01, // rep jnp +1
        0x4d, // dec ebp
        0x85, 0xc0, // test eax, eax
        0x0f, 0x8a, 0x01, 0, 0, 0,    // jp +1
        0x47, // inc edi
        0xf2, 0xe8, 0x0c, 0, 0, 0, // bnd call +12
    ];
    code.extend([0x90; 12]); // past the interpreter's tail
    code.extend([0x49, 0xf2, 0x75, 0xcb, 0xf4]); // dec ecx; bnd jnz loop; hlt
    code.extend([0x40, 0xf2, 0xc3]); // inc eax; bnd ret
    let stats = compare(&code, |_| {});
    assert!(stats.interp_exits < 8, "Firefox's builds branch on parity after UCOMISS and prefix branches: {stats:?}");
}

#[test]
fn bit_tests_with_a_register_index_match_the_interpreter() {
    let mut rng = Rng(0xb17);
    for round in 0..200 {
        let mut code = Vec::new();
        for _ in 0..20 {
            let op = [0xa3, 0xab, 0xb3, 0xbb][rng.below(4) as usize];
            let (reg, rm) = (rng.below(4) as u8, rng.below(4) as u8);
            match rng.below(3) {
                0 => code.extend([0x0f, op, modrm_rr(reg, rm)]),
                _ => code.extend([0x0f, op, 0x80 | reg << 3 | 6, 0x00, 0x01, 0, 0]), // [esi+0x100]
            }
            code.extend([0x0f, 0x92, 0xc0 | rng.below(8) as u8]); // setc r8
        }
        code.push(0xf4);
        let hex: Vec<String> = code.iter().map(|b| format!("{b:02x}")).collect();
        let mut vals = [0u32; 4];
        for v in vals.iter_mut() {
            *v = match rng.below(3) {
                0 => rng.below(64 * 8),
                1 => rng.below(64 * 8).wrapping_neg(),
                _ => rng.next(),
            };
        }
        let mut a = flat_cpu(0x1000, 0x8000);
        a.regs[..4].copy_from_slice(&vals.map(u64::from));
        a.regs[6] = 0x3100;
        let mut b = a.clone();
        let mut bus_a = bus_with(0x1000, &code);
        let mut bus_b = bus_with(0x1000, &code);
        for k in 0..0x200 {
            let byte = rng.next() as u8;
            bus_a.ram.as_mut_slice()[0x2f00 + k] = byte;
            bus_b.ram.as_mut_slice()[0x2f00 + k] = byte;
        }
        let in_range = vals.iter().all(|&v| (v as i32) >= -0x800 && (v as i32) < 0x800);
        if !in_range {
            a.regs[..4].iter_mut().zip(b.regs[..4].iter_mut()).for_each(|(x, y)| {
                *x &= 0x3ff;
                *y = *x;
            });
        }
        run_interp(&mut a, &mut bus_a);
        let stats = run_jit(&mut b, &mut bus_b);
        assert_eq!(a.regs, b.regs, "round {round} registers\ncode: {}", hex.join(" "));
        assert_eq!(a.eflags & x86::cpu::flags::CF, b.eflags & x86::cpu::flags::CF, "round {round} CF\ncode: {}", hex.join(" "));
        assert!(bus_a.ram.as_slice() == bus_b.ram.as_slice(), "round {round} memory\ncode: {}", hex.join(" "));
        assert!(stats.interp_exits < 4, "round {round}: {stats:?}");
    }
}

#[test]
fn kernel_reads_of_the_pm_timer_stay_translated() {
    for mask in [0xff_ffff, u32::MAX] {
        pm_timer_reads_stay_translated(mask);
    }
}

fn pm_timer_reads_stay_translated(mask: u32) {
    const PORT: u16 = 0x408;
    let mul = 0x2622_0000_0000_0000u64;
    let add = 12345u64;
    let mut code = vec![0xb9, 0x40, 0, 0, 0, 0x66, 0xba, 0x08, 0x04]; // mov ecx, 64; mov dx, 0x408
    code.extend([0xed, 0x89, 0xc3]); // loop: in eax, dx; mov ebx, eax
    code.extend([0x90; 12]);
    code.extend([0x49, 0x75, 0xee]); // dec ecx; jnz loop
    code.extend([0x66, 0xba, 0x09, 0x04, 0xed, 0xf4]); // mov dx, 0x409; in eax, dx; hlt
    let mut cpu = flat_cpu(0x1000, 0x8000);
    let mut bus = bus_with(0x1000, &code);
    let formula = || (((x86::cpu::host_ticks() as u128 * mul as u128) >> 64) as u64).wrapping_add(add) as u32 & mask;
    let before = formula();
    let stats = run_jit_with(&mut cpu, &mut bus, |j| j.set_pm_timer(Some((PORT, mul, add, mask))), |_| {});
    let after = formula();
    let read = cpu.regs[3];
    assert!(read.wrapping_sub(before as u64) & u64::from(mask) <= (after.wrapping_sub(before) & mask) as u64, "{before:#x} {read:#x} {after:#x}");
    assert_eq!(cpu.regs[0], 0xffff_ffff, "other ports still reach the bus");
    assert!(stats.interp_exits < 8, "XP's QueryPerformanceCounter reads the PM timer constantly: {stats:?}");
}

#[test]
fn one_operand_mul_and_imul_run_translated() {
    let mut code = vec![
        0xb9, 0x40, 0, 0, 0, // mov ecx, 64
        0xc7, 0x05, 0x00, 0x30, 0, 0, 0x07, 0xf0, 0xff, 0xff, // mov dword [0x3000], -4089
        0xb8, 0x39, 0x30, 0, 0, // loop: mov eax, 12345
        0xf7, 0x2d, 0x00, 0x30, 0, 0, // imul dword [0x3000]
        0x01, 0xd6, // add esi, edx
        0xf7, 0xe9, // imul ecx
        0x01, 0xc7, // add edi, eax
        0xf7, 0x25, 0x00, 0x30, 0, 0, // mul dword [0x3000]
        0x01, 0xd3, // add ebx, edx
    ];
    code.extend([0x90; 12]); // past the interpreter's tail
    code.extend([0x49, 0x75, 0xd8, 0xf4]); // dec ecx; jnz loop; hlt
    let stats = compare(&code, |_| {});
    assert!(stats.interp_exits < 8, "one-operand IMUL is common in XP and Linux and must not leave translated code: {stats:?}");
}

#[test]
fn popf_changes_to_ac_and_id_reach_the_cpu() {
    let code = [
        0x9c, // pushfd
        0x81, 0x34, 0x24, 0x00, 0x00, 0x24, 0x00, // xor dword [esp], AC | ID
        0x9d, // popfd
        0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, // run on in translated code
        0xf4,
    ];
    let mut a = flat_cpu(0x1000, 0x8000);
    let mut b = a.clone();
    let mut bus_a = bus_with(0x1000, &code);
    let mut bus_b = bus_with(0x1000, &code);
    run_interp(&mut a, &mut bus_a);
    run_jit(&mut b, &mut bus_b);
    assert_eq!(a.eflags, b.eflags);
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }

    fn below(&mut self, n: u32) -> u32 {
        self.next() % n
    }

    /// A general register other than ESP.
    fn reg(&mut self) -> u8 {
        let r = self.below(7) as u8;
        if r >= 4 { r + 1 } else { r }
    }
}

fn modrm_rr(reg: u8, rm: u8) -> u8 {
    0xc0 | reg << 3 | rm
}

fn random_insn(rng: &mut Rng, out: &mut Vec<u8>) {
    let mem = |out: &mut Vec<u8>, reg: u8, slot: u32| {
        out.push(reg << 3 | 5);
        out.extend((0x3000 + slot * 4).to_le_bytes());
    };
    match rng.below(41) {
        40 => match rng.below(6) {
            0 => out.extend([0x66, [0x98, 0x99][rng.below(2) as usize]]),
            1 => out.extend([0x66, [0x91, 0x92, 0x93, 0x95, 0x96, 0x97][rng.below(6) as usize]]),
            2 => out.extend([0x66, 0x6b, modrm_rr(rng.reg(), rng.reg()), rng.next() as u8]),
            3 => out.extend([0x66, 0x0f, 0xaf, modrm_rr(rng.reg(), rng.reg())]),
            4 => {
                if rng.below(2) == 0 {
                    out.extend([0x66, 0xf7]);
                } else {
                    out.push(0xf6);
                }
                out.push(modrm_rr(4 + rng.below(2) as u8, rng.reg()));
            }
            _ => {
                let signed = rng.below(2) as u8;
                let wide = rng.below(2) == 0;
                if wide {
                    out.extend(if signed == 1 { vec![0x66, 0x99] } else { vec![0x66, 0x31, 0xd2] });
                    out.extend([0x66, 0xbb]);
                    out.extend(((rng.next() as u16 & 0x7fff) | 1).to_le_bytes());
                    out.extend([0x66, 0xf7, 0xf3 | signed << 3]);
                } else {
                    out.extend(if signed == 1 { vec![0x66, 0x98] } else { vec![0x66, 0x25, 0xff, 0x00] });
                    out.extend([0xb3, (rng.next() as u8 & 0x7f) | 1, 0xf6, 0xf3 | signed << 3]);
                }
            }
        },
        38 | 39 => match rng.below(8) {
            6 => out.push([0x9e, 0x9f][rng.below(2) as usize]),
            0 => out.extend([[0x06, 0x0e, 0x1e][rng.below(3) as usize], 0x58 + rng.reg()]),
            1 => out.extend([0x0f, [0xa0, 0xa8][rng.below(2) as usize], 0x58 + rng.reg()]),
            2 => {
                out.extend([0x50 + rng.reg(), 0x8f]);
                if rng.below(2) == 0 {
                    out.push(modrm_rr(0, rng.reg()));
                } else {
                    mem(out, 0, rng.below(4));
                }
            }
            3 => out.extend([0x60, 0x83, 0xc0 + rng.reg(), rng.next() as u8, 0x61]),
            4 => out.push(0x90 + rng.reg()),
            5 => out.extend([0xf7, modrm_rr(4 + rng.below(2) as u8, rng.below(8) as u8)]),
            _ => {
                out.extend([0x0f, 0xbc + rng.below(2) as u8]);
                if rng.below(2) == 0 {
                    out.push(modrm_rr(rng.reg(), rng.reg()));
                } else {
                    mem(out, rng.reg(), rng.below(4));
                }
            }
        },
        36 | 37 => match rng.below(9) {
            0 => out.extend([0x0f, 0xc8 + rng.reg()]),
            1 => {
                let kind = [0, 1, 4, 5, 6, 7][rng.below(6) as usize];
                match rng.below(3) {
                    0 => out.extend([0xc0, modrm_rr(kind, rng.below(8) as u8), rng.below(40) as u8]),
                    1 => out.extend([0xd0, modrm_rr(kind, rng.below(8) as u8)]),
                    _ => out.extend([0xd2, modrm_rr(kind, rng.below(8) as u8)]),
                }
            }
            2 => {
                let kind = [0, 1, 4, 5, 6, 7][rng.below(6) as usize];
                match rng.below(3) {
                    0 => out.extend([0x66, 0xc1, modrm_rr(kind, rng.reg()), rng.below(40) as u8]),
                    1 => out.extend([0x66, 0xd1, modrm_rr(kind, rng.reg())]),
                    _ => out.extend([0x66, 0xd3, modrm_rr(kind, rng.reg())]),
                }
            }
            3 => {
                let r = rng.reg();
                out.extend([0x9c, 0x58 + r]);
            }
            4 => {
                let r = rng.reg();
                out.extend([0x81, modrm_rr(4, r)]);
                out.extend(0x0cd5u32.to_le_bytes());
                out.extend([0x50 + r, 0x9d]);
            }
            5 => {
                if rng.below(2) == 0 {
                    out.extend([0x0f, 0xba, modrm_rr(4 + rng.below(4) as u8, rng.reg()), rng.next() as u8]);
                } else {
                    out.extend([0x66, 0x0f, 0xba, modrm_rr(4 + rng.below(4) as u8, rng.reg()), rng.next() as u8]);
                }
            }
            6 => {
                out.extend([0x0f, 0xba, (4 + rng.below(4) as u8) << 3 | 5]);
                out.extend((0x3000 + rng.below(4) * 4).to_le_bytes());
                out.push(rng.next() as u8);
            }
            7 => out.push([0xf5, 0xf8, 0xf9][rng.below(3) as usize]),
            _ => {
                out.extend([0x0f, 0x18, (rng.below(4) as u8) << 3 | 5]);
                out.extend((0x3000u32).to_le_bytes());
            }
        },
        34 | 35 => match rng.below(10) {
            0 => out.extend([0xc1, modrm_rr(rng.below(2) as u8, rng.reg()), rng.below(40) as u8]),
            1 => out.extend([0xd1, modrm_rr(rng.below(2) as u8, rng.reg())]),
            2 => out.extend([0xd3, modrm_rr(rng.below(2) as u8, rng.reg())]),
            3 => {
                if rng.below(3) == 0 {
                    out.extend([0xf6, modrm_rr(0, rng.below(8) as u8), rng.next() as u8]);
                } else if rng.below(3) == 0 {
                    out.extend([0xff, modrm_rr(6, rng.reg())]);
                } else if rng.below(2) == 0 {
                    out.extend([0xf6, modrm_rr(2 + rng.below(2) as u8, rng.below(8) as u8)]);
                } else {
                    out.extend([0x66, 0xf7, modrm_rr(2 + rng.below(2) as u8, rng.reg())]);
                }
            }
            4 => {
                if rng.below(2) == 0 {
                    out.extend([0x66, 0x40 + rng.reg() + 8 * rng.below(2) as u8]);
                } else {
                    out.extend([0x66, 0xff, modrm_rr(rng.below(2) as u8, rng.reg())]);
                }
            }
            5 | 6 => {
                let op = if rng.below(2) == 0 { 0xc1 } else { 0xb1 };
                match rng.below(3) {
                    0 => out.extend([0x0f, op, modrm_rr(rng.reg(), rng.reg())]),
                    1 => out.extend([0x0f, op - 1, modrm_rr(rng.below(8) as u8, rng.below(8) as u8)]),
                    _ => {
                        out.extend([0x0f, op]);
                        mem(out, rng.reg(), rng.below(4));
                    }
                }
            }
            7 => {
                out.extend([0x0f, 0xc7, 1 << 3 | 5]);
                out.extend((0x3000 + rng.below(2) * 8).to_le_bytes());
            }
            8 => {
                let op = [0xa4, 0xa5, 0xac, 0xad][rng.below(4) as usize];
                out.extend([0x0f, op]);
                if rng.below(2) == 0 {
                    out.push(modrm_rr(rng.reg(), rng.reg()));
                } else {
                    mem(out, rng.reg(), rng.below(4));
                }
                if op & 1 == 0 {
                    out.push(rng.below(40) as u8);
                }
            }
            _ => {
                out.extend([0x0f, 0x2b, (rng.below(8) as u8) << 3 | 5]);
                out.extend((0x3000 + rng.below(4) * 16).to_le_bytes());
            }
        },
        30 => {
            out.extend([0xbe]);
            out.extend((0x3000 + rng.below(16)).to_le_bytes());
            out.extend([0xbf]);
            out.extend((0x3040 + rng.below(16)).to_le_bytes());
            out.extend([0xb9]);
            out.extend(rng.below(6).to_le_bytes());
            let prefix = [0xf3, 0xf2, 0x90][rng.below(3) as usize];
            let op = [0xa4, 0xa5, 0xaa, 0xab, 0xa6, 0xa7, 0xae, 0xaf, 0xac][rng.below(9) as usize];
            out.extend([prefix, op]);
        }
        31 => {
            out.extend([0x31, 0xd2]);
            out.extend([0xbb]);
            out.extend((rng.next() | 1).to_le_bytes());
            out.extend([0xf7, 0xf3]);
        }
        32 => {
            out.extend([0x99, 0xbb]);
            out.extend(((rng.next() >> 1) | 1).to_le_bytes());
            out.extend([0xf7, 0xfb]);
        }
        33 => match rng.below(4) {
            0 => out.push([0xfc, 0xfd, 0xfc][rng.below(3) as usize]),
            1 => out.extend([0xfe, modrm_rr(rng.below(2) as u8, rng.below(8) as u8)]),
            2 => {
                out.extend([0x66, 0xf7, modrm_rr(0, rng.reg())]);
                out.extend((rng.next() as u16).to_le_bytes());
            }
            _ => {
                out.extend([0xf0, 0x01]);
                out.push(rng.reg() << 3 | 5);
                out.extend((0x3000 + rng.below(4) * 4).to_le_bytes());
            }
        },
        20 => {
            let ops = [0x01, 0x03, 0x09, 0x0b, 0x11, 0x13, 0x19, 0x1b, 0x21, 0x23, 0x29, 0x2b, 0x31, 0x33, 0x39, 0x3b, 0x85, 0x89, 0x8b, 0x87];
            out.extend([0x66, ops[rng.below(ops.len() as u32) as usize], modrm_rr(rng.reg(), rng.reg())]);
        }
        21 => {
            let op = [0, 1, 4, 5, 6, 7][rng.below(6) as usize];
            if rng.below(2) == 0 {
                out.extend([0x66, 0x81, modrm_rr(op, rng.reg())]);
                out.extend((rng.next() as u16).to_le_bytes());
            } else {
                out.extend([0x66, 0x83, modrm_rr(op, rng.reg()), rng.next() as u8]);
            }
        }
        22 => {
            out.extend([0x66, 0xb8 + rng.reg()]);
            out.extend((rng.next() as u16).to_le_bytes());
        }
        23 => out.extend([0x89, 0xe5, 0xc9]),
        24 => {
            out.push([0xa1, 0xa3, 0xa0, 0xa2][rng.below(4) as usize]);
            out.extend((0x3000 + rng.below(4) * 4).to_le_bytes());
        }
        25 => out.extend([0xd3, modrm_rr([4, 5, 7][rng.below(3) as usize], rng.reg())]),
        26 => out.extend([[0x86, 0x87][rng.below(2) as usize], modrm_rr(rng.reg(), rng.reg())]),
        27 => match rng.below(4) {
            0 => out.extend([0xf7, modrm_rr(4, rng.reg())]),
            3 => out.extend([0xf7, modrm_rr(5, rng.reg())]),
            1 => out.extend([0x6b, modrm_rr(rng.reg(), rng.reg()), rng.next() as u8]),
            _ => {
                out.extend([0x69, modrm_rr(rng.reg(), rng.reg())]);
                out.extend(rng.next().to_le_bytes());
            }
        },
        28 => out.push([0x98, 0x99, 0xfa, 0xfb][rng.below(4) as usize]),
        29 => out.extend([0xe3, 0x01, 0x40 + rng.reg()]),
        0 | 1 => {
            let ops = [0x01, 0x03, 0x09, 0x0b, 0x11, 0x13, 0x19, 0x1b, 0x21, 0x23, 0x29, 0x2b, 0x31, 0x33, 0x39, 0x3b];
            out.push(ops[rng.below(16) as usize]);
            out.push(modrm_rr(rng.reg(), rng.reg()));
        }
        2 => {
            let op = rng.below(8) as u8;
            if rng.below(2) == 0 {
                out.extend([0x81, modrm_rr(op, rng.reg())]);
                out.extend(rng.next().to_le_bytes());
            } else {
                out.extend([0x83, modrm_rr(op, rng.reg()), rng.next() as u8]);
            }
        }
        3 => {
            let ops = [0x01, 0x03, 0x29, 0x2b, 0x31, 0x39, 0x89, 0x8b];
            out.push(ops[rng.below(8) as usize]);
            mem(out, rng.reg(), rng.below(4));
        }
        4 => {
            let ops = [0x00, 0x02, 0x08, 0x0a, 0x10, 0x12, 0x18, 0x1a, 0x20, 0x22, 0x28, 0x2a, 0x30, 0x32, 0x38, 0x3a, 0x84, 0x88, 0x8a];
            out.push(ops[rng.below(ops.len() as u32) as usize]);
            out.push(modrm_rr(rng.below(8) as u8, rng.below(8) as u8));
        }
        5 => {
            let op = rng.below(8) as u8;
            out.extend([0x80, modrm_rr(op, rng.below(8) as u8), rng.next() as u8]);
        }
        6 => out.push(if rng.below(2) == 0 { 0x40 } else { 0x48 } + rng.reg()),
        7 => {
            let kind = [4, 5, 7][rng.below(3) as usize];
            if rng.below(2) == 0 {
                out.extend([0xc1, modrm_rr(kind, rng.reg()), rng.below(40) as u8]);
            } else {
                out.extend([0xd1, modrm_rr(kind, rng.reg())]);
            }
        }
        8 => {
            out.extend([0x85, modrm_rr(rng.reg(), rng.reg())]);
        }
        9 => {
            out.extend([0x0f, 0xaf, modrm_rr(rng.reg(), rng.reg())]);
        }
        10 => {
            let op = [0xb6, 0xb7, 0xbe, 0xbf][rng.below(4) as usize];
            out.extend([0x0f, op, modrm_rr(rng.reg(), rng.below(8) as u8)]);
        }
        11 => {
            let cc = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 12, 13, 14, 15][rng.below(14) as usize];
            if rng.below(2) == 0 {
                out.extend([0x0f, 0x90 + cc, modrm_rr(0, rng.below(8) as u8)]);
            } else {
                out.extend([0x0f, 0x40 + cc, modrm_rr(rng.reg(), rng.reg())]);
            }
        }
        12 => out.extend([0xf7, modrm_rr(2 + rng.below(2) as u8, rng.reg())]),
        13 => {
            let r = rng.reg();
            out.extend([0x50 + rng.reg(), 0x58 + r]);
        }
        14 => {
            let cc = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 12, 13, 14, 15][rng.below(14) as usize];
            out.extend([0x70 + cc, 0x01, 0x40 + rng.reg()]);
        }
        15 => {
            out.extend([0x8d, 0x44 | rng.reg() << 3, rng.reg() << 3 | rng.reg(), rng.next() as u8]);
        }
        16 => {
            out.push(0xb8 + rng.reg());
            out.extend(rng.next().to_le_bytes());
        }
        17 => out.extend([0xa8, rng.next() as u8]),
        18 => {
            out.push(0xa9);
            out.extend(rng.next().to_le_bytes());
        }
        _ => {
            out.extend([0xf7, modrm_rr(0, rng.reg())]);
            out.extend(rng.next().to_le_bytes());
        }
    }
}

#[test]
fn random_programs_match_the_interpreter() {
    let mut rng = Rng(0x86_5109);
    let mut interp_exits = 0;
    let mut translated = 0;
    for round in 0..300 {
        let mut code = Vec::new();
        for _ in 0..40 {
            random_insn(&mut rng, &mut code);
        }
        code.push(0xf4);
        let regs: Vec<u32> = (0..8).map(|_| rng.next()).collect();
        let flags = rng.next() & ARITH_MASK;
        let xmm: Vec<u128> = (0..8).map(|_| (rng.next() as u128) << 96 | (rng.next() as u128) << 32 | rng.next() as u128).collect();
        let result = std::panic::catch_unwind(|| {
            compare(&code, |c| {
                for (i, v) in regs.iter().enumerate() {
                    if i != 4 {
                        c.regs[i] = *v as u64;
                    }
                }
                c.eflags |= flags;
                c.cr4 |= x86::cpu::cr4::OSFXSR;
                c.xmm[..8].copy_from_slice(&xmm);
            })
        });
        match result {
            Ok(stats) => {
                interp_exits += stats.interp_exits;
                translated += stats.translated_insns;
            }
            Err(e) => {
                let hex: Vec<String> = code.iter().map(|b| format!("{b:02x}")).collect();
                panic!("round {round} differs: {:?}\ncode: {}", e.downcast_ref::<String>(), hex.join(" "));
            }
        }
    }
    // Besides each final HLT, only string instructions running with DF=1 use the interpreter.
    assert!(interp_exits < 360 || moving::on(), "{interp_exits} interpreter exits");
    assert!(translated > 300 * 40);
}

#[test]
fn random_programs_with_forward_branches_match_the_interpreter() {
    let mut rng = Rng(0x5b_10c5);
    for round in 0..400 {
        let mut insns: Vec<Vec<u8>> = Vec::new();
        for _ in 0..30 {
            let mut one = Vec::new();
            match rng.below(6) {
                0 => one.extend([0x9c, 0x58 + rng.reg()]),
                1 => one.push(0x9f),
                2 => one.extend([0x0f, 0x90 + rng.below(16) as u8, modrm_rr(0, rng.below(8) as u8)]),
                _ => random_insn(&mut rng, &mut one),
            }
            insns.push(one);
        }
        let mut at = vec![0; insns.len() + 1];
        let mut out = Vec::new();
        let mut fixups = Vec::new();
        for (i, one) in insns.iter().enumerate() {
            if rng.below(3) == 0 {
                let to = (i + 1 + rng.below(6) as usize).min(insns.len());
                fixups.push((out.len(), to));
                out.extend([0x70 + rng.below(16) as u8, 0]);
            }
            at[i] = out.len();
            out.extend(one);
        }
        at[insns.len()] = out.len();
        for (pos, to) in fixups {
            out[pos + 1] = i8::try_from(at[to] - (pos + 2)).unwrap_or(0) as u8;
        }
        out.push(0xf4);
        let regs: Vec<u32> = (0..8).map(|_| rng.next()).collect();
        let flags = rng.next() & ARITH_MASK;
        let result = std::panic::catch_unwind(|| {
            compare(&out, |c| {
                for (i, v) in regs.iter().enumerate() {
                    if i != 4 {
                        c.regs[i] = *v as u64;
                    }
                }
                c.eflags |= flags;
                c.cr4 |= x86::cpu::cr4::OSFXSR;
            })
        });
        if let Err(e) = result {
            let hex: Vec<String> = out.iter().map(|b| format!("{b:02x}")).collect();
            panic!("round {round} differs: {:?}\ncode: {}", e.downcast_ref::<String>(), hex.join(" "));
        }
    }
}

#[test]
fn user_mode_code_matches_the_interpreter() {
    let code = [
        0xb8, 0x05, 0, 0, 0, // mov eax, 5
        0x01, 0xc0, // add eax, eax
        0x50, // push eax
        0x5b, // pop ebx
        0xfa, // cli: #GP at CPL 3 (IOPL 0), handled by the interpreter
    ];
    let mut a = flat_cpu(0x1000, 0x8000);
    for seg in &mut a.segs {
        seg.selector |= 3;
        seg.attr |= 3 << 5;
    }
    let mut b = a.clone();
    let mut bus_a = bus_with(0x1000, &code);
    let mut bus_b = bus_with(0x1000, &code);
    for _ in 0..5 {
        interp::step(&mut a, &mut bus_a);
    }
    let _vm = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut jit = unsafe { Jit::new(bus_b.ram.as_ptr(), RAM).unwrap() };
    assert!(supported(&b));
    let exit = jit.run(&mut b, &mut bus_b).unwrap();
    assert!(matches!(exit, RunExit::Interp(_)));
    assert_eq!(a.regs, b.regs);
    assert_eq!(a.eip, b.eip);
    assert_eq!(jit.stats.translated_insns, 4);
}

#[test]
fn long_mode_runs_with_64_bit_code_and_flat_compatibility_mode() {
    let mut cpu = flat_cpu(0x1000, 0x8000);
    assert!(supported(&cpu));
    cpu.model = x86::cpuid::Model::Athlon64;
    assert!(supported(&cpu));
    cpu.long_mode = true;
    assert!(!supported(&cpu), "compatibility mode in the kernel");
    for seg in &mut cpu.segs {
        seg.selector |= 3;
        seg.attr |= 3 << 5;
    }
    assert!(supported(&cpu), "compatibility mode");
    cpu.segs[x86::cpu::DS].base = 0x1000;
    assert!(!supported(&cpu), "compatibility mode with a segment base");
    cpu.segs[1].attr = cpu.segs[1].attr & !x86::cpu::attr::DB | x86::cpu::attr::L;
    assert!(supported(&cpu), "64-bit mode");
    cpu.eip = 1 << 47;
    assert!(!supported(&cpu), "RIP that is not canonical");
}

#[test]
fn popf_at_cpl_3_changes_if_only_with_iopl_3() {
    let code = [0x9c, 0x58, 0x25, 0xff, 0xfd, 0xff, 0xff, 0x50, 0x9d, 0x9c, 0x5b, 0xcd, 0x80]; // pushfd; pop eax; and eax, ~IF; push eax; popfd; pushfd; pop ebx; int 0x80
    for iopl in [0, x86::cpu::flags::IOPL] {
        let mut a = flat_cpu(0x1000, 0x8000);
        for seg in &mut a.segs {
            seg.selector |= 3;
            seg.attr |= 3 << 5;
        }
        a.eflags |= x86::cpu::flags::IF | iopl;
        let mut b = a.clone();
        let (mut bus_a, mut bus_b) = (bus_with(0x1000, &code), bus_with(0x1000, &code));
        while a.eip != 0x100b {
            interp::step(&mut a, &mut bus_a);
        }
        let _vm = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut jit = unsafe { Jit::new(bus_b.ram.as_ptr(), RAM).unwrap() };
        while b.eip != 0x100b {
            jit.run(&mut b, &mut bus_b).unwrap();
        }
        assert_eq!((a.regs, a.eflags), (b.regs, b.eflags), "IOPL {iopl:x}");
        assert_eq!(b.regs[3] as u32 & x86::cpu::flags::IF == 0, iopl != 0);
    }
}

#[test]
fn user_mode_rdtsc_stays_translated_unless_cr4_tsd_is_set() {
    let code = [
        0xb8, 0x05, 0, 0, 0, // mov eax, 5
        0x0f, 0x31, // rdtsc
        0x89, 0xc3, // mov ebx, eax
        0xfa, // cli: #GP at CPL 3 (IOPL 0), handled by the interpreter
    ];
    for tsd in [false, true] {
        let mut cpu = flat_cpu(0x1000, 0x8000);
        for seg in &mut cpu.segs {
            seg.selector |= 3;
            seg.attr |= 3 << 5;
        }
        if tsd {
            cpu.cr4 |= x86::cpu::cr4::TSD;
        }
        cpu.start_host_tsc();
        let mut bus = bus_with(0x1000, &code);
        let _vm = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut jit = unsafe { Jit::new(bus.ram.as_ptr(), RAM).unwrap() };
        let before = cpu.read_tsc();
        let exit = jit.run(&mut cpu, &mut bus).unwrap();
        assert!(matches!(exit, RunExit::Interp(_)));
        if tsd {
            assert_eq!(cpu.eip, 0x1005, "with CR4.TSD, RDTSC at CPL 3 must leave for the interpreter's #GP");
            assert_eq!(cpu.regs[0], 5);
        } else {
            assert_eq!(jit.stats.translated_insns, 3, "RDTSC at CPL 3 should run translated up to the CLI");
            assert_eq!(cpu.regs[3], cpu.regs[0]);
            let tsc = cpu.regs[2] << 32 | cpu.regs[0];
            assert!(before <= tsc && tsc <= cpu.read_tsc(), "the guest TSC must follow the host clock");
        }
    }
}

#[test]
fn instruction_across_a_page_end() {
    let mut code = vec![0x90; 0xffd];
    code.extend([0xb8, 0x78, 0x56, 0x34, 0x12, 0x40, 0xf4]);
    let stats = compare(&code, |_| {});
    assert_eq!(stats.interp_exits, 1, "only the final HLT should be interpreted");

    let mut cpu = flat_cpu(0x1000, 0x8000);
    let mut bus = bus_with(0x1000, &code);
    let _vm = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut jit = unsafe { Jit::new(bus.ram.as_ptr(), RAM).unwrap() };
    for round in 0..2 {
        cpu.eip = 0x1000;
        cpu.halted = false;
        while !cpu.halted {
            jit.run(&mut cpu, &mut bus).unwrap();
        }
        assert_eq!(cpu.regs[0], if round == 0 { 0x1234_5679 } else { 0x9934_5679 });
        bus.ram.as_mut_slice()[0x2001] = 0x99;
    }
}

#[test]
fn code_rewritten_every_iteration_matches_the_interpreter() {
    let code = [
        0xb9, 0x40, 0, 0, 0, // mov ecx, 64
        0x88, 0x0d, 0x0d, 0x10, 0, 0, // loop: mov [0x100d], cl (imm of the next mov)
        0xb8, 0, 0, 0, 0, // mov eax, imm32
        0x01, 0xc3, // add ebx, eax
        0x49, // dec ecx
        0x75, 0xf0, // jnz loop
        0xf4,
    ];
    let stats = compare(&code, |c| c.regs[3] = 0);
    assert!(stats.stale_blocks > 0, "the page should have switched to self-checking blocks: {stats:?}");
}

#[test]
fn a_stale_self_checking_block_keeps_the_mmx_registers() {
    let code = [
        0xb9, 0x40, 0, 0, 0, // mov ecx, 64
        0x88, 0x0d, 0x0c, 0x10, 0, 0, // loop: mov [0x100c], cl (imm of the next mov)
        0xb8, 0, 0, 0, 0, // mov eax, imm32
        0x0f, 0x6e, 0xd0, // movd mm2, eax
        0x0f, 0xfe, 0xc2, // paddd mm0, mm2
        0xeb, 0x00, // jmp next
        0x0f, 0x77, // emms
        0xd9, 0xe8, // fld1, which leaves mm0 alone
        0xeb, 0x00, // jmp next
        0xd8, 0xc0, // fadd st0, st0
        0xdd, 0xd8, // fstp st0
        0x49, // dec ecx
        0x75, 0xe0, // jnz loop
        0x0f, 0x7e, 0xc0, // movd eax, mm0
        0xf4,
    ];
    let stats = compare(&code, |_| {});
    assert!(stats.stale_blocks > 0, "the page should have switched to self-checking blocks: {stats:?}");
}

#[test]
fn rewritten_x87_code_leaves_its_self_checking_block_cleanly() {
    let code = [
        0xb9, 0x40, 0, 0, 0, // mov ecx, 64
        0xd9, 0xee, // fldz
        0x88, 0x0d, 0x0f, 0x10, 0, 0, // loop: mov [0x100f], cl (imm of the next mov)
        0xb8, 0, 0, 0, 0, // mov eax, imm32
        0x01, 0xc3, // add ebx, eax
        0xdb, 0x05, 0x00, 0x30, 0x00, 0x00, // fild dword [0x3000]
        0xdd, 0xd9, // fstp st(1)
        0xff, 0x05, 0x00, 0x30, 0x00, 0x00, // inc dword [0x3000]
        0x49, // dec ecx
        0x75, 0xe2, // jnz loop
        0xf4,
    ];
    let mut a = flat_cpu(0x1000, 0x8000);
    let mut b = a.clone();
    let mut bus_a = bus_with(0x1000, &code);
    let mut bus_b = bus_with(0x1000, &code);
    run_interp(&mut a, &mut bus_a);
    let stats = run_jit(&mut b, &mut bus_b);
    assert!(stats.stale_blocks > 0, "the page should have switched to self-checking blocks: {stats:?}");
    assert_eq!(a.regs, b.regs);
    assert_eq!(a.fpu, b.fpu, "a stale self-checking block must not lose or misplace cached x87 values");
    assert!(bus_a.ram.as_slice() == bus_b.ram.as_slice(), "memory differs");
}

#[test]
fn atomics_match_the_interpreter_when_the_compare_succeeds() {
    let programs: [&[u8]; 6] = [
        &[0xa1, 0, 0x30, 0, 0, 0xf0, 0x0f, 0xb1, 0x0d, 0, 0x30, 0, 0, 0xf4],
        &[0xa0, 0, 0x30, 0, 0, 0xf0, 0x0f, 0xb0, 0x2d, 0, 0x30, 0, 0, 0xf4],
        &[0x8b, 0x05, 0, 0x30, 0, 0, 0x8b, 0x15, 4, 0x30, 0, 0, 0xf0, 0x0f, 0xc7, 0x0d, 0, 0x30, 0, 0, 0xf4],
        &[0xf0, 0x0f, 0xc1, 0x1d, 0, 0x30, 0, 0, 0xf4],
        &[0x89, 0xc1, 0x0f, 0xb1, 0xc8, 0xf4],
        &[0x0f, 0xb1, 0xc0, 0xf4],
    ];
    for code in programs {
        compare(code, |c| {
            c.regs[1] = 0x1111_2222;
            c.regs[3] = 0x3333_4444;
            c.regs[5] = 0x5555_6666;
        });
    }
}

#[test]
fn word_atomics_run_translated_and_match_the_interpreter() {
    let programs: [&[u8]; 6] = [
        &[0x66, 0xc7, 0x05, 0, 0x30, 0, 0, 1, 0, 0xb9, 0, 0x30, 0, 0, 0x66, 0xb8, 0xff, 0xff, 0x66, 0xf0, 0x0f, 0xc1, 0x01, 0x66, 0x48, 0xf4],
        &[0x66, 0xc7, 0x05, 0, 0x30, 0, 0, 0x34, 0x12, 0x66, 0xa1, 0, 0x30, 0, 0, 0x66, 0xf0, 0x0f, 0xb1, 0x0d, 0, 0x30, 0, 0, 0xf4],
        &[0x66, 0xc7, 0x05, 0, 0x30, 0, 0, 0x34, 0x12, 0x66, 0xf0, 0x0f, 0xb1, 0x0d, 0, 0x30, 0, 0, 0xf4],
        &[0x66, 0xb8, 0xff, 0x7f, 0x66, 0xbb, 1, 0, 0x66, 0x0f, 0xc1, 0xd8, 0xf4],
        &[0x66, 0x0f, 0xb1, 0xd9, 0xf4],
        &[0x66, 0x89, 0xd8, 0x66, 0x0f, 0xb1, 0xd9, 0xf4],
    ];
    for code in programs {
        let stats = compare(code, |c| {
            c.regs[0] = 0xaaaa_0000;
            c.regs[1] = 0x1111_2222;
            c.regs[3] = 0x3333_4444;
        });
        assert_eq!(stats.interp_exits, 1, "only the final HLT should be interpreted: {code:02x?}");
    }
}

/// Identity-maps the first 4 MiB through a page table at 0x11000 (or one PSE
/// page) and turns paging on, so shadow faults go through the in-VM walk.
fn paged(cpu: &mut Cpu, bus: &mut FlatBus, big: bool) {
    let mem = bus.ram.as_mut_slice();
    let pde = if big { 0x87u32 } else { 0x11007 };
    mem[0x10000..0x10004].copy_from_slice(&pde.to_le_bytes());
    for i in 0..1024u32 {
        let pte = (i << 12) | 7;
        let at = 0x11000 + i as usize * 4;
        mem[at..at + 4].copy_from_slice(&pte.to_le_bytes());
    }
    cpu.cr3 = 0x10000;
    cpu.cr4 |= x86::cpu::cr4::PSE | x86::cpu::cr4::OSFXSR;
    cpu.cr0 |= x86::cpu::cr0::PG | x86::cpu::cr0::WP;
}

/// Identity-maps the first 4 MiB through PAE tables: the PDPT at 0x10000, the
/// directory at 0x11000 and, without `big`, page tables at 0x12000 and 0x13000.
fn paged_pae(cpu: &mut Cpu, bus: &mut FlatBus, big: bool) {
    let mem = bus.ram.as_mut_slice();
    let put = |mem: &mut [u8], at: usize, v: u64| mem[at..at + 8].copy_from_slice(&v.to_le_bytes());
    put(mem, 0x10000, 0x11001);
    for d in 0..2u64 {
        let pde = if big { d << 21 | 0x87 } else { (0x12000 + (d << 12)) | 7 };
        put(mem, 0x11000 + 8 * d as usize, pde);
        for i in 0..512u64 {
            put(mem, 0x12000 + (d as usize) * 0x1000 + 8 * i as usize, (d << 21 | i << 12) | 7);
        }
    }
    cpu.model = x86::cpuid::Model::Core2;
    cpu.cr3 = 0x10000;
    cpu.cr4 |= x86::cpu::cr4::PAE | x86::cpu::cr4::OSFXSR;
    cpu.cr0 |= x86::cpu::cr0::PG | x86::cpu::cr0::WP;
}

#[test]
fn mapping_a_page_again_and_again_does_not_grow_its_list_of_writers() {
    let mut code = vec![0xb8, 0, 0, 1, 0]; // mov eax, 0x10000
    code.extend([0x43; 64]); // inc ebx, enough of them to go back into the VM
    code.extend([0xa3, 0, 0x50, 0, 0]); // mov [0x5000], eax
    code.extend([0x83, 0x25, 0x28, 0x20, 1, 0, 0xdf]); // and dword [0x12028], ~0x20: not accessed
    code.extend([0x0f, 0x22, 0xd8]); // mov cr3, eax
    code.extend([0x49, 0x75, 0xae]); // dec ecx; jnz to the first inc
    code.push(0xf4); // hlt
    let mut cpu = flat_cpu(0x1000, 0x8000);
    let mut bus = bus_with(0x1000, &code);
    paged_pae(&mut cpu, &mut bus, false);
    cpu.cr4 |= x86::cpu::cr4::PGE;
    cpu.regs[1] = 200;
    let check = |jit: &mut Jit| {
        assert!(jit.stats.vm_fills + jit.stats.shadow_fills > 200, "the page was not mapped again: {:?}", jit.stats);
        let longest = jit.writable.iter().flat_map(|w| w.values()).map(Vec::len).max();
        assert!(longest.is_none_or(|n| n <= 16), "memory use grows with every fill");
    };
    run_jit_with(&mut cpu, &mut bus, |_| {}, check);
}

#[test]
fn pae_fills_in_the_vm_follow_every_level_and_2m_pages() {
    let code = [
        0xa1, 0x00, 0x30, 0x12, 0x40, // mov eax, [0x4012_3000]: PDPTE 1, PTE 0x123
        0x8b, 0x1d, 0x20, 0x43, 0x65, 0x00, // mov ebx, [0x0065_4320]: a 2 MiB page at PDE 3
        0x8b, 0x0d, 0x00, 0xf0, 0x1f, 0x00, // mov ecx, [0x001f_f000]: PTE 0x1ff
        0xc7, 0x05, 0x04, 0x30, 0x12, 0x40, 0xaa, 0x55, 0, 0,    // mov dword [0x4012_3004], 0x55aa
        0xf4, // hlt
    ];
    let setup = |cpu: &mut Cpu, bus: &mut FlatBus| {
        paged_pae(cpu, bus, false);
        let mem = bus.ram.as_mut_slice();
        let put = |mem: &mut [u8], at: usize, v: u64| mem[at..at + 8].copy_from_slice(&v.to_le_bytes());
        put(mem, 0x10008, 0x14001);
        put(mem, 0x14000, 0x15007);
        put(mem, 0x15000 + 0x123 * 8, 0x5_0007);
        put(mem, 0x11000 + 3 * 8, 0x20_0087);
        for (at, v) in [(0x5_0000usize, 0x1111_1111u32), (0x25_4320, 0x2222_2222), (0x1f_f000, 0x3333_3333)] {
            mem[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
    };
    let mut a = flat_cpu(0x1000, 0x8000);
    let mut b = a.clone();
    let mut bus_a = bus_with(0x1000, &code);
    let mut bus_b = bus_with(0x1000, &code);
    setup(&mut a, &mut bus_a);
    setup(&mut b, &mut bus_b);
    run_interp(&mut a, &mut bus_a);
    let stats = run_jit(&mut b, &mut bus_b);
    assert_eq!((a.regs[0], a.regs[3], a.regs[1]), (0x1111_1111, 0x2222_2222, 0x3333_3333));
    assert_eq!(a.regs, b.regs);
    assert!(bus_a.ram.as_slice() == bus_b.ram.as_slice(), "memory or Accessed/Dirty bits differ");
    // The first access to each new 2 MiB region makes a shadow table on the host.
    assert!(stats.vm_fills >= 2, "only {} fills ran in the VM", stats.vm_fills);
}

#[test]
fn xd_pages_take_data_and_refuse_code() {
    let code = [
        0xa1, 0x00, 0x00, 0x05, 0x00, // mov eax, [0x5_0000]
        0x89, 0x05, 0x04, 0x00, 0x05, 0x00, // mov [0x5_0004], eax
        0xbb, 0x00, 0x00, 0x05, 0x00, // mov ebx, 0x5_0000
        0xff, 0xe3, // jmp ebx
    ];
    let results = [false, true].map(|jit| {
        let mut cpu = flat_cpu(0x1000, 0x8000);
        let mut bus = bus_with(0x1000, &code);
        paged_pae(&mut cpu, &mut bus, false);
        cpu.model = x86::cpuid::Model::CoreDuo;
        cpu.no_execute = true;
        let mem = bus.ram.as_mut_slice();
        mem[0x12000 + 0x50 * 8 + 7] = 0x80;
        mem[0x5_0000..0x5_0004].copy_from_slice(&[0xf4, 0x90, 0x90, 0x90]);
        // The IDT's entry 14 leads to a HLT.
        mem[0x6070..0x6078].copy_from_slice(&[0x00, 0x70, 0x08, 0x00, 0x00, 0x8e, 0x00, 0x00]);
        mem[0x7000] = 0xf4;
        cpu.idtr = x86::cpu::DescriptorTable { base: 0x6000, limit: 0x7ff };
        mem[0x6808..0x6810].copy_from_slice(&[0xff, 0xff, 0, 0, 0, 0x9b, 0xcf, 0]);
        cpu.gdtr = x86::cpu::DescriptorTable { base: 0x6800, limit: 0xf };
        if jit {
            run_jit(&mut cpu, &mut bus);
        } else {
            run_interp(&mut cpu, &mut bus);
        }
        (cpu.regs, cpu.eip, cpu.cr2, bus.ram.as_slice()[0x5_0004])
    });
    assert_eq!((results[0].1, results[0].2, results[0].3), (0x7001, 0x5_0000, 0xf4));
    assert_eq!(results[0], results[1]);
}

#[test]
fn cr3_switches_in_the_vm_drop_the_old_non_global_mappings() {
    let code = [
        0xbb, 0x00, 0x00, 0x02, 0x00, // mov ebx, 0x20000
        0xba, 0x00, 0x00, 0x01, 0x00, // mov edx, 0x10000
        0xb9, 0x05, 0, 0, 0, // mov ecx, 5
        0xa1, 0x00, 0x50, 0, 0, // loop: mov eax, [0x5000]
        0x01, 0xc6, // add esi, eax
        0x0f, 0x22, 0xdb, // mov cr3, ebx
        0xa1, 0x00, 0x50, 0, 0, // mov eax, [0x5000]
        0x01, 0xc7, // add edi, eax
        0x0f, 0x22, 0xda, // mov cr3, edx
        0x49, // dec ecx
        0x75, 0xe9, // jnz loop
        0xf4, // hlt
    ];
    let setup = |cpu: &mut Cpu, bus: &mut FlatBus| {
        paged(cpu, bus, false);
        let mem = bus.ram.as_mut_slice();
        for (dir, table, data) in [(0x10000usize, 0x11000usize, 0x5000u32), (0x20000, 0x21000, 0x6000)] {
            mem[dir..dir + 4].copy_from_slice(&(table as u32 | 7).to_le_bytes());
            for i in 0..1024u32 {
                let pte = if i == 5 { data | 7 } else { i << 12 | 0x107 };
                mem[table + 4 * i as usize..table + 4 * i as usize + 4].copy_from_slice(&pte.to_le_bytes());
            }
        }
        mem[0x5000..0x5004].copy_from_slice(&0x1111_1111u32.to_le_bytes());
        mem[0x6000..0x6004].copy_from_slice(&0x2222_2222u32.to_le_bytes());
        cpu.cr4 |= x86::cpu::cr4::PGE;
    };
    let mut a = flat_cpu(0x1000, 0x8000);
    let mut b = a.clone();
    let mut bus_a = bus_with(0x1000, &code);
    let mut bus_b = bus_with(0x1000, &code);
    setup(&mut a, &mut bus_a);
    setup(&mut b, &mut bus_b);
    run_interp(&mut a, &mut bus_a);
    let stats = run_jit(&mut b, &mut bus_b);
    assert_eq!(a.regs, b.regs);
    assert_eq!((a.regs[6], a.regs[7]), (0x5555_5555, 0xaaaa_aaaa));
    assert!(stats.vm_cr3_switches >= 8, "CR3 writes left translated code: {stats:?}");
}

#[test]
fn code_at_an_address_hypervisor_framework_reads_as_an_smccc_query_runs() {
    let code = [
        0xb8, 0x03, 0xff, 0x00, 0x83, // mov eax, 0x8300ff03
        0xff, 0xe0, // jmp eax
    ];
    let target = [
        0x40, // inc eax
        0xf4, // hlt
    ];
    let mut a = flat_cpu(0x1000, 0x8000);
    let mut bus_a = bus_with(0x1000, &code);
    paged(&mut a, &mut bus_a, false);
    let mem = bus_a.ram.as_mut_slice();
    mem[0x10000 + 4 * (0x8300_ff03usize >> 22)..][..4].copy_from_slice(&0x12007u32.to_le_bytes());
    let pte_at = 0x12000 + 4 * ((0x8300_ff03usize >> 12) & 0x3ff);
    mem[pte_at..pte_at + 4].copy_from_slice(&0x5007u32.to_le_bytes());
    mem[0x5f03..0x5f03 + target.len()].copy_from_slice(&target);
    let mut b = a.clone();
    let mut bus_b = bus_with(0, &[]);
    bus_b.ram.as_mut_slice().copy_from_slice(bus_a.ram.as_slice());
    run_interp(&mut a, &mut bus_a);
    run_jit(&mut b, &mut bus_b);
    assert_eq!(a.regs, b.regs);
    assert_eq!(b.regs[0], 0x8300_ff04);
}

#[test]
fn invlpg_in_the_vm_drops_the_old_mapping() {
    let code = [
        0x8b, 0x35, 0x00, 0x50, 0, 0, // mov esi, [0x5000]
        0xc7, 0x05, 0x14, 0x10, 0x01, 0x00, 0x07, 0x60, 0, 0, // mov dword [0x11014], 0x6007: PTE of 0x5000
        0x0f, 0x01, 0x3d, 0x00, 0x50, 0, 0, // invlpg [0x5000]
        0x8b, 0x3d, 0x00, 0x50, 0, 0,    // mov edi, [0x5000]
        0xf4, // hlt
    ];
    let setup = |cpu: &mut Cpu, bus: &mut FlatBus| {
        paged(cpu, bus, false);
        let mem = bus.ram.as_mut_slice();
        mem[0x5000..0x5004].copy_from_slice(&0x1111_1111u32.to_le_bytes());
        mem[0x6000..0x6004].copy_from_slice(&0x2222_2222u32.to_le_bytes());
    };
    let mut a = flat_cpu(0x1000, 0x8000);
    let mut b = a.clone();
    let mut bus_a = bus_with(0x1000, &code);
    let mut bus_b = bus_with(0x1000, &code);
    setup(&mut a, &mut bus_a);
    setup(&mut b, &mut bus_b);
    run_interp(&mut a, &mut bus_a);
    let stats = run_jit(&mut b, &mut bus_b);
    assert_eq!(a.regs, b.regs);
    assert_eq!((b.regs[6], b.regs[7]), (0x1111_1111, 0x2222_2222));
    assert!(stats.interp_exits <= 1, "INVLPG left translated code: {stats:?}");
}

#[test]
fn interpreted_invlpgs_drop_their_pages_without_a_full_flush() {
    let mut code = vec![
        0x8b, 0x35, 0x00, 0x50, 0, 0, // mov esi, [0x5000]
        0x8b, 0x2d, 0x00, 0x70, 0, 0, // mov ebp, [0x7000]
        0xc7, 0x05, 0x14, 0x10, 0x01, 0x00, 0x07, 0x60, 0, 0, // mov dword [0x11014], 0x6007: PTE of 0x5000
        0xc7, 0x05, 0x1c, 0x10, 0x01, 0x00, 0x07, 0x60, 0, 0, // mov dword [0x1101c], 0x6007: PTE of 0x7000
        0xe4, 0x80, // in al, 0x80, after which the interpreter goes on
        0x0f, 0x01, 0x3d, 0x00, 0x50, 0, 0, // invlpg [0x5000]
        0x0f, 0x01, 0x3d, 0x00, 0x70, 0, 0, // invlpg [0x7000]
    ];
    // Enough NOPs that the interpreter hands back to translated code.
    code.extend([0x90; 16]);
    code.extend([
        0x8b, 0x3d, 0x00, 0x50, 0, 0, // mov edi, [0x5000]
        0x8b, 0x1d, 0x00, 0x70, 0, 0,    // mov ebx, [0x7000]
        0xf4, // hlt
    ]);
    let setup = |cpu: &mut Cpu, bus: &mut FlatBus| {
        paged(cpu, bus, false);
        let mem = bus.ram.as_mut_slice();
        mem[0x5000..0x5004].copy_from_slice(&0x1111_1111u32.to_le_bytes());
        mem[0x6000..0x6004].copy_from_slice(&0x2222_2222u32.to_le_bytes());
        mem[0x7000..0x7004].copy_from_slice(&0x3333_3333u32.to_le_bytes());
    };
    let mut a = flat_cpu(0x1000, 0x8000);
    let mut b = a.clone();
    let mut bus_a = bus_with(0x1000, &code);
    let mut bus_b = bus_with(0x1000, &code);
    setup(&mut a, &mut bus_a);
    setup(&mut b, &mut bus_b);
    run_interp(&mut a, &mut bus_a);
    let stats = run_jit(&mut b, &mut bus_b);
    assert_eq!(a.regs, b.regs);
    assert_eq!((b.regs[6], b.regs[5]), (0x1111_1111, 0x3333_3333));
    assert_eq!((b.regs[7], b.regs[3]), (0x2222_2222, 0x2222_2222));
    assert_eq!(stats.flush_multi_avoided, 1, "the INVLPGs fell back to a full shadow flush: {stats:?}");
}

/// Calls a routine at linear 0x5000, writes its page, remaps the page to
/// physical 0x6000 holding `copy` and calls it again.
fn run_moved_routine(copy: &[u8]) -> (Cpu, Stats) {
    let routine = [0xb8, 0x05, 0, 0, 0, 0x01, 0xd8, 0xc3]; // mov eax, 5; add eax, ebx; ret
    let mut code = vec![0xe8, 0xfb, 0x3f, 0, 0]; // call 0x5000
    code.extend([0x89, 0xc1]); // mov ecx, eax
    code.extend([0xc7, 0x05, 0x00, 0x58, 0, 0, 0x78, 0x56, 0x34, 0x12]); // mov dword [0x5800], 0x12345678
    code.extend([0xc7, 0x05, 0x14, 0x10, 0x01, 0x00, 0x07, 0x60, 0, 0]); // mov dword [0x11014], 0x6007: PTE of 0x5000
    code.extend([0x0f, 0x01, 0x3d, 0x00, 0x50, 0, 0]); // invlpg [0x5000]
    let rel = 0x5000u32.wrapping_sub(0x1000 + code.len() as u32 + 5);
    code.push(0xe8);
    code.extend(rel.to_le_bytes()); // call 0x5000
    code.push(0xf4); // hlt
    let setup = |cpu: &mut Cpu, bus: &mut FlatBus| {
        paged(cpu, bus, false);
        cpu.regs[3] = 0x100;
        let mem = bus.ram.as_mut_slice();
        mem[0x5000..0x5000 + routine.len()].copy_from_slice(&routine);
        mem[0x6000..0x6000 + copy.len()].copy_from_slice(copy);
    };
    let mut a = flat_cpu(0x1000, 0x8000);
    let mut b = a.clone();
    let mut bus_a = bus_with(0x1000, &code);
    let mut bus_b = bus_with(0x1000, &code);
    setup(&mut a, &mut bus_a);
    setup(&mut b, &mut bus_b);
    run_interp(&mut a, &mut bus_a);
    let stats = run_jit(&mut b, &mut bus_b);
    assert_eq!(a.regs, b.regs);
    assert_eq!(b.regs[1], 0x105, "translated code miscomputes before its page moves");
    (b, stats)
}

#[test]
fn blocks_move_to_an_identical_copy_of_their_page() {
    let (cpu, stats) = run_moved_routine(&[0xb8, 0x05, 0, 0, 0, 0x01, 0xd8, 0xc3]);
    assert_eq!(cpu.regs[0], 0x105);
    assert!(stats.revived_blocks >= 1, "the copy was translated again: {stats:?}");
}

#[test]
fn blocks_do_not_move_to_a_page_with_other_code() {
    let (cpu, stats) = run_moved_routine(&[0xb8, 0x07, 0, 0, 0, 0x01, 0xd8, 0xc3]);
    assert_eq!(cpu.regs[0], 0x107, "the old translation ran on the changed copy");
    assert_eq!(stats.revived_blocks, 0, "changed code reused stale translations: {stats:?}");
}

#[test]
fn random_programs_match_the_interpreter_with_paging() {
    fuzz_paged(0x5ad077, paged);
}

#[test]
fn random_programs_match_the_interpreter_with_pae_paging() {
    fuzz_paged(0x5ad078, paged_pae);
}

fn fuzz_paged(seed: u64, paged: fn(&mut Cpu, &mut FlatBus, bool)) {
    let mut rng = Rng(seed);
    let mut fills = 0;
    for round in 0..200 {
        let mut code = Vec::new();
        for _ in 0..40 {
            random_insn(&mut rng, &mut code);
        }
        code.push(0xf4);
        let regs: Vec<u32> = (0..8).map(|_| rng.next()).collect();
        let big = round % 2 == 1;
        let mut a = flat_cpu(0x1000, 0x8000);
        for (i, v) in regs.iter().enumerate() {
            if i != 4 {
                a.regs[i] = *v as u64;
            }
        }
        let mut b = a.clone();
        let mut bus_a = bus_with(0x1000, &code);
        let mut bus_b = bus_with(0x1000, &code);
        paged(&mut a, &mut bus_a, big);
        paged(&mut b, &mut bus_b, big);
        run_interp(&mut a, &mut bus_a);
        if std::env::var_os("DBG").is_some() {
            eprintln!("round {round} code at 0x4d: {:02x?} interp regs {:08x?}", &code[0x40..0x58], a.regs);
        }
        let stats = run_jit(&mut b, &mut bus_b);
        fills += stats.vm_fills;
        let hex: Vec<String> = code.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(a.regs, b.regs, "round {round} registers\ncode: {}", hex.join(" "));
        assert_eq!(a.eflags & ARITH_MASK, b.eflags & ARITH_MASK, "round {round} flags");
        let (ma, mb) = (bus_a.ram.as_slice(), bus_b.ram.as_slice());
        if let Some(i) = (0..RAM).find(|&i| ma[i] != mb[i]) {
            panic!("round {round}: memory differs at {i:#x}: interp {:#04x} jit {:#04x}\ncode: {}", ma[i], mb[i], hex.join(" "));
        }
    }
    assert!(fills > 0, "the in-VM walk never ran");
}

#[test]
fn a_page_fault_after_sse_code_in_the_same_block_keeps_the_xmm_results() {
    let mut code = vec![0u8; 0x140];
    code[..22].copy_from_slice(&[
        0x0f, 0x28, 0xc1, // movaps xmm0, xmm1
        0x0f, 0x58, 0xc2, // addps xmm0, xmm2
        0x0f, 0x59, 0xdb, // mulps xmm3, xmm3
        0x66, 0x0f, 0xfe, 0xe5, // paddd xmm4, xmm5
        0xa1, 0x00, 0x50, 0, 0, // mov eax, [0x5000]: not present
        0x0f, 0x28, 0xf0, // movaps xmm6, xmm0
        0xf4, // hlt
    ]);
    code[0x40] = 0xf4;
    code[0x88..0x98].copy_from_slice(&[0xff, 0xff, 0, 0, 0, 0x9a, 0xcf, 0, 0xff, 0xff, 0, 0, 0, 0x92, 0xcf, 0]);
    code[0x130..0x138].copy_from_slice(&[0x40, 0x10, 0x08, 0, 0, 0x8e, 0, 0]);
    let mut a = flat_cpu(0x1000, 0x8000);
    a.gdtr.base = 0x1080;
    a.gdtr.limit = 0x17;
    a.idtr.base = 0x10c0;
    a.idtr.limit = 0x7f;
    for i in 0..8 {
        a.xmm[i] = 0x3f80_0000_4000_0000_4040_0000_4080_0000u128.rotate_left(8 * i as u32) ^ (i as u128 * 0x1111);
    }
    let mut b = a.clone();
    let mut bus_a = bus_with(0x1000, &code);
    let mut bus_b = bus_with(0x1000, &code);
    for (cpu, bus) in [(&mut a, &mut bus_a), (&mut b, &mut bus_b)] {
        paged(cpu, bus, false);
        bus.ram.as_mut_slice()[0x11014..0x11018].copy_from_slice(&0u32.to_le_bytes());
    }
    run_interp(&mut a, &mut bus_a);
    run_jit(&mut b, &mut bus_b);
    assert_eq!(a.eip, b.eip, "both must stop in the #PF handler");
    assert_eq!(a.cr2, 0x5000, "the load must fault");
    for i in 0..8 {
        assert_eq!(a.xmm[i], b.xmm[i], "xmm{i} lost what the SSE code before the fault computed");
    }
}

#[test]
fn sse_results_survive_the_back_edge_of_an_x87_loop() {
    let code = [
        0xd9, 0xe8, // fld1
        0xd9, 0xee, // fldz
        0xb9, 0x08, 0, 0, 0, // mov ecx, 8
        0xeb, 0x00, // jmp loop: the loop starts its own block
        0x0f, 0x58, 0xc1, // loop: addps xmm0, xmm1
        0xd8, 0xc1, // fadd st0, st1
        0x49, // dec ecx
        0x75, 0xf8, // jnz loop
        0xd9, 0x1d, 0x00, 0x30, 0, 0, // fstp dword [0x3000]
        0xd9, 0x1d, 0x04, 0x30, 0, 0, // fstp dword [0x3004]
        0x0f, 0x29, 0x05, 0x10, 0x30, 0, 0,    // movaps [0x3010], xmm0
        0xf4, // hlt
    ];
    let stats = compare(&code, |c| {
        c.cr4 |= x86::cpu::cr4::OSFXSR;
        c.xmm[0] = 0x3f80_0000_3f80_0000_3f80_0000_3f80_0000;
        c.xmm[1] = 0x4000_0000_4000_0000_4000_0000_4000_0000;
    });
    assert!(stats.x87_loops > 0, "the loop must run as an x87 loop block for this to test its back edge: {stats:?}");
}

#[test]
fn untranslatable_instruction_across_a_page_end() {
    let mut code = vec![0x90; 0xfff];
    code.extend([0x0f, 0xa2, 0x40, 0xf4]);
    compare(&code, |_| {});
}

fn random_mmx(rng: &mut Rng, out: &mut Vec<u8>) {
    const REG_OPS: [u8; 39] = [
        0xfc, 0xfd, 0xfe, 0xd4, 0xf8, 0xf9, 0xfa, 0xfb, 0xec, 0xed, 0xdc, 0xdd, 0xe8, 0xe9, 0xd8, 0xd9, 0x74, 0x75, 0x76, 0x64, 0x65, 0x66, 0xd5,
        0xe0, 0xe3, 0xda, 0xde, 0xea, 0xee, 0x60, 0x61, 0x62, 0x63, 0x67, 0x68, 0x69, 0x6a, 0x6b, 0xe5,
    ];
    const MORE_OPS: [u8; 7] = [0xe4, 0xf5, 0xdb, 0xdf, 0xeb, 0xef, 0x6f];
    let mm = rng.below(8) as u8;
    match rng.below(6) {
        0 | 1 => {
            let all: Vec<u8> = REG_OPS.iter().chain(MORE_OPS.iter()).copied().collect();
            let op = all[rng.below(all.len() as u32) as usize];
            out.extend([0x0f, op, modrm_rr(mm, rng.below(8) as u8)]);
        }
        2 => {
            let all: Vec<u8> = REG_OPS.iter().chain(MORE_OPS.iter()).copied().collect();
            let op = all[rng.below(all.len() as u32) as usize];
            out.extend([0x0f, op, mm << 3 | 5]);
            out.extend((0x3000 + rng.below(8) * 8).to_le_bytes());
        }
        3 => match rng.below(5) {
            4 => out.extend([0x0f, 0x77]),
            0 => out.extend([0x0f, 0x6e, modrm_rr(mm, rng.reg())]),
            1 => out.extend([0x0f, 0x7e, modrm_rr(mm, rng.reg())]),
            2 => {
                out.extend([0x0f, 0x7f, mm << 3 | 5]);
                out.extend((0x3000 + rng.below(8) * 8).to_le_bytes());
            }
            _ => out.extend([0x0f, 0x7f, modrm_rr(mm, rng.below(8) as u8)]),
        },
        _ => {
            let (op, sub) = match rng.below(3) {
                0 => (0x71, [2, 4, 6][rng.below(3) as usize]),
                1 => (0x72, [2, 4, 6][rng.below(3) as usize]),
                _ => (0x73, [2, 6][rng.below(2) as usize]),
            };
            out.extend([0x0f, op, modrm_rr(sub, mm), rng.below(70) as u8]);
        }
    }
}

#[test]
fn random_mmx_programs_match_the_interpreter() {
    let mut rng = Rng(0x3d_f00d);
    for round in 0..300 {
        let mut code = Vec::new();
        for _ in 0..30 {
            random_mmx(&mut rng, &mut code);
        }
        code.push(0xf4);
        let regs: Vec<u32> = (0..8).map(|_| rng.next()).collect();
        let mms: Vec<u64> = (0..8).map(|_| (rng.next() as u64) << 32 | rng.next() as u64).collect();
        let mem: Vec<u8> = (0..64).map(|_| rng.next() as u8).collect();
        let mut a = flat_cpu(0x1000, 0x8000);
        for (i, v) in regs.iter().enumerate() {
            if i != 4 {
                a.regs[i] = *v as u64;
            }
        }
        for (i, v) in mms.iter().enumerate() {
            a.fpu.set_mm(i, *v);
        }
        let mut b = a.clone();
        let mut bus_a = bus_with(0x1000, &code);
        let mut bus_b = bus_with(0x1000, &code);
        bus_a.ram.as_mut_slice()[0x3000..0x3040].copy_from_slice(&mem);
        bus_b.ram.as_mut_slice()[0x3000..0x3040].copy_from_slice(&mem);
        let hex: Vec<String> = code.iter().map(|b| format!("{b:02x}")).collect();
        run_interp(&mut a, &mut bus_a);
        let stats = run_jit(&mut b, &mut bus_b);
        assert_eq!(a.regs, b.regs, "round {round} registers\ncode: {}", hex.join(" "));
        assert_eq!(a.fpu, b.fpu, "round {round} MMX state\ncode: {}", hex.join(" "));
        assert!(bus_a.ram.as_slice() == bus_b.ram.as_slice(), "round {round} memory\ncode: {}", hex.join(" "));
        assert!(stats.interp_exits <= 1, "round {round}: {} interpreter exits\ncode: {}", stats.interp_exits, hex.join(" "));
    }
}

#[test]
fn mmx_results_survive_a_store_into_the_running_code() {
    let mut code = Vec::new();
    code.extend([0x0f, 0x6e, 0xc8]); // movd mm1, eax
    code.extend([0x0f, 0x6e, 0xd3]); // movd mm2, ebx
    code.extend([0x0f, 0xfc, 0xca]); // paddb mm1, mm2
    code.extend([0x0f, 0x62, 0xd1]); // punpckldq mm2, mm1
    let after = 0x1000 + code.len() as u32 + 7;
    code.extend([0xc6, 0x05]); // mov byte [after], 0x90
    code.extend(after.to_le_bytes());
    code.extend([0x90, 0x90]);
    code.extend([0x0f, 0xef, 0xca, 0xf4]); // pxor mm1, mm2; hlt
    let mut a = flat_cpu(0x1000, 0x8000);
    (a.regs[0], a.regs[3]) = (0x1234_5678, 0x9abc_def0);
    let mut b = a.clone();
    let mut buses = [bus_with(0x1000, &code), bus_with(0x1000, &code)];
    run_interp(&mut a, &mut buses[0]);
    let stats = run_jit(&mut b, &mut buses[1]);
    assert!(stats.smc_invalidations > 0, "the store did not hit the running block: {stats:?}");
    assert_eq!(a.fpu, b.fpu);
}

const THREE_D_NOW: [u8; 24] = [
    0x0c, 0x0d, 0x1c, 0x1d, 0x8a, 0x8e, 0x90, 0x94, 0x96, 0x97, 0x9a, 0x9e, 0xa0, 0xa4, 0xa6, 0xa7, 0xaa, 0xae, 0xb0, 0xb4, 0xb6, 0xb7, 0xbb, 0xbf,
];

#[test]
fn every_3dnow_operation_matches_the_interpreter_whatever_the_control_words_say() {
    const EDGES: [u32; 26] = [
        0, 1, 0x7f_ffff, 0x80_0000, 0x80_0001, 0x100_0000, 0x3f00_0000, 0x3f7f_ffff, 0x3f80_0000, 0x3f80_0001, 0x4049_0fdb, 0x46ff_fe00, 0x4700_0000,
        0x4b80_0000, 0x4eff_ffff, 0x4f00_0000, 0x5f00_0000, 0x7f00_0000, 0x7f7f_ffff, 0x7f80_0000, 0x7f80_0001, 0x7fa1_2345, 0x7fc0_0000, 0x7fff_ffff,
        0x0100_0001, 0x01ff_ffff,
    ];
    const TABLE: usize = 0x1_0000;
    let mut rng = Rng(0x3d_4e0f);
    let edges: Vec<u32> = EDGES.iter().flat_map(|&e| [e, e | 0x8000_0000]).collect();
    let mut rows: Vec<[u32; 4]> = edges.iter().flat_map(|&a| edges.iter().map(move |&b| [a, b, b, a])).collect();
    rows.extend((0..1500).map(|_| std::array::from_fn(|_| sse_value(&mut rng))));
    rows.extend((0..500).map(|_| std::array::from_fn(|_| rng.next())));
    for suffix in THREE_D_NOW {
        for (mxcsr, cw) in [(0x1f80, 0x37f), (0x3f80, 0xc7f), (0x5fbf, 0x07f), (0xffc0, 0xb7f)] {
            let code = [
                0x0f, 0x6f, 0x06, // movq mm0, [esi]
                0x0f, 0x0f, 0x46, 0x08, suffix, // op mm0, [esi+8]
                0x0f, 0x7f, 0x46, 0x10, // movq [esi+16], mm0
                0x0f, 0x6f, 0x0e, // movq mm1, [esi]
                0x0f, 0x6f, 0x56, 0x08, // movq mm2, [esi+8]
                0x0f, 0x0f, 0xca, suffix, // op mm1, mm2
                0x0f, 0x7f, 0x4e, 0x18, // movq [esi+24], mm1
                0x0f, 0x0f, 0xd2, suffix, // op mm2, mm2
                0x0f, 0x7f, 0x56, 0x08, // movq [esi+8], mm2
                0x83, 0xc6, 0x20, // add esi, 32
                0x49, // dec ecx
                0x75, 0xd3, // jnz
                0xf4,
            ];
            let mut a = flat_cpu(0x1000, 0x8000);
            a.model = x86::cpuid::Model::Athlon;
            (a.mxcsr, a.fpu.cw) = (mxcsr, cw);
            (a.regs[1], a.regs[6]) = (rows.len() as u64, TABLE as u64);
            let mut b = a.clone();
            let mut buses = [bus_with(0x1000, &code), bus_with(0x1000, &code)];
            for bus in &mut buses {
                for (row, at) in rows.iter().zip(bus.ram.as_mut_slice()[TABLE..].chunks_mut(32)) {
                    for (v, to) in row.iter().zip(at.chunks_mut(4)) {
                        to.copy_from_slice(&v.to_le_bytes());
                    }
                }
            }
            let [bus_a, bus_b] = &mut buses;
            while !a.halted {
                assert_eq!(interp::step(&mut a, bus_a), interp::Exit::Continue);
            }
            let stats = run_jit(&mut b, bus_b);
            for (i, row) in rows.iter().enumerate() {
                let at = TABLE + 32 * i..TABLE + 32 * i + 32;
                let (want, got) = (&bus_a.ram.as_slice()[at.clone()], &bus_b.ram.as_slice()[at]);
                assert!(want == got, "suffix {suffix:02x} mxcsr {mxcsr:x} on {row:08x?}: {got:02x?} instead of {want:02x?}");
            }
            assert_eq!((a.mxcsr, &a.fpu, a.regs), (b.mxcsr, &b.fpu, b.regs), "suffix {suffix:02x}");
            assert!(stats.interp_exits <= 1, "suffix {suffix:02x}: {} interpreter exits", stats.interp_exits);
        }
    }
}

#[test]
fn random_3dnow_among_mmx_sse_and_x87_matches_the_interpreter() {
    let mut rng = Rng(0x3d_0055);
    for round in 0..400 {
        let mut code = Vec::new();
        for _ in 0..12 {
            match rng.below(6) {
                0 => {
                    code.extend([0x0f, 0x0e]);
                    for _ in 0..3 {
                        mem_abs(&mut code, 0xdd, 0, 0x3000 + 8 * rng.below(8));
                        random_x87(&mut rng, &mut code);
                    }
                }
                1 => {
                    let (reg, rm) = (rng.below(8) as u8, rng.below(8) as u8);
                    let op = [0x51, 0x58, 0x59, 0x5c, 0x5d, 0x5e, 0x5f][rng.below(7) as usize];
                    sse_op(&mut code, [0, 0xf3][rng.below(2) as usize], op, reg, Some(rm), 0);
                }
                2 => sse_op(&mut code, 0, 0xae, 2, None, 0x3100 + 4 * rng.below(8)),
                3 => {
                    let at = code.len();
                    random_mmx(&mut rng, &mut code);
                    // PADDQ and PSUBQ are SSE2.
                    if matches!(code[at + 1], 0xd4 | 0xfb) {
                        code.truncate(at);
                    }
                }
                _ => {
                    for _ in 0..4 {
                        let rm = if rng.below(3) == 0 { None } else { Some(rng.below(8) as u8) };
                        sse_op(&mut code, 0, 0x0f, rng.below(8) as u8, rm, 0x3000 + 8 * rng.below(8));
                        code.push(THREE_D_NOW[rng.below(24) as usize]);
                    }
                }
            }
        }
        code.push(0xf4);
        let mut mem = x87_memory(&mut rng);
        for (j, csr) in [0x1f80u32, 0x3f80, 0x5f80, 0x7f80, 0x9f80, 0x1fc0, 0x1fbf, 0x1fbe].iter().enumerate() {
            mem[0x100 + 4 * j..0x104 + 4 * j].copy_from_slice(&csr.to_le_bytes());
        }
        let mut a = flat_cpu(0x1000, 0x8000);
        a.model = x86::cpuid::Model::AthlonXp;
        a.cr4 |= x86::cpu::cr4::OSFXSR;
        a.fpu.cw = [0x37f, 0x27f, 0x07f, 0xc7f, 0x77f, 0xb7f][round % 6];
        a.mxcsr = [0x1f80, 0x3f80, 0x5f80, 0x7f80][round % 4];
        for i in 0..8 {
            a.fpu.set_mm(i, (sse_value(&mut rng) as u64) << 32 | sse_value(&mut rng) as u64);
            a.xmm[i] = (0..4).fold(0u128, |v, k| v | (sse_value(&mut rng) as u128) << (32 * k));
        }
        let mut b = a.clone();
        let mut bus_a = bus_with(0x1000, &code);
        let mut bus_b = bus_with(0x1000, &code);
        for bus in [&mut bus_a, &mut bus_b] {
            bus.ram.as_mut_slice()[0x3000..0x3600].copy_from_slice(&mem);
        }
        let hex: Vec<String> = code.iter().map(|b| format!("{b:02x}")).collect();
        run_interp(&mut a, &mut bus_a);
        run_jit(&mut b, &mut bus_b);
        let de = x86::fpu::exc::DE as u32;
        assert_eq!(a.mxcsr | de, b.mxcsr | de, "round {round} mxcsr\ncode: {}", hex.join(" "));
        assert_eq!(a.fpu, b.fpu, "round {round} x87 state\ncode: {}", hex.join(" "));
        assert_eq!(a.xmm, b.xmm, "round {round} xmm\ncode: {}", hex.join(" "));
        assert_eq!(a.regs, b.regs, "round {round} registers\ncode: {}", hex.join(" "));
        assert!(bus_a.ram.as_slice() == bus_b.ram.as_slice(), "round {round} memory\ncode: {}", hex.join(" "));
    }
}

#[test]
fn unassigned_3dnow_suffixes_fault_with_the_flags_before_them() {
    for suffix in (0..=255u8).filter(|s| !THREE_D_NOW.contains(s)) {
        let code = [
            0x0f, 0x0f, 0xc1, 0x9e, // pfadd mm0, mm1
            0x83, 0xe8, 0x01, // sub eax, 1
            0x0f, 0x0f, 0xc1, suffix,
            0x01, 0xc0, // add eax, eax
            0xf4,
        ];
        let mut a = flat_cpu(0x1000, 0x8000);
        a.model = x86::cpuid::Model::Athlon;
        (a.gdtr.base, a.gdtr.limit) = (0x5000, 0x17);
        (a.idtr.base, a.idtr.limit) = (0x6000, 0x7ff);
        let mut b = a.clone();
        let mut buses = [bus_with(0x1000, &code), bus_with(0x1000, &code)];
        for bus in &mut buses {
            let ram = bus.ram.as_mut_slice();
            ram[0x5008..0x5010].copy_from_slice(&0x00cf_9b00_0000_ffffu64.to_le_bytes());
            ram[0x5010..0x5018].copy_from_slice(&0x00cf_9300_0000_ffffu64.to_le_bytes());
            ram[0x6030..0x6038].copy_from_slice(&0x0000_8e00_0008_7000u64.to_le_bytes());
            ram[0x7000] = 0xf4;
        }
        let [bus_a, bus_b] = &mut buses;
        run_interp(&mut a, bus_a);
        run_jit(&mut b, bus_b);
        assert_eq!((b.eip, b.regs), (0x7001, a.regs), "suffix {suffix:02x}");
        assert!(bus_a.ram.as_slice() == bus_b.ram.as_slice(), "suffix {suffix:02x}: the exception frames differ");
    }
}

/// A ModRM byte and disp32 for `[disp32]` with the given reg field.
fn mem_abs(out: &mut Vec<u8>, op: u8, reg: u8, addr: u32) {
    out.extend([op, reg << 3 | 5]);
    out.extend(addr.to_le_bytes());
}

fn random_x87(rng: &mut Rng, out: &mut Vec<u8>) {
    let i = rng.below(8) as u8;
    let k = rng.below(8);
    match rng.below(31) {
        30 => out.extend([0xd9, [0xf0, 0xf1, 0xfd][rng.below(3) as usize]]),
        29 => out.extend([0x80, 0xf9, rng.below(4) as u8, [0xda, 0xdb][rng.below(2) as usize], 0xc0 | (rng.below(4) as u8) << 3 | i]),
        27 => out.extend([0xd9, 0xf3]),
        28 => out.extend([0xd9, [0xfe, 0xff, 0xf2, 0xfb][rng.below(4) as usize]]),
        24 => mem_abs(out, 0xdb, [5, 7][rng.below(2) as usize], 0x3540 + 10 * k),
        25 => out.extend([0xdd, 0xc0 | i]),
        0 => mem_abs(out, 0xdd, 0, 0x3000 + 8 * k),
        1 => mem_abs(out, 0xd9, 0, 0x3100 + 4 * k),
        2 => mem_abs(out, 0xdb, 0, 0x3200 + 4 * k),
        3 => mem_abs(out, [0xdf, 0xdf][k as usize % 2], [0, 5][k as usize % 2], 0x3300 + 8 * k),
        4 | 5 => {
            let op = [0xd8, 0xdc, 0xde][rng.below(3) as usize];
            let reg = [0, 1, 4, 5, 6, 7][rng.below(6) as usize];
            out.extend([op, 0xc0 | reg << 3 | i]);
        }
        6 => mem_abs(out, [0xdc, 0xd8, 0xda][rng.below(3) as usize], rng.below(8) as u8, 0x3000 + 8 * k),
        7 => out.extend([0xd9, 0xc8 | i]),
        8 => out.extend([0xd9, 0xc0 | i]),
        9 => out.extend([0xdd, [0xd0, 0xd8][rng.below(2) as usize] | i]),
        10 => out.extend([0xd9, [0xe0, 0xe1, 0xe8 + (k as u8).min(6), 0xe8 + (i & 3), 0xfa, 0xfc, 0xe4, 0xe5, 0xf8][rng.below(9) as usize]]),
        11 => out.extend([0xd8, 0xd0 | i]),
        12 => out.extend([0xd8, 0xd8 | i]),
        13 => out.extend([[0xde, 0xd9], [0xda, 0xe9]][rng.below(2) as usize]),
        14 => out.extend([[0xdb, 0xdf][rng.below(2) as usize], [0xe8, 0xf0][rng.below(2) as usize] | i]),
        15 => out.extend([0xdf, 0xe0]),
        16 => out.extend([0xdd, 0xe0 | i]),
        17 => mem_abs(out, 0xdd, [2, 3][rng.below(2) as usize], 0x3400 + 8 * k),
        18 => mem_abs(out, 0xd9, [2, 3][rng.below(2) as usize], 0x3480 + 4 * k),
        19 => {
            let (op, reg) = [(0xdb, 2), (0xdb, 3), (0xdf, 2), (0xdf, 3), (0xdf, 7), (0xdb, 1), (0xdf, 1), (0xdd, 1)][rng.below(8) as usize];
            mem_abs(out, op, reg, 0x34c0 + 8 * k);
        }
        20 => mem_abs(out, 0xd9, 5, 0x3500 + 2 * (k % 6)),
        21 => mem_abs(out, [0xd9, 0xdd][rng.below(2) as usize], 7, 0x3520 + 2 * k),
        22 => match rng.below(5) {
            0 => out.extend([0x0f, 0x6f, modrm_rr(rng.below(8) as u8, rng.below(8) as u8)]),
            1 => out.extend([0x0f, 0x77]),
            2 => out.extend([0xdb, 0xe2]),
            _ => out.push(0x9b),
        },
        _ => mem_abs(out, [0xd8, 0xdc][rng.below(2) as usize], [2, 3][rng.below(2) as usize], 0x3100 + 4 * k),
    }
}

fn x87_memory(rng: &mut Rng) -> Vec<u8> {
    let mut mem = vec![0u8; 0x600];
    let pick = |rng: &mut Rng| -> f64 {
        match rng.below(10) {
            0 => 0.0,
            1 => -0.0,
            2 => 1.0e300,
            3 => 1.0 / 3.0,
            4 => (rng.next() as i32) as f64 * 1.0e-6,
            5 => (rng.next() as i32) as f64 * 1.0e-19,
            _ => (rng.below(2001) as f64 - 1000.0) / 8.0,
        }
    };
    for k in 0..8 {
        let d = pick(rng);
        mem[8 * k..8 * k + 8].copy_from_slice(&d.to_le_bytes());
        let f = if rng.below(5) == 0 { f32::from_bits(rng.below(0x80_0000) | rng.below(2) << 31) } else { pick(rng) as f32 };
        mem[0x100 + 4 * k..0x104 + 4 * k].copy_from_slice(&f.to_le_bytes());
        let n = rng.next() as i32 >> rng.below(31);
        mem[0x200 + 4 * k..0x204 + 4 * k].copy_from_slice(&n.to_le_bytes());
        let q = ((rng.next() as u64) << 32 | rng.next() as u64) as i64 >> rng.below(63);
        mem[0x300 + 8 * k..0x308 + 8 * k].copy_from_slice(&q.to_le_bytes());
        let low = if rng.below(2) == 0 { 0 } else { rng.next() as u64 & 0x7ff };
        let mant = (1u64 << 63) | (rng.next() as u64) << 11 | low;
        let se = (0x3fff - 30 + rng.below(60)) as u16 | (rng.below(2) as u16) << 15;
        mem[0x540 + 10 * k..0x548 + 10 * k].copy_from_slice(&mant.to_le_bytes());
        mem[0x548 + 10 * k..0x54a + 10 * k].copy_from_slice(&se.to_le_bytes());
    }
    for (j, cw) in [0x37fu16, 0x27f, 0xf7f, 0x77f, 0xb7f, 0x07f].iter().enumerate() {
        mem[0x500 + 2 * j..0x502 + 2 * j].copy_from_slice(&cw.to_le_bytes());
    }
    mem
}

#[test]
fn fninit_and_emms_match_the_interpreter() {
    let code = [
        0xd9, 0xe8, // fld1
        0xd9, 0x05, 0x00, 0x31, 0, 0, // fld dword [0x3100]
        0xdb, 0xe3, // fninit
        0xd9, 0xeb, // fldpi
        0xd9, 0x35, 0x00, 0x30, 0, 0, // fnstenv [0x3000]
        0x0f, 0x6e, 0xc0, // movd mm0, eax
        0x0f, 0x77, // emms
        0xd9, 0x35, 0x40, 0x30, 0, 0, // fnstenv [0x3040]
        0x0f, 0x6e, 0xc8, // movd mm1, eax
        0xdb, 0xe3, // fninit
        0xd9, 0x35, 0x80, 0x30, 0, 0, // fnstenv [0x3080]
        0xd9, 0xe8, // fld1
        0xdd, 0x1d, 0xc0, 0x30, 0, 0,    // fstp qword [0x30c0]
        0xf4, // hlt
    ];
    let stats = compare(&code, |c| {
        c.fpu.cw = 0x27f;
        (c.fpu.fip, c.fpu.fop, c.fpu.fdp) = (0x6666, 0x123, 0x5555);
    });
    assert!(stats.interp_exits <= 4, "FNINIT and EMMS should stay translated: {stats:?}");
}

#[test]
fn x87_sine_cosine_and_tangent_match_the_interpreter() {
    let mut exits = 0;
    let mut runs = 0;
    for &x in
        &[0.5f64, -0.5, 1.0, 3.0, -7.25, 100.0, 1.0e5, -1.0e6, 1.0e-9, 0.0, -0.0, 1.0e7, std::f64::consts::FRAC_PI_2, std::f64::consts::PI, 1.0e-30]
    {
        for op in [0xfe, 0xff, 0xf2, 0xfb] {
            let code = [
                0xdd, 0x05, 0x00, 0x30, 0, 0, // fld qword [0x3000]
                0xd9, op, // the instruction under test
                0xdd, 0x1d, 0x08, 0x30, 0, 0, // fstp qword [0x3008]
                0xdd, 0x1d, 0x10, 0x30, 0, 0, // fstp qword [0x3010]
                0xdf, 0xe0, // fnstsw ax
                0xf4, // hlt
            ];
            let mut a = flat_cpu(0x1000, 0x8000);
            let mut b = a.clone();
            let mut bus_a = bus_with(0x1000, &code);
            let mut bus_b = bus_with(0x1000, &code);
            bus_a.ram.as_mut_slice()[0x3000..0x3008].copy_from_slice(&x.to_le_bytes());
            bus_b.ram.as_mut_slice()[0x3000..0x3008].copy_from_slice(&x.to_le_bytes());
            run_interp(&mut a, &mut bus_a);
            let stats = run_jit(&mut b, &mut bus_b);
            assert_eq!(a.regs, b.regs, "x {x:e} op {op:#x}: registers (FSW in AX)");
            assert!(bus_a.ram.as_slice() == bus_b.ram.as_slice(), "x {x:e} op {op:#x}: results differ");
            exits += stats.interp_exits;
            runs += 1;
        }
    }
    assert!(exits < runs * 2 - 20, "{exits} interpreter exits in {runs} runs: in-range inputs should stay translated");
}

/// Runs `code` with `data` at 0x3000 in both the interpreter and the JIT and
/// checks they agree, x87 state included.
fn compare_x87(code: &[u8], data: &[u8], what: &str) -> Stats {
    let mut a = flat_cpu(0x1000, 0x8000);
    let mut b = a.clone();
    let mut bus_a = bus_with(0x1000, code);
    let mut bus_b = bus_with(0x1000, code);
    bus_a.ram.as_mut_slice()[0x3000..0x3000 + data.len()].copy_from_slice(data);
    bus_b.ram.as_mut_slice()[0x3000..0x3000 + data.len()].copy_from_slice(data);
    if moving::on() {
        moving::set_up(&mut a, &mut bus_a);
        moving::set_up(&mut b, &mut bus_b);
    }
    run_interp(&mut a, &mut bus_a);
    let stats = run_jit(&mut b, &mut bus_b);
    assert_eq!(a.regs, b.regs, "{what}: registers (FSW in AX)");
    assert_eq!(a.fpu, b.fpu, "{what}: x87 state");
    assert!(bus_a.ram.as_slice() == bus_b.ram.as_slice(), "{what}: results in memory differ");
    stats
}

#[test]
fn x87_loads_after_emms_replace_the_mmx_exponent() {
    let code = [
        0xdd, 0x05, 0x00, 0x30, 0, 0, // fld qword [0x3000]
        0x0f, 0x6f, 0xfc, // movq mm7, mm4
        0x0f, 0x77, // emms
        0xdf, 0x2d, 0x08, 0x30, 0, 0,    // fild qword [0x3008]: into the register MM7 shares
        0xf4, // hlt
    ];
    let mut data = 2.5f64.to_le_bytes().to_vec();
    data.extend(13i64.to_le_bytes());
    compare_x87(&code, &data, "FILD after MOVQ MM7 and EMMS");
}

#[test]
fn fpatan_matches_the_interpreter_without_leaving_translated_code() {
    let code = [
        0xdd, 0x05, 0x00, 0x30, 0, 0, // fld qword [0x3000]
        0xdd, 0x05, 0x08, 0x30, 0, 0, // fld qword [0x3008]
        0xd9, 0xf3, // fpatan
        0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, // inc eax, past the interpreter's tail
        0xdd, 0x1d, 0x10, 0x30, 0, 0, // fstp qword [0x3010]
        0xdf, 0xe0, // fnstsw ax
        0xf4, // hlt
    ];
    let normal = [
        (1.0f64, 2.0f64),
        (-3.5, 0.25),
        (0.25, -3.5),
        (-1.0e-3, -7.0),
        (5.0, 5.0),
        (-5.0, 5.0),
        (5.0, -5.0),
        (1.0e-12, 3.0),
        (3.0, -1.0e-12),
        (0.7, 0.69),
        (0.3, 0.6),
        (-0.6, -0.3),
        (2.0e-9, 1.0e9),
        (0.8, 1.0),
        (-1.0, 0.9),
        (0.45, -0.98),
        (3.0, 7.0),
        (0.6, 1.0),
        (0.52, 1.0),
        (0.66, 1.0),
        (0.45, 1.0),
        (0.613, 1.1),
    ];
    for (y, x) in normal {
        let data: Vec<u8> = [y, x].iter().flat_map(|v| v.to_le_bytes()).collect();
        let stats = compare_x87(&code, &data, &format!("atan2({y:e}, {x:e})"));
        assert_eq!(stats.interp_exits, 1, "atan2({y:e}, {x:e}) should stay translated: {stats:?}");
    }
    for (y, x) in
        [(0.0f64, 1.0f64), (-0.0, 1.0), (0.0, -2.0), (-0.0, -2.0), (1.0, 0.0), (-1.0, 0.0), (2.0, -0.0), (0.0, -0.0), (-0.0, -0.0), (-0.0, 0.0)]
    {
        let data: Vec<u8> = [y, x].iter().flat_map(|v| v.to_le_bytes()).collect();
        let stats = compare_x87(&code, &data, &format!("atan2({y:e}, {x:e})"));
        assert_eq!(stats.interp_exits, 1, "atan2({y:e}, {x:e}) with zeros should stay translated: {stats:?}");
    }
    for (y, x) in [(1.0e-300f64, 1.0e300f64), (-1.0e300, 1.0e-300)] {
        let data: Vec<u8> = [y, x].iter().flat_map(|v| v.to_le_bytes()).collect();
        compare_x87(&code, &data, &format!("atan2({y:e}, {x:e})"));
    }
}

#[test]
fn f2xm1_fyl2x_and_fscale_match_the_interpreter_without_leaving_translated_code() {
    let run = |op: u8, below: f64, top: f64, name: &str| {
        let mut code = vec![];
        mem_abs(&mut code, 0xdd, 0, 0x3000);
        mem_abs(&mut code, 0xdd, 0, 0x3008);
        code.extend([0xd9, op]);
        code.extend([0x40; 16]);
        mem_abs(&mut code, 0xdd, 3, 0x3010);
        code.extend([0xdf, 0xe0, 0xf4]); // fnstsw ax; hlt
        let data: Vec<u8> = [below, top].iter().flat_map(|v| v.to_le_bytes()).collect();
        let name = format!("{name} of {top:e} and {below:e}");
        (compare_x87(&code, &data, &name).interp_exits, name)
    };
    let stays = |(exits, name): (u64, String)| assert_eq!(exits, 1, "{name} should stay translated");
    let mut rng = Rng(0xf2f1);
    let mut unit = || (rng.next() as f64 / u32::MAX as f64) * 2.0 - 1.0;
    let mut powers = vec![0.0, -0.0, 1.0, -1.0, 0.5, -0.5, 0.5 + f64::EPSILON, -0.5 - f64::EPSILON, 1.0e-16, -3.0e-9];
    powers.extend((0..150).map(|_| unit()));
    for x in powers {
        stays(run(0xf0, 1.0, x, "f2xm1"));
    }
    let mut logs = vec![1.0, 2.0, 0.5, 1.0e300, 1.0e-300, f64::MIN_POSITIVE, 1.0 + f64::EPSILON, 1.0 - f64::EPSILON, 0.7, std::f64::consts::SQRT_2];
    logs.extend((0..150).map(|_| (unit() * 40.0).exp()));
    for x in logs {
        for y in [1.0, -0.3, 0.0] {
            stays(run(0xf1, y, x, "fyl2x"));
        }
    }
    for n in [0.0, 1.0, -1.0, 0.99, -0.99, 7.5, -7.5, 1000.0, -1000.0] {
        for x in [1.0, -0.75, 3.0e5, 0.0, -0.0] {
            stays(run(0xfd, n, x, "fscale"));
        }
    }
    for (op, below, top) in [
        (0xf0, 1.0, 1.5),
        (0xf0, 1.0, -2.0),
        (0xf0, 1.0, 1.0e-30),
        (0xf1, 1.0, 0.0),
        (0xf1, 1.0, -2.0),
        (0xf1, 1.0e308, 1.0e-300),
        (0xf1, 1.0e-300, 1.0 + f64::EPSILON),
        (0xfd, 1024.0, 1.0),
        (0xfd, -1023.0, 1.0),
        (0xfd, 1.0e18, 1.0),
        (0xfd, -1.0e300, 2.0),
    ] {
        run(op, below, top, "edge case");
    }
}

#[test]
fn trig_of_tiny_angles_stays_translated() {
    for &x in &[1.0e-9f64, -3.0e-15, 7.0e-300, -2.0e-20] {
        for op in [0xfe, 0xff, 0xf2, 0xfb] {
            let code = [
                0xdd, 0x05, 0x00, 0x30, 0, 0, // fld qword [0x3000]
                0xd9, op, // the instruction under test
                0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40,
                0x40, // inc eax, past the interpreter's tail
                0xdd, 0x1d, 0x08, 0x30, 0, 0, // fstp qword [0x3008]
                0xdf, 0xe0, // fnstsw ax
                0xf4, // hlt
            ];
            let stats = compare_x87(&code, &x.to_le_bytes(), &format!("x {x:e} op {op:#x}"));
            assert_eq!(stats.interp_exits, 1, "x {x:e} op {op:#x} should stay translated: {stats:?}");
        }
    }
}

#[test]
fn fld_of_a_float_denormal_stays_translated_and_flags_de() {
    let code = [
        0xd9, 0x05, 0x00, 0x30, 0, 0, // fld dword [0x3000]
        0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, // inc eax, past the interpreter's tail
        0xd8, 0x0d, 0x04, 0x30, 0, 0, // fmul dword [0x3004]
        0xdd, 0x1d, 0x08, 0x30, 0, 0, // fstp qword [0x3008]
        0xdf, 0xe0, // fnstsw ax
        0xf4, // hlt
    ];
    for bits in [1u32, 0x8000_0001, 0x7f_ffff, 0x0012_3456, 0x8040_0000] {
        let mut data = bits.to_le_bytes().to_vec();
        data.extend(3.0f32.to_le_bytes());
        let stats = compare_x87(&code, &data, &format!("{bits:#x}"));
        assert_eq!(stats.interp_exits, 1, "FLD of {bits:#x} should stay translated: {stats:?}");
    }
}

#[test]
fn sixteen_bit_cmov_runs_translated_on_every_condition() {
    let mut code = vec![0x9e]; // sahf
    for cc in 0..16u8 {
        code.extend([0x66, 0x0f, 0x40 + cc, 0xd1]); // cmovcc dx, cx
        mem_abs(&mut code, 0x89, 2, 0x3000 + 8 * cc as u32); // mov [...], edx
        code.extend([0x66, 0x0f, 0x40 + cc, 0x15]); // cmovcc dx, [0x3100]
        code.extend(0x3100u32.to_le_bytes());
        mem_abs(&mut code, 0x89, 2, 0x3004 + 8 * cc as u32); // mov [...], edx
        code.extend([0xc1, 0xc2, 0x05, 0x9e]); // rol edx, 5; sahf
    }
    code.push(0xf4);
    for test in [|| {}, || TIER2.with(|t| t.set(true))] {
        test();
        for ah in [0u32, 0x01, 0x04, 0x40, 0x80, 0xc5] {
            let stats = compare(&code, |c| {
                c.regs[0] = u64::from(ah) << 8;
                c.regs[1] = 0x1111_2222;
                c.regs[2] = 0x89ab_cdef;
            });
            assert!(stats.interp_exits <= 1, "CMOVcc r16 left translated code: {stats:?}");
        }
    }
}

#[test]
fn fcmov_on_every_condition_runs_translated() {
    let mut code = vec![0xd9, 0xe8, 0xd9, 0xee]; // fld1; fldz
    for (k, op) in [0xda, 0xdb].into_iter().enumerate() {
        for cc in 0..4u8 {
            code.extend([0xd9, 0xc0]); // fld st0
            code.extend([0x9e, op, 0xc2 | cc << 3]); // sahf; fcmovcc st0, st2
            mem_abs(&mut code, 0xd9, 3, 0x3000 + 4 * (4 * k as u32 + cc as u32)); // fstp dword [...]
        }
    }
    code.push(0xf4);
    for test in [|| {}, || TIER2.with(|t| t.set(true))] {
        test();
        for ah in [0u32, 0x01, 0x04, 0x40, 0x45] {
            let stats = compare(&code, |c| c.regs[0] = u64::from(ah) << 8);
            assert!(stats.interp_exits <= 1, "FCMOVcc left translated code: {stats:?}");
        }
    }
}

#[test]
fn a_block_of_long_x87_sequences_splits_where_its_branches_no_longer_reach() {
    let mut code = vec![0xd9, 0xe8]; // fld1
    code.extend([0xd9, 0xfe, 0xd9, 0xff].repeat(40)); // fsin; fcos
    mem_abs(&mut code, 0xdd, 3, 0x3000);
    code.push(0xf4);
    let stats = compare(&code, |c| c.fpu.cw = 0x27f);
    assert!(stats.interp_exits <= 1, "left translated code: {stats:?}");
}

#[test]
fn arithmetic_on_constants_wider_than_a_double_stays_translated() {
    let mut code = vec![0xd9, 0xe8]; // fld1
    for (k, constant) in (0xe9..=0xedu8).enumerate() {
        let slot = 0x3000 + 0x40 * k as u32;
        code.extend([0xd9, constant, 0xd8, 0xc9]); // fldXX; fmul st0, st1
        mem_abs(&mut code, 0xdd, 3, slot);
        code.extend([0xd9, constant, 0xd8, 0xe9]); // fldXX; fsubr st0, st1
        mem_abs(&mut code, 0xdd, 3, slot + 8);
        code.extend([0xd9, constant, 0xd9, 0xc1]); // fldXX; fld st1
        code.extend([0xd8, 0xc1, 0xdc, 0xc1, 0xde, 0xc9]); // fadd st0, st1; fadd st1, st0; fmulp
        mem_abs(&mut code, 0xdd, 3, slot + 16);
        code.extend([0xd9, constant]);
        mem_abs(&mut code, 0xdb, 7, slot + 24); // fstp tbyte
        mem_abs(&mut code, 0xdb, 5, slot + 24);
        mem_abs(&mut code, 0xd8, 0, slot); // fadd dword
        code.extend([0xd9, 0xfa]); // fsqrt
        mem_abs(&mut code, 0xdd, 3, slot + 40);
    }
    code.push(0xf4);
    for cw in [0x37f, 0x27f, 0x07f, 0x77f, 0xb7f, 0xf7f] {
        let stats = compare(&code, |c| c.fpu.cw = cw);
        assert!(stats.interp_exits <= 1, "control word {cw:x}: left translated code: {stats:?}");
    }
}

#[test]
fn random_x87_programs_match_the_interpreter() {
    let mut rng = Rng(0x87_87);
    let (mut exits, mut insns) = (0, 0);
    for round in 0..400 {
        let mut code = Vec::new();
        for k in 0..4 {
            mem_abs(&mut code, 0xdd, 0, 0x3000 + 8 * k);
        }
        let n = 30;
        for _ in 0..n {
            random_x87(&mut rng, &mut code);
            if rng.below(4) == 0 {
                code.extend([0xeb, 0x00]);
            }
        }
        code.push(0xf4);
        let mem = x87_memory(&mut rng);
        let mut a = flat_cpu(0x1000, 0x8000);
        a.fpu.cw = [0x37f, 0x27f, 0x07f, 0xc7f, 0x77f, 0xb7f][round % 6];
        let mut b = a.clone();
        let mut bus_a = bus_with(0x1000, &code);
        let mut bus_b = bus_with(0x1000, &code);
        bus_a.ram.as_mut_slice()[0x3000..0x3600].copy_from_slice(&mem);
        bus_b.ram.as_mut_slice()[0x3000..0x3600].copy_from_slice(&mem);
        let hex: Vec<String> = code.iter().map(|b| format!("{b:02x}")).collect();
        run_interp(&mut a, &mut bus_a);
        let stats = run_jit(&mut b, &mut bus_b);
        assert_eq!(a.regs, b.regs, "round {round} registers\ncode: {}", hex.join(" "));
        assert_eq!(a.eflags & ARITH_MASK, b.eflags & ARITH_MASK, "round {round} flags\ncode: {}", hex.join(" "));
        assert_eq!(a.fpu, b.fpu, "round {round} x87 state\ncode: {}", hex.join(" "));
        assert!(bus_a.ram.as_slice() == bus_b.ram.as_slice(), "round {round} memory\ncode: {}", hex.join(" "));
        exits += stats.interp_exits;
        insns += n + 4;
    }
    assert!(exits * 4 < insns, "{exits} interpreter exits for {insns} x87 instructions");
}

/// An x87 instruction tier 2 compiles that keeps the stack between 1 and 8
/// deep: `depth` is how many registers are full.
fn random_tier2_x87(rng: &mut Rng, out: &mut Vec<u8>, depth: &mut u32) {
    let k = rng.below(8);
    let i = rng.below((*depth).max(1)) as u8;
    let push = *depth < 8;
    let pop = *depth > 1;
    match rng.below(15) {
        14 => out.extend([0x80, 0xf9, rng.below(4) as u8, [0xda, 0xdb][rng.below(2) as usize], 0xc0 | (rng.below(4) as u8) << 3 | i]),
        0 if push => {
            let (op, base) = [(0xdd, 0x3000), (0xd9, 0x3100), (0xdb, 0x3200)][rng.below(3) as usize];
            mem_abs(out, op, 0, base + if op == 0xdd { 8 * k } else { 4 * k });
            *depth += 1;
        }
        1 if push => {
            out.extend([0xd9, 0xc0 | i]);
            *depth += 1;
        }
        2 if push => {
            out.extend([0xd9, [0xe8, 0xee][rng.below(2) as usize]]);
            *depth += 1;
        }
        3 => {
            let p = pop && rng.below(2) == 0;
            mem_abs(out, [0xd9, 0xdd][rng.below(2) as usize], 2 + p as u8, 0x3400 + 8 * k);
            *depth -= p as u32;
        }
        4 if pop => {
            mem_abs(out, 0xdb, 3, 0x3480 + 4 * k);
            *depth -= 1;
        }
        5 => out.extend([0xd9, 0xc8 | i]),
        6 => out.extend([0xd9, [0xe0, 0xe1][rng.below(2) as usize]]),
        7 => {
            let reg = [0, 1, 4, 5][rng.below(4) as usize];
            let op = [0xd8, 0xdc][rng.below(2) as usize];
            out.extend([op, 0xc0 | reg << 3 | i]);
        }
        8 if pop && i > 0 => {
            let reg = [0, 1, 4, 5][rng.below(4) as usize];
            out.extend([0xde, 0xc0 | reg << 3 | i]);
            *depth -= 1;
        }
        9 => {
            let reg = [0, 1, 4, 5][rng.below(4) as usize];
            mem_abs(out, [0xd8, 0xdc][rng.below(2) as usize], reg, if rng.below(2) == 0 { 0x3100 + 4 * k } else { 0x3000 + 8 * k });
        }
        10 => out.extend([0xd8, 0xd0 | i]),
        11 if pop => {
            out.extend([0xdb, 0xf0 | i]);
        }
        12 => out.extend([0xdf, 0xe0]),
        _ => mem_abs(out, 0xd8, 2, 0x3100 + 4 * k),
    }
}

/// Tier 2 keeps neither PE nor C1, FIP, FDP and FOP, nor what empty
/// registers hold, and computes overflows and NaNs as plain doubles.
#[test]
fn random_x87_programs_match_the_interpreter_in_tier_2() {
    TIER2.with(|t| t.set(true));
    let mut rng = Rng(0x87_87);
    let mut compared = 0;
    for round in 0..400 {
        let mut code = Vec::new();
        for k in 0..4 {
            mem_abs(&mut code, 0xdd, 0, 0x3000 + 8 * k);
        }
        let mut depth = 4;
        for _ in 0..30 {
            random_tier2_x87(&mut rng, &mut code, &mut depth);
            if rng.below(4) == 0 {
                code.extend([0xeb, 0x00]);
            }
        }
        code.push(0xf4);
        let mem = x87_memory(&mut rng);
        let mut a = flat_cpu(0x1000, 0x8000);
        a.fpu.cw = [0x37f, 0x27f, 0x07f, 0x77f, 0xb7f, 0xf7f, 0x47f][round % 7];
        let mut b = a.clone();
        let mut bus_a = bus_with(0x1000, &code);
        let mut bus_b = bus_with(0x1000, &code);
        bus_a.ram.as_mut_slice()[0x3000..0x3600].copy_from_slice(&mem);
        bus_b.ram.as_mut_slice()[0x3000..0x3600].copy_from_slice(&mem);
        run_interp(&mut a, &mut bus_a);
        let clears_exceptions = code.windows(2).any(|w| w == [0xdb, 0xe2]);
        if a.fpu.sw & 0x1f != 0 || clears_exceptions {
            continue;
        }
        run_jit(&mut b, &mut bus_b);
        let hex: Vec<String> = code.iter().map(|b| format!("{b:02x}")).collect();
        let relaxed = 0x220;
        let regs = |c: &Cpu| {
            let mut r = c.regs;
            r[0] &= !relaxed;
            r
        };
        assert_eq!(regs(&a), regs(&b), "round {round} registers\ncode: {}", hex.join(" "));
        assert_eq!(a.eflags & ARITH_MASK, b.eflags & ARITH_MASK, "round {round} flags\ncode: {}", hex.join(" "));
        assert_eq!(
            (a.fpu.cw, a.fpu.sw & !relaxed as u16, a.fpu.tags),
            (b.fpu.cw, b.fpu.sw & !relaxed as u16, b.fpu.tags),
            "round {round} x87 control\ncode: {}",
            hex.join(" ")
        );
        for p in 0..8 {
            if a.fpu.tags & 1 << p != 0 {
                assert_eq!(a.fpu.regs[p], b.fpu.regs[p], "round {round} R{p}\ncode: {}", hex.join(" "));
            }
        }
        let (ma, mb) = (bus_a.ram.as_slice(), bus_b.ram.as_slice());
        if let Some(i) = (0..RAM).find(|&i| ma[i] != mb[i] && !(0x3520..0x3540).contains(&i)) {
            panic!("round {round} memory at {i:#x}\ncode: {}", hex.join(" "));
        }
        compared += 1;
    }
    assert!(compared > 100, "only {compared} rounds stayed clear of exceptions");
}

fn sse_op(out: &mut Vec<u8>, pfx: u8, op: u8, reg: u8, rm: Option<u8>, addr: u32) {
    if pfx != 0 {
        out.push(pfx);
    }
    out.extend([0x0f, op]);
    match rm {
        Some(rm) => out.push(modrm_rr(reg, rm)),
        None => {
            out.push(reg << 3 | 5);
            out.extend(addr.to_le_bytes());
        }
    }
}

fn random_sse(rng: &mut Rng, out: &mut Vec<u8>) {
    let reg = rng.below(8) as u8;
    let rm = if rng.below(3) == 0 { None } else { Some(rng.below(8) as u8) };
    let slot = 0x3000 + 16 * rng.below(16);
    let any_pfx = [0, 0x66, 0xf3, 0xf2][rng.below(4) as usize];
    let packed_pfx = [0, 0x66][rng.below(2) as usize];
    const INT_OPS: [u8; 46] = [
        0x60, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x6b, 0x6c, 0x6d, 0x74, 0x75, 0x76, 0xd4, 0xd5, 0xd8, 0xd9, 0xda, 0xdc,
        0xdd, 0xde, 0xe0, 0xe3, 0xe4, 0xe5, 0xe8, 0xe9, 0xea, 0xec, 0xed, 0xee, 0xf4, 0xf5, 0xf6, 0xf8, 0xf9, 0xfa, 0xfb, 0xfc, 0xfd, 0xfe, 0xdb,
    ];
    const SHIFT_OPS: [u8; 8] = [0xd1, 0xd2, 0xd3, 0xe1, 0xe2, 0xf1, 0xf2, 0xf3];
    match rng.below(28) {
        27 => sse_op(out, packed_pfx, 0x50, rng.reg(), Some(reg), 0),
        24 => sse_op(out, 0x66, SHIFT_OPS[rng.below(8) as usize], reg, rm, slot),
        25 => {
            out.extend([0xc7, 0x05, 0x80, 0x31, 0, 0]);
            out.extend(rng.below(70).to_le_bytes());
            out.extend([0xc7, 0x05, 0x84, 0x31, 0, 0, 0, 0, 0, 0]);
            sse_op(out, 0x66, SHIFT_OPS[rng.below(8) as usize], reg, None, 0x3180);
        }
        26 => {
            out.extend([0x0f, 0xae, 3 << 3 | 5]);
            out.extend((0x31c0 + 4 * rng.below(4)).to_le_bytes());
        }
        20 | 21 => sse_op(out, 0x66, INT_OPS[rng.below(INT_OPS.len() as u32) as usize], reg, rm, slot),
        22 => {
            let (op, sub) = [(0x71, 2), (0x71, 4), (0x71, 6), (0x72, 2), (0x72, 4), (0x72, 6), (0x73, 2), (0x73, 3), (0x73, 6), (0x73, 7)]
                [rng.below(10) as usize];
            out.extend([0x66, 0x0f, op, modrm_rr(sub, reg), rng.below(70) as u8]);
        }
        23 => match rng.below(3) {
            0 => {
                sse_op(out, 0x66, 0xc4, reg, rm.map(|_| rng.reg()), slot + 2 * rng.below(8));
                out.push(rng.next() as u8);
            }
            1 => out.extend([0x66, 0x0f, 0xc5, modrm_rr(rng.reg(), reg), rng.next() as u8]),
            _ => out.extend([0x66, 0x0f, 0xd7, modrm_rr(rng.reg(), reg)]),
        },
        0 => sse_op(out, packed_pfx, [0x10, 0x11, 0x28, 0x29][rng.below(4) as usize], reg, rm, slot),
        1 => sse_op(out, [0xf3, 0xf2][rng.below(2) as usize], [0x10, 0x11][rng.below(2) as usize], reg, rm, slot + 4 * rng.below(3)),
        2 => {
            let op = [0x12, 0x13, 0x16, 0x17][rng.below(4) as usize];
            let rm = if op & 1 == 1 || packed_pfx == 0x66 { None } else { rm };
            sse_op(out, packed_pfx, op, reg, rm, slot + 8 * rng.below(2));
        }
        3 => sse_op(out, packed_pfx, [0x14, 0x15, 0x54, 0x55, 0x56, 0x57][rng.below(6) as usize], reg, rm, slot),
        4 => sse_op(out, 0x66, [0xdb, 0xdf, 0xeb, 0xef][rng.below(4) as usize], reg, rm, slot),
        5 => {
            if rng.below(2) == 0 {
                sse_op(out, packed_pfx, 0xc6, reg, rm, slot);
            } else {
                sse_op(out, 0x66, 0x70, reg, rm, slot);
            }
            out.push(rng.next() as u8);
        }
        6 => match rng.below(4) {
            0 => sse_op(out, 0x66, 0x6e, reg, rm.map(|_| rng.reg()), slot + 4 * rng.below(4)),
            1 => sse_op(out, 0x66, 0x7e, reg, rm.map(|_| rng.reg()), slot + 4 * rng.below(4)),
            2 => sse_op(out, 0xf3, 0x7e, reg, rm, slot + 8 * rng.below(2)),
            _ => sse_op(out, 0x66, 0xd6, reg, rm, slot + 8 * rng.below(2)),
        },
        7 => sse_op(out, [0x66, 0xf3][rng.below(2) as usize], [0x6f, 0x7f][rng.below(2) as usize], reg, rm, slot),
        8..=11 => sse_op(out, any_pfx, [0x58, 0x59, 0x5c, 0x5e, 0x5d, 0x5f, 0x51][rng.below(7) as usize], reg, rm, slot),
        12 | 13 => {
            sse_op(out, any_pfx, 0xc2, reg, rm, slot);
            out.push(rng.below(8) as u8);
        }
        14 => sse_op(out, packed_pfx, [0x2e, 0x2f][rng.below(2) as usize], reg, rm, slot),
        15 => sse_op(out, [0xf3, 0xf2][rng.below(2) as usize], 0x2a, reg, rm.map(|_| rng.reg()), slot + 4 * rng.below(4)),
        16 => sse_op(out, [0xf3, 0xf2][rng.below(2) as usize], [0x2c, 0x2d][rng.below(2) as usize], rng.reg(), rm, slot),
        17 => sse_op(out, [0xf3, 0xf2][rng.below(2) as usize], 0x5a, reg, rm, slot),
        19 => match rng.below(4) {
            0 => sse_op(out, [0xf3, 0][rng.below(2) as usize], [0x52, 0x53][rng.below(2) as usize], reg, rm, slot),
            1 => sse_op(out, [0, 0xf3][rng.below(2) as usize], 0x5b, reg, rm, slot),
            2 => sse_op(out, 0xf3, 0xe6, reg, rm, slot),
            _ => sse_op(out, 0, [0x52, 0x53][rng.below(2) as usize], reg, rm, slot),
        },
        18 => {
            out.extend([0x0f, 0xae, 2 << 3 | 5]);
            out.extend((0x3100 + 4 * rng.below(8)).to_le_bytes());
        }
        _ => sse_op(out, any_pfx, [0x58, 0x59][rng.below(2) as usize], reg, rm, slot),
    }
}

fn sse_value(rng: &mut Rng) -> u32 {
    match rng.below(12) {
        0 => 0,
        1 => 0x8000_0000,
        2 => 0x7f80_0000,
        3 => 0xff80_0000,
        4 => 0x7fc0_0000 | rng.below(0x1000),
        5 => 0x7f80_0001 | rng.below(0x1000),
        6 => rng.below(0x80_0000) | (rng.below(2) << 31),
        7 => rng.next(),
        _ => (rng.next() & 0x87ff_ffff) | 0x3800_0000,
    }
}

/// Runs `rounds` random programs from `program` in the interpreter and the JIT and
/// compares them; returns the interpreter exits and the instructions run.
fn fuzz_sse(seed: u64, rounds: usize, program: fn(&mut Rng, &mut Vec<u8>)) -> (u64, u64) {
    let mut rng = Rng(seed);
    let (mut exits, mut insns) = (0, 0);
    for round in 0..rounds {
        let mut code = Vec::new();
        let n = 30;
        for _ in 0..n {
            program(&mut rng, &mut code);
        }
        code.push(0xf4);
        let mut mem = vec![0u8; 0x200];
        for k in 0..64 {
            let v = if rng.below(3) == 0 { (rng.next() as u64) << 32 | rng.next() as u64 } else { sse_value(&mut rng) as u64 };
            mem[4 * k..4 * k + 4].copy_from_slice(&(v as u32).to_le_bytes());
        }
        for (j, csr) in [0x1f80u32, 0x3f80, 0x5f80, 0x7f80, 0x9f80, 0x1fc0, 0x1fbf, 0x1fbe].iter().enumerate() {
            mem[0x100 + 4 * j..0x104 + 4 * j].copy_from_slice(&csr.to_le_bytes());
        }
        let mut a = flat_cpu(0x1000, 0x8000);
        a.cr4 |= x86::cpu::cr4::OSFXSR;
        for i in 0..8 {
            a.xmm[i] = (0..4).fold(0u128, |v, k| v | (sse_value(&mut rng) as u128) << (32 * k));
            if i != 4 {
                a.regs[i] = (rng.next() >> rng.below(32)) as u64;
            }
        }
        let mut b = a.clone();
        let mut bus_a = bus_with(0x1000, &code);
        let mut bus_b = bus_with(0x1000, &code);
        bus_a.ram.as_mut_slice()[0x3000..0x3200].copy_from_slice(&mem);
        bus_b.ram.as_mut_slice()[0x3000..0x3200].copy_from_slice(&mem);
        let hex: Vec<String> = code.iter().map(|b| format!("{b:02x}")).collect();
        run_interp(&mut a, &mut bus_a);
        let stats = run_jit(&mut b, &mut bus_b);
        assert_eq!(a.regs, b.regs, "round {round} registers\ncode: {}", hex.join(" "));
        assert_eq!(a.eflags & ARITH_MASK, b.eflags & ARITH_MASK, "round {round} flags\ncode: {}", hex.join(" "));
        for i in 0..8 {
            assert_eq!(a.xmm[i], b.xmm[i], "round {round} xmm{i}\ncode: {}", hex.join(" "));
        }
        let de = x86::fpu::exc::DE as u32;
        assert_eq!(a.mxcsr | de, b.mxcsr | de, "round {round} mxcsr\ncode: {}", hex.join(" "));
        for ram in [bus_a.ram.as_mut_slice(), bus_b.ram.as_mut_slice()] {
            for k in 0..4 {
                ram[0x31c0 + 4 * k] |= de as u8;
            }
        }
        assert!(bus_a.ram.as_slice() == bus_b.ram.as_slice(), "round {round} memory\ncode: {}", hex.join(" "));
        exits += stats.interp_exits;
        insns += n;
    }
    (exits, insns)
}

#[test]
fn random_sse_programs_match_the_interpreter() {
    let (exits, insns) = fuzz_sse(0x55e2, 400, random_sse);
    assert!(exits * 3 < insns, "{exits} interpreter exits for {insns} SSE instructions");
}

fn ssse3_op(out: &mut Vec<u8>, pfx: u8, map: u8, op: u8, reg: u8, rm: Option<u8>, addr: u32) {
    if pfx != 0 {
        out.push(pfx);
    }
    out.extend([0x0f, map, op]);
    match rm {
        Some(rm) => out.push(modrm_rr(reg, rm)),
        None => {
            out.push(reg << 3 | 5);
            out.extend(addr.to_le_bytes());
        }
    }
}

/// SSE3 and SSSE3 among the SSE and SSE2 of `random_sse`, including the forms
/// the JIT leaves to the interpreter.
fn random_sse3(rng: &mut Rng, out: &mut Vec<u8>) {
    let reg = rng.below(8) as u8;
    let rm = if rng.below(3) == 0 { None } else { Some(rng.below(8) as u8) };
    let slot = 0x3000 + 16 * rng.below(16);
    const SSSE3: [u8; 15] = [0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x1c, 0x1d, 0x1e];
    match rng.below(12) {
        0 => sse_op(out, 0xf2, 0x12, reg, rm, slot + 4 * rng.below(3)),
        1 => sse_op(out, 0xf3, [0x12, 0x16][rng.below(2) as usize], reg, rm, slot),
        2 => sse_op(out, 0xf2, 0xf0, reg, None, slot + rng.below(16)),
        3 | 4 => sse_op(out, [0x66, 0xf2][rng.below(2) as usize], [0x7c, 0x7d][rng.below(2) as usize], reg, rm, slot),
        5 => sse_op(out, [0x66, 0xf2][rng.below(2) as usize], 0xd0, reg, rm, slot),
        6 | 7 => ssse3_op(out, 0x66, 0x38, SSSE3[rng.below(15) as usize], reg, rm, slot),
        8 => ssse3_op(out, 0, 0x38, SSSE3[rng.below(15) as usize], reg & 3, rm.map(|r| r & 3), slot + 8 * rng.below(2)),
        9 => {
            ssse3_op(out, 0x66, 0x3a, 0x0f, reg, rm, slot);
            out.push(rng.below(40) as u8);
        }
        _ => random_sse(rng, out),
    }
}

#[test]
fn random_sse3_and_ssse3_programs_match_the_interpreter() {
    let (exits, insns) = fuzz_sse(0x55e3, 400, random_sse3);
    assert!(exits * 3 < insns, "{exits} interpreter exits for {insns} SSE instructions");
}

/// SSE among integer instructions, compares that decide branches, and short loops.
fn random_sse_with_control_flow(rng: &mut Rng, out: &mut Vec<u8>) {
    let some = |rng: &mut Rng| {
        let mut body = Vec::new();
        for _ in 0..1 + rng.below(3) {
            if rng.below(3) == 0 {
                random_insn(rng, &mut body);
            } else {
                random_sse(rng, &mut body);
            }
        }
        body
    };
    let body = some(rng);
    match rng.below(5) {
        0 | 1 => {
            if rng.below(2) == 0 {
                sse_op(out, [0, 0x66][rng.below(2) as usize], 0x2e, rng.below(8) as u8, Some(rng.below(8) as u8), 0);
            }
            out.extend([0x70 + rng.below(16) as u8, body.len() as u8]);
            out.extend(body);
        }
        2 => {
            let counter = 0x3190u32.to_le_bytes();
            out.extend([0xc7, 0x05]); // mov dword [counter], 1 to 4
            out.extend(counter);
            out.extend((1 + rng.below(4)).to_le_bytes());
            let top = out.len();
            out.extend(body);
            out.extend([0xff, 0x0d]); // dec dword [counter]
            out.extend(counter);
            let back = top as i32 - (out.len() as i32 + 2);
            out.extend([0x75, i8::try_from(back).unwrap() as u8]);
        }
        _ => out.extend(body),
    }
}

#[test]
fn random_sse_programs_with_control_flow_match_the_interpreter() {
    fuzz_sse(0x55e4, 600, random_sse_with_control_flow);
}

#[test]
fn random_sse_programs_with_control_flow_match_the_interpreter_in_tier_2() {
    in_tier2(random_sse_programs_with_control_flow_match_the_interpreter);
}

#[test]
fn abandoning_a_tier_2_region_restores_the_xmm_registers() {
    TIER2.with(|t| t.set(true));
    let mut code = Vec::new();
    code.extend([0xe9, 0xfb, 0x0f, 0x00, 0x00]); // jmp to the next page
    let start = 0x2000u32;
    let mut region = Vec::new();
    sse_op(&mut region, 0x66, 0x58, 0, Some(1), 0); // addpd xmm0, xmm1
    sse_op(&mut region, 0xf2, 0x59, 2, Some(0), 0); // mulsd xmm2, xmm0
    sse_op(&mut region, 0x66, 0x6e, 3, Some(0), 0); // movd xmm3, eax
    let store = start + region.len() as u32;
    region.extend([0xc6, 0x05]); // mov byte [the nop after it], 0x90
    region.extend((store + 7).to_le_bytes());
    region.extend([0x90, 0x90]);
    sse_op(&mut region, 0x66, 0x58, 4, Some(2), 0); // addpd xmm4, xmm2
    region.push(0xf4);
    let mut a = flat_cpu(0x1000, 0x8000);
    a.cr4 |= x86::cpu::cr4::OSFXSR;
    a.regs[0] = 0x1234_5678;
    for i in 0..8 {
        a.xmm[i] = (1.5f64 + i as f64).to_bits() as u128 | ((2.25f64 * i as f64).to_bits() as u128) << 64;
    }
    let mut b = a.clone();
    let (mut bus_a, mut bus_b) = (bus_with(0x1000, &code), bus_with(0x1000, &code));
    for bus in [&mut bus_a, &mut bus_b] {
        bus.ram.as_mut_slice()[start as usize..start as usize + region.len()].copy_from_slice(&region);
    }
    run_interp(&mut a, &mut bus_a);
    let stats = run_jit(&mut b, &mut bus_b);
    assert!(stats.tier2_regions > 0, "{stats:?}");
    assert!(stats.smc_invalidations > 0, "the store did not hit the running block: {stats:?}");
    assert_eq!(a.xmm, b.xmm);
    assert_eq!(a.regs, b.regs);
}

#[test]
fn mixed_x87_and_sse_keep_their_own_flags_and_rounding() {
    let mut rng = Rng(0x8787_55e2);
    for round in 0..300 {
        let mut code = Vec::new();
        for k in 0..4 {
            mem_abs(&mut code, 0xdd, 0, 0x3000 + 8 * k);
        }
        for _ in 0..24 {
            if rng.below(2) == 0 {
                random_x87(&mut rng, &mut code);
            } else {
                random_sse(&mut rng, &mut code);
            }
        }
        code.push(0xf4);
        let mut mem = x87_memory(&mut rng);
        for (j, csr) in [0x1f80u32, 0x3f80, 0x5f80, 0x7f80, 0x9f80, 0x1fc0, 0x1fbf, 0x1fbe].iter().enumerate() {
            mem[0x100 + 4 * j..0x104 + 4 * j].copy_from_slice(&csr.to_le_bytes());
        }
        let mut a = flat_cpu(0x1000, 0x8000);
        a.cr4 |= x86::cpu::cr4::OSFXSR;
        a.fpu.cw = [0x37f, 0x27f, 0x07f, 0xc7f, 0x77f, 0xb7f][round % 6];
        a.mxcsr = [0x1f80, 0x3f80, 0x5f80, 0x7f80][round % 4];
        for i in 0..8 {
            a.xmm[i] = (0..4).fold(0u128, |v, k| v | (sse_value(&mut rng) as u128) << (32 * k));
        }
        let mut b = a.clone();
        let mut bus_a = bus_with(0x1000, &code);
        let mut bus_b = bus_with(0x1000, &code);
        bus_a.ram.as_mut_slice()[0x3000..0x3600].copy_from_slice(&mem);
        bus_b.ram.as_mut_slice()[0x3000..0x3600].copy_from_slice(&mem);
        let hex: Vec<String> = code.iter().map(|b| format!("{b:02x}")).collect();
        run_interp(&mut a, &mut bus_a);
        run_jit(&mut b, &mut bus_b);
        let de = x86::fpu::exc::DE as u32;
        assert_eq!(a.mxcsr | de, b.mxcsr | de, "round {round} mxcsr\ncode: {}", hex.join(" "));
        assert_eq!(a.fpu, b.fpu, "round {round} x87 state\ncode: {}", hex.join(" "));
        for i in 0..8 {
            assert_eq!(a.xmm[i], b.xmm[i], "round {round} xmm{i}\ncode: {}", hex.join(" "));
        }
        assert_eq!(a.regs, b.regs, "round {round} registers\ncode: {}", hex.join(" "));
    }
}

#[test]
fn sysenter_sysexit_and_fs_loads_match_the_interpreter() {
    let user = [
        0x40, // inc eax
        0x89, 0xe2, // mov edx, esp
        0x0f, 0x34, // sysenter
        0x50, // push eax
        0x0f, 0xa2, // cpuid: an exit back to the host with FS = 0x3b
        0x58, // pop eax
        0x64, 0x8b, 0x1d, 0, 0, 0, 0, // mov ebx, fs:[0]
        0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, // keeps the interpreter out of the kernel
        0xeb, 0xe0, // jmp 0x1000
    ];
    let kernel = [
        0xfe, 0x05, 0x3c, 0x40, 0, 0, // inc byte [0x403c]: the 0x3b descriptor's base moves by 64 KiB
        0x89, 0xd5, // mov ebp, edx
        0x6a, 0x30, // push 0x30
        0x0f, 0xa1, // pop fs
        0x64, 0x8b, 0x0d, 0, 0, 0, 0, // mov ecx, fs:[0]
        0x01, 0xce, // add esi, ecx
        0xb9, 0x23, 0, 0, 0, // mov ecx, 0x23
        0x8e, 0xd9, // mov ds, cx
        0x8e, 0xc1, // mov es, cx
        0x0f, 0x20, 0xd7, // mov edi, cr2
        0x83, 0xf8, 0x10, // cmp eax, 16: later rounds run with no exits in between
        0x74, 0x0e, // je the final pop fs
        0x6a, 0x3b, // push 0x3b
        0x0f, 0xa1, // pop fs
        0xba, 0x05, 0x10, 0, 0, // mov edx, 0x1005
        0x89, 0xe9, // mov ecx, ebp
        0xfb, // sti
        0x0f, 0x35, // sysexit
        0x6a, 0x3b, // push 0x3b
        0x0f, 0xa1, // pop fs
        0xf4, // hlt
    ];
    let mut a = flat_cpu(0x1000, 0x8000);
    let mut bus_a = bus_with(0x1000, &user);
    let mem = bus_a.ram.as_mut_slice();
    mem[0x2000..0x2000 + kernel.len()].copy_from_slice(&kernel);
    let gdt: [u64; 8] = [
        0,
        0x00cf_9b00_0000_ffff,
        0x00cf_9300_0000_ffff,
        0x00cf_fb00_0000_ffff,
        0x00cf_f300_0000_ffff,
        0,
        0x0040_9200_5000_0fff,
        0x0040_f300_5100_0fff,
    ];
    for (i, d) in gdt.iter().enumerate() {
        mem[0x4000 + 8 * i..0x4008 + 8 * i].copy_from_slice(&d.to_le_bytes());
    }
    mem[0x5000..0x5004].copy_from_slice(&0x1111_1111u32.to_le_bytes());
    for k in 0..32usize {
        let at = 0x5100 + (k << 16);
        mem[at..at + 4].copy_from_slice(&(0x2222_0000 + k as u32).to_le_bytes());
    }
    paged(&mut a, &mut bus_a, false);
    a.gdtr = x86::cpu::DescriptorTable { base: 0x4000, limit: 0x3f };
    a.sysenter_cs = 8;
    a.sysenter_esp = 0x9000;
    a.sysenter_eip = 0x2000;
    for (seg, sel) in [(0, 0x23), (1, 0x1b), (2, 0x23), (3, 0x23)] {
        a.segs[seg].selector = sel;
        a.segs[seg].attr |= 3 << 5;
    }
    assert!(interp::load_segment(&mut a, &mut bus_a, 4, 0x3b));
    let mut b = a.clone();
    let mut bus_b = bus_with(0, &[]);
    bus_b.ram.as_mut_slice().copy_from_slice(bus_a.ram.as_slice());
    run_interp(&mut a, &mut bus_a);
    let stats = run_jit(&mut b, &mut bus_b);
    assert_eq!(a.regs, b.regs);
    assert_eq!(a.eip, b.eip);
    assert_eq!(a.eflags & ARITH_MASK, b.eflags & ARITH_MASK);
    assert_eq!(a.segs, b.segs);
    assert!(bus_a.ram.as_slice() == bus_b.ram.as_slice(), "memory differs, such as a descriptor's Accessed bit");
    assert!(stats.interp_exits <= 17, "system calls left translated code: {stats:?}");
}

#[test]
fn a_segment_keeps_its_cached_base_after_its_descriptor_changes() {
    let code = [
        0x66, 0xb8, 0x30, 0x00, // mov ax, 0x30
        0x8e, 0xe0, // mov fs, ax
        0xc7, 0x05, 0x34, 0x40, 0, 0, 0, 0, 0, 0, // mov dword [0x4034], 0: the descriptor is gone
        0x0f, 0xa2, // cpuid: an exit to the host
        0x64, 0x8b, 0x1d, 0, 0, 0, 0,    // mov ebx, fs:[0]
        0xf4, // hlt
    ];
    let mut a = flat_cpu(0x1000, 0x8000);
    let mut bus_a = bus_with(0x1000, &code);
    let mem = bus_a.ram.as_mut_slice();
    let gdt: [u64; 7] = [0, 0x00cf_9b00_0000_ffff, 0x00cf_9300_0000_ffff, 0, 0, 0, 0x0040_9200_5000_0fff];
    for (i, d) in gdt.iter().enumerate() {
        mem[0x4000 + 8 * i..0x4008 + 8 * i].copy_from_slice(&d.to_le_bytes());
    }
    mem[0x5000..0x5004].copy_from_slice(&0x1111_1111u32.to_le_bytes());
    a.gdtr = x86::cpu::DescriptorTable { base: 0x4000, limit: 0x37 };
    let mut b = a.clone();
    let mut bus_b = bus_with(0, &[]);
    bus_b.ram.as_mut_slice().copy_from_slice(bus_a.ram.as_slice());
    run_interp(&mut a, &mut bus_a);
    run_jit(&mut b, &mut bus_b);
    assert_eq!(a.regs[3], 0x1111_1111, "the interpreter forgot the cached FS base");
    assert_eq!(b.regs, a.regs, "the JIT lost FS's cached base when its descriptor changed");
    assert_eq!(b.segs[4].base, 0x5000, "FS should keep the base the load cached");
}

fn ring_test_machine(user: &[u8], kernel: &[u8]) -> (Cpu, FlatBus) {
    let mut cpu = flat_cpu(0x2000, 0x9000);
    let mut bus = bus_with(0x1000, user);
    let mem = bus.ram.as_mut_slice();
    mem[0x2000..0x2000 + kernel.len()].copy_from_slice(kernel);
    let gdt: [u64; 8] = [
        0,
        0x00cf_9b00_0000_ffff,
        0x00cf_9300_0000_ffff,
        0x00cf_fb00_0000_ffff,
        0x00cf_f300_0000_ffff,
        0,
        0x0040_9300_5000_0fff,
        0x0040_f300_5100_0fff,
    ];
    for (i, d) in gdt.iter().enumerate() {
        mem[0x4000 + 8 * i..0x4008 + 8 * i].copy_from_slice(&d.to_le_bytes());
    }
    paged(&mut cpu, &mut bus, false);
    cpu.gdtr = x86::cpu::DescriptorTable { base: 0x4000, limit: 0x3f };
    cpu.sysenter_cs = 8;
    cpu.sysenter_esp = 0x9000;
    cpu.sysenter_eip = 0x2100;
    for (seg, sel) in [(0, 0x23), (2, 0x10), (3, 0x23)] {
        cpu.segs[seg].selector = sel;
    }
    cpu.segs[0].attr |= 3 << 5;
    cpu.segs[3].attr |= 3 << 5;
    assert!(interp::load_segment(&mut cpu, &mut bus, 4, 0x3b));
    assert!(interp::load_segment(&mut cpu, &mut bus, 5, 0));
    (cpu, bus)
}

#[test]
fn iret_within_the_kernel_and_to_user_mode_matches_the_interpreter() {
    let user = [
        0x40, // inc eax
        0x89, 0xe2, // mov edx, esp
        0x0f, 0x34, // sysenter
    ];
    let mut kernel = vec![
        0x9c, // pushfd
        0x6a, 0x08, // push 0x08
        0x68, 0x0b, 0x20, 0, 0,    // push 0x200b
        0xcf, // iretd, to the next instruction at CPL 0
        0x90, 0x90, // padding to 0x200b
        0x6a, 0x23, // push 0x23
        0x68, 0x00, 0x80, 0, 0, // push 0x8000
        0x68, 0x02, 0x02, 0, 0, // push 0x202 (IF)
        0x6a, 0x1b, // push 0x1b
        0x68, 0x00, 0x10, 0, 0,    // push 0x1000
        0xcf, // iretd, to user mode
    ];
    kernel.resize(0x100, 0x90);
    kernel.extend([
        0x83, 0xf8, 0x03, // cmp eax, 3
        0x75, 0x01, // jne over the hlt
        0xf4, // hlt
        0xbc, 0x00, 0x90, 0, 0, // mov esp, 0x9000
        0xe9, 0xfb, 0xfe, 0xff, 0xff, // jmp 0x200b
    ]);
    let (mut a, mut bus_a) = ring_test_machine(&user, &kernel);
    let mut b = a.clone();
    let mut bus_b = bus_with(0, &[]);
    bus_b.ram.as_mut_slice().copy_from_slice(bus_a.ram.as_slice());
    run_interp(&mut a, &mut bus_a);
    let stats = run_jit(&mut b, &mut bus_b);
    assert_eq!(a.regs, b.regs);
    assert_eq!(a.eip, b.eip);
    assert_eq!(a.eflags & ARITH_MASK, b.eflags & ARITH_MASK);
    assert_eq!(a.segs, b.segs);
    assert!(stats.interp_exits <= 1, "IRET left translated code: {stats:?}");
}

#[test]
fn x87_state_survives_an_iret_to_user_mode_in_the_same_block() {
    let user = [0x40, 0x0f, 0x34]; // inc eax; sysenter
    let mut kernel = vec![
        0xd9, 0xe8, // fld1
        0xd9, 0xeb, // fldpi
        0x6a, 0x23, // push 0x23
        0x68, 0x00, 0x80, 0, 0, // push 0x8000
        0x68, 0x02, 0x02, 0, 0, // push 0x202 (IF)
        0x6a, 0x1b, // push 0x1b
        0x68, 0x00, 0x10, 0, 0,    // push 0x1000
        0xcf, // iretd, to user mode
    ];
    kernel.resize(0x100, 0x90);
    kernel.push(0xf4); // hlt
    let (mut a, mut bus_a) = ring_test_machine(&user, &kernel);
    let mut b = a.clone();
    let mut bus_b = bus_with(0, &[]);
    bus_b.ram.as_mut_slice().copy_from_slice(bus_a.ram.as_slice());
    run_interp(&mut a, &mut bus_a);
    run_jit(&mut b, &mut bus_b);
    assert_eq!(a.regs, b.regs);
    assert_eq!(a.fpu, b.fpu);
}

#[test]
fn x87_results_survive_a_store_into_the_running_code() {
    let code = [
        0xdd, 0x05, 0x00, 0x30, 0, 0, // fld qword [0x3000]
        0xdc, 0x05, 0x08, 0x30, 0, 0, // fadd qword [0x3008]
        0xd9, 0xc0, // fld st(0)
        0xde, 0xc9, // fmulp
        0xc6, 0x05, 0x1a, 0x10, 0, 0, 0x90, // mov byte [0x101a], 0x90: a store into this page
        0x90, 0xf4, // nop, hlt
    ];
    let mut a = flat_cpu(0x1000, 0x8000);
    let mut bus_a = bus_with(0x1000, &code);
    bus_a.ram.as_mut_slice()[0x3000..0x3008].copy_from_slice(&1.5f64.to_le_bytes());
    bus_a.ram.as_mut_slice()[0x3008..0x3010].copy_from_slice(&2.25f64.to_le_bytes());
    let mut b = a.clone();
    let mut bus_b = bus_with(0, &[]);
    bus_b.ram.as_mut_slice().copy_from_slice(bus_a.ram.as_slice());
    run_interp(&mut a, &mut bus_a);
    let stats = run_jit(&mut b, &mut bus_b);
    assert!(stats.smc_invalidations > 0, "the store did not hit the running block: {stats:?}");
    assert_eq!(a.fpu, b.fpu);
}

/// A store into the running code abandons a region in the middle, where the
/// stack is deeper or shallower than at the region's entry.
#[test]
fn abandoning_a_tier_2_region_restores_the_x87_stack() {
    TIER2.with(|t| t.set(true));
    let steps: [&[&[u8]]; 4] = [
        &[&[0xd9, 0xe8], &[0xd8, 0xc1]],                         // fld1; fadd st0, st1
        &[&[0xde, 0xc1], &[0xdd, 0xd8]],                         // faddp; fstp st0
        &[&[0xd9, 0xc9], &[0xd9, 0xc2], &[0xde, 0xcb]],          // fxch; fld st2; fmulp st3
        &[&[0xdd, 0xd8], &[0xdd, 0xd8], &[0xd9, 0xee, 0xd9, 0xe8]], // fstp st0; fstp st0; fldz; fld1
    ];
    for (n, step) in steps.iter().enumerate() {
        let mut code = Vec::new();
        for k in 0..3 {
            mem_abs(&mut code, 0xdd, 0, 0x3000 + 8 * k);
        }
        code.extend([0xe9, 0x00, 0x10, 0x00, 0x00]); // jmp to the next page
        let start = 0x1000 + code.len() as u32 + 0x1000;
        let mut region = step.concat();
        let store = start + region.len() as u32;
        region.extend([0xc6, 0x05]); // mov byte [the nop after it], 0x90
        region.extend((store + 7).to_le_bytes());
        region.extend([0x90, 0x90]);
        region.extend([0xdf, 0xe0, 0xd9, 0xe1, 0xf4]); // fnstsw ax; fabs; hlt
        let mut a = flat_cpu(0x1000, 0x8000);
        let mut bus_a = bus_with(0x1000, &code);
        let ram = bus_a.ram.as_mut_slice();
        ram[start as usize..start as usize + region.len()].copy_from_slice(&region);
        for (k, v) in [1.5f64, -2.25, 7.0].into_iter().enumerate() {
            ram[0x3000 + 8 * k..0x3008 + 8 * k].copy_from_slice(&v.to_le_bytes());
        }
        let mut b = a.clone();
        let mut bus_b = bus_with(0, &[]);
        bus_b.ram.as_mut_slice().copy_from_slice(bus_a.ram.as_slice());
        run_interp(&mut a, &mut bus_a);
        let stats = run_jit(&mut b, &mut bus_b);
        assert!(stats.smc_invalidations > 0, "case {n}: the store did not hit the running block: {stats:?}");
        assert_eq!(a.regs, b.regs, "case {n}");
        let stack = |c: &Cpu| (0..8).map(|i| (!c.fpu.is_empty(i)).then(|| c.fpu.st(i))).collect::<Vec<_>>();
        assert_eq!((a.fpu.top(), stack(&a)), (b.fpu.top(), stack(&b)), "case {n}");
    }
}

#[test]
fn code_mapped_at_two_linear_addresses_pushes_each_return_address() {
    let code = [
        0xe8, 0xfb, 0x0f, 0x00, 0x00, // call 0x2000
        0x89, 0xc3, // mov ebx, eax
        0xe8, 0xf4, 0x3f, 0x00, 0x00, // call 0x5000
        0xf4,
    ];
    let thunk = [0xe8, 0x00, 0x00, 0x00, 0x00, 0x58, 0xc3]; // call next; pop eax; ret
    let mut a = flat_cpu(0x1000, 0x8000);
    let mut bus_a = bus_with(0x1000, &code);
    bus_a.ram.as_mut_slice()[0x2000..0x2000 + thunk.len()].copy_from_slice(&thunk);
    paged(&mut a, &mut bus_a, false);
    bus_a.ram.as_mut_slice()[0x11014..0x11018].copy_from_slice(&0x2007u32.to_le_bytes());
    let mut b = a.clone();
    let mut bus_b = bus_with(0, &[]);
    bus_b.ram.as_mut_slice().copy_from_slice(bus_a.ram.as_slice());
    run_interp(&mut a, &mut bus_a);
    run_jit(&mut b, &mut bus_b);
    assert_eq!((a.regs[3], a.regs[0]), (0x2005, 0x5005));
    assert_eq!(b.regs, a.regs);
}

#[test]
fn rdtsc_reads_the_host_clock_without_leaving_translated_code() {
    let mut code = vec![
        0x0f, 0x31, // rdtsc
        0x89, 0xc6, // mov esi, eax
        0x89, 0xd7, // mov edi, edx
    ];
    code.extend([0x40; 16]); // inc eax, past the interpreter's tail
    code.extend([0x0f, 0x31, 0x89, 0xc5, 0x0f, 0x31, 0xf4]); // rdtsc; mov ebp, eax; rdtsc; hlt
    let mut cpu = flat_cpu(0x1000, 0x8000);
    cpu.start_host_tsc();
    let mut bus = bus_with(0x1000, &code);
    let before = cpu.read_tsc();
    let stats = run_jit(&mut cpu, &mut bus);
    let after = cpu.read_tsc();
    let first = cpu.regs[7] << 32 | cpu.regs[6];
    let second = cpu.regs[2] << 32 | cpu.regs[0];
    assert!(
        before <= first && first <= second && second <= after,
        "the guest TSC must agree with the host clock and never run backwards: {before} {first} {second} {after}"
    );
    assert!(cpu.regs[0] != cpu.regs[5], "back-to-back reads must differ, or Windows 7 divides by zero: {:#x}", cpu.regs[0]);
    assert_eq!(stats.interp_exits, 1, "Linux reads the TSC constantly for scheduling, so RDTSC must not exit: {stats:?}");
}

#[test]
fn framebuffer_writes_skip_the_host_and_are_reported_once() {
    let code = [
        0xbf, 0x00, 0x00, 0x00, 0xe0, // mov edi, 0xe0000000
        0xb8, 0x44, 0x33, 0x22, 0x11, // mov eax, 0x11223344
        0x89, 0x07, // mov [edi], eax
        0x89, 0x87, 0x00, 0x30, 0x00, 0x00, // mov [edi+0x3000], eax
        0x8b, 0x1f, // mov ebx, [edi]
        0xf4,
    ];
    let len = 1 << 20;
    let layout = std::alloc::Layout::from_size_align(len, 16 << 10).unwrap();
    let fb = unsafe { std::alloc::alloc_zeroed(layout) };
    let _free = scopeguard(move || unsafe { std::alloc::dealloc(fb, layout) });
    let mut cpu = flat_cpu(0x1000, 0x8000);
    let mut bus = bus_with(0x1000, &code);
    let mut reports = Vec::new();
    let stats = run_jit_with(
        &mut cpu,
        &mut bus,
        |j| unsafe { j.shared.set_framebuffer(Some((0xe000_0000, fb, len))).unwrap() },
        |j| {
            reports.push(j.shared.take_framebuffer_written().unwrap());
            reports.push(j.shared.take_framebuffer_written().unwrap());
        },
    );
    let pixels = unsafe { std::slice::from_raw_parts(fb, len) };
    assert_eq!(&pixels[..4], &[0x44, 0x33, 0x22, 0x11]);
    assert_eq!(&pixels[0x3000..0x3004], &[0x44, 0x33, 0x22, 0x11]);
    assert_eq!(cpu.regs[3], 0x1122_3344);
    assert_eq!(stats.mmio_exits, 0, "framebuffer stores must not leave the VM, or drawing crawls: {stats:?}");
    assert_eq!(reports, [true, false], "the display must redraw after writes, and only then");
}

#[test]
fn a_mapped_vga_window_takes_writes_without_the_host_and_reports_them() {
    let code = [
        0xbf, 0x04, 0x00, 0x0a, 0x00, // mov edi, 0xa0004
        0xb8, 0x44, 0x33, 0x22, 0x11, // mov eax, 0x11223344
        0xb9, 0x00, 0x10, 0x00, 0x00, // mov ecx, 0x1000
        0xf3, 0xab, // rep stosd
        0xf4,
    ];
    let len = 0x1_0000;
    let layout = std::alloc::Layout::from_size_align(len, 16 << 10).unwrap();
    let bank = unsafe { std::alloc::alloc_zeroed(layout) };
    let _free = scopeguard(move || unsafe { std::alloc::dealloc(bank, layout) });
    let mut cpu = flat_cpu(0x1000, 0x8000);
    let mut bus = bus_with(0x1000, &code);
    let mut written = false;
    let stats = run_jit_with(
        &mut cpu,
        &mut bus,
        |j| unsafe { j.shared.set_vga_window(Some(bank)).unwrap() },
        |j| written = j.shared.take_framebuffer_written().unwrap(),
    );
    let pixels = unsafe { std::slice::from_raw_parts(bank, len) };
    assert_eq!((&pixels[..4], &pixels[0x4000..0x4004], pixels[0x4004]), (&[0; 4][..], &[0x44, 0x33, 0x22, 0x11][..], 0));
    assert_eq!((stats.mmio_exits, written), (0, true), "{stats:?}");
}

fn long_block_at_the_end_of_a_chunk(chunk_ends_at: Option<usize>) {
    let mut code = Vec::new();
    for _ in 0..31 {
        code.extend([0xd9, 0x03, 0xd9, 0x5b, 0x04]); // fld dword [ebx]; fstp dword [ebx+4]
    }
    code.extend([0xff, 0x43, 0x08, 0xf4]); // inc dword [ebx+8]; hlt
    let mut cpu = flat_cpu(0x1000, 0x8000);
    cpu.regs[3] = 0x3000;
    let mut bus = bus_with(0x1000, &code);
    let fill = |j: &mut Jit| {
        while chunk_ends_at.is_some_and(|end| j.cache.current().end < end) {
            j.cache.advance();
        }
        j.open_chunk();
        j.cache.take(j.cache.current().end - j.cache.next() - super::BLOCK_BYTES);
    };
    run_jit_with(&mut cpu, &mut bus, fill, |_| {});
    assert_eq!(bus.ram.as_slice()[0x3008], 1, "a long block near the end of its chunk must translate and run");
}

#[test]
fn a_long_block_moves_on_when_its_chunk_of_the_code_cache_is_nearly_full() {
    long_block_at_the_end_of_a_chunk(None);
}

#[test]
fn a_long_block_moves_on_when_its_chunk_ends_where_branches_stop_reaching_the_runtime() {
    CODE_CACHE.with(|c| c.set(Some(256 << 20)));
    long_block_at_the_end_of_a_chunk(Some(super::BRANCH_REACH));
}

#[test]
fn shadowed_rom_chunks_are_read_without_exits() {
    let code = [
        0xa1, 0x00, 0x00, 0x0c, 0x00, // mov eax, [0xc0000]
        0x8b, 0x1d, 0x00, 0x40, 0x0c, 0x00, // mov ebx, [0xc4000]
        0x89, 0x0d, 0x10, 0x00, 0x0c, 0x00, // mov [0xc0010], ecx
        0x89, 0x0d, 0x00, 0x80, 0x0c, 0x00, // mov [0xc8000], ecx
        0xf4,
    ];
    let mut cpu = flat_cpu(0x1000, 0x8000);
    cpu.regs[1] = 0x5555_aaaa;
    let mut bus = bus_with(0x1000, &code);
    bus.ram.as_mut_slice()[0xc0000..0xc0004].copy_from_slice(&0x1122_3344u32.to_le_bytes());
    bus.ram.as_mut_slice()[0xc4000..0xc4004].copy_from_slice(&0x5566_7788u32.to_le_bytes());
    let mut chunks = [None; 16];
    chunks[0] = Some(false);
    chunks[2] = Some(true);
    let stats = run_jit_with(&mut cpu, &mut bus, |j| j.shared.set_shadowed_rom(chunks).unwrap(), |_| {});
    assert_eq!((cpu.regs[0], cpu.regs[3]), (0x1122_3344, 0x5566_7788));
    assert_eq!(&bus.ram.as_slice()[0xc8000..0xc8004], &0x5555_aaaau32.to_le_bytes());
    assert_eq!(stats.mmio_exits, 2, "only the unmapped chunk and the write-protected one may reach the bus: {stats:?}");
}

#[test]
fn ram_without_a_hole_is_used_directly_below_1_mib() {
    let code = [
        0x89, 0x0d, 0x10, 0x00, 0x0a, 0x00, // mov [0xa0010], ecx
        0xa1, 0x10, 0x00, 0x0a, 0x00, // mov eax, [0xa0010]
        0x89, 0x0d, 0xfc, 0xff, 0x0f, 0x00, // mov [0xffffc], ecx
        0xf4,
    ];
    let run = || {
        let mut cpu = flat_cpu(0x1000, 0x8000);
        cpu.regs[1] = 0x5555_aaaa;
        let mut bus = bus_with(0x1000, &code);
        let stats = run_jit(&mut cpu, &mut bus);
        assert_eq!(cpu.regs[0], 0x5555_aaaa);
        assert_eq!(&bus.ram.as_slice()[0xffffc..0x10_0000], &0x5555_aaaau32.to_le_bytes());
        stats.mmio_exits
    };
    assert_eq!(run(), 3);
    FLAT_RAM.with(|f| f.set(true));
    assert_eq!(run(), 0);
    FULL48.with(|f| f.set(true));
    assert_eq!(run(), 0);
}

#[test]
fn a_rom_is_read_directly_everywhere_it_repeats() {
    let code = [
        0xa1, 0x04, 0x00, 0xff, 0xff, // mov eax, [0xffff0004]
        0x8b, 0x1d, 0x04, 0x40, 0xff, 0xff, // mov ebx, [0xffff4004]
        0xf4,
    ];
    let mut cpu = flat_cpu(0x1000, 0x8000);
    let mut bus = bus_with(0x1000, &code);
    let mut rom = GuestMemory::new(0x4000).unwrap();
    rom.as_mut_slice()[4..8].copy_from_slice(&0x1122_3344u32.to_le_bytes());
    let stats = run_jit_with(&mut cpu, &mut bus, |j| unsafe { j.shared.set_rom(Some((0xffff_0000, rom.as_mut_slice()))).unwrap() }, |_| {});
    assert_eq!((cpu.regs[0], cpu.regs[3], stats.mmio_exits), (0x1122_3344, 0x1122_3344, 0));
}

#[test]
fn a_write_that_turns_a20_off_wraps_the_accesses_after_it() {
    let mut code = vec![0xb0, 0x00, 0xe6, 0x92]; // mov al, 0; out 0x92, al
    code.extend([0x43; 4 * INTERP_RUN_TAIL]); // inc ebx
    code.extend([0xa1, 0x00, 0x30, 0x10, 0x00]); // mov eax, [0x103000]
    code.push(0xf4);
    let mut cpu = flat_cpu(0x1000, 0x8000);
    let mut bus = bus_with(0x1000, &code);
    bus.ram.as_mut_slice()[0x3000] = 1;
    bus.ram.as_mut_slice()[0x10_3000] = 2;
    run_jit(&mut cpu, &mut bus);
    assert_eq!(cpu.regs[0], 1, "translated code must not reach the odd megabyte while A20 is off");
}

#[test]
fn hidden_ram_leaves_accesses_to_the_bus_until_it_is_shown_again() {
    let code = [
        0x89, 0x0d, 0x00, 0x00, 0x10, 0x00, // mov [0x100000], ecx
        0xa1, 0x00, 0x40, 0x10, 0x00, // mov eax, [0x104000]
        0xf4,
    ];
    let mmio = |hide: &'static dyn Fn(&crate::shared::SharedVm)| {
        let mut cpu = flat_cpu(0x1000, 0x8000);
        let mut bus = bus_with(0x1000, &code);
        run_jit_with(&mut cpu, &mut bus, |j| hide(&j.shared), |_| {}).mmio_exits
    };
    assert_eq!(mmio(&|s| s.set_hidden_ram(0x10_0000..0x10_4000).unwrap()), 1);
    assert_eq!(
        mmio(&|s| {
            s.set_hidden_ram(0x10_0000..0x10_8000).unwrap();
            s.set_hidden_ram(0..0).unwrap();
        }),
        0
    );
}

const APIC: u32 = 0xfee0_0000;

struct ApicBus {
    flat: FlatBus,
    image: ApicImage,
    eois: u32,
    timers: Vec<(u32, u64)>,
    tpr: u8,
    threshold: u8,
    host_tpr_accesses: u32,
    other: Vec<(u32, Option<u32>)>,
}

impl Bus for ApicBus {
    fn read8(&mut self, addr: u32) -> u8 {
        self.flat.read8(addr)
    }

    fn write8(&mut self, addr: u32, value: u8) {
        self.flat.write8(addr, value)
    }

    fn read32(&mut self, addr: u32) -> u32 {
        match addr {
            0xfee0_0080 => {
                self.host_tpr_accesses += 1;
                self.tpr.into()
            }
            _ if addr >> 12 == APIC >> 12 => {
                self.other.push((addr, None));
                0x5005_0014
            }
            _ => u32::from_le_bytes([0, 1, 2, 3].map(|i| self.flat.read8(addr + i))),
        }
    }

    fn write32(&mut self, addr: u32, value: u32) {
        match addr {
            0xfee0_0080 => {
                self.host_tpr_accesses += 1;
                self.tpr = value as u8;
            }
            _ if addr >> 12 == APIC >> 12 => self.other.push((addr, Some(value))),
            _ => (0..4).for_each(|i| self.flat.write8(addr + i, (value >> (8 * i)) as u8)),
        }
    }

    fn io_read(&mut self, _port: u16, _size: u8) -> u32 {
        0xffff_ffff
    }

    fn io_write(&mut self, _port: u16, _size: u8, _value: u32) {}

    fn apic_page(&self) -> Option<u32> {
        Some(APIC)
    }

    fn apic_tpr(&self) -> u8 {
        self.tpr
    }

    fn set_apic_tpr(&mut self, tpr: u8) {
        self.tpr = tpr;
    }

    fn tpr_threshold(&self) -> u8 {
        self.threshold
    }

    fn apic_image(&self, image: &mut ApicImage) {
        *image = self.image;
    }

    fn apic_eoi(&mut self) {
        self.eois += 1;
        self.image.eoi = 0;
    }

    fn apic_timer(&mut self, count: u32, at: u64) {
        self.timers.push((count, at));
    }

    fn smi_due(&self) -> bool {
        self.other.iter().any(|&(at, written)| at == APIC + 0x300 && written.is_some())
    }
}

/// A paged CPU at 0x1000 with the APIC mapped at its physical address, as XP's HAL maps it.
fn apic_setup(code: &[u8]) -> (Cpu, ApicBus) {
    let mut cpu = flat_cpu(0x1000, 0x8000);
    let mut bus = ApicBus { flat: bus_with(0x1000, code), image: ApicImage::default(), eois: 0, timers: Vec::new(), tpr: 0, threshold: 0, host_tpr_accesses: 0, other: Vec::new() };
    paged(&mut cpu, &mut bus.flat, false);
    let mem = bus.flat.ram.as_mut_slice();
    mem[0x10000 + 4 * (APIC >> 22) as usize..][..4].copy_from_slice(&0x12003u32.to_le_bytes());
    mem[0x12000 + 4 * (APIC >> 12 & 0x3ff) as usize..][..4].copy_from_slice(&(APIC | 0x13).to_le_bytes());
    cpu.regs[2] = 0;
    (cpu, bus)
}

fn run_apic(cpu: &mut Cpu, bus: &mut ApicBus) -> (Stats, usize) {
    let _vm = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut jit = unsafe { Jit::new(bus.flat.ram.as_ptr(), RAM).unwrap() };
    jit.vm_fill = true;
    jit.tier2_eager |= TIER2.with(|t| t.get());
    let mut runs = 0;
    while !cpu.halted && runs < 1000 {
        runs += 1;
        jit.run(cpu, bus).unwrap();
    }
    assert!(cpu.halted, "JIT run did not reach HLT; eip {:#x}", cpu.eip);
    (jit.stats, runs)
}

#[test]
fn apic_tpr_accesses_stay_in_the_vm() {
    let code = [
        0xbe, 0x80, 0x00, 0xe0, 0xfe, // mov esi, 0xfee00080
        0xb9, 0xe8, 0x03, 0x00, 0x00, // mov ecx, 1000
        0x89, 0x0e, // loop: mov [esi], ecx
        0x8b, 0x1e, // mov ebx, [esi]
        0x01, 0xda, // add edx, ebx
        0x49, // dec ecx
        0x75, 0xf7, // jnz loop
        0x8b, 0x46, 0x80, // mov eax, [esi-0x80]
        0xc7, 0x06, 0x20, 0x00, 0x00, 0x00, // mov dword [esi], 0x20
        0xf4,
    ];
    let (mut cpu, mut bus) = apic_setup(&code);
    let (stats, _) = run_apic(&mut cpu, &mut bus);
    let sum: u32 = (1..=1000u32).map(|i| i & 0xff).sum();
    assert_eq!(cpu.regs[2], sum as u64, "XP's IRQL would come back wrong");
    assert_eq!(bus.tpr, 0x20);
    assert_eq!(cpu.regs[0], 0x5005_0014);
    assert_eq!(bus.other, [(APIC, None)]);
    assert!(bus.host_tpr_accesses <= 1, "every IRQL change would cost a VM exit: {} host accesses, {stats:?}", bus.host_tpr_accesses);
    assert!(stats.tpr_fast >= 2000);
}

/// 50 loops of `body` with ESI = APIC + `at` + 0x100, EBX = `value` and the APIC page armed.
fn run_apic_loop(at: u32, value: u32, body: &[u8], image: ApicImage) -> (Cpu, ApicBus) {
    let mut code = vec![0xa1]; // mov eax, [APIC], which arms the page
    code.extend(APIC.to_le_bytes());
    code.push(0xbe); // mov esi
    code.extend((APIC + at + 0x100).to_le_bytes());
    code.push(0xbb); // mov ebx
    code.extend(value.to_le_bytes());
    code.extend([0xb9, 50, 0, 0, 0]); // mov ecx, 50
    code.extend(body);
    code.extend([0x49, 0x75, -(body.len() as i8 + 3) as u8, 0xf4]); // dec ecx; jnz loop; hlt
    let (mut cpu, mut bus) = apic_setup(&code);
    bus.image = image;
    run_apic(&mut cpu, &mut bus);
    bus.other.remove(0);
    (cpu, bus)
}

#[test]
fn settled_apic_registers_are_read_in_the_vm() {
    let image = ApicImage { regs: std::array::from_fn(|n| 0x0101_0000 + n as u32), eoi: 0, timer_at: 0 };
    let body = [0x8b, 0x9e, 0x00, 0xff, 0xff, 0xff, 0x01, 0xda]; // mov ebx, [esi-0x100]; add edx, ebx
    for n in (0..64).filter(|&n| n != 8) {
        let (cpu, bus) = run_apic_loop(16 * n, 0, &body, image);
        let in_vm = ApicImage::READABLE >> n & 1 != 0;
        let each = if in_vm { image.regs[n as usize] } else { 0x5005_0014 };
        assert_eq!(cpu.regs[2] as u32, each.wrapping_mul(50), "register {n:#x} read wrong");
        assert_eq!(bus.other.len(), if in_vm { 0 } else { 50 }, "register {n:#x}");
    }
    let (_, bus) = run_apic_loop(0x204, 0, &body, image);
    assert_eq!(bus.other.len(), 50, "only the first word of a register's 16 bytes is the register");
}

#[test]
fn only_writes_that_change_an_apic_register_leave_the_vm() {
    let image = ApicImage { regs: [0x0102_0304; 64], eoi: 0, timer_at: 0 };
    let body = [0x89, 0x9e, 0x00, 0xff, 0xff, 0xff]; // mov [esi-0x100], ebx
    for n in (0..64).filter(|&n| n != 8) {
        for (value, same) in [(0x0102_0304, true), (0x0102_0305, false)] {
            let (_, bus) = run_apic_loop(16 * n, value, &body, image);
            let in_vm = n == ApicImage::TIMER_INITIAL as u32 || same && ApicImage::SETTLED >> n & 1 != 0;
            assert_eq!(bus.other, vec![(APIC + 16 * n, Some(value)); if in_vm { 0 } else { 50 }], "register {n:#x}");
        }
    }
}

#[test]
fn an_eoi_with_nothing_else_waiting_reaches_the_apic_once_at_the_next_exit() {
    let mut image = ApicImage { regs: [0; 64], eoi: 1, timer_at: 0 };
    image.regs[0x12] = 4;
    // or edx, [esi-0x90]; mov [esi-0x100], ebx
    let body = [0x0b, 0x96, 0x70, 0xff, 0xff, 0xff, 0x89, 0x9e, 0x00, 0xff, 0xff, 0xff];
    let (cpu, bus) = run_apic_loop(0xb0, 0, &body, image);
    assert_eq!(cpu.regs[2], 4, "the interrupt was in service before");
    assert_eq!(bus.eois, 1);
    assert_eq!(bus.other.len(), 49, "a second EOI ends another interrupt, which is not for the VM to decide");
}

#[test]
fn the_apic_hears_at_the_next_exit_of_the_last_timer_count_and_when_it_was_set() {
    // add ebx, 1; mov [esi-0x100], ebx; mov edx, [esi-0x100]
    let body = [0x83, 0xc3, 0x01, 0x89, 0x9e, 0x00, 0xff, 0xff, 0xff, 0x8b, 0x96, 0x00, 0xff, 0xff, 0xff];
    let before = x86::cpu::host_ticks();
    let (cpu, bus) = run_apic_loop(0x380, 1000, &body, ApicImage::default());
    assert_eq!(cpu.regs[2], 1050, "the count reads back");
    assert!(bus.other.is_empty(), "{:?}", bus.other);
    let &(count, at) = bus.timers.last().expect("the APIC never heard of the count");
    assert_eq!(count, 1050);
    assert!((before..=x86::cpu::host_ticks()).contains(&at));
    assert!(bus.timers.len() < 10, "each count left the VM: {:?}", bus.timers);
}

#[test]
fn tpr_movs_with_absolute_addresses_match_the_apic() {
    let code = [
        0xb9, 0xe8, 0x03, 0x00, 0x00, // mov ecx, 1000
        0x89, 0x0d, 0x80, 0x00, 0xe0, 0xfe, // loop: mov [0xfee00080], ecx
        0x8b, 0x1d, 0x80, 0x00, 0xe0, 0xfe, // mov ebx, [0xfee00080]
        0x01, 0xda, // add edx, ebx
        0xa1, 0x80, 0x00, 0xe0, 0xfe, // mov eax, [0xfee00080]
        0x01, 0xc2, // add edx, eax
        0xc7, 0x05, 0x80, 0x00, 0xe0, 0xfe, 0x41, 0x01, 0x00, 0x00, // mov dword [0xfee00080], 0x141
        0x03, 0x15, 0x80, 0x00, 0xe0, 0xfe, // add edx, [0xfee00080]
        0x49, // dec ecx
        0x75, 0xd8, // jnz loop
        0xb8, 0x20, 0x01, 0x00, 0x00, // mov eax, 0x120
        0xa3, 0x80, 0x00, 0xe0, 0xfe, // mov [0xfee00080], eax
        0x8b, 0x35, 0x80, 0x00, 0xe0, 0xfe, // mov esi, [0xfee00080]
        0xf4,
    ];
    let (mut cpu, mut bus) = apic_setup(&code);
    let (stats, _) = run_apic(&mut cpu, &mut bus);
    let sum: u32 = (1..=1000u32).map(|i| i & 0xff).sum();
    assert_eq!(cpu.regs[2], (2 * sum + 1000 * 0x41) as u64, "XP's IRQL would come back wrong");
    assert_eq!(bus.tpr, 0x20, "only the low byte of a TPR write counts");
    assert_eq!(cpu.regs[6], 0x20);
    assert!(bus.host_tpr_accesses <= 1, "every IRQL change would cost a VM exit: {} host accesses, {stats:?}", bus.host_tpr_accesses);
}

#[test]
fn an_absolute_tpr_store_below_a_held_back_interrupt_leaves_the_vm() {
    let code = [
        0xb8, 0x30, 0x00, 0x00, 0x00, // mov eax, 0x30
        0xa3, 0x80, 0x00, 0xe0, 0xfe, // mov [0xfee00080], eax
        0xb8, 0x50, 0x00, 0x00, 0x00, // mov eax, 0x50
        0xa3, 0x80, 0x00, 0xe0, 0xfe, // mov [0xfee00080], eax
        0xb9, 0x20, 0x00, 0x00, 0x00, // mov ecx, 0x20
        0x89, 0x0d, 0x80, 0x00, 0xe0, 0xfe, // mov [0xfee00080], ecx
        0xeb, 0xfe, // jmp $
    ];
    let (mut cpu, mut bus) = apic_setup(&code);
    bus.threshold = 0x40;
    let _vm = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut jit = unsafe { Jit::new(bus.flat.ram.as_ptr(), RAM).unwrap() };
    jit.tier2_eager |= TIER2.with(|t| t.get());
    let kicker = jit.kicker();
    let watchdog = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(3));
        kicker.kick();
    });
    let start = std::time::Instant::now();
    let mut exit = jit.run(&mut cpu, &mut bus).unwrap();
    while bus.tpr != 0x20 && start.elapsed() < std::time::Duration::from_secs(2) {
        exit = jit.run(&mut cpu, &mut bus).unwrap();
    }
    let took = start.elapsed();
    watchdog.join().unwrap();
    assert!(matches!(exit, RunExit::Kicked), "the guest never got to run on after lowering the TPR: {exit:?}");
    assert!(took < std::time::Duration::from_secs(1), "an interrupt unmasked by a TPR write waited {took:?} for delivery");
    assert_eq!(bus.tpr, 0x20);
}

#[test]
fn tpr_movs_match_the_apic_in_tier_2() {
    in_tier2(tpr_movs_with_absolute_addresses_match_the_apic);
    in_tier2(an_absolute_tpr_store_below_a_held_back_interrupt_leaves_the_vm);
}

/// Page offset 0x80 on any other page is plain memory.
#[test]
fn movs_at_the_offset_of_the_tpr_outside_the_apic_reach_memory_in_tier_2() {
    fn test() {
        let mut code = vec![0x01, 0xc8]; // add eax, ecx
        mem_abs(&mut code, 0x89, 0, 0x3080); // mov [0x3080], eax
        mem_abs(&mut code, 0x8b, 3, 0x3080); // mov ebx, [0x3080]
        code.push(0xa3); // mov [0x4080], eax
        code.extend(0x4080u32.to_le_bytes());
        code.extend([0x11, 0xc3]); // adc ebx, eax
        code.push(0xa1); // mov eax, [0x4080]
        code.extend(0x4080u32.to_le_bytes());
        code.extend([0x13, 0xc3, 0xf4]); // adc eax, ebx; hlt
        let stats = compare(&code, |c| {
            c.regs[0] = 0xffff_fff0;
            c.regs[1] = 0x20;
        });
        assert!(stats.tier2_regions > 0, "the code never reached tier 2, so this tests nothing: {stats:?}");
    }
    in_tier2(test);
}

#[test]
fn lowering_the_tpr_below_a_held_back_interrupt_leaves_the_vm() {
    let code = [
        0xc7, 0x05, 0x80, 0x00, 0xe0, 0xfe, 0x30, 0x00, 0x00, 0x00, // mov dword [0xfee00080], 0x30
        0xc7, 0x05, 0x80, 0x00, 0xe0, 0xfe, 0x50, 0x00, 0x00, 0x00, // mov dword [0xfee00080], 0x50
        0xc7, 0x05, 0x80, 0x00, 0xe0, 0xfe, 0x20, 0x00, 0x00, 0x00, // mov dword [0xfee00080], 0x20
        0xeb, 0xfe, // jmp $
    ];
    let (mut cpu, mut bus) = apic_setup(&code);
    bus.threshold = 0x40;
    let _vm = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut jit = unsafe { Jit::new(bus.flat.ram.as_ptr(), RAM).unwrap() };
    let kicker = jit.kicker();
    let watchdog = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(3));
        kicker.kick();
    });
    let start = std::time::Instant::now();
    let exit = jit.run(&mut cpu, &mut bus).unwrap();
    let took = start.elapsed();
    watchdog.join().unwrap();
    assert!(matches!(exit, RunExit::Kicked));
    assert!(took < std::time::Duration::from_secs(1), "an interrupt unmasked by a TPR write waited {took:?} for delivery");
    assert_eq!(bus.tpr, 0x20);
}

#[test]
fn decodes_the_loads_and_stores_translated_code_makes() {
    let mut a = a64::Asm::new();
    a.ldr(a64::Width::W, a64::r(22), a64::r(9), 0);
    a.str(a64::Width::W, a64::r(20), a64::r(9), 0);
    a.ldst(true, a64::Width::H, true, false, a64::r(3), a64::r(9), -2);
    a.ldst_reg(false, a64::Width::B, false, false, a64::r(4), a64::r(9), a64::r(10), a64::Extend::Uxtw, false);
    a.ldst_index(true, a64::Width::W, a64::r(5), a64::r(9), 4, true);
    a.ldr(a64::Width::X, a64::r(6), a64::r(9), 0);
    let got: Vec<_> = a.finish().into_iter().map(decode_access).collect();
    let acc = |load, size, sign, rt| Some(Access { load, size, sign, rt });
    assert_eq!(got, [acc(true, 4, false, 22), acc(false, 4, false, 20), acc(true, 2, true, 3), acc(false, 1, false, 4), None, None]);
}

/// Counts down ECX from 2,000,000, storing to a 64 KiB buffer and summing
/// into XMM0 on every pass.
const LONG_LOOP: &[u8] = &[
    0xb9, 0x80, 0x84, 0x1e, 0x00, // mov ecx, 2000000
    0x01, 0xc8, // add eax, ecx
    0x69, 0xd8, 0x03, 0x00, 0x00, 0x00, // imul ebx, eax, 3
    0x89, 0xca, // mov edx, ecx
    0x81, 0xe2, 0xff, 0x3f, 0x00, 0x00, // and edx, 0x3fff
    0x89, 0x1c, 0x95, 0x00, 0x00, 0x20, 0x00, // mov [edx*4 + 0x200000], ebx
    0x66, 0x0f, 0x6e, 0xc8, // movd xmm1, eax
    0x66, 0x0f, 0xfe, 0xc1, // paddd xmm0, xmm1
    0x49, // dec ecx
    0x75, 0xde, // jnz back to the add
    0xf4, // hlt
];

#[test]
fn a_snapshot_taken_mid_run_resumes_to_the_same_result() {
    use snapshot::{Reader, Snap, Writer};
    let mut cpu = flat_cpu(0x1000, 0x8000);
    let mut bus = bus_with(0x1000, LONG_LOOP);
    paged(&mut cpu, &mut bus, false);
    let mut snap: Option<(Vec<u8>, Vec<u8>)> = None;
    let mut resumed = None;
    let reference = {
        let mut c = cpu.clone();
        let mut b = bus_with(0x1000, LONG_LOOP);
        paged(&mut c, &mut b, false);
        run_jit(&mut c, &mut b);
        (c, b.ram.as_slice().to_vec())
    };
    let _vm = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut jit = unsafe { Jit::new(bus.ram.as_ptr(), RAM).unwrap() };
    let kicker = jit.kicker();
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = done.clone();
    let kicks = std::thread::spawn(move || {
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_micros(200));
            kicker.kick();
        }
    });
    let _join = scopeguard(move || {
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = kicks.join();
    });
    for _ in 0..100_000 {
        if cpu.halted {
            break;
        }
        if snap.is_none() && cpu.regs[1] != 0 && cpu.regs[1] < 1_500_000 {
            let mut w = Writer::new();
            cpu.save(&mut w);
            snap = Some((w.buf, bus.ram.as_slice().to_vec()));
            bus.ram.as_mut_slice().fill(0x55);
            cpu = flat_cpu(0, 0);
            let (state, ram) = snap.as_ref().unwrap();
            cpu.load(&mut Reader::new(state)).unwrap();
            bus.ram.as_mut_slice().copy_from_slice(ram);
            jit.forget_guest();
            resumed = Some(cpu.regs[1]);
        }
        jit.run(&mut cpu, &mut bus).unwrap();
    }
    assert!(cpu.halted, "the resumed run did not reach HLT");
    let at = resumed.expect("no kick landed in the middle of the loop");
    assert!(at > 0 && at < 2_000_000, "snapshot at ECX {at}");
    let (want, want_ram) = reference;
    assert_eq!(cpu.regs, want.regs);
    assert_eq!(cpu.xmm, want.xmm);
    assert_eq!(cpu.eflags & ARITH_MASK, want.eflags & ARITH_MASK);
    assert!(bus.ram.as_slice() == &want_ram[..], "memory differs");
}

const GATT: u32 = 0x20000;

/// `paged`, plus linear 0x800000.. mapped onto the aperture, whose GATT maps
/// page 0 to 0x30000, page 1 to 0x31000 and leaves page 2 invalid.
fn paged_with_aperture(cpu: &mut Cpu, bus: &mut FlatBus) {
    paged(cpu, bus, false);
    bus.gart = Some(Gart { gatt: GATT, epoch: 0 });
    let mem = bus.ram.as_mut_slice();
    mem[0x10008..0x1000c].copy_from_slice(&0x12007u32.to_le_bytes());
    for i in 0..1024u32 {
        let pte = (APERTURE + (i << 12)) | 7;
        let at = 0x12000 + i as usize * 4;
        mem[at..at + 4].copy_from_slice(&pte.to_le_bytes());
    }
    for (i, entry) in [0x30001u32, 0x31001].into_iter().enumerate() {
        let at = GATT as usize + i * 4;
        mem[at..at + 4].copy_from_slice(&entry.to_le_bytes());
    }
}

fn compare_with_aperture(code: &[u8], setup: impl Fn(&mut FlatBus)) -> (Stats, FlatBus, Cpu) {
    let mut a = flat_cpu(0x1000, 0x8000);
    let mut b = a.clone();
    let mut bus_a = bus_with(0x1000, code);
    let mut bus_b = bus_with(0x1000, code);
    paged_with_aperture(&mut a, &mut bus_a);
    paged_with_aperture(&mut b, &mut bus_b);
    setup(&mut bus_a);
    setup(&mut bus_b);
    run_interp(&mut a, &mut bus_a);
    let stats = run_jit(&mut b, &mut bus_b);
    assert_eq!(a.regs, b.regs, "registers");
    let (ma, mb) = (bus_a.ram.as_slice(), bus_b.ram.as_slice());
    if let Some(i) = (0..RAM).find(|&i| ma[i] != mb[i]) {
        panic!("memory differs at {i:#x}: interp {:#04x} jit {:#04x}", ma[i], mb[i]);
    }
    (stats, bus_b, b)
}

#[test]
fn aperture_accesses_reach_the_gatt_pages_without_exits() {
    let code = [
        0xbf, 0x00, 0x00, 0x80, 0x00, // mov edi, 0x800000
        0xb8, 0x44, 0x33, 0x22, 0x11, // mov eax, 0x11223344
        0x89, 0x07, // mov [edi], eax
        0x89, 0x87, 0x04, 0x10, 0x00, 0x00, // mov [edi+0x1004], eax
        0x8b, 0x1f, // mov ebx, [edi]
        0xb9, 0xe8, 0x03, 0x00, 0x00, // mov ecx, 1000
        0x01, 0x4f, 0x08, // loop: add [edi+8], ecx
        0x49, // dec ecx
        0x75, 0xfa, // jnz loop
        0xbe, 0x00, 0x20, 0x00, 0x00, // mov esi, 0x2000
        0x81, 0xc7, 0x00, 0x01, 0x00, 0x00, // add edi, 0x100
        0xb9, 0x40, 0x00, 0x00, 0x00, // mov ecx, 64
        0xfc, 0xf3, 0xa5, // cld; rep movsd
        0x8b, 0x15, 0x00, 0x20, 0x80, 0x00, // mov edx, [0x802000]
        0xa3, 0x04, 0x20, 0x80, 0x00, // mov [0x802004], eax
        0xf4,
    ];
    let (stats, bus, cpu) = compare_with_aperture(&code, |bus| {
        for (i, b) in bus.ram.as_mut_slice()[0x2000..0x2100].iter_mut().enumerate() {
            *b = i as u8 ^ 0x5a;
        }
    });
    let ram = bus.ram.as_slice();
    assert_eq!(&ram[0x30000..0x30004], &[0x44, 0x33, 0x22, 0x11]);
    assert_eq!(&ram[0x31004..0x31008], &[0x44, 0x33, 0x22, 0x11]);
    assert_eq!(u32::from_le_bytes(ram[0x30008..0x3000c].try_into().unwrap()), 500_500);
    assert_eq!(&ram[0x30100..0x30200], &ram[0x2000..0x2100]);
    assert_eq!(cpu.regs[2], u32::MAX as u64, "an invalid GATT entry reads all ones");
    assert!(stats.aperture_fills >= 2, "aperture pages exit on every access instead of mapping directly: {stats:?}");
    assert!(stats.mmio_exits <= 2, "only the invalid page may exit: {stats:?}");
}

#[test]
fn a_gtlb_flush_remaps_the_aperture() {
    let mut code = vec![
        0xbf, 0x00, 0x00, 0x80, 0x00, // mov edi, 0x800000
        0xc7, 0x07, 0xaa, 0xaa, 0xaa, 0xaa, // mov dword [edi], 0xaaaaaaaa
        0xc7, 0x87, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // mov dword [edi+0x2000], 0 (invalid: dropped)
        0x8b, 0x8f, 0x00, 0x20, 0x00, 0x00, // mov ecx, [edi+0x2000]
        0xc7, 0x05, 0x00, 0x00, 0x02, 0x00, 0x01, 0x20, 0x03, 0x00, // mov dword [GATT], 0x32001
        0xc7, 0x05, 0x08, 0x00, 0x02, 0x00, 0x01, 0x30, 0x03, 0x00, // mov dword [GATT+8], 0x33001
        0x66, 0xba, 0xfc, 0x0c, // mov dx, 0xcfc
        0xee, // out dx, al
    ];
    code.extend([0x46; 32]); // inc esi, past the interpreter's tail
    code.extend([
        0xc7, 0x07, 0xbb, 0xbb, 0xbb, 0xbb, // mov dword [edi], 0xbbbbbbbb
        0x8b, 0x07, // mov eax, [edi]
        0xc7, 0x87, 0x00, 0x20, 0x00, 0x00, 0xcc, 0xcc, 0xcc, 0xcc, // mov dword [edi+0x2000], 0xcccccccc
        0xf4,
    ]);
    let (stats, bus, cpu) = compare_with_aperture(&code, |_| {});
    let ram = bus.ram.as_slice();
    assert_eq!(&ram[0x30000..0x30004], &[0xaa; 4]);
    assert_eq!(&ram[0x32000..0x32004], &[0xbb; 4]);
    assert_eq!(&ram[0x33000..0x33004], &[0xcc; 4], "a page that was invalid before the flush must map now");
    assert_eq!((cpu.regs[0], cpu.regs[1]), (0xbbbb_bbbb, u32::MAX as u64));
    assert!(stats.aperture_flushes >= 1 && stats.aperture_fills >= 3, "a GTLB flush left stale aperture mappings in place: {stats:?}");
}

#[test]
fn code_rewritten_through_the_aperture_is_translated_again() {
    let mut code = vec![
        0xbf, 0x00, 0x00, 0x80, 0x00, // mov edi, 0x800000
        0xc6, 0x47, 0x01, 0x01, // mov byte [edi+1], 1
    ];
    code.extend([0x46; 32]); // inc esi, past the interpreter's tail
    code.extend([
        0xbb, 0x00, 0x00, 0x03, 0x00, // mov ebx, 0x30000
        0xff, 0xd3, // call ebx
        0x89, 0xc2, // mov edx, eax
        0xc6, 0x47, 0x01, 0x02, // mov byte [edi+1], 2
    ]);
    code.extend([0x46; 32]);
    code.extend([0xff, 0xd3, 0xf4]); // call ebx; hlt
    let (_, _, cpu) = compare_with_aperture(&code, |bus| {
        bus.ram.as_mut_slice()[0x30000..0x30006].copy_from_slice(&[0xb8, 0, 0, 0, 0, 0xc3]); // mov eax, imm; ret
    });
    assert_eq!((cpu.regs[2], cpu.regs[0]), (1, 2));
}

/// Writes the runtime's code to the file named by RT_OUT, for disassembly:
/// `RT_OUT=rt.bin cargo test -p jit dump_runtime_code -- --ignored`.
#[test]
#[ignore]
fn dump_runtime_code() {
    let (code, e) = crate::runtime::build(crate::runtime::Board { smp: false, hole: true }, default_space());
    let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
    std::fs::write(std::env::var("RT_OUT").unwrap(), bytes).unwrap();
    eprintln!("resume {:#x} dispatch {:#x} exit {:#x}", e.resume, e.dispatch, e.exit);
}

fn real_cpu(cs: u16, ip: u16) -> Cpu {
    let mut cpu = Cpu::new();
    cpu.reset();
    cpu.segs = [Segment::real(0); 6];
    cpu.segs[CS] = Segment { attr: Segment::real(cs).attr | attr::CODE, ..Segment::real(cs) };
    cpu.eip = (ip as u32) as u64;
    cpu
}

/// Runs the same state in the interpreter and the JIT over RAM holding
/// `chunks` (linear address, bytes) and checks they end alike, segment
/// registers included.
fn compare_seg(cpu: &Cpu, chunks: &[(u32, &[u8])]) -> (Stats, Cpu) {
    compare_seg_with(cpu, chunks, |_| {})
}

fn compare_seg_with(cpu: &Cpu, chunks: &[(u32, &[u8])], before: impl FnOnce(&mut Jit)) -> (Stats, Cpu) {
    let bus = || {
        let mut bus = bus_with(0, &[]);
        for &(at, bytes) in chunks {
            bus.ram.as_mut_slice()[at as usize..at as usize + bytes.len()].copy_from_slice(bytes);
        }
        bus
    };
    let (mut a, mut b) = (cpu.clone(), cpu.clone());
    let (mut bus_a, mut bus_b) = (bus(), bus());
    run_interp(&mut a, &mut bus_a);
    let stats = run_jit_with(&mut b, &mut bus_b, before, |_| {});
    assert_eq!(a.regs, b.regs, "registers");
    assert_eq!((a.segs[CS].selector, a.eip), (b.segs[CS].selector, b.eip), "CS:EIP");
    assert_eq!(a.eflags, b.eflags, "flags {:#x} vs {:#x}", a.eflags, b.eflags);
    for s in 0..6 {
        assert_eq!((a.segs[s].selector, a.segs[s].base), (b.segs[s].selector, b.segs[s].base), "segment register {s}");
    }
    let (ma, mb) = (bus_a.ram.as_slice(), bus_b.ram.as_slice());
    if let Some(at) = (0..RAM).find(|&i| ma[i] != mb[i]) {
        panic!("memory differs at {at:#x}: interpreter {:#04x}, JIT {:#04x}", ma[at], mb[at]);
    }
    (stats, b)
}

#[test]
fn real_mode_code_runs_translated_with_segment_bases() {
    let code = [
        0xb8, 0x34, 0x12, // mov ax, 0x1234
        0xa3, 0x10, 0x00, // mov [0x10], ax
        0x26, 0x89, 0x06, 0x20, 0x00, // mov [es:0x20], ax
        0x50, // push ax
        0x5b, // pop bx
        0x83, 0xc3, 0x05, // add bx, 5
        0xbe, 0x08, 0x00, // mov si, 8
        0x89, 0x58, 0x03, // mov [bx+si+3], bx
        0xb9, 0x05, 0x00, // mov cx, 5
        0x01, 0xc8, // loop: add ax, cx
        0xe8, 0x03, 0x00, // call sub
        0xe2, 0xf9, // loop loop
        0xf4, // hlt
        0x40, // sub: inc ax
        0xc3, // ret
    ];
    // CS 0x123 puts the code at a linear address that is not page-aligned.
    let mut cpu = real_cpu(0x123, 0x10);
    for (s, sel) in [(DS, 0x200), (ES, 0x300), (SS, 0x400)] {
        cpu.segs[s] = Segment::real(sel);
    }
    cpu.regs[4] = 0x100;
    let (stats, cpu) = compare_seg(&cpu, &[(0x1240, &code)]);
    assert_eq!(cpu.regs[0] & 0xffff, 0x1234 + 15 + 5);
    assert!(stats.translated_insns >= 10 && stats.interp_exits <= 1, "real-mode code left translated code: {stats:?}");
}

#[test]
fn sixteen_bit_operations_match_the_interpreter() {
    let code = [
        0xb8, 0x85, 0xff, // mov ax, 0xff85
        0x98, // cbw
        0x99, // cwd
        0x93, // xchg ax, bx
        0xb8, 0x10, 0x27, // mov ax, 10000
        0xb9, 0x07, 0x00, // mov cx, 7
        0xf7, 0xe1, // mul cx
        0xf7, 0xf1, // div cx
        0xf7, 0xe9, // imul cx
        0xf6, 0xe1, // mul cl
        0xf6, 0xf1, // div cl
        0x60, // pusha
        0x31, 0xc0, // xor ax, ax
        0x61, // popa
        0x8d, 0x70, 0x05, // lea si, [bx+si+5]
        0x8c, 0xda, // mov dx, ds
        0xc8, 0x00, 0x00, 0x00, // not translated: enter 0, 0
        0xc9, // leave
        0x9c, // pushf
        0x58, // pop ax
        0x2e, 0xd7, // xlat cs:
        0xfa, // cli
        0xfb, // sti
        0xf4, // hlt
    ];
    let mut cpu = real_cpu(0x100, 0);
    cpu.segs[DS] = Segment::real(0x234);
    cpu.segs[SS] = Segment::real(0x300);
    cpu.regs[4] = 0x800;
    cpu.regs[5] = 0x1234;
    cpu.regs[6] = 0xfff0;
    let (stats, _) = compare_seg(&cpu, &[(0x1000, &code)]);
    assert!(stats.interp_exits <= 3, "16-bit operations left translated code: {stats:?}");
}

#[test]
fn ip_sp_and_addresses_wrap_at_64_kib() {
    let code = [
        0xbb, 0xf0, 0xff, // mov bx, 0xfff0
        0xbe, 0x20, 0x00, // mov si, 0x20
        0xc6, 0x00, 0x5a, // mov byte [bx+si], 0x5a: offset 0x10
        0x8a, 0x40, 0x11, // mov al, [bx+si+0x11]: offset 0x21
        0x68, 0x99, 0x88, // push 0x8899: SP 0 wraps to 0xfffe
        0xe9, 0xe5, 0xff, // jmp 0xfffd
    ];
    let wrap = [
        0xeb, 0x0f, // jmp short 0x000e, past IP 0xffff
    ];
    let end = [0x5a, 0xf4]; // pop dx; hlt
    let mut cpu = real_cpu(0x1000, 0x15);
    cpu.segs[DS] = Segment::real(0x2000);
    cpu.segs[SS] = Segment::real(0x3000);
    let (stats, cpu) = compare_seg(&cpu, &[(0x10015, &code), (0x1fffd, &wrap), (0x1000e, &end), (0x20021, &[0x66])]);
    assert_eq!((cpu.regs[0] & 0xff, cpu.regs[2] & 0xffff, cpu.regs[4]), (0x66, 0x8899, 0));
    assert!(stats.interp_exits <= 1, "wrapping code left translated code: {stats:?}");
}

#[test]
fn real_mode_segment_loads_change_bases() {
    let code = [
        0xb8, 0x00, 0x05, // mov ax, 0x500
        0x8e, 0xd8, // mov ds, ax
        0xc6, 0x06, 0x00, 0x00, 0x77, // mov byte [0], 0x77
        0x1e, // push ds
        0x07, // pop es
        0x26, 0xa0, 0x00, 0x00, // mov al, [es:0]
        0xc4, 0x1e, 0x10, 0x00, // les bx, [0x10]
        0x26, 0xc6, 0x07, 0x55, // mov byte [es:bx], 0x55
        0x8c, 0xc2, // mov dx, es
        0x8e, 0xd2, // mov ss, dx
        0xbc, 0x00, 0x20, // mov sp, 0x2000
        0x6a, 0x42, // push 0x42
        0x0f, 0xa1, // pop fs
        0x64, 0x8a, 0x26, 0x02, 0x00, // mov ah, [fs:2]
        0xf4, // hlt
    ];
    let cpu = real_cpu(0x100, 0);
    let (stats, cpu) = compare_seg(&cpu, &[(0x1000, &code), (0x5010, &[0x11, 0x11, 0x00, 0x06]), (0x422, &[0x33])]);
    assert_eq!((cpu.segs[ES].base, cpu.segs[SS].base, cpu.segs[FS].base), (0x6000, 0x6000, 0x420));
    assert_eq!(cpu.regs[0] & 0xffff, 0x3377);
    assert!(stats.interp_exits <= 1, "segment loads left translated code: {stats:?}");
}

#[test]
fn the_same_offsets_in_two_code_segments_run_their_own_code() {
    // Both segments start at IP 0 with different code, and far jumps (run by
    // the interpreter) switch between them, so the dispatcher sees the same
    // EIPs in two contexts.
    let a = [
        0x40, // inc ax
        0x83, 0xf8, 0x0a, // cmp ax, 10
        0x73, 0x05, // jae done
        0xea, 0x00, 0x00, 0x00, 0x02, // jmp 0x200:0
        0xf4, // done: hlt
    ];
    let b = [
        0x83, 0xc3, 0x03, // add bx, 3
        0xea, 0x00, 0x00, 0x00, 0x01, // jmp 0x100:0
    ];
    let cpu = real_cpu(0x100, 0);
    let (_, cpu) = compare_seg(&cpu, &[(0x1000, &a), (0x2000, &b)]);
    assert_eq!((cpu.regs[0], cpu.regs[3]), (10, 27));
}

#[test]
fn code_reached_through_two_code_segments_pushes_its_own_offsets() {
    // The code at linear 0x2010 runs as 0x200:0x10 and as 0x100:0x1010.
    let shared = [
        0xe8, 0x00, 0x00, // call next
        0x5a, // next: pop dx
        0x01, 0xd6, // add si, dx
        0x47, // inc di
        0x83, 0xff, 0x04, // cmp di, 4
        0x73, 0x0a, // jae done
        0xf7, 0xc7, 0x01, 0x00, // test di, 1
        0x75, 0x05, // jnz other
        0xea, 0x10, 0x00, 0x00, 0x02, // jmp 0x200:0x10
        0xea, 0x10, 0x10, 0x00, 0x01, // other: jmp 0x100:0x1010
        0xf4, // done: hlt
    ];
    let mut shared = shared.to_vec();
    shared[11] = 0x10; // jae done, past both far jumps
    let cpu = real_cpu(0x200, 0x10);
    let (_, cpu) = compare_seg(&cpu, &[(0x2010, &shared)]);
    assert_eq!(cpu.regs[6], 0x13 + 0x1013 + 0x13 + 0x1013);
}

/// A 16-bit protected-mode CPU at CPL 0 with byte-granular limits: CS 0x08 at
/// 0x21230, DS 0x10 at 0x30010 (limit 0xfff), SS 0x18 at 0x40000, and #GP
/// sent through a 16-bit interrupt gate to CS:0x40.
fn pm16_setup() -> (Cpu, Vec<(u32, Vec<u8>)>) {
    let gdt: [u64; 4] = [0, 0x0000_9b02_1230_ffff, 0x0000_9303_0010_0fff, 0x0000_9304_0000_ffff];
    let gdt: Vec<u8> = gdt.iter().flat_map(|d| d.to_le_bytes()).collect();
    let gate: u64 = 0x40 | 0x08 << 16 | 0x86 << 40;
    let mut cpu = Cpu::new();
    cpu.cr0 = cr0::PE | cr0::ET;
    cpu.eflags = x86::cpu::flags::FIXED1;
    cpu.gdtr = x86::cpu::DescriptorTable { base: 0x500, limit: 0x1f };
    cpu.idtr = x86::cpu::DescriptorTable { base: 0x800, limit: 0x7ff };
    let data = |sel: u16, base: u32, limit: u32| Segment { selector: sel, attr: attr::P | attr::S | attr::RW | attr::ACCESSED, base: base as u64, limit };
    cpu.segs = [Segment::default(); 6];
    cpu.segs[CS] = Segment { attr: data(0, 0, 0).attr | attr::CODE, ..data(0x08, 0x21230, 0xffff) };
    cpu.segs[DS] = data(0x10, 0x30010, 0xfff);
    cpu.segs[ES] = data(0x10, 0x30010, 0xfff);
    cpu.segs[SS] = data(0x18, 0x40000, 0xffff);
    cpu.regs[4] = 0x1000;
    cpu.eip = 0;
    (cpu, vec![(0x500, gdt), (0x800 + 13 * 8, gate.to_le_bytes().to_vec()), (0x21270, vec![0xf4])])
}

#[test]
fn protected_mode_16_bit_code_checks_segment_limits() {
    let code = [
        0xb8, 0xcd, 0xab, // mov ax, 0xabcd
        0xa3, 0xfe, 0x0f, // mov [0xffe], ax: the last word inside the limit
        0x8b, 0x1e, 0xfe, 0x0f, // mov bx, [0xffe]
        0x50, // push ax
        0x5a, // pop dx
        0x81, 0xc3, 0x01, 0x00, // add bx, 1
        0xa1, 0xff, 0x0f, // mov ax, [0xfff]: crosses the limit, #GP
        0xf4, // hlt
    ];
    let (cpu, mut chunks) = pm16_setup();
    chunks.push((0x21230, code.to_vec()));
    let chunks: Vec<(u32, &[u8])> = chunks.iter().map(|(a, b)| (*a, b.as_slice())).collect();
    let (stats, cpu) = compare_seg(&cpu, &chunks);
    assert_eq!((cpu.eip, cpu.regs[0] & 0xffff), (0x41, 0xabcd), "the access past the limit did not raise #GP");
    assert!(stats.translated_insns >= 7, "16-bit protected-mode code was not translated: {stats:?}");
}

#[test]
fn protected_mode_writes_to_a_code_segment_fault() {
    let code = [
        0x2e, 0xa1, 0x00, 0x00, // mov ax, [cs:0]: code segments are readable
        0x2e, 0xa3, 0x02, 0x00, // mov [cs:2], ax: but not writable, #GP
        0xf4, // hlt
    ];
    let (cpu, mut chunks) = pm16_setup();
    chunks.push((0x21230, code.to_vec()));
    let chunks: Vec<(u32, &[u8])> = chunks.iter().map(|(a, b)| (*a, b.as_slice())).collect();
    let (_, cpu) = compare_seg(&cpu, &chunks);
    assert_eq!((cpu.eip, cpu.regs[0] & 0xffff), (0x41, 0xa12e));
}

#[test]
fn protected_mode_segment_loads_and_far_transfers_stay_in_the_vm() {
    // GDT: 0x08 code at 0x21230, 0x10 data at 0x30010 (limit 0xfff), 0x18
    // stack, 0x20 a second code segment at 0x22000, 0x28 read-only data at
    // 0x31000. LDT selector 0x0f: data at 0x32000.
    let code = [
        0xb8, 0x28, 0x00, // mov ax, 0x28
        0x8e, 0xc0, // mov es, ax
        0x26, 0x8b, 0x1e, 0x04, 0x00, // mov bx, [es:4]
        0x6a, 0x0f, // push 0x0f
        0x1f, // pop ds: an LDT selector
        0x89, 0x1e, 0x02, 0x00, // mov [2], bx
        0x9a, 0x00, 0x00, 0x20, 0x00, // call 0x20:0
        0xc4, 0x36, 0x10, 0x00, // les si, [0x10]: ES 0x10
        0x26, 0xc6, 0x04, 0x99, // mov byte [es:si], 0x99
        0x31, 0xc0, // xor ax, ax
        0x8e, 0xe0, // mov fs, ax: null
        0xc8, 0x04, 0x00, 0x00, // enter 4, 0
        0xc7, 0x46, 0xfe, 0x34, 0x12, // mov word [bp-2], 0x1234
        0xc9, // leave
        0x26, 0xa1, 0x00, 0x10, // mov ax, [es:0x1000]: past ES's limit, #GP
        0xf4, // hlt
    ];
    let far = [
        0x41, // inc cx
        0x83, 0xf9, 0x03, // cmp cx, 3
        0x73, 0x05, // jae back
        0x9a, 0x00, 0x00, 0x20, 0x00, // call 0x20:0, recursing
        0xcb, // back: retf
    ];
    let (cpu, mut chunks) = pm16_setup();
    let mut cpu = cpu;
    let more: [u64; 3] = [0x0000_9b02_2000_ffff, 0x0000_9103_1000_0fff, 0x0040_8200_0600_0017];
    let ldt: [u64; 2] = [0, 0x0000_f303_2000_ffff];
    cpu.gdtr.limit = 0x2f + 8;
    cpu.ldtr = Segment { selector: 0x30, attr: attr::P | 2, base: 0x600, limit: 0x17 };
    chunks.push((0x520, more.iter().flat_map(|d| d.to_le_bytes()).collect()));
    chunks.push((0x600, ldt.iter().flat_map(|d| d.to_le_bytes()).collect()));
    chunks.push((0x21230, code.to_vec()));
    chunks.push((0x22000, far.to_vec()));
    chunks.push((0x31004, vec![0x78, 0x56]));
    chunks.push((0x30020, vec![0x22, 0x00, 0x10, 0x00]));
    let chunks: Vec<(u32, &[u8])> = chunks.iter().map(|(a, b)| (*a, b.as_slice())).collect();
    let (stats, cpu) = compare_seg(&cpu, &chunks);
    assert_eq!((cpu.eip, cpu.regs[1] & 0xffff, cpu.regs[3] & 0xffff), (0x41, 3, 0x5678));
    assert!(stats.interp_exits <= 2, "segment loads or far transfers left the VM: {stats:?}");
}

#[test]
fn real_mode_far_calls_and_returns_stay_in_the_vm() {
    let code = [
        0x9a, 0x00, 0x00, 0x00, 0x02, // call 0x200:0
        0xff, 0x1e, 0x20, 0x00, // call far [0x20]
        0xea, 0x10, 0x00, 0x00, 0x02, // jmp 0x200:0x10
    ];
    let far = [
        0x43, // inc bx
        0xcb, // retf
    ];
    let mut tail = vec![0x90; 16];
    tail.extend([0x8c, 0xc8, 0xf4]); // mov ax, cs; hlt
    let mut cpu = real_cpu(0x100, 0);
    cpu.segs[SS] = Segment::real(0x800);
    cpu.regs[4] = 0x100;
    let (stats, cpu) = compare_seg(&cpu, &[(0x1000, &code), (0x2000, &far), (0x2010, &tail[16..]), (0x20, &[0, 0, 0, 2])]);
    assert_eq!((cpu.regs[0] & 0xffff, cpu.regs[3]), (0x200, 2));
    assert!(stats.interp_exits <= 3, "far transfers left the VM: {stats:?}");
}

#[test]
fn segmented_string_instructions_match_the_interpreter() {
    let code = [
        0xbe, 0xf8, 0xff, // mov si, 0xfff8: wraps past 0xffff
        0xbf, 0x00, 0x01, // mov di, 0x100
        0xb9, 0x08, 0x00, // mov cx, 8
        0xf3, 0xa5, // rep movsw
        0xb0, 0x7e, // mov al, 0x7e
        0xb9, 0x05, 0x00, // mov cx, 5
        0xf3, 0xaa, // rep stosb
        0xbe, 0x00, 0x00, // mov si, 0
        0xac, // lodsb
        0xad, // lodsw
        0x26, 0xac, // lodsb es:
        0xbe, 0xf8, 0xff, // mov si, 0xfff8
        0xbf, 0x00, 0x01, // mov di, 0x100
        0xb9, 0x10, 0x00, // mov cx, 16
        0xf3, 0xa6, // repe cmpsb
        0xbf, 0x00, 0x01, // mov di, 0x100
        0xb9, 0x20, 0x00, // mov cx, 32
        0xb0, 0x7e, // mov al, 0x7e
        0xf2, 0xae, // repne scasb
        0xfd, // std
        0xbe, 0x05, 0x00, // mov si, 5
        0xbf, 0x01, 0x00, // mov di, 1
        0xb9, 0x04, 0x00, // mov cx, 4: DI wraps below 0
        0xf3, 0xa4, // rep movsb
        0xfc, // cld
        0xf4, // hlt
    ];
    let mut cpu = real_cpu(0x100, 0);
    cpu.segs[DS] = Segment::real(0x2000);
    cpu.segs[ES] = Segment::real(0x3000);
    let data: Vec<u8> = (0..16).map(|i| i * 7 + 1).collect();
    let (stats, _) = compare_seg(&cpu, &[(0x1000, &code), (0x2fff8, &data[..8]), (0x20000, &data[8..])]);
    assert!(stats.interp_exits <= 1, "string instructions left translated code: {stats:?}");
}

#[test]
fn sixteen_bit_rotates_through_carry_imul_and_pop_to_memory_match_the_interpreter() {
    let code = [
        0xb8, 0x01, 0x80, // mov ax, 0x8001
        0xf9, // stc
        0xd1, 0xd0, // rcl ax, 1
        0xd1, 0xd8, // rcr ax, 1
        0xd1, 0xd8, // rcr ax, 1
        0xd0, 0xd4, // rcl ah, 1
        0xd1, 0x16, 0x10, 0x00, // rcl word [0x10], 1
        0x0f, 0x92, 0xc1, // setc cl
        0x0f, 0x90, 0xc5, // seto ch
        0xbb, 0x00, 0x40, // mov bx, 0x4000
        0x6b, 0xd3, 0x03, // imul dx, bx, 3
        0x0f, 0x90, 0xc1, // seto cl
        0x69, 0xf3, 0xff, 0xff, // imul si, bx, -1
        0x0f, 0xaf, 0xfb, // imul di, bx
        0x0f, 0x92, 0xc5, // setc ch
        0x68, 0x34, 0x12, // push 0x1234
        0x8f, 0x47, 0x02, // pop word [bx+2]
        0xf4, // hlt
    ];
    let mut cpu = real_cpu(0x100, 0);
    cpu.segs[DS] = Segment::real(0x200);
    cpu.segs[SS] = Segment::real(0x300);
    cpu.regs[4] = 0x100;
    cpu.regs[7] = 0x7;
    let (stats, _) = compare_seg(&cpu, &[(0x1000, &code), (0x2010, &[0x55, 0xaa])]);
    assert!(stats.interp_exits <= 1, "rotates or multiplies left translated code: {stats:?}");
}

#[test]
fn expand_down_data_segments_fault_below_their_limit() {
    // Windows 98 runs Win32 code with DS, ES and SS at base 0, limit 0xffff,
    // expand-down and 32-bit: every offset from 64 KiB up is valid.
    let code = [
        0xb8, 0x44, 0x33, 0x22, 0x11, // mov eax, 0x11223344
        0xa3, 0x00, 0x30, 0x01, 0x00, // mov [0x13000], eax
        0x8b, 0x1d, 0x00, 0x30, 0x01, 0x00, // mov ebx, [0x13000]
        0x89, 0x1d, 0x00, 0x30, 0x00, 0x00, // mov [0x3000], ebx: below the limit, #GP
        0xf4, // hlt
    ];
    let (mut cpu, mut chunks) = pm16_setup();
    cpu.segs[CS] = Segment { attr: cpu.segs[CS].attr | attr::DB, ..cpu.segs[CS] };
    let ed = Segment { selector: 0x10, attr: attr::P | attr::S | attr::RW | attr::DC | attr::ACCESSED | attr::DB, base: 0, limit: 0xffff };
    cpu.segs[DS] = ed;
    cpu.segs[ES] = ed;
    let gate: u64 = 0x40 | 0x08 << 16 | 0x8e << 40;
    cpu.segs[CS].base = 0x21000;
    let gdt: [u64; 2] = [0, 0x0040_9b02_1000_ffff];
    chunks[0] = (0x500, gdt.iter().flat_map(|d| d.to_le_bytes()).collect());
    chunks[1] = (0x800 + 13 * 8, gate.to_le_bytes().to_vec());
    chunks[2] = (0x21040, vec![0xf4]);
    chunks.push((0x21000, code.to_vec()));
    let chunks: Vec<(u32, &[u8])> = chunks.iter().map(|(a, b)| (*a, b.as_slice())).collect();
    let (stats, cpu) = compare_seg(&cpu, &chunks);
    assert_eq!((cpu.eip, cpu.regs[3]), (0x41, 0x1122_3344), "the access below the limit did not raise #GP");
    assert!(stats.translated_insns >= 3, "expand-down accesses were not translated: {stats:?}");
}

#[test]
fn flags_live_at_a_jmp_rel32_target_are_kept() {
    let mut code = vec![0u8; 0x120];
    code[..7].copy_from_slice(&[
        0x39, 0xd8, // cmp eax, ebx
        0xe9, 0x10, 0x01, 0x00, 0x00, // jmp 0x1117; read as a rel8, 0x1017
    ]);
    code[0x17..0x1a].copy_from_slice(&[0x31, 0xc9, 0xf4]); // xor ecx, ecx; hlt
    code[0x117..0x11d].copy_from_slice(&[0x74, 0x01, 0x41, 0x41, 0xf4, 0x90]); // jz +1; inc ecx; inc ecx; hlt
    compare(&code, |c| (c.regs[0], c.regs[3]) = (5, 5));
}

#[test]
fn lar_and_lsl_read_descriptors_in_the_vm() {
    let code = [
        0xb8, 0x10, 0x00, // mov ax, 0x10
        0x0f, 0x03, 0xd8, // lsl bx, ax
        0x0f, 0x94, 0xc1, // setz cl
        0x66, 0x0f, 0x02, 0xd0, // lar edx, ax
        0x0f, 0x94, 0xc5, // setz ch
        0xb8, 0x40, 0x00, // mov ax, 0x40: past the GDT's limit
        0x0f, 0x03, 0xf0, // lsl si, ax
        0x0f, 0x94, 0xc4, // setz ah
        0x31, 0xc0, // xor ax, ax
        0x0f, 0x03, 0xf8, // lsl di, ax: null
        0x9c, // pushf
        0x5d, // pop bp
        0xf4, // hlt
    ];
    let (cpu, mut chunks) = pm16_setup();
    chunks.push((0x21230, code.to_vec()));
    let chunks: Vec<(u32, &[u8])> = chunks.iter().map(|(a, b)| (*a, b.as_slice())).collect();
    let (stats, cpu) = compare_seg(&cpu, &chunks);
    assert_eq!((cpu.regs[3] & 0xffff, cpu.regs[2], cpu.regs[1] & 0xffff), (0xfff, 0x9300, 0x0101));
    assert!(stats.interp_exits <= 1, "LAR or LSL left the VM: {stats:?}");
}

#[test]
fn lldt_with_a_null_selector_hides_the_old_table() {
    let code = [
        0x0f, 0x02, 0xd9, // lar ebx, ecx
        0x0f, 0x00, 0xd0, // lldt ax
        0x0f, 0x02, 0xd1, // lar edx, ecx
        0x0f, 0x94, 0xc0, // sete al
        0xf4, // hlt
    ];
    let mut a = flat_cpu(0x1000, 0x8000);
    let mut bus_a = bus_with(0x1000, &code);
    bus_a.ram.as_mut_slice()[0x4000..0x4008].copy_from_slice(&0x00cf_9300_0000_ffffu64.to_le_bytes());
    a.ldtr = x86::cpu::Segment { selector: 0x28, base: 0x4000, limit: 7, attr: 0x82 };
    a.regs[0] = 0;
    a.regs[1] = 4;
    let mut b = a.clone();
    let mut bus_b = bus_with(0, &[]);
    bus_b.ram.as_mut_slice().copy_from_slice(bus_a.ram.as_slice());
    run_interp(&mut a, &mut bus_a);
    run_jit(&mut b, &mut bus_b);
    assert_eq!((a.regs[3] >> 8 & 0xff, a.regs[0] & 1), (0x93, 0));
    assert_eq!(a.regs, b.regs);
}

#[test]
fn lar_and_lsl_read_descriptors_in_flat_code() {
    let code = [
        0xb8, 0x10, 0x00, 0x00, 0x00, // mov eax, 0x10
        0x0f, 0x03, 0xd8, // lsl ebx, eax
        0x0f, 0x94, 0xc1, // setz cl
        0x0f, 0x02, 0xd0, // lar edx, eax
        0x0f, 0x94, 0xc5, // setz ch
        0xb8, 0x40, 0x00, 0x00, 0x00, // mov eax, 0x40: past the GDT's limit
        0x0f, 0x03, 0xf0, // lsl esi, eax
        0x0f, 0x94, 0xc4, // setz ah
        0x31, 0xc0, // xor eax, eax
        0x0f, 0x03, 0xf8, // lsl edi, eax: null
        0xf4, // hlt
    ];
    let mut cpu = flat_cpu(0x1000, 0x8000);
    cpu.gdtr.base = 0x500;
    cpu.gdtr.limit = 0x1f;
    let gdt: [u64; 3] = [0, 0x00cf_9b00_0000_ffff, 0x0041_9300_0000_0fff];
    let gdt: Vec<u8> = gdt.iter().flat_map(|d| d.to_le_bytes()).collect();
    let (stats, cpu) = compare_seg(&cpu, &[(0x500, &gdt), (0x1000, &code)]);
    assert_eq!((cpu.regs[3], cpu.regs[2], cpu.regs[1] & 0xffff), (0x1_0fff, 0x0041_9300, 0x0101));
    assert_eq!((stats.translated_insns, stats.interp_exits), (10, 1), "LAR or LSL left the VM");
}

#[test]
fn flat_loop_instructions_stay_in_the_vm() {
    let code = [
        0xb9, 0x05, 0x00, 0x00, 0x00, // mov ecx, 5
        0x40, // inc eax
        0xe2, 0xfd, // loop -3
        0xb9, 0x03, 0x00, 0x00, 0x00, // mov ecx, 3
        0x43, // inc ebx
        0x39, 0xc3, // cmp ebx, eax
        0xe1, 0xfb, // loope -5
        0xf4, // hlt
    ];
    let stats = compare(&code, |c| c.regs[3] = 4);
    assert!(stats.interp_exits <= 1, "LOOP left translated code: {stats:?}");
}

/// The random 32-bit programs, run with DS, ES and SS on an expand-down
/// segment above 4 KiB (as Windows 98 runs Win32 code), and on a based
/// expand-up one, so every access takes the segmented path.
#[test]
fn random_programs_match_the_interpreter_on_segmented_data() {
    let ed = Segment { selector: 0x10, attr: attr::P | attr::S | attr::RW | attr::DC | attr::ACCESSED | attr::DB, base: 0, limit: 0xfff };
    let based = Segment { selector: 0x18, attr: attr::P | attr::S | attr::RW | attr::ACCESSED | attr::DB, base: 0x10000, limit: 0xffff };
    for (n, data) in [ed, based].into_iter().enumerate() {
        let mut rng = Rng(0x5e6_0000 + n as u64);
        let mut translated = 0;
        for round in 0..300 {
            let mut code = Vec::new();
            for _ in 0..40 {
                random_insn(&mut rng, &mut code);
            }
            code.push(0xf4);
            let regs: Vec<u32> = (0..8).map(|_| rng.next()).collect();
            let flags = rng.next() & ARITH_MASK;
            let mut cpu = flat_cpu(0x1000, 0x8000);
            for (i, v) in regs.iter().enumerate() {
                if i != 4 {
                    cpu.regs[i] = *v as u64;
                }
            }
            cpu.eflags |= flags;
            cpu.cr4 |= x86::cpu::cr4::OSFXSR;
            for s in [DS, ES, SS] {
                cpu.segs[s] = data;
            }
            let result = std::panic::catch_unwind(|| compare_seg(&cpu, &[(0x1000, &code)]));
            match result {
                Ok((stats, _)) => translated += stats.translated_insns,
                Err(e) => {
                    let hex: Vec<String> = code.iter().map(|b| format!("{b:02x}")).collect();
                    panic!("data segment {n}, round {round} differs: {:?}\ncode: {}", e.downcast_ref::<String>(), hex.join(" "));
                }
            }
        }
        assert!(translated > 300 * 30, "only {translated} instructions were translated");
    }
}

#[test]
fn real_mode_interrupts_and_iret_stay_in_the_vm() {
    let code = [
        0xb9, 0x04, 0x00, // mov cx, 4
        0xcd, 0x21, // loop: int 0x21
        0xe2, 0xfc, // loop loop
        0xfb, // sti
        0xcd, 0x22, // int 0x22: its handler returns with IF set
        0x9c, // pushf
        0x5a, // pop dx
        0xf4, // hlt
    ];
    let handler = [
        0x40, // inc ax
        0x9c, // pushf
        0x5b, // pop bx: IF is clear in the handler
        0xcf, // iret
    ];
    let mut cpu = real_cpu(0x100, 0);
    cpu.segs[SS] = Segment::real(0x800);
    cpu.regs[4] = 0x100;
    cpu.eflags |= x86::cpu::flags::IF;
    let ivt = [0x00u8, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x03];
    let (stats, cpu) = compare_seg(&cpu, &[(0x1000, &code), (0x3000, &handler), (0x84, &ivt)]);
    assert_eq!(cpu.regs[0] & 0xffff, 5);
    assert_eq!(cpu.regs[3] & 0x200, 0, "IF stayed set in the handler");
    assert!(stats.interp_exits <= 3, "INT or IRET left the VM: {stats:?}");
}

#[test]
fn real_mode_32_bit_near_branches_stay_in_the_vm() {
    let code = [
        0x66, 0xe8, 0x1a, 0x00, 0x00, 0x00, // 00: call dword 0x20
        0x66, 0xb9, 0x30, 0x00, 0x00, 0x00, // 06: mov ecx, 0x30
        0x66, 0x6a, 0x00, // 0c: push dword 0
        0x66, 0xff, 0xd1, // 0f: call ecx
        0x66, 0xe9, 0x28, 0x00, 0x00, 0x00, // 12: jmp dword 0x40
        0xf4, // 18: hlt
    ];
    let mut image = vec![0u8; 0x60];
    image[..code.len()].copy_from_slice(&code);
    image[0x20..0x23].copy_from_slice(&[0x40, 0x66, 0xc3]); // inc ax; retd
    image[0x30..0x35].copy_from_slice(&[0x43, 0x66, 0xc2, 0x04, 0x00]); // inc bx; retd 4
    image[0x40..0x49].copy_from_slice(&[0x66, 0xb9, 0x50, 0x00, 0x00, 0x00, 0x66, 0xff, 0xe1]); // mov ecx, 0x50; jmp ecx
    image[0x50] = 0xf4;
    let mut cpu = real_cpu(0x100, 0);
    cpu.segs[SS] = Segment::real(0x800);
    cpu.regs[4] = 0x100;
    let (stats, cpu) = compare_seg(&cpu, &[(0x1000, &image)]);
    assert_eq!((cpu.regs[0] & 0xffff, cpu.regs[3] & 0xffff, cpu.regs[4]), (1, 1, 0x100));
    assert_eq!(cpu.eip, 0x51);
    assert!(stats.interp_exits <= 1, "a 32-bit near branch left the VM: {stats:?}");
}

#[test]
fn real_mode_32_bit_near_branches_past_the_segment_fault_like_the_interpreter() {
    let programs: [&[u8]; 3] = [
        &[0x66, 0xb9, 0x00, 0x00, 0x01, 0x00, 0x66, 0xff, 0xd1],
        &[0x66, 0x68, 0x05, 0x00, 0x01, 0x00, 0x66, 0xc3],
        &[0x66, 0xe8, 0x00, 0x00, 0x01, 0x00],
    ];
    for code in programs {
        let mut cpu = real_cpu(0x100, 0);
        cpu.segs[SS] = Segment::real(0x800);
        cpu.regs[4] = 0x100;
        let ivt = [0x00u8, 0x00, 0x00, 0x03];
        compare_seg(&cpu, &[(0x1000, code), (0x3000, &[0xf4]), (0x34, &ivt)]);
    }
}

#[test]
fn real_mode_iret_to_a_segment_only_the_interpreter_entered_stays_in_the_vm() {
    let main = [
        0xb9, 0x14, 0x00, // mov cx, 20
        0xcd, 0x21, // loop: int 0x21
        0xe2, 0xfc, // loop loop
        0xf4, // hlt
    ];
    let handler = [
        0x89, 0xe5, // mov bp, sp
        0xc7, 0x46, 0x00, 0x00, 0x00, // mov word [bp], 0
        0xc7, 0x46, 0x02, 0x00, 0x05, // mov word [bp+2], 0x500
        0xcf, // iret
    ];
    let back = [0xea, 0x05, 0x00, 0x00, 0x01]; // jmp 0x100:5
    let mut cpu = real_cpu(0x100, 0);
    cpu.segs[SS] = Segment::real(0x800);
    cpu.regs[4] = 0x100;
    let ivt = [0x00u8, 0x00, 0x00, 0x03];
    let (stats, cpu) = compare_seg(&cpu, &[(0x1000, &main), (0x3000, &handler), (0x5000, &back), (0x84, &ivt)]);
    assert_eq!(cpu.regs[1] & 0xffff, 0);
    assert!(stats.interp_exits <= 4, "IRET left the VM for a segment the interpreter entered: {stats:?}");
}

#[test]
fn descriptor_reads_walk_the_page_tables_when_the_vm_does_not_fill() {
    // The GDT sits on a page whose linear address is not its physical one,
    // and the in-VM fill is off, so the descriptor read finishes in the walk.
    let code = [
        0xb8, 0x10, 0x00, // mov ax, 0x10
        0x8e, 0xd8, // mov ds, ax
        0x8b, 0x1e, 0x04, 0x00, // mov bx, [4]
        0xf4, // hlt
    ];
    let (mut cpu, chunks) = pm16_setup();
    let mut chunks: Vec<(u32, Vec<u8>)> = chunks.into_iter().filter(|(a, _)| *a != 0x500).collect();
    let gdt: [u64; 4] = [0, 0x0000_9b02_1230_ffff, 0x0000_9303_0010_0fff, 0x0000_9304_0000_ffff];
    chunks.push((0x7500, gdt.iter().flat_map(|d| d.to_le_bytes()).collect()));
    let mut pt: Vec<u8> = (0..1024u32).flat_map(|i| ((i << 12) | 3).to_le_bytes()).collect();
    pt[0x50 * 4..0x50 * 4 + 4].copy_from_slice(&0x7003u32.to_le_bytes());
    chunks.push((0x11000, pt));
    chunks.push((0x10000, 0x11003u32.to_le_bytes().to_vec()));
    chunks.push((0x21230, code.to_vec()));
    chunks.push((0x30014, vec![0x34, 0x12]));
    cpu.gdtr.base = 0x50500;
    cpu.cr3 = 0x10000;
    cpu.cr0 |= cr0::PG;
    let chunks: Vec<(u32, &[u8])> = chunks.iter().map(|(a, b)| (*a, b.as_slice())).collect();
    let (stats, cpu) = compare_seg_with(&cpu, &chunks, |j| j.vm_fill = false);
    assert_eq!(cpu.regs[3] & 0xffff, 0x1234);
    assert!(stats.interp_exits <= 1, "the segment load left the VM: {stats:?}");
}

#[test]
fn rep_movs_and_stos_match_the_interpreter_for_any_count_and_overlap() {
    for op in [0xa4u8, 0xa5, 0xaa, 0xab] {
        for prefix in [None, Some(0x66u8)] {
            for df in [false, true] {
                for count in [0u32, 1, 3, 4, 5, 15, 16, 17, 31, 32, 33, 64, 100] {
                    for gap in [-40i32, -17, -16, -9, -8, -4, -1, 0, 1, 2, 4, 8, 9, 15, 16, 17, 40] {
                        let mut code = vec![];
                        if df {
                            code.push(0xfd);
                        }
                        code.extend([0xbe]);
                        code.extend(0x5000u32.to_le_bytes());
                        code.extend([0xbf]);
                        code.extend((0x5000i32 + gap).to_le_bytes());
                        code.extend([0xb9]);
                        code.extend(count.to_le_bytes());
                        code.extend([0xb8, 0x11, 0x22, 0x33, 0x44]);
                        if let Some(p) = prefix {
                            code.push(p);
                        }
                        code.extend([0xf3, op, 0xfc, 0xf4]);
                        let data: Vec<u8> = (0..0x400u32).map(|i| (i * 7 + 3) as u8).collect();
                        let cpu = flat_cpu(0x1000, 0x8000);
                        let result = std::panic::catch_unwind(|| compare_seg(&cpu, &[(0x1000, &code), (0x4e00, &data)]));
                        if let Err(e) = result {
                            panic!("op {op:#x} prefix {prefix:?} df {df} count {count} gap {gap}: {:?}", e.downcast_ref::<String>());
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn a_page_remapped_after_a_full_flush_without_invlpg_reads_the_new_page() {
    // Windows 98's pager points a window PTE at another page right after a
    // full flush and reads through it without INVLPG.
    let code = [
        0xc7, 0x05, 0x1c, 0x10, 0x01, 0x00, 0x07, 0x50, 0x00, 0x00, // mov dword [0x1101c], 0x5007
        0x0f, 0x01, 0x3d, 0x00, 0x70, 0x00, 0x00, // invlpg [0x7000]
        0xa1, 0x00, 0x70, 0x00, 0x00, // mov eax, [0x7000]
        0x0f, 0x20, 0xe1, // mov ecx, cr4
        0x81, 0xf1, 0x80, 0x00, 0x00, 0x00, // xor ecx, PGE
        0x0f, 0x22, 0xe1, // mov cr4, ecx: a full flush, in the interpreter
        0x81, 0xf1, 0x80, 0x00, 0x00, 0x00, // xor ecx, PGE
        0x0f, 0x22, 0xe1, // mov cr4, ecx
        0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, // back to translated code
        0xc7, 0x05, 0x1c, 0x10, 0x01, 0x00, 0x07, 0x60, 0x00, 0x00, // mov dword [0x1101c], 0x6007
        0x8b, 0x1d, 0x00, 0x70, 0x00, 0x00, // mov ebx, [0x7000]
        0xf4, // hlt
    ];
    let mut a = flat_cpu(0x1000, 0x8000);
    let mut b = a.clone();
    let mut bus_a = bus_with(0x1000, &code);
    let mut bus_b = bus_with(0x1000, &code);
    for (cpu, bus) in [(&mut a, &mut bus_a), (&mut b, &mut bus_b)] {
        paged(cpu, bus, false);
        let mem = bus.ram.as_mut_slice();
        mem[0x5000..0x5004].copy_from_slice(&0x1111_1111u32.to_le_bytes());
        mem[0x6000..0x6004].copy_from_slice(&0x2222_2222u32.to_le_bytes());
    }
    run_interp(&mut a, &mut bus_a);
    run_jit(&mut b, &mut bus_b);
    assert_eq!((a.regs[0], a.regs[3]), (0x1111_1111, 0x2222_2222));
    assert_eq!((b.regs[0], b.regs[3]), (0x1111_1111, 0x2222_2222), "the read went through the mapping from before the flush");
}

#[test]
fn sse3_ssse3_and_fisttp_decode_and_translate() {
    let translated: [&[u8]; 20] = [
        &[0xdb, 0x0d, 0x00, 0x30, 0, 0],
        &[0xdd, 0x0d, 0x00, 0x30, 0, 0],
        &[0xdf, 0x0d, 0x00, 0x30, 0, 0],
        &[0xf2, 0x0f, 0x12, 0xc1],
        &[0xf3, 0x0f, 0x16, 0xc1],
        &[0x66, 0x0f, 0x7c, 0xc1],
        &[0xf2, 0x0f, 0x7d, 0xc1],
        &[0xf2, 0x0f, 0xf0, 0x05, 0x00, 0x30, 0, 0],
        &[0x66, 0x0f, 0x38, 0x00, 0xc1],
        &[0x66, 0x0f, 0x38, 0x1e, 0x44, 0x1d, 0x10],
        &[0x66, 0x0f, 0x38, 0x07, 0xc1],
        &[0x66, 0x0f, 0x38, 0x0a, 0xc1],
        &[0x66, 0x0f, 0x3a, 0x0f, 0xc1, 0x05],
        &[0x66, 0x0f, 0x3a, 0x0f, 0xc1, 0x15],
        &[0xf2, 0x0f, 0xd0, 0xc1],
        &[0x66, 0x0f, 0xd0, 0xc1],
        &[0x66, 0x0f, 0x38, 0x04, 0xc1],
        &[0x66, 0x0f, 0x38, 0x0b, 0xc1],
        &[0x0f, 0x38, 0x00, 0xc1],
        &[0x0f, 0x3a, 0x0f, 0xc1, 0x03],
    ];
    for bytes in translated {
        let insn = x86::decode::decode::<()>(true, |i| Ok(bytes[i as usize])).unwrap();
        assert_eq!(insn.len as usize, bytes.len(), "{bytes:x?}");
        assert!(translate::translatable(&insn, 0x1000, false, false, None), "{bytes:x?}");
    }
}

#[test]
fn blocks_with_sse3_and_ssse3_match_the_interpreter() {
    let mut code = vec![
        0xb8, 0xff, 0xff, 0xff, 0xff, // mov eax, -1
        0x05, 0x01, 0, 0, 0, // add eax, 1: CF set
        0x66, 0x0f, 0x38, 0x00, 0xc1, // pshufb xmm0, xmm1
        0x66, 0x0f, 0x3a, 0x0f, 0x54, 0x1d, 0x10, 0x05, // palignr xmm2, [ebp+ebx+0x10], 5
        0x83, 0xd1, 0x00, // adc ecx, 0
        0xf2, 0x0f, 0x7c, 0xdc, // haddps xmm3, xmm4
        0xf2, 0x0f, 0x12, 0x2d, 0x20, 0x30, 0, 0, // movddup xmm5, [0x3020]
        0xdd, 0x05, 0x28, 0x30, 0, 0, // fld qword [0x3028]
        0xdb, 0x0d, 0x30, 0x30, 0, 0, // fisttp dword [0x3030]
        0x0f, 0x38, 0x03, 0xc1, // phaddsw mm0, mm1
        0x0f, 0x7f, 0x05, 0x40, 0x30, 0, 0, // movq [0x3040], mm0
        0x0f, 0x77, // emms
        0xf3, 0x0f, 0x7f, 0x05, 0x50, 0x30, 0, 0, // movdqu [0x3050], xmm0
        0xf3, 0x0f, 0x7f, 0x15, 0x60, 0x30, 0, 0, // movdqu [0x3060], xmm2
        0xf3, 0x0f, 0x7f, 0x1d, 0x70, 0x30, 0, 0, // movdqu [0x3070], xmm3
        0xf3, 0x0f, 0x7f, 0x2d, 0x80, 0x30, 0, 0,    // movdqu [0x3080], xmm5
        0xf4, // hlt
    ];
    code.resize(0x2090, 0);
    for (i, b) in code[0x2000..0x2030].iter_mut().enumerate() {
        *b = 0x40 + i as u8;
    }
    code[0x2028..0x2030].copy_from_slice(&(-7.9f64).to_le_bytes());
    let mut a = flat_cpu(0x1000, 0x8000);
    {
        let c = &mut a;
        c.cr4 |= x86::cpu::cr4::OSFXSR;
        c.regs[3] = 0x3000;
        c.regs[5] = 0;
        c.xmm[0] = 0x0f0e_0d0c_0b0a_0908_0706_0504_0302_0100;
        c.xmm[1] = 0x8001_0203_8405_0607_0809_8a0b_0c0d_0e0f;
        c.xmm[2] = 0x1f1e_1d1c_1b1a_1918_1716_1514_1312_1110;
        c.xmm[3] = 0x4080_0000_4040_0000_4000_0000_3f80_0000;
        c.xmm[4] = 0x4120_0000_4100_0000_40e0_0000_40c0_0000;
        c.fpu.set_mm(0, 0x7fff_0001_0002_0003);
        c.fpu.set_mm(1, 0x8000_ffff_0004_0005);
    }
    let mut b = a.clone();
    let mut bus_a = bus_with(0x1000, &code);
    let mut bus_b = bus_with(0x1000, &code);
    run_interp(&mut a, &mut bus_a);
    run_jit(&mut b, &mut bus_b);
    let mem = |bus: &FlatBus, at: usize| u128::from_le_bytes(bus.ram.as_slice()[at..at + 16].try_into().unwrap());
    assert_eq!(a.regs[1], 1, "ADC saw the carry from before the interpreted instructions");
    assert_eq!(mem(&bus_a, 0x3030) as u32 as i32, -7);
    assert_eq!(mem(&bus_a, 0x3040) as u64, 0x8000_0009_7fff_0005);
    assert_eq!(mem(&bus_a, 0x3060), 0x1413_1211_105f_5e5d_5c5b_5a59_5857_5655);
    assert_eq!(mem(&bus_a, 0x3080), 0x6766_6564_6362_6160_6766_6564_6362_6160);
    assert_eq!((a.regs, a.eip, a.eflags & ARITH_MASK), (b.regs, b.eip, b.eflags & ARITH_MASK));
    assert!(bus_a.ram.as_slice() == bus_b.ram.as_slice(), "memory differs");
}

#[test]
fn blocks_with_sse3_and_ssse3_match_the_interpreter_in_tier_2() {
    in_tier2(blocks_with_sse3_and_ssse3_match_the_interpreter);
}

#[test]
fn ldmxcsr_changes_the_rounding_in_translated_code() {
    let code = [
        0xb9, 0xe8, 0x03, 0, 0, // mov ecx, 1000
        0x0f, 0xae, 0x15, 0, 0x32, 0, 0, // 5: ldmxcsr [0x3200], rounding down
        0x66, 0x0f, 0x5b, 0xd1, // cvtps2dq xmm2, xmm1
        0x0f, 0x58, 0xc1, // addps xmm0, xmm1
        0x0f, 0xae, 0x15, 4, 0x32, 0, 0, // ldmxcsr [0x3204], to nearest
        0x66, 0x0f, 0x5b, 0xd9, // cvtps2dq xmm3, xmm1
        0x0f, 0x58, 0xc1, // addps xmm0, xmm1
        0x49, // dec ecx
        0x75, 0xe1, // jnz 5
        0xf4, // hlt
    ];
    let exits = compare_mxcsr(&code, [0x3f80, 0x1f80]);
    assert!(exits.iter().all(|&eip| eip == 0x1000 || eip >= 0x1024), "left at {exits:x?}");
}

#[test]
fn rounding_that_ldmxcsr_set_survives_leaving_the_vm() {
    let code = [
        0xb9, 0x40, 0, 0, 0, // mov ecx, 64
        0x0f, 0xae, 0x15, 0, 0x32, 0, 0, // 5: ldmxcsr [0x3200], rounding up
        0x0f, 0x09, // wbinvd
        0x0f, 0x58, 0xc1, // addps xmm0, xmm1
        0x0f, 0xae, 0x15, 4, 0x32, 0, 0, // ldmxcsr [0x3204], denormal results to zero
        0x0f, 0x09, // wbinvd
        0x0f, 0x58, 0xc1, // addps xmm0, xmm1
        0x0f, 0x5e, 0xd4, // divps xmm2, xmm4
        0x49, // dec ecx
        0x75, 0xe2, // jnz 5
        0xf4, // hlt
    ];
    compare_mxcsr(&code, [0x5f80, 0x9f80]);
    compare_mxcsr(&code, [0x1f80, 0x7f80]);
    // Unmasked exceptions and denormals as zero go to the interpreter.
    compare_mxcsr(&code, [0x1f00, 0x1fc0]);
}

/// `compare_fx` with two values for LDMXCSR at 0x3200.
fn compare_mxcsr(code: &[u8], values: [u32; 2]) -> Vec<u32> {
    let mut all = code.to_vec();
    all.resize(0x2200, 0);
    all.extend(values.iter().flat_map(|v| v.to_le_bytes()));
    compare_fx(&all)
}

/// Returns where the JIT left for the interpreter.
fn compare_fx(code: &[u8]) -> Vec<u32> {
    let mut a = flat_cpu(0x1000, 0x8000);
    a.cr4 |= x86::cpu::cr4::OSFXSR;
    a.segs[SS].selector = 0x18;
    for (i, x) in a.xmm.iter_mut().enumerate() {
        *x = 0x3ff0_0000_0000_0000_4000_0000_0000_0000u128.wrapping_mul(i as u128 + 1) ^ 0x1234_5678;
    }
    let mut b = a.clone();
    let data = 1.5f64.to_le_bytes();
    let mut bus_a = bus_with(0x1000, code);
    let mut bus_b = bus_with(0x1000, code);
    bus_a.ram.as_mut_slice()[0x3100..0x3108].copy_from_slice(&data);
    bus_b.ram.as_mut_slice()[0x3100..0x3108].copy_from_slice(&data);
    run_interp(&mut a, &mut bus_a);
    let mut exits = Vec::new();
    run_jit_with(&mut b, &mut bus_b, |j| j.set_profiling(true), |j| exits = j.interp_sites.keys().map(|&(_, eip)| eip).collect());
    exits.sort();
    assert_eq!(a.regs, b.regs, "registers");
    assert_eq!(a.fpu, b.fpu, "x87 state");
    // Translated code never sets DE.
    assert_eq!((a.xmm, a.mxcsr | 2), (b.xmm, b.mxcsr | 2), "SSE state");
    let (ma, mb) = (bus_a.ram.as_slice(), bus_b.ram.as_slice());
    if let Some(i) = (0..RAM).find(|&i| ma[i] != mb[i]) {
        panic!("memory differs at {i:#x}: interp {:#04x} jit {:#04x}", ma[i], mb[i]);
    }
    exits
}

#[test]
fn fxsave_stores_live_x87_and_sse_state_in_the_vm() {
    let code = [
        0xd9, 0xe8, // fld1
        0xdd, 0x05, 0x00, 0x31, 0x00, 0x00, // fld qword [0x3100]
        0xdc, 0x05, 0x00, 0x31, 0x00, 0x00, // fadd qword [0x3100]
        0x0f, 0x28, 0xc1, // movaps xmm0, xmm1
        0x0f, 0x58, 0xc2, // addps xmm0, xmm2
        0x83, 0xe0, 0x00, // and eax, 0: flags still owed to this result
        0x0f, 0xae, 0x05, 0x00, 0x32, 0x00, 0x00, // fxsave [0x3200]
        0xf4, // hlt
    ];
    assert_eq!(compare_fx(&code), [0x1000 + code.len() as u32 - 1], "only HLT should leave the VM");
}

#[test]
fn fxsave_keeps_the_tags_of_registers_loaded_with_24_bit_precision() {
    let code = [
        0x66, 0xc7, 0x05, 0x00, 0x33, 0x00, 0x00, 0x7f, 0x00, // mov word [0x3300], 0x7f
        0xd9, 0x2d, 0x00, 0x33, 0x00, 0x00, // fldcw [0x3300]
        0xdd, 0x05, 0x00, 0x31, 0x00, 0x00, // fld qword [0x3100]
        0x83, 0xe0, 0x00, // and eax, 0: flags still owed to this result
        0x0f, 0xae, 0x05, 0x00, 0x32, 0x00, 0x00, // fxsave [0x3200]
        0xf4, // hlt
    ];
    assert_eq!(compare_fx(&code), [0x1000 + code.len() as u32 - 1], "only HLT should leave the VM");
}

#[test]
fn fxsave_records_the_stack_segment_of_an_x87_operand() {
    let code = [
        0xbd, 0x00, 0x31, 0x00, 0x00, // mov ebp, 0x3100
        0xdd, 0x45, 0x00, // fld qword [ebp]
        0x0f, 0xae, 0x05, 0x00, 0x32, 0x00, 0x00, // fxsave [0x3200]
        0xf4, // hlt
    ];
    assert_eq!(compare_fx(&code), [0x1000 + code.len() as u32 - 1], "only HLT should leave the VM");
}

#[test]
fn fxrstor_brings_back_saved_x87_and_sse_state_in_the_vm() {
    let code = [
        0xd9, 0xe8, // fld1
        0xdd, 0x05, 0x00, 0x31, 0x00, 0x00, // fld qword [0x3100]
        0x0f, 0xae, 0x05, 0x00, 0x32, 0x00, 0x00, // fxsave [0x3200]
        0xdd, 0xd8, // fstp st0
        0xdd, 0xd8, // fstp st0
        0xd9, 0xee, // fldz
        0x0f, 0x28, 0xc3, // movaps xmm0, xmm3
        0x83, 0xe0, 0x00, // and eax, 0: flags still owed to this result
        0x0f, 0xae, 0x0d, 0x00, 0x32, 0x00, 0x00, // fxrstor [0x3200]
        0xd8, 0xc1, // fadd st0, st1
        0x0f, 0x28, 0xc8, // movaps xmm1, xmm0
        0x0f, 0xae, 0x05, 0x00, 0x34, 0x00, 0x00, // fxsave [0x3400]
        0xf4, // hlt
    ];
    assert_eq!(compare_fx(&code), [0x1000 + code.len() as u32 - 1], "only HLT should leave the VM");
}

#[test]
fn fxrstor_of_a_different_control_word_matches_the_interpreter() {
    let code = [
        0x0f, 0xae, 0x05, 0x00, 0x32, 0x00, 0x00, // fxsave [0x3200]
        0x66, 0xc7, 0x05, 0x00, 0x32, 0x00, 0x00, 0x7f, 0x00, // mov word [0x3200], 0x7f
        0x83, 0xe0, 0x00, // and eax, 0: flags still owed to this result
        0x0f, 0xae, 0x0d, 0x00, 0x32, 0x00, 0x00, // fxrstor [0x3200]
        0xd9, 0xe8, // fld1
        0x0f, 0xae, 0x05, 0x00, 0x34, 0x00, 0x00, // fxsave [0x3400]
        0xf4, // hlt
    ];
    compare_fx(&code);
}

#[test]
fn fxsave_after_mmx_code_matches_the_interpreter() {
    let code = [
        0xd9, 0xe8, // fld1
        0x0f, 0xef, 0xc9, // pxor mm1, mm1
        0x83, 0xe0, 0x00, // and eax, 0: flags still owed to this result
        0x0f, 0xae, 0x05, 0x00, 0x32, 0x00, 0x00, // fxsave [0x3200]
        0x0f, 0x77, // emms
        0xf4, // hlt
    ];
    compare_fx(&code);
}

/// A flat bus with one external interrupt, vector 0x20, held until acknowledged.
struct IrqBus {
    flat: FlatBus,
    irq: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Bus for IrqBus {
    fn read8(&mut self, addr: u32) -> u8 {
        self.flat.read8(addr)
    }

    fn write8(&mut self, addr: u32, value: u8) {
        self.flat.write8(addr, value)
    }

    fn io_read(&mut self, port: u16, size: u8) -> u32 {
        self.flat.io_read(port, size)
    }

    fn io_write(&mut self, port: u16, size: u8, value: u32) {
        self.flat.io_write(port, size, value)
    }

    fn intr(&mut self) -> bool {
        self.irq.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn inta(&mut self) -> u8 {
        self.irq.store(false, std::sync::atomic::Ordering::Relaxed);
        0x20
    }
}

/// A drive's data port at 0x1F0, with a number in each word and 2 KiB in a block.
struct DataPortBus {
    flat: FlatBus,
    taken: usize,
}

impl DataPortBus {
    const BLOCK: usize = 2048;

    fn byte(at: usize) -> u8 {
        ((at / 2) as u16).to_le_bytes()[at & 1]
    }
}

impl Bus for DataPortBus {
    fn read8(&mut self, addr: u32) -> u8 {
        self.flat.read8(addr)
    }

    fn write8(&mut self, addr: u32, value: u8) {
        self.flat.write8(addr, value)
    }

    fn io_read(&mut self, port: u16, size: u8) -> u32 {
        assert_eq!(port, 0x1f0);
        let v = (0..size as usize).fold(0, |v, i| v | u32::from(Self::byte(self.taken + i)) << (8 * i));
        self.taken += size as usize;
        v
    }

    fn io_write(&mut self, _port: u16, _size: u8, _value: u32) {}

    fn port_data(&mut self, port: u16, size: u8, out: &mut [u8]) -> usize {
        assert_eq!(port, 0x1f0);
        let left = Self::BLOCK - self.taken % Self::BLOCK - size as usize;
        for (i, b) in out[..left].iter_mut().enumerate() {
            *b = Self::byte(self.taken + i);
        }
        left
    }

    fn port_data_taken(&mut self, _port: u16, _size: u8, bytes: usize) {
        self.taken += bytes;
    }
}

#[test]
fn a_data_port_gives_each_word_once_however_often_the_vm_stops() {
    const TO: usize = 0x10_0000;
    const BYTES: usize = 0x8_0000;
    for size in [2u8, 4] {
        let mut code = vec![0xbf, 0, 0, 0x10, 0]; // mov edi, TO
        code.push(0xb9); // mov ecx, count
        code.extend(((BYTES / size as usize) as u32).to_le_bytes());
        code.extend([0x66, 0xba, 0xf0, 0x01]); // mov dx, 0x1f0
        let top = code.len();
        let word: &[u8] = if size == 2 { &[0x66] } else { &[] };
        code.extend(word);
        code.push(0xed); // in (e)ax, dx
        code.extend(word);
        code.extend([0x89, 0x07]); // mov [edi], (e)ax
        code.extend([0x83, 0xc7, size]); // add edi, size
        code.extend([0x90; 12]);
        code.push(0x49); // dec ecx
        code.extend([0x75, (top as i32 - code.len() as i32 - 2) as u8]); // jnz top
        code.push(0xf4);
        let mut cpu = flat_cpu(0x1000, 0x8000);
        let mut bus = DataPortBus { flat: bus_with(0x1000, &code), taken: 0 };
        let _vm = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut jit = unsafe { Jit::new(bus.flat.ram.as_ptr(), RAM).unwrap() };
        let kicker = jit.kicker();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = done.clone();
        let kicks = std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                kicker.kick();
                for _ in 0..20_000 {
                    std::hint::spin_loop();
                }
            }
        });
        let start = std::time::Instant::now();
        while !cpu.halted && start.elapsed() < std::time::Duration::from_secs(10) {
            jit.run(&mut cpu, &mut bus).unwrap();
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        kicks.join().unwrap();
        assert!(cpu.halted, "still at {:#x} with {} bytes read", cpu.eip, bus.taken);
        let read = &bus.flat.ram.as_slice()[TO..TO + BYTES];
        let wrong = (0..BYTES).find(|&i| read[i] != DataPortBus::byte(i));
        assert_eq!((wrong, bus.taken), (None, BYTES), "a CD-ROM drive's data arrives damaged");
        let exits = jit.stats.interp_exits;
        assert!(exits < (BYTES / size as usize / 8) as u64, "{exits} exits: an Intel iMac loads Mac OS X this way");
    }
}

#[test]
fn an_interrupt_arrives_in_the_shadow_of_sti_before_a_jump() {
    let code = [
        0xfa, // cli
        0xfb, // sti
        0xeb, 0x00, // jmp $+2: the one instruction an interrupt waits for
        0xfa, // cli
        0x41, // inc ecx
        0xeb, 0xf9, // jmp to the sti
    ];
    let mut cpu = flat_cpu(0x1000, 0x8000);
    cpu.gdtr = x86::cpu::DescriptorTable { base: 0x2000, limit: 0x17 };
    cpu.idtr = x86::cpu::DescriptorTable { base: 0x3000, limit: 0x7ff };
    let irq = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut bus = IrqBus { flat: bus_with(0x1000, &code), irq: irq.clone() };
    let mem = bus.flat.ram.as_mut_slice();
    for (i, d) in [0u64, 0x00cf_9b00_0000_ffff, 0x00cf_9300_0000_ffff].iter().enumerate() {
        mem[0x2000 + 8 * i..0x2008 + 8 * i].copy_from_slice(&d.to_le_bytes());
    }
    let gate: u64 = 0x5000 | 0x08 << 16 | 0x8e << 40;
    mem[0x3000 + 0x20 * 8..0x3008 + 0x20 * 8].copy_from_slice(&gate.to_le_bytes());
    mem[0x5000] = 0xf4;
    let _vm = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut jit = unsafe { Jit::new(bus.flat.ram.as_ptr(), RAM).unwrap() };
    let kicker = jit.kicker();
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = done.clone();
    // The interrupt comes once the loop's blocks are chained to each other.
    let kicks = std::thread::spawn(move || {
        for n in 0.. {
            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
            if n == 10 {
                irq.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            kicker.kick();
        }
    });
    let start = std::time::Instant::now();
    while !cpu.halted && start.elapsed() < std::time::Duration::from_secs(2) {
        if cpu.flag(x86::cpu::flags::IF) && bus.intr() {
            interp::step(&mut cpu, &mut bus);
        } else {
            jit.run(&mut cpu, &mut bus).unwrap();
        }
    }
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    kicks.join().unwrap();
    assert_eq!((cpu.halted, cpu.eip), (true, 0x5001), "Windows 98's VMM waits for its timer in this loop");
}

#[test]
fn instructions_a_cpu_lacks_go_to_the_interpreter() {
    use x86::cpuid::Model::{Pentium4, PentiumII, PentiumIII};
    let translated = |model: x86::cpuid::Model, code: &[u8]| {
        translate::insn_at(&mut Code::new(&mut Default::default(), 0, |i: u64| code.get(i as usize).copied()), model.isa(), None, 0).is_ok()
    };
    let (movdqa, addps) = ([0x66, 0x0f, 0x6f, 0xc1], [0x0f, 0x58, 0xc1]);
    assert_eq!([PentiumII, PentiumIII, Pentium4].map(|i| translated(i, &addps)), [false, true, true]);
    assert_eq!([PentiumII, PentiumIII, Pentium4].map(|i| translated(i, &movdqa)), [false, false, true]);
}

/// Locked forms with [EBX] as their memory operand, and what to ignore of the flags.
fn locked_forms() -> Vec<(Vec<u8>, u32)> {
    use x86::cpu::flags::{AF, OF, PF, SF, ZF};
    let mut forms = Vec::new();
    let mut add = |code: &[u8], undefined| forms.push((code.to_vec(), undefined));
    for (prefix, wide) in [(&[][..], 0), (&[][..], 1), (&[0x66][..], 1)] {
        let with = |tail: &[u8]| [&[0xf0][..], prefix, tail].concat();
        for op in 0..7u8 {
            let undefined = if matches!(op, 1 | 4 | 6) { AF } else { 0 };
            add(&with(&[op << 3 | wide, 0x0b]), undefined);
            add(&with(&[if wide == 1 { 0x83 } else { 0x80 }, op << 3 | 3, 0x9c]), undefined);
        }
        for (op, reg) in [(0xf6, 2), (0xf6, 3), (0xfe, 0), (0xfe, 1)] {
            add(&with(&[op | wide, reg << 3 | 3]), 0);
        }
        add(&with(&[0x0f, 0xc0 | wide, 0x0b]), 0);
        add(&with(&[0x0f, 0xb0 | wide, 0x0b]), 0);
        add(&[prefix, &[0x86 | wide, 0x0b]].concat(), 0);
        if wide == 1 {
            for op in [0xab, 0xb3, 0xbb] {
                add(&with(&[0x0f, op, 0x0b]), AF | OF | PF | SF | ZF);
                add(&with(&[0x0f, 0xba, (op - 0x83) & 0x38 | 3, 21]), AF | OF | PF | SF | ZF);
            }
        }
    }
    add(&[0xf0, 0x0f, 0xc7, 0x0b], 0);
    forms
}

#[test]
fn locked_instructions_match_the_interpreter_on_a_guest_with_several_cpus() {
    let values = [(0u32, 0u32), (0x7fff_ffff, 1), (0x8000_80ff, 0x8000_8001), (0x1234_5678, 0x1234_5678), (0xffff_ffff, 45)];
    let mut code = vec![];
    for (form, undefined) in locked_forms() {
        for (i, (mem, reg)) in values.into_iter().enumerate() {
            code.extend([0xc7, 0x03]); // mov dword [ebx], mem
            code.extend(mem.to_le_bytes());
            code.extend([0xc7, 0x43, 4]); // mov dword [ebx+4], ~mem
            code.extend((!mem).to_le_bytes());
            code.push(0xb9); // mov ecx, reg
            code.extend(reg.to_le_bytes());
            code.push(0xb8); // mov eax, mem or something else
            code.extend((if i % 2 == 0 { mem } else { reg }).to_le_bytes());
            code.push(0xba); // mov edx, ~mem
            code.extend((!mem).to_le_bytes());
            code.push(if i % 2 == 0 { 0xf9 } else { 0xf8 }); // stc or clc
            code.extend(&form);
            code.push(0x9c); // pushfd
            code.extend([0x81, 0x24, 0x24]); // and dword [esp], the defined flags
            code.extend((x86::cpu::flags::ARITH & !undefined).to_le_bytes());
            code.extend([0x51, 0x50, 0x52, 0xff, 0x33, 0xff, 0x73, 4]); // push ecx, eax, edx, [ebx], [ebx+4]
        }
    }
    code.extend([0x31, 0xc0, 0xf4]); // xor eax, eax; hlt
    for (at, crosses) in [(0x1_0000, false), (0x1_000e, true)] {
        let stats = compare_smp(&code, |c| {
            c.regs[3] = at;
            c.regs[4] = 0x8_0000;
        });
        assert_eq!(stats.split_locks > 0, crosses, "only an access across 16 bytes needs the interpreter: {stats:?}");
        assert!(stats.interp_exits < 40 || crosses, "locked instructions left translated code: {stats:?}");
    }
}

/// RAM that several CPUs share, which each has to itself outside the VM.
struct TurnBus {
    turn: std::sync::Arc<std::sync::atomic::AtomicBool>,
    vm: std::sync::Arc<SharedVm>,
    ram: *mut u8,
    cpu: usize,
}

unsafe impl Send for TurnBus {}

impl TurnBus {
    fn byte(&self, addr: u32) -> Option<*mut u8> {
        ((addr as usize) < RAM).then(|| unsafe { self.ram.add(addr as usize) })
    }

    fn word<'a>(&self, addr: u32) -> Option<&'a AtomicU32> {
        let aligned = addr.is_multiple_of(4) && addr as usize + 4 <= RAM;
        aligned.then(|| unsafe { AtomicU32::from_ptr(self.ram.add(addr as usize) as *mut u32) })
    }
}

impl Bus for TurnBus {
    fn read8(&mut self, addr: u32) -> u8 {
        self.byte(addr).map_or(0xff, |p| unsafe { p.read_volatile() })
    }

    fn write8(&mut self, addr: u32, value: u8) {
        if let Some(p) = self.byte(addr) {
            self.vm.code_written(addr >> 12);
            unsafe { p.write_volatile(value) };
        }
    }

    fn read32(&mut self, addr: u32) -> u32 {
        match self.word(addr) {
            Some(w) => u32::from_le(w.load(Ordering::SeqCst)),
            None => (0..4).map(|i| (self.read8(addr.wrapping_add(i)) as u32) << (8 * i)).sum(),
        }
    }

    fn write32(&mut self, addr: u32, value: u32) {
        match self.word(addr) {
            Some(w) => {
                self.vm.code_written(addr >> 12);
                w.store(value.to_le(), Ordering::SeqCst);
            }
            None => (0..4).for_each(|i| self.write8(addr.wrapping_add(i), (value >> (8 * i)) as u8)),
        }
    }

    fn replace32(&mut self, addr: u32, old: u32, new: u32) -> bool {
        let w = self.word(addr).expect("page tables are aligned RAM");
        w.compare_exchange(old.to_le(), new.to_le(), Ordering::SeqCst, Ordering::SeqCst).is_ok()
    }

    fn io_read(&mut self, _port: u16, _size: u8) -> u32 {
        0xffff_ffff
    }

    fn io_write(&mut self, _port: u16, _size: u8, _value: u32) {}

    fn release(&mut self) {
        self.turn.store(false, std::sync::atomic::Ordering::Release);
    }

    fn acquire(&mut self) {
        while self.turn.swap(true, std::sync::atomic::Ordering::Acquire) {
            std::hint::spin_loop();
        }
    }

    fn lock(&mut self) {
        self.vm.stop_others(self.cpu);
    }
}

/// Runs a CPU for each of `cpus` at once until all halt, and returns the RAM.
fn run_together(programs: &[(u32, &[u8])], cpus: Vec<Cpu>) -> GuestMemory {
    use std::sync::atomic::{AtomicBool, Ordering};
    let _vm = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut ram = GuestMemory::new(RAM).unwrap();
    for (at, code) in programs {
        ram.as_mut_slice()[*at as usize..*at as usize + code.len()].copy_from_slice(code);
    }
    let vm = std::sync::Arc::new(sized(unsafe { SharedVm::new(ram.as_ptr(), RAM, cpus.len()).unwrap() }));
    let turn = std::sync::Arc::new(AtomicBool::new(false));
    let running = std::sync::atomic::AtomicUsize::new(cpus.len());
    std::thread::scope(|s| {
        for (n, mut cpu) in cpus.into_iter().enumerate() {
            let mut bus = TurnBus { turn: turn.clone(), vm: vm.clone(), ram: ram.as_ptr(), cpu: n };
            let (running, turn) = (&running, &turn);
            s.spawn(move || {
                let _done = scopeguard(|| {
                    // After a panic nobody else would let the other CPU go on.
                    turn.store(false, Ordering::Release);
                    running.fetch_sub(1, Ordering::Relaxed);
                });
                let mut jit = Jit::for_cpu(bus.vm.clone(), n).unwrap();
                let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
                while !cpu.halted {
                    bus.acquire();
                    jit.run(&mut cpu, &mut bus).unwrap();
                    bus.release();
                    assert!(std::time::Instant::now() < end, "CPU {n} is stuck at {:#x}", cpu.eip);
                }
            });
        }
        while running.load(Ordering::Relaxed) > 0 {
            std::thread::sleep(std::time::Duration::from_micros(500));
            vm.kick_all();
        }
    });
    ram
}

fn word(ram: &GuestMemory, at: usize) -> u32 {
    u32::from_le_bytes(ram.as_slice()[at..at + 4].try_into().unwrap())
}

#[test]
fn a_locked_instruction_keeps_later_loads_after_earlier_stores() {
    const ROUNDS: u32 = 200_000;
    let program = |locked: &[u8]| {
        let mut code = vec![0x89, 0x17]; // round: mov [edi], edx
        code.extend_from_slice(locked);
        code.extend_from_slice(&[
            0x8b, 0x06, // mov eax, [esi]
            0x89, 0x47, 0x40, // mov [edi+0x40], eax
            0x89, 0x57, 0x44, // mov [edi+0x44], edx
            0x39, 0x56, 0x44, // cmp [esi+0x44], edx
            0x72, 0xfb, // jb -5
            0x39, 0xd0, // cmp eax, edx
            0x73, 0x08, // jae +8
            0x39, 0x56, 0x40, // cmp [esi+0x40], edx
            0x73, 0x03, // jae +3
            0xff, 0x47, 0x48, // inc dword [edi+0x48]
            0x89, 0x57, 0x4c, // mov [edi+0x4c], edx
            0x39, 0x56, 0x4c, // cmp [esi+0x4c], edx
            0x72, 0xfb, // jb -5
            0x42, // inc edx
            0x49, // dec ecx
            0x75,
        ]);
        code.push((-(code.len() as i32 + 1)) as u8); // jnz round
        code.push(0xf4); // hlt
        code
    };
    let ways: [(&str, &[u8]); 6] = [
        ("LOCK OR", &[0xf0, 0x83, 0x0b, 0]),
        ("LOCK INC", &[0xf0, 0xff, 0x03]),
        ("LOCK ADC", &[0xf0, 0x83, 0x13, 0]),
        ("XCHG", &[0x87, 0x2b]),
        ("LOCK XADD", &[0xf0, 0x0f, 0xc1, 0x2b]),
        ("LOCK CMPXCHG", &[0xf0, 0x0f, 0xb1, 0x2b]),
    ];
    for (name, locked) in ways {
        let code = program(locked);
        let cpu = |n: u32| {
            let mut c = flat_cpu(0x1000, 0x8000 + n * 0x1000);
            c.regs[1] = ROUNDS as u64;
            c.regs[2] = 1;
            c.regs[3] = (0x1_0000 + n * 0x100) as u64;
            c.regs[7] = (0x1_1000 + n * 0x100) as u64;
            c.regs[6] = (0x1_1000 + (1 - n) * 0x100) as u64;
            c
        };
        let ram = run_together(&[(0x1000, &code)], vec![cpu(0), cpu(1)]);
        for n in 0..2 {
            assert_eq!(word(&ram, 0x1_1048 + n * 0x100), 0, "{name}: both CPUs missed the other's store");
        }
    }
}

/// CPU 0 moves the page at 0x8_0000 between two physical pages and waits for
/// CPU 1, which keeps writing through it, to flush its TLB with `flush`.
fn a_page_moves_away_from_a_cpu_that_writes_it(pte_flags: u8, cr4: u32, flush: &[u8]) {
    const ROUNDS: u32 = 20_000;
    let mut mover = vec![
        0x8b, 0xf3, // round: mov esi, ebx
        0x81, 0xf3, 0, 0x10, 0, 0, // xor ebx, 0x1000
        0x8d, 0x83, pte_flags, 1, 0, 0, // lea eax, [ebx+0x100+flags]
        0x87, 0x05, 0, 0x12, 0x02, 0, // xchg [0x2_1200], eax
        0x89, 0x55, 0x00, // mov [ebp], edx
        0x39, 0x55, 0x40, // cmp [ebp+0x40], edx
        0x75, 0xfb, // jne -5
        0x8b, 0x3e, // mov edi, [esi]
        0xa8, 0x40, // test al, 0x40
        0x75, 0x08, // jnz +8
        0x3b, 0x7e, 0x04, // cmp edi, [esi+4]
        0x74, 0x03, // je +3
        0xff, 0x45, 0x48, // inc dword [ebp+0x48]
        0x89, 0x7e, 0x04, // mov [esi+4], edi
        0xb8, 200, 0, 0, 0, // mov eax, 200
        0x48, // dec eax
        0x75, 0xfd, // jnz -3
        0x3b, 0x3e, // cmp edi, [esi]
        0x74, 0x03, // je +3
        0xff, 0x45, 0x4c, // inc dword [ebp+0x4c]
        0x42, // inc edx
        0x49, // dec ecx
        0x75,
    ];
    mover.push((-(mover.len() as i32 + 1)) as u8); // jnz round
    mover.extend([0xc7, 0x45, 0x7c, 1, 0, 0, 0, 0xf4]); // mov dword [ebp+0x7c], 1; hlt
    let mut writer = vec![
        0x46, // loop: inc esi
        0x89, 0x37, // mov [edi], esi
        0x8b, 0x45, 0x00, // mov eax, [ebp]
        0x3b, 0x45, 0x40, // cmp eax, [ebp+0x40]
        0x74, flush.len() as u8 + 3, // je past the flush
    ];
    writer.extend_from_slice(flush);
    writer.extend([0x89, 0x45, 0x40]); // mov [ebp+0x40], eax
    writer.extend([0x83, 0x7d, 0x7c, 0, 0x74]); // cmp dword [ebp+0x7c], 0; je loop
    writer.push((-(writer.len() as i32 + 1)) as u8);
    writer.extend([0x89, 0x75, 0x78, 0xf4]); // mov [ebp+0x78], esi; hlt
    let tables: Vec<u8> = (0..1024u32).map(|i| i << 12 | 7).map(|e| if e >> 12 == 0x80 { 0x4_0107 } else { e }).flat_map(u32::to_le_bytes).collect();
    let cpu = |n: u32| {
        let mut c = flat_cpu(0x1000 + n * 0x1000, 0x8000 + n * 0x1000);
        c.cr3 = 0x2_0000;
        c.cr4 |= cr4;
        c.cr0 |= cr0::PG | cr0::WP;
        c.regs[1] = ROUNDS as u64;
        c.regs[2] = 1;
        c.regs[3] = 0x4_0000;
        c.regs[5] = 0x1_0000;
        c.regs[7] = 0x8_0000;
        c
    };
    let programs: [(u32, &[u8]); 4] = [(0x1000, &mover), (0x2000, &writer), (0x2_0000, &0x2_1007u32.to_le_bytes()), (0x2_1000, &tables)];
    let ram = run_together(&programs, vec![cpu(0), cpu(1)]);
    assert_eq!(word(&ram, 0x1_0040), ROUNDS);
    assert_eq!(word(&ram, 0x1_0048), 0, "a page was written without its Dirty bit");
    assert_eq!(word(&ram, 0x1_004c), 0, "a page was written after its TLB entry was flushed");
    assert_eq!(word(&ram, 0x4_0000).max(word(&ram, 0x4_1000)), word(&ram, 0x1_0078), "a write got lost");
}

#[test]
fn a_page_moves_away_from_a_cpu_that_flushes_it_with_invlpg() {
    a_page_moves_away_from_a_cpu_that_writes_it(7, 0, &[0x0f, 0x01, 0x3f]);
    a_page_moves_away_from_a_cpu_that_writes_it(7, x86::cpu::cr4::PGE, &[0x0f, 0x01, 0x3f]);
}

#[test]
fn a_page_moves_away_from_a_cpu_that_loads_cr3() {
    a_page_moves_away_from_a_cpu_that_writes_it(7, 0, &[0x0f, 0x20, 0xdb, 0x0f, 0x22, 0xdb]);
}

#[test]
fn cpus_that_run_at_once_see_each_others_memory_as_x86_promises() {
    const ROUNDS: u32 = 200_000;
    let code = [
        0xf0, 0xff, 0x03, // lock inc dword [ebx]
        0xb8, 1, 0, 0, 0, // spin: mov eax, 1
        0x87, 0x43, 0x10, // xchg [ebx+0x10], eax
        0x85, 0xc0, // test eax, eax
        0x75, 0xf4, // jnz spin
        0xff, 0x43, 0x14, // inc dword [ebx+0x14]
        0xc7, 0x43, 0x10, 0, 0, 0, 0, // mov dword [ebx+0x10], 0
        0xba, 1, 0, 0, 0, // mov edx, 1
        0xf0, 0x0f, 0xc1, 0x53, 0x1e, // lock xadd [ebx+0x1e], edx: across 16 bytes
        0xff, 0x07, // inc dword [edi]
        0xff, 0x47, 0x40, // inc dword [edi+0x40]
        0x8b, 0x46, 0x40, // mov eax, [esi+0x40]
        0x8b, 0x16, // mov edx, [esi]
        0x39, 0xc2, // cmp edx, eax
        0x73, 0x03, // jae +3
        0xff, 0x47, 0x44, // inc dword [edi+0x44]
        0x49, // dec ecx
        0x75, 0xc9, // jnz back to the start
        0xf4, // hlt
    ];
    let cpu = |n: u32| {
        let mut c = flat_cpu(0x1000, 0x8000 + n * 0x1000);
        c.regs[1] = ROUNDS as u64;
        c.regs[3] = 0x1_0000;
        c.regs[7] = (0x1_1000 + n * 0x100) as u64;
        c.regs[6] = (0x1_1000 + (1 - n) * 0x100) as u64;
        c
    };
    let ram = run_together(&[(0x1000, &code)], vec![cpu(0), cpu(1)]);
    assert_eq!(word(&ram, 0x1_0000), 2 * ROUNDS, "LOCK INC lost updates");
    assert_eq!(word(&ram, 0x1_0014), 2 * ROUNDS, "XCHG let two CPUs into a critical section");
    assert_eq!(word(&ram, 0x1_001e), 2 * ROUNDS, "LOCK XADD across 16 bytes lost updates");
    for n in 0..2 {
        assert_eq!(word(&ram, 0x1_1044 + n * 0x100), 0, "CPU {n} saw the other's stores out of order");
    }
}

#[test]
fn a_cpu_runs_the_code_another_one_wrote() {
    const ROUNDS: u32 = 3000;
    // [ebx] is the round the code at 0x20000 is for, [ebx+4] the last one that ran.
    let writer = [
        0x40, // inc eax
        0xa3, 0x01, 0x00, 0x02, 0x00, // mov [0x20001], eax
        0x89, 0x03, // mov [ebx], eax
        0x39, 0x43, 0x04, // wait: cmp [ebx+4], eax
        0x75, 0xfb, // jne wait
        0x49, // dec ecx
        0x75, 0xf0, // jnz back to the start
        0xf4, // hlt
    ];
    let reader = [
        0x8b, 0x2e, // mov ebp, [esi]
        0x3b, 0x6e, 0x04, // cmp ebp, [esi+4]
        0x74, 0xf9, // je back to the start
        0x31, 0xc0, 0x0f, 0xa2, // xor eax, eax; cpuid
        0xff, 0xd7, // call edi
        0x39, 0xe8, // cmp eax, ebp
        0x74, 0x03, // je +3
        0xff, 0x46, 0x08, // inc dword [esi+8]
        0x89, 0x6e, 0x04, // mov [esi+4], ebp
        0x81, 0xfd, 0xb8, 0x0b, 0, 0, // cmp ebp, ROUNDS
        0x75, 0xe1, // jne back to the start
        0xf4, // hlt
    ];
    assert_eq!(ROUNDS, 0xbb8);
    let function = [0xb8, 0, 0, 0, 0, 0xc3]; // mov eax, 0; ret
    let mut a = flat_cpu(0x1000, 0x8000);
    a.regs[1] = ROUNDS as u64;
    a.regs[3] = 0x1_0000;
    let mut b = flat_cpu(0x4000, 0x9000);
    b.regs[6] = 0x1_0000;
    b.regs[7] = 0x2_0000;
    let ram = run_together(&[(0x1000, &writer), (0x4000, &reader), (0x2_0000, &function)], vec![a, b]);
    assert_eq!(word(&ram, 0x1_0004), ROUNDS);
    assert_eq!(word(&ram, 0x1_0008), 0, "a CPU ran a stale translation of code another one replaced");
}

mod cache;
mod long;

#[test]
fn the_xbox_kernel_sleeps_only_once_it_has_nothing_to_do() {
    #[rustfmt::skip]
    let code = [
        0xfb, // sti: the kernel's idle loop
        0x90, 0x90, // nop; nop
        0xfa, // cli
        0x3b, 0x6d, 0x00, // cmp ebp, [ebp]
        0x74, 0x0c, // je past the deferred calls
        0x41, // inc ecx
        0x89, 0x6d, 0x00, // mov [ebp], ebp: the queue is empty now
        0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, // nops
        0x83, 0x7b, 0x2c, 0x00, // cmp dword [ebx+0x2c], 0
        0x74, 0xe5, // je to the sti
    ];
    let mut cpu = flat_cpu(0x1000, 0x8000);
    (cpu.regs[3], cpu.regs[5]) = (0x4000, 0x4050);
    cpu.halts_in_xbox_idle = true;
    let mut bus = bus_with(0x1000, &code);
    run_jit_with(&mut cpu, &mut bus, |_| (), |_| ());
    assert_eq!((cpu.regs[1], cpu.eip, cpu.flag(x86::cpu::flags::IF)), (1, 0x1001, true));
}
