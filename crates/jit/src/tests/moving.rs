//! CPL 3 code that runs at several linear addresses, from one translation.

use super::page_faults::set_gate;
use super::*;
use x86::cpu::DescriptorTable;

const GDT: usize = 0x2_0000;
const TSS: usize = 0x2_0100;
const IDT: usize = 0x2_0800;
const HANDLER: u32 = 0x2_1000;
const RUNS_LEFT: usize = 0x2_2000;
const NEXT: usize = 0x2_2010;
const STACK0: u32 = 0x2_4000;

/// All RAM is mapped again at every multiple of this.
pub(super) const ALIAS: u32 = 4 << 20;
/// The mappings `at_every_alias` runs a program in, last one first.
const ORDER: [u32; 6] = [0, 3, 1, 0, 2, 1];

thread_local! {
    static ON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `test` with `compare` and `compare_x87` running each program at CPL 3,
/// once for every entry of `ORDER`.
fn at_every_alias(test: fn()) {
    ON.with(|a| a.set(true));
    test();
}

pub(super) fn on() -> bool {
    ON.with(|a| a.get())
}

pub(super) fn map_aliases(bus: &mut FlatBus) {
    for i in 1..4 {
        bus.ram.as_mut_slice()[0x1_0000 + 4 * i..][..4].copy_from_slice(&0x1_1007u32.to_le_bytes());
    }
}

/// Moves a program that ends in HLT to CPL 3, where HLT faults and the handler
/// starts it again in another mapping.
pub(super) fn set_up(cpu: &mut Cpu, bus: &mut FlatBus) {
    paged(cpu, bus, false);
    map_aliases(bus);
    let mut handler = vec![0x50]; // push eax
    handler.push(0xa1); // mov eax, [RUNS_LEFT]
    handler.extend((RUNS_LEFT as u32).to_le_bytes());
    handler.extend([0x48, 0x78, 0x15]); // dec eax; js to the hlt
    handler.push(0xa3); // mov [RUNS_LEFT], eax
    handler.extend((RUNS_LEFT as u32).to_le_bytes());
    handler.extend([0x8b, 0x04, 0x85]); // mov eax, [eax*4+NEXT]
    handler.extend((NEXT as u32).to_le_bytes());
    handler.extend([0x89, 0x44, 0x24, 0x08]); // mov [esp+8], eax
    handler.extend([0x58, 0x83, 0xc4, 0x04, 0xcf]); // pop eax; add esp, 4; iretd
    handler.extend([0x58, 0xf4]); // pop eax; hlt
    let ram = bus.ram.as_mut_slice();
    ram[HANDLER as usize..][..handler.len()].copy_from_slice(&handler);
    ram[HANDLER as usize + 0x100] = 0xf4;
    ram[RUNS_LEFT..RUNS_LEFT + 4].copy_from_slice(&(ORDER.len() as u32).to_le_bytes());
    for (i, alias) in ORDER.into_iter().enumerate() {
        ram[NEXT + 4 * i..NEXT + 4 * i + 4].copy_from_slice(&(cpu.eip as u32 + alias * ALIAS).to_le_bytes());
    }
    let descriptors: [u64; 6] = [
        0,
        0x00cf_9b00_0000_ffff,
        0x00cf_9300_0000_ffff,
        0x00cf_fb00_0000_ffff,
        0x00cf_f300_0000_ffff,
        0x0000_8b00_0000_0067 | (TSS as u64 & 0xffff) << 16 | (TSS as u64 >> 16) << 32,
    ];
    for (i, d) in descriptors.into_iter().enumerate() {
        ram[GDT + 8 * i..GDT + 8 * i + 8].copy_from_slice(&d.to_le_bytes());
    }
    ram[TSS + 4..TSS + 8].copy_from_slice(&STACK0.to_le_bytes());
    ram[TSS + 8..TSS + 12].copy_from_slice(&0x10u32.to_le_bytes());
    for v in 0..32 {
        set_gate(ram, IDT, v, 0x08, HANDLER + 0x100, 0xee);
    }
    set_gate(ram, IDT, 13, 0x08, HANDLER, 0x8e);
    cpu.gdtr = DescriptorTable { base: GDT as u64, limit: 0x2f };
    cpu.idtr = DescriptorTable { base: IDT as u64, limit: 0xff };
    cpu.tr = Segment { selector: 0x28, attr: attr::P | 11, base: TSS as u64, limit: 0x67 };
    // The programs may use CLI and STI.
    cpu.eflags |= x86::cpu::flags::IOPL;
    for (i, seg) in cpu.segs.iter_mut().enumerate() {
        seg.selector = if i == CS { 0x1b } else { 0x23 };
        seg.attr |= 3 << 5;
    }
}

/// `compare` in every mapping. The code before the HLT runs from few enough
/// blocks that they cannot have been translated once for each.
fn compare_at_every_alias(code: &[u8], most_blocks: u64) -> Stats {
    ON.with(|a| a.set(true));
    let stats = compare(code, |c| c.cr4 |= x86::cpu::cr4::OSFXSR);
    if runtime::moves(default_space()) {
        assert!(stats.blocks <= most_blocks, "{stats:?}");
    }
    stats
}

/// Adds EAX to the dword at 0x3000 and rotates it.
const NOTE: [u8; 13] = [0x01, 0x05, 0, 0x30, 0, 0, 0xc1, 0x05, 0, 0x30, 0, 0, 5];

#[test]
fn random_programs_match_the_interpreter_at_every_alias() {
    at_every_alias(random_programs_match_the_interpreter);
}

#[test]
fn random_branches_match_the_interpreter_at_every_alias() {
    at_every_alias(random_programs_with_forward_branches_match_the_interpreter);
}

#[test]
fn random_calls_match_the_interpreter_at_every_alias() {
    at_every_alias(random_calls_match_the_interpreter);
}

#[test]
fn random_calls_match_the_interpreter_at_every_alias_with_several_cpus() {
    SMP.with(|s| s.set(true));
    at_every_alias(random_calls_match_the_interpreter);
}

#[test]
fn random_calls_out_of_reach_of_the_runtime_match_the_interpreter_at_every_alias() {
    FAR_CODE.with(|f| f.set(true));
    at_every_alias(random_calls_match_the_interpreter);
}

#[test]
fn random_programs_match_the_interpreter_at_every_alias_in_tier_2() {
    TIER2.with(|t| t.set(true));
    at_every_alias(random_programs_match_the_interpreter);
}

#[test]
fn random_calls_match_the_interpreter_at_every_alias_in_tier_2() {
    TIER2.with(|t| t.set(true));
    at_every_alias(random_calls_match_the_interpreter);
}

#[test]
fn random_x87_and_sse_programs_match_the_interpreter_at_every_alias() {
    at_every_alias(random_x87_programs_match_the_interpreter);
    at_every_alias(random_sse_programs_match_the_interpreter);
}

#[test]
fn random_x87_and_sse_programs_match_the_interpreter_at_every_alias_in_tier_2() {
    TIER2.with(|t| t.set(true));
    at_every_alias(random_x87_programs_match_the_interpreter_in_tier_2);
    at_every_alias(random_sse_programs_match_the_interpreter);
}

#[test]
fn position_independent_code_finds_its_own_address() {
    for tier2 in [false, true] {
        TIER2.with(|t| t.set(tier2));
        let mut code = vec![0xe8, 0, 0, 0, 0, 0x58]; // call $+5; pop eax
        code.extend(NOTE);
        code.extend([0xe8, 0x01, 0, 0, 0, 0xf4, 0x8b, 0x04, 0x24]); // call over the hlt; mov eax, [esp]
        code.extend(NOTE);
        code.push(0xc3); // ret
        compare_at_every_alias(&code, 12);
    }
}

#[test]
fn an_x87_environment_has_the_address_the_code_ran_at() {
    let mut code = vec![0xd9, 0xe8, 0xd9, 0xe8, 0xde, 0xc1]; // fld1; fld1; faddp
    code.extend([0xd9, 0x35, 0, 0x31, 0, 0]); // fnstenv [0x3100]
    code.extend([0xa1, 0x0c, 0x31, 0, 0]); // mov eax, [0x310c]
    code.extend(NOTE);
    code.extend([0xdd, 0xd8, 0xf4]); // fstp st0; hlt
    compare_at_every_alias(&code, 8);
}

#[test]
fn code_across_a_page_end_runs_in_every_mapping() {
    for start in 0xff0..0x1000 {
        let mut code = vec![0xe9]; // jmp start
        code.extend((start as u32 - 5).to_le_bytes());
        code.push(0xc3); // 5: ret
        code.resize(start, 0x90);
        code.push(0xe8); // call 5
        code.extend((-(start as i32)).to_le_bytes());
        code.extend([0x3d, 1, 0, 0, 0]); // cmp eax, 1
        code.extend([0x0f, 0x82, 1, 0, 0, 0, 0x90]); // jb +1; nop
        code.extend([0xe8, 0, 0, 0, 0, 0x58]); // call $+5; pop eax
        code.extend(NOTE);
        code.push(0xf4);
        compare_at_every_alias(&code, 12);
    }
}

#[test]
fn sixteen_bit_branches_drop_the_mapping() {
    let mut code = vec![0x66, 0xe8, 0x01, 0, 0xf4]; // call16 over the hlt, to 0x1005 in the first mapping
    code.extend([0xe8, 0, 0, 0, 0, 0x58]); // call $+5; pop eax
    code.extend(NOTE);
    code.extend([0x66, 0x58, 0x31, 0xc0, 0x66, 0x74, 0x01, 0xf4, 0xf4]); // pop ax; xor eax, eax; jz16 +1; hlt; hlt
    compare_at_every_alias(&code, 20);
}

#[test]
fn code_that_rewrites_itself_changes_in_every_mapping() {
    for tier2 in [false, true] {
        TIER2.with(|t| t.set(tier2));
        let mut code = vec![0xb9, 9, 0, 0, 0]; // mov ecx, 9
        code.extend([0xe8, 0, 0, 0, 0, 0x5b, 0xfe, 0x43, 0x05]); // call $+5; pop ebx; inc byte [ebx+5], the immediate below
        code.extend([0xb8, 0, 0, 0, 0]); // mov eax, 0
        code.extend(NOTE);
        code.extend([0xe8, 0, 0, 0, 0, 0x58]); // call $+5; pop eax
        code.extend(NOTE);
        let back = -(code.len() as i32 + 3 - 5) as i8 as u8;
        code.extend([0x49, 0x75, back, 0xf4]); // dec ecx; jnz to the inc; hlt
        compare_at_every_alias(&code, u64::MAX);
    }
}

#[test]
fn a_store_through_another_mapping_changes_the_code() {
    let mut code = vec![0xe8, 0, 0, 0, 0, 0x5b]; // call $+5; pop ebx
    code.extend([0x81, 0xf3, 0, 0, 0x40, 0]); // xor ebx, 4 MiB: the mapping next to this one
    code.extend([0xfe, 0x43, 0x0d]); // inc byte [ebx+13], the immediate below
    code.extend([0x0f, 0xa2]); // cpuid, as another address needs a serializing instruction
    code.extend([0xb8, 0, 0, 0, 0]); // mov eax, 0
    code.extend(NOTE);
    code.push(0xf4);
    compare_at_every_alias(&code, u64::MAX);
}

#[test]
fn a_full_code_cache_forgets_code_in_every_mapping() {
    const ROUTINES: u32 = 1500;
    CODE_CACHE.with(|c| c.set(Some(512 << 10)));
    WARMUP.with(|w| w.set(Some(1)));
    let mut code = vec![0xe8, 0, 0, 0, 0, 0x5f]; // call $+5; pop edi
    code.extend([0x81, 0xc7, 0xfb, 0xff, 0x03, 0]); // add edi, 0x3fffb: this mapping of 0x41000
    code.push(0xbe); // mov esi, ROUTINES
    code.extend(ROUTINES.to_le_bytes());
    code.extend([0xff, 0xd7, 0x83, 0xc7, 0x40, 0x4e, 0x75, 0xf8]); // call edi; add edi, 64; dec esi; jnz to the call
    code.push(0xf4);
    code.resize(0x4_0000, 0x90);
    for i in 0..ROUTINES {
        let start = code.len();
        code.push(0x05); // add eax, imm32
        code.extend((i * 0x9e37 + 1).to_le_bytes());
        code.extend([0x31, 0xc3, 0xc1, 0xc3, 0x05]); // xor ebx, eax; rol ebx, 5
        code.extend([0xa8, 0x01, 0x74, 0x03, 0x83, 0xc3, 0x07]); // test al, 1; jz +3; add ebx, 7
        code.extend([0xa8, 0x02, 0x75, 0x03, 0x83, 0xf3, 0x55, 0xc3]); // test al, 2; jnz +3; xor ebx, 0x55; ret
        code.resize(start + 64, 0x90);
    }
    let stats = compare_at_every_alias(&code, u64::MAX);
    assert!(stats.cache_evictions >= 8, "the code fit into the cache, so nothing was tested: {stats:?}");
}
