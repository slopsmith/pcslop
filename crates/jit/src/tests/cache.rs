//! The code cache's ring of chunks, and which blocks get translated.

use super::*;

const ROUTINES: u32 = 1500;
const ROUTINES_AT: u32 = 0x4_0000;
const STEP: u32 = 64;

/// Routines that together need more code than `in_small_cache` has room for,
/// one at every `STEP` bytes.
fn routines() -> Vec<u8> {
    let mut code = Vec::new();
    for i in 0..ROUTINES {
        let start = code.len();
        code.push(0x05); // add eax, imm32
        code.extend((i * 0x9e37 + 1).to_le_bytes());
        code.extend([0x31, 0xc3]); // xor ebx, eax
        code.extend([0xc1, 0xc3, 0x05]); // rol ebx, 5
        code.extend([0xa8, 0x01, 0x74, 0x03, 0x83, 0xc3, 0x07]); // test al, 1; jz +3; add ebx, 7
        code.extend([0xa8, 0x02, 0x75, 0x03, 0x83, 0xf3, 0x55]); // test al, 2; jnz +3; xor ebx, 0x55
        code.push(0xc3); // ret
        code.resize(start + STEP as usize, 0x90);
    }
    code
}

/// Calls every routine, three times over, and stores EBX at EBP.
fn caller() -> Vec<u8> {
    let mut code = vec![0xb9, 3, 0, 0, 0]; // mov ecx, 3
    code.push(0xbf); // 5: mov edi, ROUTINES_AT
    code.extend(ROUTINES_AT.to_le_bytes());
    code.push(0xbe); // mov esi, ROUTINES
    code.extend(ROUTINES.to_le_bytes());
    code.extend([0xff, 0xd7]); // 15: call edi
    code.extend([0x81, 0xc7]); // add edi, STEP
    code.extend(STEP.to_le_bytes());
    code.extend([0x83, 0xee, 0x01, 0x75, 0xf3]); // sub esi, 1; jnz 15
    code.extend([0x83, 0xe9, 0x01, 0x75, 0xe4]); // sub ecx, 1; jnz 5
    code.extend([0x89, 0x5d, 0x00, 0xf4]); // mov [ebp], ebx; hlt
    code
}

/// Translates everything, even once the cache has been full.
fn in_small_cache(test: impl FnOnce()) {
    CODE_CACHE.with(|c| c.set(Some(512 << 10)));
    WARMUP.with(|w| w.set(Some(1)));
    test();
}

fn everything_three_times() -> (Cpu, FlatBus) {
    let mut bus = bus_with(0x1000, &caller());
    let routines = routines();
    bus.ram.as_mut_slice()[ROUTINES_AT as usize..][..routines.len()].copy_from_slice(&routines);
    let mut cpu = flat_cpu(0x1000, 0x8000);
    cpu.regs[5] = 0x9000;
    (cpu, bus)
}

fn run_everything_three_times() {
    let ((mut a, mut bus_a), (mut b, mut bus_b)) = (everything_three_times(), everything_three_times());
    run_interp(&mut a, &mut bus_a);
    let stats = run_jit(&mut b, &mut bus_b);
    assert_eq!(a.regs, b.regs);
    assert!(stats.cache_evictions >= 8, "the code fit into the cache, so nothing was tested: {stats:?}");
    assert_eq!(stats.cache_resets, 0, "a full cache must lose its oldest code only: {stats:?}");
}

#[test]
fn a_full_code_cache_makes_room_a_chunk_at_a_time() {
    in_small_cache(run_everything_three_times);
}

#[test]
fn dropping_a_code_cache_leaves_no_block_to_find() {
    let known = |j: &mut Jit| {
        let table = &j.mem.as_mut_slice()[layout::LOOKUP..layout::LOOKUP + layout::LOOKUP_ENTRIES * 16];
        table.chunks(16).filter(|e| e.iter().any(|&b| b != 0xff)).count()
    };
    let drops = |cpu: &mut Cpu, bus: &mut FlatBus, blocks: std::ops::Range<usize>| {
        run_jit_with(cpu, bus, |_| {}, |j| {
            assert!(blocks.contains(&j.blocks.len()), "{} blocks", j.blocks.len());
            assert!(known(j) > 0);
            j.reset_code_cache();
            assert_eq!(known(j), 0);
        });
    };
    let (mut cpu, mut bus) = everything_three_times();
    drops(&mut cpu, &mut bus, 1024..usize::MAX);
    let (mut cpu, mut bus) = (flat_cpu(0x1000, 0x8000), bus_with(0x1000, &[0xeb, 0x00, 0xf4])); // jmp +0; hlt
    drops(&mut cpu, &mut bus, 1..1024);
    let (mut cpu, mut bus) = long::machine(&[0xeb, 0x00, 0xf4]);
    drops(&mut cpu, &mut bus, 1..1024);
}

#[test]
fn what_was_noted_about_evicted_code_goes_with_it() {
    let known = |j: &mut Jit| {
        let sites = &j.mem.as_mut_slice()[layout::FAULT_SITES..layout::FAULT_SITES_END];
        sites.chunks(crate::state::site::BYTES).filter(|s| s.iter().any(|&b| b != 0xff)).count()
    };
    let key = block_key(ROUTINES_AT, ROUTINES_AT, false);
    let (mut cpu, mut bus) = everything_three_times();
    in_small_cache(|| {
        let mut left = None;
        let fault = |j: &mut Jit| {
            let at = j.space.va(j.cache.current().start + 0x40);
            let e = interp::Exception { vector: interp::vector::PF, error: Some(4) };
            j.note_fault_site(at, 0x1234, false, e);
            j.tier2_tried.insert(key);
            assert_eq!(known(j), 1);
        };
        let stats = run_jit_with(&mut cpu, &mut bus, fault, |j| left = Some((known(j), j.tier2_tried.contains(&key))));
        assert!(stats.cache_evictions >= 8);
        assert_eq!(left, Some((0, false)), "other code there would report the old EIP, or the block would stay in tier 1");
    });
}

#[test]
fn a_full_code_cache_makes_room_in_48_bit_space() {
    in_small_cache(|| in_full48(run_everything_three_times));
}

#[test]
fn a_full_code_cache_makes_room_with_tier_2() {
    in_small_cache(|| in_tier2(run_everything_three_times));
}

#[test]
fn a_full_code_cache_makes_room_in_long_mode() {
    let code: Vec<u8> = [0x48, 0xbf] // mov rdi, HIGH + ROUTINES_AT
        .into_iter()
        .chain((long::HIGH + ROUTINES_AT as u64).to_le_bytes())
        .chain([0xb9, 3, 0, 0, 0]) // mov ecx, 3
        .chain([0x48, 0x89, 0xfa]) // 15: mov rdx, rdi
        .chain([0xbe])
        .chain(ROUTINES.to_le_bytes()) // mov esi, ROUTINES
        .chain([0xff, 0xd2]) // 23: call rdx
        .chain([0x48, 0x83, 0xc2, STEP as u8]) // add rdx, STEP
        .chain([0x83, 0xee, 0x01, 0x75, 0xf5]) // sub esi, 1; jnz 23
        .chain([0x83, 0xe9, 0x01, 0x75, 0xe8, 0xf4]) // sub ecx, 1; jnz 15; hlt
        .collect();
    in_small_cache(|| {
        let (_, stats, ..) = long::both(|| {
            let (cpu, mut bus) = long::machine(&code);
            let routines = routines();
            bus.ram.as_mut_slice()[ROUTINES_AT as usize..][..routines.len()].copy_from_slice(&routines);
            (cpu, bus)
        });
        assert!(stats.cache_evictions >= 8, "the code fit into the cache, so nothing was tested: {stats:?}");
        // Going into long mode is the one time everything goes.
        assert_eq!(stats.cache_resets, 1, "{stats:?}");
    });
}

#[test]
fn each_of_several_cpus_makes_room_in_its_own_code_cache() {
    let cpu = |n: u32| {
        let mut c = flat_cpu(0x1000, 0x8000 + n * 0x1000);
        c.regs[5] = (0xb000 + 0x100 * n) as u64;
        c
    };
    let (code, routines) = (caller(), routines());
    let mut alone = cpu(0);
    let mut bus = bus_with(0x1000, &code);
    bus.ram.as_mut_slice()[ROUTINES_AT as usize..][..routines.len()].copy_from_slice(&routines);
    run_interp(&mut alone, &mut bus);
    in_small_cache(|| {
        let ram = run_together(&[(0x1000, &code), (ROUTINES_AT, &routines)], vec![cpu(0), cpu(1)]);
        assert_eq!([word(&ram, 0xb000), word(&ram, 0xb100)], [alone.regs[3] as u32; 2]);
    });
}

fn far(test: fn()) {
    CODE_CACHE.with(|c| c.set(Some(256 << 20)));
    FAR_CODE.with(|f| f.set(true));
    test();
}

#[test]
fn code_out_of_reach_of_the_runtime_gets_there_in_long_mode() {
    far(long::system_calls_and_swapgs_stay_in_translated_code);
    far(long::returns_to_user_code_through_iretq_stay_in_translated_code);
    far(long::invlpg_makes_a_changed_page_table_entry_count_for_data_and_code);
    far(long::a_new_cr3_replaces_all_pages_but_global_ones);
}

#[test]
fn code_out_of_reach_of_the_runtime_gets_there() {
    far(random_mmx_programs_match_the_interpreter);
    far(protected_mode_segment_loads_and_far_transfers_stay_in_the_vm);
    far(x87_loops_keep_values_in_registers_and_check_the_stack_on_entry);
    far(random_calls_match_the_interpreter);
}

#[test]
fn code_out_of_reach_of_the_runtime_gets_there_in_48_bit_space() {
    in_full48(|| {
        far(random_mmx_programs_match_the_interpreter);
        far(protected_mode_segment_loads_and_far_transfers_stay_in_the_vm);
    });
}

#[test]
fn blocks_too_far_apart_for_a_branch_still_find_each_other() {
    let mut code = vec![0xb9, 0xe8, 0x03, 0, 0]; // mov ecx, 1000
    code.extend([0xeb, 0x00, 0x40, 0xeb, 0x00, 0x43, 0x49, 0x75, 0xf7, 0xf4]); // 5: jmp; inc eax; jmp; inc ebx; dec ecx; jnz 5; hlt
    CODE_CACHE.with(|c| c.set(Some(256 << 20)));
    let mut cpu = flat_cpu(0x1000, 0x8000);
    let mut bus = bus_with(0x1000, &code);
    let mut ends = Vec::new();
    run_jit_with(
        &mut cpu,
        &mut bus,
        |j| {
            // Room for one block at the end of the ring; the next goes to its start.
            while j.cache.current().end < j.cache.end() {
                j.cache.advance();
            }
            j.open_chunk();
            let left = j.cache.current().end - j.cache.next();
            j.cache.take(left - crate::BLOCK_BYTES);
        },
        |j| ends = j.blocks.values().map(|b| b.site.at()).collect(),
    );
    assert_eq!((cpu.regs[0], cpu.regs[3]), (1000, 1000));
    let apart = ends.iter().max().unwrap() - ends.iter().min().unwrap();
    assert!(apart > crate::BRANCH_REACH, "the blocks are close together, so nothing was tested");
}

#[test]
fn code_that_runs_once_is_interpreted_and_a_loop_is_translated() {
    let mut code = Vec::new();
    for _ in 0..50 {
        code.extend([0xe8, 0, 0, 0, 0, 0x58]); // call next; pop eax
    }
    code.extend([0xb9, 0xe8, 0x03, 0, 0]); // mov ecx, 1000
    code.extend([0x43, 0x49, 0x75, 0xfc, 0xf4]); // inc ebx; dec ecx; jnz -4; hlt
    WARMUP.with(|w| w.set(Some(3)));
    let stats = compare(&code, |_| {});
    assert_eq!((stats.blocks, stats.translated_insns), (1, 3), "only the loop is worth translating: {stats:?}");
}

#[test]
fn only_a_full_code_cache_leaves_new_code_to_the_interpreter() {
    let cold = || {
        let (mut cpu, mut bus) = everything_three_times();
        run_jit(&mut cpu, &mut bus).cold_blocks
    };
    assert_eq!(cold(), 0);
    CODE_CACHE.with(|c| c.set(Some(512 << 10)));
    assert_ne!(cold(), 0);
}

#[test]
fn a_kick_gets_a_cold_jump_to_itself_out_of_the_interpreter() {
    let code = [0xeb, 0xfe]; // jmp $
    let (mut cpu, mut bus) = apic_setup(&code);
    let _vm = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut jit = unsafe { Jit::new(bus.flat.ram.as_ptr(), RAM).unwrap() };
    jit.warmup = Some(u8::MAX);
    let kicker = jit.kicker();
    let kick = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        kicker.kick();
    });
    let exit = jit.run(&mut cpu, &mut bus).unwrap();
    kick.join().unwrap();
    assert!(matches!(exit, RunExit::Kicked), "{exit:?}");
}

#[test]
fn an_smi_that_cold_code_sends_itself_comes_at_once() {
    let code = [
        0xa3, 0x00, 0x03, 0xe0, 0xfe, // mov [0xfee00300], eax
        0xeb, 0x00, // jmp to the next instruction
        0x43, // inc ebx
        0xf4, // hlt
    ];
    let (mut cpu, mut bus) = apic_setup(&code);
    let ebx = cpu.regs[3];
    let _vm = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut jit = unsafe { Jit::new(bus.flat.ram.as_ptr(), RAM).unwrap() };
    jit.warmup = Some(2);
    let exit = jit.run(&mut cpu, &mut bus).unwrap();
    assert!(matches!(exit, RunExit::Kicked), "{exit:?}");
    assert_eq!(cpu.regs[3], ebx);
}

#[test]
fn random_programs_match_the_interpreter_while_they_warm_up() {
    WARMUP.with(|w| w.set(Some(3)));
    random_programs_with_forward_branches_match_the_interpreter();
    random_calls_match_the_interpreter();
    long::returns_to_user_code_through_iretq_stay_in_translated_code();
}

#[test]
fn copies_of_a_page_that_take_turns_each_keep_their_blocks() {
    let mut code = vec![0xb9, 50, 0, 0, 0]; // mov ecx, 50
    code.extend([0x81, 0x35, 0x14, 0x10, 0x01, 0x00, 0, 0x30, 0, 0]); // 5: xor dword [0x11014], 0x3000: PTE of 0x5000
    code.extend([0x0f, 0x01, 0x3d, 0x00, 0x50, 0, 0]); // invlpg [0x5000]
    let rel = 0x5000u32 - (0x1000 + code.len() as u32 + 5);
    code.push(0xe8);
    code.extend(rel.to_le_bytes()); // call 0x5000
    code.extend([0x49, 0x75, 0xe7, 0xf4]); // dec ecx; jnz 5; hlt
    let mut cpu = flat_cpu(0x1000, 0x8000);
    let mut bus = bus_with(0x1000, &code);
    paged(&mut cpu, &mut bus, false);
    for at in [0x5000, 0x6000] {
        bus.ram.as_mut_slice()[at..at + 4].copy_from_slice(&[0x83, 0xc3, 0x03, 0xc3]); // add ebx, 3; ret
    }
    let stats = run_jit(&mut cpu, &mut bus);
    assert_eq!(cpu.regs[3], 150);
    assert!(stats.revived_blocks <= 4, "the blocks keep moving between the copies: {stats:?}");
}
