# AMD64

pcslop runs 64-bit guests on a CPU model that has long mode, `athlon64` today.
The interpreter runs all of it, at about 20 million instructions a second. Tier
1 of the JIT translates its 64-bit integer and SSE code, and 32-bit programs
under a 64-bit kernel. `PCSLOP_JIT_LONG=off` leaves long mode to the
interpreter. This document describes what is there, and the design behind it.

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
- `scripts/amd64-test --jit` runs the same image through the JIT, set up for
  one CPU and for two, and compares each byte of the results with the
  interpreter's. `--only sequence` makes cases of several instructions.
  `jit_differs` has the two reasons for a difference: the arithmetic flags a
  page fault pushes may be those of the instruction that restarts, and the
  denormal exception flag of `SQRTPS` and the conversions is not set.
- `crates/jit/src/tests/long.rs` tests how blocks connect: calls, system calls,
  interrupts, rewritten code, changes of mode.
- `scripts/amd64-linux-iso` builds a CD with a current Linux kernel and
  BusyBox, whose shell is on the screen and on COM1.

### Guests

| Guest | Interpreter | JIT |
| --- | --- | --- |
| Linux 6.18 with BusyBox | A shell after about a minute, on the virtual boards and on the GA-K8N51GMF | A shell in under 7 seconds, with one and two CPUs |
| ReactOS 0.4.17 x64 live CD | Its desktop after 4 minutes, then "Installing devices" for longer than we waited (17 minutes). QEMU held to the same speed with `-icount` takes more than 27 | Its desktop with all devices installed in about 2 minutes |
| Windows XP x64 beta, build 1069 | Text-mode Setup in 30 minutes, then it starts from the disk into graphical Setup. We stopped there | Text-mode Setup in 3 minutes, then graphical Setup as far as the product key. We had none |
| Windows 8 x64, build 7880 | Not tried | Resets while it starts: its kernel reads the MSR `C0010114` (`VM_CR`) on every AMD CPU before it can handle a fault, and our `athlon64` does not have it. In a test build that returned 0, Setup's first window came in under a minute |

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

The translator for 64-bit code does this, too, with `code64` off. It computes
an address with a displacement or segment base in a 32-bit register before the
access, so nothing reaches above 4 GiB and the submodes share the page
tables. An access that starts below 4 GiB and ends above it faults, and the
interpreter wraps it. A bit in the block's key and in the dispatcher's tag tells
the two kinds of code apart. Only CPL 3 with flat segments is translated;
16-bit code stays in the interpreter.

An earlier plan was a `TTBR0` root of its own with nothing above 4 GiB, for the
32-bit translator with its folded displacements. That needs care at each fill
and a write to `TTBR0` at each change of submode, and the two translators would
have to agree on registers.

### 32-bit guests

They keep today's layout in every detail: `T0SZ = 32`, state behind plain loads
and pairs, code without `LDTR`. The JIT picks the layout when long
mode starts or ends (`Jit::set_long`). It then drops all translations and the shadow tables, sets up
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
| `x16` | The number of instructions run |
| `x17`, `x18` | The results that PF and AF come from |
| `x27` | The base of GS at CPL 0 and of FS at CPL 3 |
| `x28` | The state |
| `x29` | The state's far fields, which `LDTR`'s offsets do not reach from `x28` |
| `x30` | Link, and the assembler's temporary |
| `x0` to `x7` | Temporaries |
| `v16` to `v31` | XMM0 to XMM15 |
| `v0` to `v3` | Temporaries |

- The code is in files of its own: `translate/long.rs` for integers,
  `translate/long/sse.rs`, `translate/long/x87.rs` (see
  [below](#x87-and-mmx)), `runtime/long.rs` for the handlers and the
  dispatcher, and `long.rs` for the host. Tier 1 for 32-bit code uses up to 17
  temporaries where 8 are left here.
- **32-bit operands** zero the upper half, as writing a `w` register does. 8-bit
  and 16-bit ones insert with `BFI`, as today.
- **FS and GS:** a 64-bit guest uses one of them all the time, GS in kernels and
  Windows programs, FS in Linux programs. `x27` holds the likely one for the
  CPL, and the other is loaded from the state, as GS is for 64-bit Windows
  programs.
- **RIP-relative operands** are constants at translation time. The lookup of a
  block includes its RIP, as it does for EIP. Host keys name the page of RIP by a
  number, since 48 bits do not fit.
- **Tags:** RIP's upper 17 bits are copies of one, so the dispatcher's tags are
  RIP with the CPL, the submode and a 13-bit epoch XORed into them. The return
  ring uses the same ones.
- **Flags** are computed only where something may read them before they change
  again. An instruction that reads and writes both flags and memory, such as
  `ADC`, tries the write first, so that it can restart after a page fault.

### System instructions

These run inside the VM from the start, since a kernel uses them all the time:

- `SYSCALL` and `SYSRET`: selectors, flags, the root switch, then the dispatcher.
  Both have checks that fall back to the interpreter, such as a return address
  that is not canonical, or TF.
- `SWAPGS` exchanges two fields of the state and reloads `x27`.
- `MOV CR8` works on the copy of the APIC's task priority that the state has
  for `FFFE0080` today. x64 Windows uses it for every change of IRQL.
- `CLI`, `STI`, `PUSHFQ`, `POPFQ` as today.
- `MOV` and `POP` to a segment register: a null selector at any CPL, and at CPL 0
  a data segment from the GDT that is already marked accessed. A null selector
  keeps the base of FS and GS. The host takes the new segments in at the next
  exit.
- `WRMSR` and `RDMSR` of FS.BASE, GS.BASE and KERNEL_GS.BASE.
- `INVLPG` of a 4 KiB page, and `MOV CR3` with CR4.PGE set. `MOV CR3` clears the
  leaves on the list of pages that are not global. A process with more of them
  than the list holds goes to the host.
- `FXSAVE`, `FXRSTOR`, `LDMXCSR` and `STMXCSR`, unless the control bits of FCW or
  MXCSR change.
- `WBINVD` does nothing, and `IN EAX` from the ACPI timer is read in the VM.

Interrupts and exceptions are delivered by the host through the interpreter's
code, IST included, except for page faults, which the fault handler delivers in
the VM when the gate leads to `SYSCALL`'s code segment (see
[architecture.md](architecture.md)). `IRETQ` runs in the VM when it stays at the same CPL or
goes to the user segments of the last `IRETQ` that the interpreter ran, as long
as their descriptors in the GDT have not changed.

### x87 and MMX

The 32-bit translator does these for 64-bit code, too, so there is one version
of them. It needs registers that hold R8 to R15 and some XMM registers here, so
a run of x87 and MMX instructions forms a *window*:

- **Opening** it puts R8 to R15 into the state and the XMM registers in question
  into `v0` to `v7`. Closing it, before any other instruction, puts them back.
- **An address** is computed by the 64-bit translator, then the 32-bit one does
  the access.
- **A fault** cannot be handled from inside, since the host and the fault handler
  expect the guest's registers in their places. Each access therefore has a stub,
  which closes the window and gives the instruction to the interpreter. The host
  continues at the stub when it cannot resolve the fault. It never adds such an
  access to `FAULT_SITES`, so the VM does not deliver a page fault there.

The interpreter still runs MMX with values that x87 code left in `fp64`, moves
between MMX and R8 to R15 or 64-bit registers, conversions between MMX and SSE,
SSSE3 on MMX registers, and `FST m32` of a NaN or an infinity.

### Exits to the interpreter

From 64-bit code (the interpreter also counts instructions that it runs right
after an exit for something else), before and after stage 4:

| Guest | Before | After | What is left |
| --- | --- | --- | --- |
| Linux, `/bin/true` 1,500 times | 61,257 | 1,130 | The serial port |
| Linux, boot to the shell | 133,227 | 47,640 | Serial port, PCI, ACPI |
| ReactOS x64 to its first dialog | 2,624,876 | 483,515 | Ports: VGA, PIC, PIT, IDE |
| XP x64 Setup to its regional options | 16,900,762 | 1,333,565 | Ports, mostly IDE and VGA |

The process test takes 0.34 s instead of 0.53 s, medians of ten interleaved
runs of four each (0.32 to 0.38 s and 0.50 to 0.58 s).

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
3. **Long mode in tier 1** (done): 4-level tables with fills in the VM, NX, CPL
   and the root for each half, 64-bit integer code, SSE and SSE2, string
   instructions, compatibility mode, and the system instructions above.
4. **What tier 1 left to the interpreter** (done): x87 and MMX, segment loads,
   `INVLPG`, `MOV CR3`, `FXSAVE` and the like, `RCL` and `RCR` by one.
   [The counts](#exits-to-the-interpreter) are below. Still missing: `RCL` and
   `RCR` by more, 16-bit `SHLD`, `BT` with a 16-bit register and stack operands,
   `CMPXCHG16B`, and compatibility mode with other segment bases or in 16 bits.
5. **Beyond the Athlon 64:** long mode for `core2` with Leopard's and Snow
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
