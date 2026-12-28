//! A program and a kernel with their own address spaces, as in 32-bit Mac OS X:
//! each system call loads CR3 twice.

use super::*;
use x86::cpu::{DescriptorTable, attr, cr4};

const GDT: usize = 0x4000;
const LDT: usize = 0x4800;
const IDT: usize = 0x5000;
const USER: u32 = 0x1000;
const KERNEL: u32 = 0x2000;
/// PDPT, directory and the page table each address space has for itself.
const USER_TABLES: usize = 0x10000;
const KERNEL_TABLES: usize = 0x14000;
const OWN_TABLE: usize = 0x2000 + 0x4000;
/// Where that table's 2 MiB are, and what they map.
const OWN: u32 = 0x40_0000;
const USER_RAM: u32 = 0x20_0000;
const KERNEL_RAM: u32 = 0x10_0000;

const FLAT_CODE: u64 = 0x00cf_9b00_0000_ffff;
const FLAT_DATA: u64 = 0x00cf_9300_0000_ffff;
const USER_CODE: u64 = 0x00cf_fb00_0000_ffff;
const USER_DATA: u64 = 0x00cf_f300_0000_ffff;

fn table(root: usize) -> usize {
    root + OWN_TABLE
}

/// Runs `user` at CPL 3 with `KERNEL` as the target of SYSENTER. Both address
/// spaces have the first 4 MiB of RAM, and `OWN` for themselves.
fn machine(user: &[u8], kernel: &[u8]) -> (Cpu, FlatBus) {
    let mut cpu = flat_cpu(USER, 0x8000);
    let mut bus = bus_with(USER, user);
    paged_pae(&mut cpu, &mut bus, false);
    let mem = bus.ram.as_mut_slice();
    mem[KERNEL as usize..KERNEL as usize + kernel.len()].copy_from_slice(kernel);
    let mut put = |at: usize, v: u64| mem[at..at + 8].copy_from_slice(&v.to_le_bytes());
    for (i, d) in [FLAT_CODE, FLAT_DATA, USER_CODE, USER_DATA].into_iter().enumerate() {
        put(LDT + 8 * i, d);
    }
    for (i, d) in [0, FLAT_CODE, FLAT_DATA].into_iter().enumerate() {
        put(GDT + 8 * i, d);
    }
    put(KERNEL_TABLES, KERNEL_TABLES as u64 + 0x1001);
    for (root, ram) in [(USER_TABLES, USER_RAM), (KERNEL_TABLES, KERNEL_RAM)] {
        put(root + 0x1000, 0x12007);
        put(root + 0x1008, 0x13007);
        put(root + 0x1010, table(root) as u64 | 7);
        for i in 0..512 {
            put(table(root) + 8 * i, (ram + ((i as u32) << 12)) as u64 | 7);
        }
    }
    cpu.cr4 |= cr4::PGE;
    cpu.gdtr = DescriptorTable { base: GDT as u64, limit: 0x17 };
    cpu.ldtr = Segment { selector: 0x18, attr: attr::P | 2, base: LDT as u64, limit: 0x1f };
    cpu.idtr = DescriptorTable { base: IDT as u64, limit: 0x7ff };
    (cpu.sysenter_cs, cpu.sysenter_esp, cpu.sysenter_eip) = (7, 0x9000, KERNEL);
    for s in 0..6 {
        cpu.segs[s].selector = if s == CS { 0x17 } else { 0x1f };
        cpu.segs[s].attr |= 3 << 5;
    }
    (cpu, bus)
}

/// Adds one word of each of the first `pages` pages of `OWN` to EAX, from the last on.
fn touch(pages: u32) -> Vec<u8> {
    let mut code = vec![0xbe]; // mov esi, pages << 12
    code.extend((pages << 12).to_le_bytes());
    code.extend([0x03, 0x86]); // add eax, [esi + OWN - 0x1000 + 0x40]
    code.extend((OWN - 0x1000 + 0x40).to_le_bytes());
    code.extend([0x81, 0xee, 0, 0x10, 0, 0, 0x75, 0xf2]); // sub esi, 0x1000; jnz
    code
}

/// `EBX` system calls, which run `kernel` in the kernel's address space.
fn system_calls(user: &[u8], kernel: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut u = user.to_vec();
    u.extend([0x89, 0xe1, 0xba]); // mov ecx, esp; mov edx, the end of SYSENTER
    let back = USER + u.len() as u32 + 4 + 2;
    u.extend(back.to_le_bytes());
    u.extend([0x0f, 0x34]); // sysenter
    u.extend([0x4b, 0x0f, 0x85]); // dec ebx; jnz the start
    u.extend((-(u.len() as i32 + 4)).to_le_bytes());
    u.extend([0x31, 0xd2, 0x0f, 0x34]); // xor edx, edx; sysenter
    let mut k = vec![0x85, 0xd2, 0x75, 0x01, 0xf4]; // test edx, edx; jnz; hlt
    k.extend([0x1e, 0x06, 0x0f, 0xa0, 0x0f, 0xa8, 0x52, 0x51]); // push ds, es, fs, gs, edx, ecx
    k.extend([0x0f, 0x20, 0xdf, 0xb8]); // mov edi, cr3; mov eax, KERNEL_TABLES
    k.extend((KERNEL_TABLES as u32).to_le_bytes());
    k.extend([0x0f, 0x22, 0xd8]); // mov cr3, eax
    k.extend([0x8c, 0xd1, 0x8e, 0xd9, 0x8e, 0xe1, 0x8e, 0xc1]); // mov ecx, ss; mov ds, fs, es from ecx
    k.extend(kernel);
    k.extend([0x0f, 0x22, 0xdf]); // mov cr3, edi
    k.extend([0x59, 0x5a, 0x0f, 0xa9, 0x0f, 0xa1, 0x07, 0x1f]); // pop ecx, edx, gs, fs, es, ds
    k.extend([0x0f, 0x35]); // sysexit
    (u, k)
}

/// Prints the time of a system call by the pages each side touches:
/// `cargo test --release -p jit time_of_system_calls -- --ignored --nocapture`.
#[test]
#[ignore]
fn time_of_system_calls() {
    let _vm = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for pages in [1, 8, 32, 64, 128, 256] {
        let (user, kernel) = system_calls(&touch(pages), &touch(pages));
        let calls = 4_000_000 / (pages + 16);
        let mut times = Vec::new();
        let mut stats = String::new();
        for _ in 0..3 {
            let (mut cpu, mut bus) = machine(&user, &kernel);
            cpu.regs[3] = calls.into();
            let mut jit = unsafe { Jit::new(bus.ram.as_ptr(), RAM).unwrap() };
            jit.vm_fill = true;
            let start = std::time::Instant::now();
            while !cpu.halted {
                jit.run(&mut cpu, &mut bus).unwrap();
            }
            times.push(start.elapsed().as_nanos() as u64 / calls as u64);
            let s = jit.stats;
            stats = format!("{:.1} fills, {:.3} exits", s.vm_fills as f64 / calls as f64, (s.interp_exits + s.miss_exits) as f64 / calls as f64);
        }
        eprintln!("{pages:4} pages on each side: {:6} ns a call, {stats}", times.iter().min().unwrap());
    }
}

/// Runs `calls` system calls both ways and compares all of the machine.
fn compare_calls(user: &[u8], kernel: &[u8], calls: u32, setup: impl Fn(&mut Cpu, &mut FlatBus)) -> (Stats, Cpu) {
    let (user, kernel) = system_calls(user, kernel);
    let ((mut a, mut bus_a), (mut b, mut bus_b)) = (machine(&user, &kernel), machine(&user, &kernel));
    for (cpu, bus) in [(&mut a, &mut bus_a), (&mut b, &mut bus_b)] {
        cpu.regs[3] = calls.into();
        setup(cpu, bus);
    }
    run_interp(&mut a, &mut bus_a);
    let stats = run_jit(&mut b, &mut bus_b);
    assert_eq!((a.regs, a.eip, a.cr2, a.cr3, a.segs), (b.regs, b.eip, b.cr2, b.cr3, b.segs));
    same_ram(&bus_a, &bus_b);
    (stats, a)
}

fn same_ram(a: &FlatBus, b: &FlatBus) {
    let (a, b) = (a.ram.as_slice(), b.ram.as_slice());
    if let Some(at) = (0..RAM).find(|&i| a[i] != b[i]) {
        panic!("memory differs at {at:#x}: {:#04x} and {:#04x}", a[at], b[at]);
    }
}

fn fill_ram(bus: &mut FlatBus) {
    for i in (USER_RAM as usize..RAM).chain(KERNEL_RAM as usize..USER_RAM as usize).step_by(64) {
        bus.ram.as_mut_slice()[i] = (i >> 6) as u8 ^ (i >> 12) as u8;
    }
}

/// `xor dword [at], value`
fn xor_mem(at: u32, value: u32) -> Vec<u8> {
    [&[0x81, 0x35][..], &at.to_le_bytes(), &value.to_le_bytes()].concat()
}

#[test]
fn pages_of_both_address_spaces_stay_mapped_across_system_calls() {
    let (stats, _) = compare_calls(&touch(40), &touch(40), 300, |_, bus| fill_ram(bus));
    assert!(stats.interp_exits <= 3, "{stats:?}");
    assert!(stats.vm_fills < 1000, "the pages were filled again and again: {stats:?}");
    assert!(stats.leaves_kept > 300 * 80, "{stats:?}");
}

#[test]
fn a_page_table_changed_while_another_address_space_runs_counts_on_the_way_back() {
    let pte = |page: usize| (table(USER_TABLES) + 8 * page) as u32;
    let changes: [(&str, Vec<u8>); 6] = [
        ("another page", xor_mem(pte(3), 0x4_0000)),
        ("accessed bit", [xor_mem(pte(3), 0x20), xor_mem(pte(5), 0x60)].concat()),
        ("read-only and back", [xor_mem(pte(3), 2), xor_mem(pte(3), 2)].concat()),
        ("another table", xor_mem(USER_TABLES as u32 + 0x1010, (table(USER_TABLES) ^ table(KERNEL_TABLES)) as u32)),
        ("another directory", xor_mem(USER_TABLES as u32, (USER_TABLES ^ KERNEL_TABLES) as u32)),
        ("the kernel's own page", [xor_mem((table(KERNEL_TABLES) + 24) as u32, 0x4_0000), vec![0x0f, 0x20, 0xd8, 0x0f, 0x22, 0xd8]].concat()),
    ];
    for (what, change) in changes {
        let kernel = [touch(6), change, touch(6)].concat();
        eprintln!("{what}");
        let (stats, _) = compare_calls(&[touch(8), xor_mem(OWN + 0x3080, 0x1234)].concat(), &kernel, 100, |_, bus| fill_ram(bus));
        assert!(stats.vm_cr3_switches >= 190, "{what}: {stats:?}");
    }
}

#[test]
fn code_of_an_address_space_follows_its_page_table() {
    // `OWN` + 0x2000 has a function in both pages that it can map.
    let call = |at: u32| [&[0xbf][..], &at.to_le_bytes(), &[0xff, 0xd7]].concat(); // mov edi, at; call edi
    let setup = |_: &mut Cpu, bus: &mut FlatBus| {
        for (ram, add) in [(USER_RAM, 1), (USER_RAM + 0x4_0000, 3), (KERNEL_RAM, 5), (KERNEL_RAM + 0x4_0000, 7)] {
            bus.ram.as_mut_slice()[ram as usize + 0x2000..][..4].copy_from_slice(&[0x83, 0xc5, add, 0xc3]); // add ebp, add; ret
        }
    };
    let user = call(OWN + 0x2000);
    let change = xor_mem((table(USER_TABLES) + 16) as u32, 0x4_0000);
    for kernel in [[touch(1), change.clone()].concat(), change] {
        let (_, cpu) = compare_calls(&user, &kernel, 100, setup);
        assert_eq!(cpu.regs[5], 50 * (1 + 3));
    }
}

#[test]
fn a_page_that_became_code_elsewhere_is_no_longer_writable() {
    // The program writes the kernel's function, which it has mapped as data.
    let shared = KERNEL_RAM as usize + 0x2000;
    let user = [vec![0x88, 0x1d], (OWN + 0x7002).to_le_bytes().to_vec(), touch(3)].concat(); // mov [the operand], bl
    let kernel = [&[0x51, 0xb8][..], &(OWN + 0x2000).to_le_bytes(), &[0xff, 0xd0, 0x59]].concat(); // push ecx; mov eax; call eax; pop ecx
    let (stats, cpu) = compare_calls(&user, &kernel, 100, |_, bus| {
        let mem = bus.ram.as_mut_slice();
        mem[shared..shared + 4].copy_from_slice(&[0x83, 0xc5, 0, 0xc3]); // add ebp, 0; ret
        let pte = table(USER_TABLES) + 7 * 8;
        mem[pte..pte + 8].copy_from_slice(&(shared as u64 | 7).to_le_bytes());
    });
    assert_eq!(cpu.regs[5], (1..=100).sum::<u64>(), "{stats:?}");
}

#[test]
fn one_write_to_a_page_that_became_code_elsewhere_counts() {
    // The program writes to the page before the kernel has run its function,
    // and changes the function's operand much later.
    let shared = KERNEL_RAM as usize + 0x2000;
    let write = |at: u32, ebx: u8| [&[0x83, 0xfb, ebx, 0x75, 6, 0x88, 0x1d][..], &(OWN + 0x7000 + at).to_le_bytes()].concat(); // cmp ebx; jne; mov [at], bl
    let user = [touch(3), write(0x800, 100), write(2, 50)].concat();
    let kernel = [&[0x51, 0xb8][..], &(OWN + 0x2000).to_le_bytes(), &[0xff, 0xd0, 0x59]].concat(); // push ecx; mov eax; call eax; pop ecx
    let (stats, cpu) = compare_calls(&user, &kernel, 100, |_, bus| {
        let mem = bus.ram.as_mut_slice();
        mem[shared..shared + 4].copy_from_slice(&[0x83, 0xc5, 1, 0xc3]); // add ebp, 1; ret
        let pte = table(USER_TABLES) + 7 * 8;
        mem[pte..pte + 8].copy_from_slice(&(shared as u64 | 7).to_le_bytes());
    });
    assert_eq!(cpu.regs[5], 50 + 50 * 50, "{stats:?}");
}

#[test]
fn more_address_spaces_than_there_is_room_for() {
    // 12 directories, each with another page at `OWN`.
    let mut code = vec![0xb9, 40, 0, 0, 0]; // mov ecx, 40
    let top = code.len();
    for i in 0..12u32 {
        code.push(0xb8); // mov eax, the PDPT
        code.extend((0x2_0000 + i * 0x4000).to_le_bytes());
        code.extend([0x0f, 0x22, 0xd8, 0x03, 0x1d]); // mov cr3, eax; add ebx, [OWN]
        code.extend(OWN.to_le_bytes());
        code.extend([0xff, 0x05]); // inc dword [OWN]
        code.extend(OWN.to_le_bytes());
        // Reads the code's page, too: going on in a block marks no entry as accessed.
        code.extend([0x03, 0x15, 0, 0x10, 0, 0]); // add edx, [0x1000]
    }
    code.extend([0x49, 0x0f, 0x85]); // dec ecx; jnz top
    code.extend((top as i32 - (code.len() as i32 + 4)).to_le_bytes());
    code.push(0xf4);
    let make = || {
        let mut cpu = flat_cpu(0x1000, 0x8000);
        let mut bus = bus_with(0x1000, &code);
        paged_pae(&mut cpu, &mut bus, false);
        cpu.cr4 |= cr4::PGE;
        let mut put = |at: usize, v: u64| bus.ram.as_mut_slice()[at..at + 8].copy_from_slice(&v.to_le_bytes());
        for i in 0..12u64 {
            let root = 0x2_0000 + i * 0x4000;
            put(root as usize, (root + 0x1000) | 1);
            put(root as usize + 0x1000, 0x12007);
            put(root as usize + 0x1008, 0x13007);
            put(root as usize + 0x1010, (root + 0x2000) | 7);
            put(root as usize + 0x2000, (0x10_0000 + (i << 12)) | 7);
            put(0x10_0000 + (i << 12) as usize, i * 100);
        }
        (cpu, bus)
    };
    let ((mut a, mut bus_a), (mut b, mut bus_b)) = (make(), make());
    run_interp(&mut a, &mut bus_a);
    let stats = run_jit(&mut b, &mut bus_b);
    assert_eq!((a.regs, a.eip), (b.regs, b.eip));
    same_ram(&bus_a, &bus_b);
    assert!(stats.vm_cr3_switches >= 470, "{stats:?}");
}

/// Kicks the vCPU of `jit` without pause while `f` runs.
fn kicked(jit: &mut Jit, f: impl FnOnce(&mut Jit)) {
    let (kicker, running) = (jit.kicker(), std::sync::Arc::new(()));
    let done = std::sync::Arc::downgrade(&running);
    let thread = std::thread::spawn(move || {
        while done.strong_count() != 0 {
            kicker.kick();
            std::thread::sleep(std::time::Duration::from_micros(2));
        }
    });
    f(jit);
    drop(running);
    thread.join().unwrap();
}

#[test]
fn kicks_during_system_calls_change_nothing() {
    let _vm = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let change = xor_mem((table(USER_TABLES) + 24) as u32, 0x4_0000);
    let busy = system_calls(&[touch(8), xor_mem(OWN + 0x3080, 0x1234)].concat(), &[touch(6), change].concat());
    for ((user, kernel), calls) in [(system_calls(&[], &[]), 2_000_000), (busy, 200_000)] {
        let [a, b] = [false, true].map(|kick| {
            let (mut cpu, mut bus) = machine(&user, &kernel);
            fill_ram(&mut bus);
            cpu.regs[3] = calls;
            let mut jit = unsafe { Jit::new(bus.ram.as_ptr(), RAM).unwrap() };
            jit.vm_fill = true;
            let mut run = |jit: &mut Jit| {
                while !cpu.halted {
                    jit.run(&mut cpu, &mut bus).unwrap();
                    assert_eq!(cpu.segs[SS].dpl() as u16, cpu.segs[CS].selector & 3, "eip {:#x}", cpu.eip);
                }
            };
            if kick { kicked(&mut jit, run) } else { run(&mut jit) }
            (cpu, bus)
        });
        assert_eq!((a.0.regs, a.0.eip, a.0.cr3), (b.0.regs, b.0.eip, b.0.cr3));
        same_ram(&a.1, &b.1);
    }
}

/// Random kernel code that edits the page tables of ten address spaces and
/// switches between them, with INVLPG wherever x86 asks for it.
struct Edits {
    code: Vec<u8>,
    random: u64,
    pae: bool,
    current: u32,
}

/// Tables of an address space: the directories and two sets of page tables.
const EDIT_TABLES: u32 = 0x10_0000;
const EDIT_SPACE: u32 = 0xc000;
/// 8 MiB of linear addresses whose pages get edited, and their data.
const EDITED: u32 = 0x40_0000;
const EDIT_DATA: u32 = 0x20_0000;
/// Which pages of 2 MiB get used.
const EDIT_PAGES: [u32; 6] = [0, 1, 63, 64, 300, 511];

impl Edits {
    fn below(&mut self, n: u32) -> u32 {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        ((self.random >> 32) % n as u64) as u32
    }

    fn page(&mut self) -> u32 {
        EDITED + (self.below(4) << 21) + (EDIT_PAGES[self.below(6) as usize] << 12)
    }

    fn data(&mut self) -> u32 {
        EDIT_DATA + (self.below(64) << 12)
    }

    fn root(space: u32) -> u32 {
        EDIT_TABLES + space * EDIT_SPACE
    }

    fn pde_at(&self, space: u32, lin: u32) -> u32 {
        if self.pae { Self::root(space) + 0x1000 + (lin >> 21) * 8 } else { Self::root(space) + (lin >> 22) * 4 }
    }

    /// The page table of set 0 or 1 for `lin`.
    fn table(&self, space: u32, set: u32, lin: u32) -> u32 {
        let i = if self.pae { (lin - EDITED) >> 21 } else { (lin - EDITED) >> 22 };
        Self::root(space) + 0x2000 + ((set * 4 + i) << 12)
    }

    fn pte_at(&self, space: u32, set: u32, lin: u32) -> u32 {
        let (bits, size) = if self.pae { (0x1ff, 8) } else { (0x3ff, 4) };
        self.table(space, set, lin) + (lin >> 12 & bits) * size
    }

    fn set(&mut self, at: u32, value: u32) {
        self.code.extend([0xc7, 0x05]); // mov dword [at], value
        self.code.extend(at.to_le_bytes());
        self.code.extend(value.to_le_bytes());
    }

    fn invlpg(&mut self, lin: u32) {
        self.code.extend([0x0f, 0x01, 0x3d]);
        self.code.extend(lin.to_le_bytes());
    }

    fn enter(&mut self, space: u32) {
        self.current = space;
        self.code.push(0xb8); // mov eax, the root
        self.code.extend(Self::root(space).to_le_bytes());
        self.code.extend([0x0f, 0x22, 0xd8]); // mov cr3, eax
    }

    fn touch(&mut self) {
        let at = self.page() + self.below(1023) * 4;
        if self.below(3) == 0 {
            self.code.extend([0x81, 0x35]); // xor dword [at], imm
            self.code.extend(at.to_le_bytes());
            let v = self.below(u32::MAX);
            self.code.extend(v.to_le_bytes());
        } else {
            self.code.extend([0x69, 0xdb, 3, 1, 0, 0, 0x03, 0x1d]); // imul ebx, ebx, 0x103; add ebx, [at]
            self.code.extend(at.to_le_bytes());
        }
    }

    /// A present entry, accessed and dirty or not. Without CR0.WP the kernel
    /// may write in either case.
    fn entry(&mut self, phys: u32) -> u32 {
        phys | 1 | self.below(2) << 1 | self.below(4) << 5
    }

    /// Changes a page or a directory entry of `space`; returns the pages that need INVLPG.
    fn edit(&mut self, space: u32) -> Vec<u32> {
        let lin = self.page();
        if self.below(3) != 0 {
            for set in 0..2 {
                let phys = self.data();
                let entry = self.entry(phys);
                self.set(self.pte_at(space, set, lin), entry);
            }
            return vec![lin];
        }
        let set = self.below(2);
        let large = self.pae && self.below(3) == 0;
        let entry = if large { self.entry(EDIT_DATA) | 0x80 } else { self.table(space, set, lin) | 7 | self.below(2) << 5 };
        self.set(self.pde_at(space, lin), entry);
        let (first, regions) = if self.pae { (lin >> 21, 1) } else { (lin >> 22 << 1, 2) };
        (0..regions).flat_map(|r| EDIT_PAGES.map(|p| ((first + r) << 21) + (p << 12))).collect()
    }

    fn step(&mut self) {
        match self.below(10) {
            0 | 1 => {
                let to = self.below(10);
                self.enter(to);
            }
            2 => {
                let other = (self.current + 1 + self.below(9)) % 10;
                self.edit(other);
            }
            3 => {
                self.edit(self.current);
                self.enter(self.current);
            }
            4 => {
                for page in self.edit(self.current) {
                    self.invlpg(page);
                }
            }
            _ => self.touch(),
        }
    }

    /// The machine: RAM identity-mapped with global pages or without, and the
    /// edited 8 MiB with a page of data for each.
    fn machine(&self, global: bool) -> (Cpu, FlatBus) {
        let mut cpu = flat_cpu(0x1000, 0x8000);
        let mut bus = bus_with(0x1000, &self.code);
        let mem = bus.ram.as_mut_slice();
        let mut put = |at: u32, v: u32| mem[at as usize..at as usize + 4].copy_from_slice(&v.to_le_bytes());
        let g = if global { 0x100 } else { 0 };
        let size = if self.pae { 8 } else { 4 };
        for i in 0..1024 {
            put(0xe_0000 + i * size, i << 12 | 0x67 | g);
        }
        for space in 0..10 {
            if self.pae {
                put(Self::root(space), Self::root(space) + 0x1001);
                put(self.pde_at(space, 0x20_0000), 0xe_1067);
            }
            put(self.pde_at(space, 0), 0xe_0067);
            for lin in (EDITED..EDITED + 0x80_0000).step_by(0x1000) {
                put(self.pde_at(space, lin), self.table(space, 0, lin) | 7);
                for set in 0..2 {
                    put(self.pte_at(space, set, lin), (EDIT_DATA + ((lin >> 12) + space * 5 + set * 3) % 512 * 0x1000) | 7);
                }
            }
        }
        for i in 0..0x8_0000 {
            put(EDIT_DATA + i * 4, i.wrapping_mul(0x9e37_79b9));
        }
        cpu.model = x86::cpuid::Model::Core2;
        cpu.cr3 = Self::root(0).into();
        cpu.cr4 |= cr4::PGE | if self.pae { cr4::PAE } else { cr4::PSE };
        cpu.cr0 |= x86::cpu::cr0::PG;
        (cpu, bus)
    }
}

#[test]
fn random_page_table_edits_across_address_spaces_match_the_interpreter() {
    for seed in 1..=60u64 {
        let mut e = Edits { code: vec![0xb9, 12, 0, 0, 0], random: seed.wrapping_mul(0x9e37_79b9_7f4a_7c15), pae: seed % 3 != 0, current: 0 }; // mov ecx, 12
        let top = e.code.len();
        e.enter(0);
        while e.code.len() < 0x5000 {
            e.step();
        }
        e.code.extend([0x49, 0x0f, 0x85]); // dec ecx; jnz top
        e.code.extend((top as i32 - (e.code.len() as i32 + 4)).to_le_bytes());
        e.code.push(0xf4);
        let ((mut a, mut bus_a), (mut b, mut bus_b)) = (e.machine(seed % 2 == 0), e.machine(seed % 2 == 0));
        run_interp(&mut a, &mut bus_a);
        let stats = run_jit(&mut b, &mut bus_b);
        assert_eq!((a.regs, a.eip), (b.regs, b.eip), "seed {seed}: {stats:?}");
        same_ram(&bus_a, &bus_b);
        assert!(stats.vm_cr3_switches > 1000, "seed {seed}: {stats:?}");
    }
}

#[test]
fn more_large_areas_than_there_are_tables_for() {
    // Reads a page in each 2 MiB of 4 GiB, in two address spaces by turns.
    let code = [
        0xbd, 6, 0, 0, 0, // mov ebp, 6
        0x31, 0xf6, // xor esi, esi
        0x03, 0x1e, // add ebx, [esi]
        0x81, 0xc6, 0, 0, 0x20, 0, // add esi, 0x20_0000
        0x75, 0xf6, // jnz to the add
        0x0f, 0x22, 0xd8, // mov cr3, eax
        0x91, // xchg eax, ecx
        0x4d, 0x75, 0xed, // dec ebp; jnz to the xor
        0xf4,
    ];
    let make = || {
        let mut cpu = flat_cpu(0x1000, 0x8000);
        let mut bus = bus_with(0x1000, &code);
        paged_pae(&mut cpu, &mut bus, false);
        let mut put = |at: usize, v: u64| bus.ram.as_mut_slice()[at..at + 8].copy_from_slice(&v.to_le_bytes());
        for root in [0x2_0000, 0x3_0000] {
            for d in 0..4 {
                put(root + 8 * d, (root + 0x1000 * (d + 1)) as u64 | 1);
                for i in 0..512 {
                    put(root + 0x1000 * (d + 1) + 8 * i, 0x12067);
                }
            }
        }
        cpu.cr3 = 0x2_0000;
        (cpu.regs[0], cpu.regs[1]) = (0x3_0000, 0x2_0000);
        cpu.cr4 |= cr4::PGE;
        (cpu, bus)
    };
    let ((mut a, mut bus_a), (mut b, mut bus_b)) = (make(), make());
    run_interp(&mut a, &mut bus_a);
    run_jit(&mut b, &mut bus_b);
    assert_eq!((a.regs, a.eip), (b.regs, b.eip));
    same_ram(&bus_a, &bus_b);
}
