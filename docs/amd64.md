# AMD64

pcslop runs 64-bit guests on a CPU model that has long mode, `athlon64` today.
The interpreter runs all of it. The JIT translates such a guest while it is
outside long mode and leaves the rest to the interpreter, which manages about
20 million instructions a second. This document describes what is there, and
the design for the JIT.

Section numbers of the "APM" are those of AMD's Architecture Programmer's
Manual, volume 2, revision 3.11. Timings are from
[the probe](../experiments/amd64-probe/probe.c) on an M4 Pro.

## Interpreter

There is one interpreter for all modes. Registers, addresses and the
instruction pointer are 64 bits wide, and code outside long mode keeps the
upper halves at zero.

- **Modes.** `Cpu::long_mode` is EFER.LMA, which follows CR0.PG and EFER.LME.
  `Cpu::code64()` adds CS.L. Compatibility mode is long mode without it, and
  runs through the 32-bit and 16-bit paths of the decoder.
- **Physical addresses** stay 32 bits wide. A page table entry that points
  above 4 GiB reaches nothing.
- **Paging:** legacy, PAE and 4-level tables in one walker, with NX behind
  EFER.NXE. Addresses that are not canonical raise #GP, or #SS through the
  stack segment.
- **Interrupts** go through 16-byte gates and the 64-bit TSS with its IST.
- **Memory type and speed** are not modelled, as before.

What differs from Intel's CPUs follows AMD's manual: `SYSENTER` is undefined
in long mode, `SYSCALL` works in compatibility mode, a `66` prefix on a near
branch cuts RIP to 16 bits, far pointers have at most 32 bits of offset, and
loading a null selector into FS or GS keeps the base.

### CPU models

`athlon64` is the Athlon 64 3200+ for Socket 754 (2.2 GHz, 512 KiB, revision
DH-CG, CPUID 0FC0h). Its revision has no SSE3, `CMPXCHG16B`, `LAHF` in 64-bit
code, fast `FXSAVE` or `RDTSCP`, and CPUID says so.

Every other model stays without long mode, and `EFER.LME` is a reserved bit
there. `core2` is a 64-bit CPU in reality. It does not offer long mode yet,
because Mac OS X would use it, and lose the JIT. `CMPXCHG16B` and `LAHF` for it
are in the interpreter already.

### Tests

- `crates/x86/src/interp/long_tests.rs` has the cases that need a whole
  machine: mode switches, interrupts, system calls, faults.
- `scripts/amd64-test` generates random instructions with random registers
  and memory, puts them into one bare-metal image, runs it in QEMU's TCG and in
  our interpreter, and compares registers, flags, memory and exceptions.
  Where QEMU is wrong or undefined results differ, `qemu_differs` in
  `crates/cputest/src/bin/amd64` gives the reason.
- `scripts/amd64-linux-iso` builds a CD with a current Linux kernel and
  BusyBox, whose shell is on the screen and on COM1.

### Guests that ran in the interpreter

| Guest | Result |
| --- | --- |
| Linux 6.18 with BusyBox | A shell after about a minute, on the virtual boards and on the GA-K8N51GMF |
| ReactOS 0.4.17 x64 live CD | Its desktop after 4 minutes, then "Installing devices" for longer than we waited (17 minutes). QEMU held to the same speed with `-icount` takes more than 27 |
| Windows XP x64 beta, build 1069 | Text-mode Setup in 30 minutes, then it starts from the disk into graphical Setup. We stopped there |

## The JIT's address space

The 32-bit JIT is fast because a guest access is one ARM instruction: `TTBR0`
maps the guest's linear space at 0, and `TTBR1` holds the runtime, which a
zero-extended 32-bit address cannot name. A 64-bit guest can name any address,
so this protection is gone.

### Layout

Both halves use 48-bit addresses (`T0SZ = T1SZ = 16`), with a 4 KiB granule and
without ignoring the top byte:

| Address | Table | Content |
| --- | --- | --- |
| `0000_0000_0000_0000` to `0000_7FFF_FFFF_FFFF` | `TTBR0` | The guest's lower half |
| `0000_8000_0000_0000` to `0000_FFFF_FFFF_FFFF` | `TTBR0` | Never mapped |
| Everything between the halves | none | Faults in the MMU |
| `FFFF_0000_0000_0000` to `FFFF_7FFF_FFFF_FFFF` | `TTBR1` | The runtime, with its own part never mapped at the end |
| `FFFF_8000_0000_0000` to `FFFF_FFFF_FFFF_FFFF` | `TTBR1` | The guest's upper half |

Each ARM half is twice as large as its x86 half. What is left over is not
canonical on x86, so no correct program uses it, and the runtime can live there.
A guest access is still one ARM instruction at the guest's own address. The
probe confirms that Hypervisor.framework accepts this and that a bad address
faults with the exact address in `FAR_EL1`. The handler raises #GP or #SS if it
is not canonical and goes on to the page tables otherwise.

`T1SZ = 17` would cover exactly the guest's upper half and make the rest fault
by itself, but leaves no place for the runtime.

### Keeping the guest out of the runtime

A guest that reads or writes `FFFF_0000_...` must get #GP and must not reach the
runtime. ARM's PAN bit does this at no cost for each access:

- **All translated code runs at EL1 with `PSTATE.PAN` set**, for CPL 0 and for
  CPL 3. An ordinary load or store then faults on every page that EL0 may
  access.
- **The runtime's pages are open to EL0**, and nothing runs at EL0. Translated
  code reaches its state with `LDTR` and `STTR`, which are checked as if from
  EL0 and which PAN does not stop.
- **Guest pages are closed to EL0.** Guest accesses are plain `LDR`, `STR` and
  atomics.
- **The code cache** is read-only and open to EL0. PAN hides it from loads, and
  EL1 still executes it.

The guest supplies addresses but no ARM instructions, so EL1 gives it no power.
The probe ran all of these cases. The costs:

| | ns |
| --- | --- |
| Six loads with `LDR` / with `LDTR` | 0.51 / 0.53 |
| Store and load back, `LDR` / `LDTR` | 1.27 / 1.28 |
| Load that waits for the one before, `LDR` / `LDTR` | 0.26 / 0.76 |
| `MSR PAN` twice | 6.2 |

What this asks of the translator:

- `LDTR` has a signed 9-bit byte offset, no pairs, no register offset and no
  NEON form. What translated code touches must be within 256 bytes of the state
  pointer, or of a second base. NEON registers go through general registers, or
  through a runtime routine that clears PAN.
- Constants cannot come from a literal pool with `LDR`, since PAN hides the
  code cache. A kernel address takes three `MOVZ`/`MOVK`, so a block should
  build one base for its RIP-relative operands and add to it.
- Runtime routines use `LDTR`, too, or clear PAN and pay the 6 ns when they do
  more than a few accesses. `ERET` restores PAN from `SPSR_EL1`. With
  `SCTLR_EL1.SPAN` set an exception leaves PAN alone.

Alternatives:

| Idea | Why not |
| --- | --- |
| Mask each address | One or two instructions on every access, and #GP is lost |
| A random place for the runtime | A guest can search 47 bits for it, and a correct answer for a stray access depends on luck |
| Guest kernel at EL0, runtime at EL1 | Translated code needs the state all the time, and each use would be an `SVC` (17 ns) |
| CPL 3 at EL0 | EL0 has nothing like PAN: whatever translated user code can read, the guest's user code can read |
| Nested virtualization (EL2) | Every exit goes through macOS |

### What the layout costs

32-bit guests in the new layout against the old one, medians of interleaved
runs on an M4 Pro that other work was sharing:

| | Runs | Old | New | |
| --- | --- | --- | --- | --- |
| XP, one CPU, `bench` total | 3 | 2.325 s | 2.275 s | -2% |
| the same, `games` total | 3 | 0.904 s | 0.883 s | -2% |
| the same, CoreMark | 3 | | | equal |
| the same, SciMark, Whetstone | 3 | | | 3% and 2% slower |
| the same, thread ping-pong | 24 | 41 ms | 42 ms | +2% |
| XP, two CPUs, `bench` total | 3 | 5.016 s | 4.997 s | equal |
| the same, SciMark, Whetstone | 3 | 1504, 569 | 1509, 569 | equal |
| Ubuntu 8.04, one CPU, total | 3 | 5.68 s | 5.80 s | +2% |

The spread between runs of one layout is 2 to 5%, so only the Ubuntu total and
SciMark hint at a real cost, of at most 3%.

### CPL and the page tables

Both levels run at EL1, so the MMU tells them apart only by the tables. There
are two shadow trees today, one for each level, and that is enough: the tree for
CPL 3 lacks supervisor pages. In long mode each
tree has a root for each half, so changing CPL writes `TTBR0` and `TTBR1` and
needs one `ISB`. A switch of `TTBR0` with an `ISB` took 12 ns.

- **ASIDs:** one for each tree, taken from `TTBR0`. Guest pages are never global
  for the ARM MMU, because kernel pages would then hit in the user tree.
  The runtime's are, and both `TTBR1` roots map it alike.
- **NX** is not an ARM permission here, since the guest's pages are never
  executed. A software bit in the shadow leaf keeps it, and the dispatcher's
  walk checks it before it uses or translates a block.
- **WP, Accessed and Dirty, code pages, the APIC page** work as today.
- **Large pages** become 4 KiB leaves. jit-performance.md measured 12 to 18% for
  a test built to show their worth, and little for others.
- **Filling:** the handler in the VM learns the 8-byte entries of PAE and
  4-level tables. That helps 32-bit guests with PAE as well.
- **A CR3 load** clears the leaves that are not global. A 64-bit process touches
  more memory, and clearing should not depend on that. The lower half is not
  global in practice, so it gets a new empty root and a new ASID (there are
  65,536), and its tables go back to the pool as a whole. The upper half is
  almost all global and keeps today's list of leaves to clear.
- **Trees for several CR3 values** are not worth it, for the reason in
  jit-performance.md: x86 lets a guest edit tables freely before the load.
- **INVLPG** costs a `TLBI`, `DSB` and `ISB`: 250 ns.

A walk has four levels instead of three. Random loads over 128 MiB, where nearly
every load misses the TLB, took 44 to 48 ns with `T0SZ = 32` and 48 to 56 ns with
`T0SZ = 16`, with as much noise as difference. Real programs should not notice.

### Compatibility mode

32-bit code in long mode uses the same registers and the same translator as a
32-bit guest, with the state behind `LDTR`. Its addresses are zero-extended.
What is new is that something may be mapped above 4 GiB: an address with a
folded displacement may pass 4 GiB, must wrap, and today faults into a slow
path that wraps it.

So compatibility mode gets roots of its own for `TTBR0`: a top table with one
entry, for a table with four entries, which name the same tables as the 64-bit
tree's. Everything above 4 GiB stays unmapped and the slow path works as today.
Only those four entries need care when a fill adds a table. The alternative,
one root and `T0SZ = 32`, costs a write to `TCR_EL1`; Hypervisor.framework does
not trap it, and the switch took 15 ns instead of 12.

A far jump or `SYSRET` between the submodes changes the root, and the block's
context (`Ctx`) tells 64-bit from 32-bit code.

### 32-bit guests

They keep today's layout in every detail: `T0SZ = 32`, state behind plain loads
and pairs, code without `LDTR`. The JIT picks the layout when long
mode starts or ends. It then drops the code cache and the shadow tables, sets up
the system registers and goes on. A guest does that once per boot.

In the translator the difference is one abstraction for "load or store a field
of the state", which emits `LDR`, `LDP` or `LDTR`. It must not add
instructions to the 32-bit output. A test compares the code for a set of
blocks before and after the change, byte by byte.

## The JIT's registers

| Registers | Use in 64-bit code |
| --- | --- |
| `x19` to `x26` | RAX, RCX, RDX, RBX, RSP, RBP, RSI, RDI, as today |
| `x8` to `x15` | R8 to R15 |
| `x17`, `x18` | The results that PF and AF come from |
| `x27` | The base of GS at CPL 0 and of FS at CPL 3 |
| `x28` | The state |
| `x29` | The return ring |
| `x30` | Link |
| `x0` to `x7`, `x16` | Temporaries |
| `v16` to `v31` | XMM0 to XMM15 |
| `v0` to `v15` | x87 and MMX values, temporaries |

- jit-performance.md arrived at the same count: 16 registers fit if the
  instruction counter moves to memory, which costs no measurable time. Nine
  temporaries are left where tier 1 uses up to 17, so new code in tier 1 should
  get by with that from now on.
- **32-bit operands** zero the upper half, as writing a `w` register does. 8-bit
  and 16-bit ones insert with `BFI`, as today.
- **FS and GS:** a 64-bit guest uses one of them all the time, GS in kernels and
  Windows programs, FS in Linux programs. `x27` holds the likely one for the
  CPL, and the other is loaded from the state. Which one is likely should come
  from use, since Windows uses GS at both levels.
- **RIP-relative operands** are constants at translation time. The lookup of a
  block then has to include its RIP, as it does today for EIP.
- **The return ring** needs whole 64-bit tags, with no room for an epoch in
  them. jit-performance.md's prototype already clears the ring at a change of
  address space, and long mode needs that version.

### System instructions

These run inside the VM from the start, since a kernel uses them all the time:

- `SYSCALL` and `SYSRET`: selectors, flags, the root switch, then the dispatcher.
  Both have checks that fall back to the interpreter, such as a return address
  that is not canonical, or TF.
- `SWAPGS` exchanges two fields of the state and reloads `x27`.
- `MOV CR8` works on the copy of the APIC's task priority that the state has
  for `FFFE0080` today. x64 Windows uses it for every change of IRQL.
- `IRETQ` to the same CPL and to CPL 3.
- `CLI`, `STI`, `PUSHFQ`, `POPFQ` as today.

Interrupts and exceptions are delivered by the host through the interpreter's
code, IST included, as today.

## Save states

There is one format. A snapshot has the CPU's 64-bit registers, 16 XMM
registers, EFER and the new MSRs in every model. The JIT's translations and
shadow tables are not in it, so a state from inside long mode loads like any
other, and the JIT sets up the layout for the mode it finds. Snapshots from
before this change are refused through the hash of the layout, as after every
change to a device.

## Stages

1. **Interpreter** (done), with the tests above. The JIT refuses long mode
   (`Ctx::Unsupported`), and the main loop falls back.
2. **The new layout under 32-bit code** (done). `PCSLOP_JIT_SPACE=48` runs
   normal 32-bit guests in it, tier 2, several CPUs and save states included.
   The code for the old layout did not change by a byte. All of the JIT's tests
   pass in both, and XP and Ubuntu 8.04 reach their desktops with one and two
   CPUs. [What it costs](#what-the-layout-costs) is little.
3. **Compatibility mode, PAE and 4-level fills**, NX, the roots for each half
   and CPL. *Test:* `PCSLOP_JIT_AUDIT` against the interpreter's walker, and
   32-bit programs under a 64-bit Linux kernel that still runs in the
   interpreter.
4. **Tier 1 for 64-bit integer code**, with everything in the list of system
   instructions. *Test:* a mode of `amd64-test` that runs its cases through the
   JIT, `PCSLOP_JIT_VERIFY`, Linux to its shell. After this stage a 64-bit guest
   is usable.
5. **SSE and SSE2 with 16 registers, x87 and MMX** in 64-bit code, 64-bit string
   instructions. *Test:* as before, XP x64 to its desktop, a 64-bit build of the
   programs in `bench/`.
6. **Beyond the Athlon 64:** long mode for `core2` with Leopard's and Snow
   Leopard's 64-bit programs, tier 2 for 64-bit code, memory above 4 GiB. The
   last needs wider physical addresses in the interpreter, the DMA paths and
   the board models, and a place for the runtime's tables above the guest's
   memory in the VM's physical address space.

## Missing in the interpreter

- Memory above 4 GiB.
- `RDTSCP`, fast `FXSAVE` and 1 GiB pages, which no model here has.
- Virtualization (SVM), which came with later revisions of the K8.
- Breakpoints: the debug registers are stored but never raise #DB, as in
  32-bit code.
