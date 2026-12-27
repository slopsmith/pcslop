# JIT performance: where the time goes and what to do next

Measured on 2026-12-27 on an M4 Pro at trunk `uqlvkxkw`, with Windows XP on
`--board k8n51gmf` as the guest. The machine was shared and often busy (load
20 to 50), so timings vary by about 10%, sometimes more. Host instructions
per guest instruction barely depend on load; prefer them when checking a claim
from here. The design of the two translators is in
[architecture.md](architecture.md) and [jit-tier2.md](jit-tier2.md).

## Summary

- pcslop is already far ahead of QEMU's TCG: 8 to 12 times faster on the
  whole synthetic suite, 7 times on the game kernels, 2.8 times on 7-Zip.
- Against the same C code compiled for ARM64, integer code runs 1.2 to 2.3
  times slower, x87 code 3 to 4 times, MMX code 8 times.
- The worst results were holes, not design limits. One missing instruction in
  a hot loop makes the whole loop run in the interpreter. Translating `FCMOVcc`
  and 16-bit `CMOVcc` made Linpack 7.5 times faster, the vertex transform
  26 times and CoreMark 1.9 times.
- After those holes, the best returns should come from the x87 and MMX register
  work, then from tier 2 regions that do not stop at `RET`. A cheaper call and
  return alone removed 7 to 12% of the instructions but almost no time.
- Interrupt polls and the instruction counter cost nothing measurable in
  cycles. Large pages and a persistent code cache are worth little here.

## Baselines

Lower is better for seconds. "Slowdown" is pcslop at trunk against native.

| Test | pcslop | With the two fixes | Native ARM64 | Slowdown | Rosetta 2 | QEMU TCG |
| --- | --- | --- | --- | --- | --- | --- |
| crc32, s | 0.177 | | 0.127 | 1.4 | 0.154 | 0.212 |
| shellsort, s | 0.609 | | 0.330 | 1.8 | 0.375 | 4.75 |
| memcpy, s | 0.018 | | 0.008 | 2.3 | 0.016 | 0.626 |
| mandel x87, s | 0.196 | | 0.063 | 3.1 | 0.058 (SSE2) | 11.5 |
| mandel SSE2, s | 0.073 | | 0.063 | 1.2 | 0.058 | 0.159 |
| xform x87, s | 0.322 | 0.012 | 0.001 | 300 | 0.002 (SSE2) | 0.298 |
| blit MMX, s | 0.184 | | 0.022 | 8.4 | 0.028 | 0.448 |
| pathfind, s | 0.248 | | 0.199 | 1.2 | 0.223 | 1.157 |
| entities, s | 0.245 | | 0.108 | 2.3 | 0.141 | 0.810 |
| raster, s | 0.221 | | 0.106 | 2.1 | 0.131 | 1.956 |
| physics x87, s | 0.146 | | 0.045 | 3.2 | 0.054 (SSE2) | 4.823 |
| CoreMark, iterations/s | 13,800 | 26,700 to 28,200 | 48,200 | 3.5 (now 1.8) | 34,700 | 7,010 |
| SciMark 2, Mflops | 904 | 1,220 to 1,260 | 3,750 | 4.1 (now 3.0) | 4,130 (SSE2) | 20.7 |
| Linpack, MFLOPS | 255 | 2,010 | 8,230 | 32 (now 4.1) | 7,320 (SSE2) | 21 |
| Whetstone, MWIPS | 172 | 172 | 26,500 | 154 | see below | 156 |
| 7-Zip, total rating | 3,716 | | not built | | | 1,341 |
| syscall, s | 0.028 to 0.045 | 0.028 to 0.033 | | | | 0.263 |
| file create, s | 0.533 | | | | | 6.950 |
| page faults, s | 0.207 | 0.200 | | | | 0.513 |
| thread ping-pong, s | 0.055 | 0.044 | | | | 0.873 |
| process creation, s | 0.426 | | | | | 3.527 |

The second column also has the TPR fix described below. Empty cells there were
not measured or are not affected.

### How fair each comparison is

- **Native** (`scripts/bench-native`): the same sources and the same GCC
  version as the guest programs, without vectorising or fused multiply-add,
  because the guest code has neither. It is still 64-bit code with 31
  registers, and doubles stand in for x87. That makes it a bound nobody can
  reach, not a target. The xform time is at the clock's resolution, so its
  ratio only says "very large".
- **Rosetta 2** (`ARCH=x86_64 scripts/bench-native`): user mode only, 64-bit
  x86 with 16 registers, built by Clang and with SSE2 where the guest uses x87.
  macOS has no 32-bit programs, so the guest's own binaries cannot be used. Fair for integer kernels, not for x87. Its
  Whetstone figure (126,000) is above native and probably means that Clang
  removed part of the test, so it is left out.
- **QEMU** 11.1.2, TCG: the same XP disk and CD, but its own `pc` machine and
  `-cpu coreduo`. It computes x87 in 80-bit software floats, so it is exact
  where pcslop uses doubles; that is much of the gap on x87 tests.
- **box64 and FEX** do not run on macOS, so only published numbers apply.
  They translate user-mode programs, without paging, interrupts or a kernel.
  The box64 author's
  [comparison](https://box86.org/2022/03/box86-box64-vs-qemu-vs-fex-vs-rosetta2/)
  from 2022 gives 7-Zip on an M1 as 57% of native for box64 and 71% for
  Rosetta 2. On a Raspberry Pi 4 it gives 53% for box64, 26% for FEX and 16%
  for QEMU user mode. Both projects changed a lot since. FEX credits most of
  a "nearly 39%" gain in one game to
  [call-return prediction](https://fex-emu.com/FEX-2508/).
- **Captive**, the published design closest to pcslop (a hypervisor that maps
  guest pages with host page tables), reports 2.2 times QEMU on SPEC integer
  and 6.5 times on floating point
  ([Spink et al., ATC 2019](https://www.usenix.org/conference/atc19/presentation/spink)).

## Where the time goes

Host instructions per guest instruction, instructions per cycle (IPC) and
guest speed, from the Mac's own counters
(`proc_pid_rusage`, which include time inside the VM):

| Test | Host/guest | IPC | Cycles/guest | Guest MIPS |
| --- | --- | --- | --- | --- |
| shellsort | 1.54 | 4.64 | 0.33 | 9,700 |
| crc32 | 1.90 | 1.68 | 1.13 | 2,980 |
| raster | 2.13 | 5.35 | 0.40 | 9,330 |
| 7-Zip | 2.37 | 2.62 | 0.90 | 4,390 |
| pathfind | 2.43 | 2.77 | 0.88 | 4,470 |
| CoreMark (fixed) | 2.75 | 6.10 | 0.45 | 8,010 |
| entities | 3.80 | 4.06 | 0.93 | 3,990 |
| SciMark 2 (fixed) | 4.17 | 7.04 | 0.59 | 6,360 |
| blit | 4.29 | 3.08 | 1.39 | 2,620 |
| mandel | 4.63 | 2.95 | 1.57 | 2,810 |
| Linpack (fixed) | 4.74 | 7.59 | 0.62 | 6,040 |
| physics | 5.04 | 6.41 | 0.79 | 4,950 |
| process creation | 6.91 | 2.33 | 2.97 | 1,320 |
| file create (fixed) | 7.21 | 2.45 | 2.94 | 1,280 |
| syscall (fixed) | 8.12 | 2.81 | 2.89 | 1,310 |
| page faults | 20.3 | 1.85 | 11.0 | 358 |
| Whetstone | 435 | 3.93 | 110 | 34 |

IPC says which work pays. At 5 to 7.6 (CoreMark, SciMark, Linpack, physics,
raster) the core is close to its width, so fewer instructions can mean less
time. That is a hint, not a rule: the return ring prototype below removed 12% of
CoreMark's instructions and its time did not change, because the removed ones
ran in parallel with the rest. Time a prototype before building on a count.
At 1.7 to 3 (crc32, 7-Zip, pathfind) the program waits for its own dependency
chains, mispredicted branches and cache misses, and native code waits as well.
Shorter code gains little there, and those tests are already within 1.2 to 1.4
times native where a native figure exists.

### Exits and the interpreter

- After an instruction the JIT cannot translate, the host keeps interpreting
  until 12 instructions in a row needed no help (`INTERP_RUN_TAIL`). An
  untranslated instruction in a loop shorter than that keeps the whole loop in
  the interpreter. Each such exit cost 26 to 60 us in these tests.
- `FCMOVcc` (`DA`/`DB` `C0` to `D7`): xform, Linpack and SciMark's LU.
- `CMOVcc r16` (`66 0F 4x`): CoreMark.
- `FLDL2E` and `FLDLN2` (`D9 EA`, `D9 ED`), then `FMUL` with the constant they
  loaded, which is not an exact double: Whetstone, 742,000 exits of each
  in 6 s.
- Tier 2 lacks tier 1's inline path for the APIC's task priority register at
  `FFFE0080`, so each access faults, about 10 million times a second in system
  call loops. Tier 2 made syscall slower than tier 1 alone: 0.030 s without it,
  0.043 s with it, 0.031 s once tier 2 leaves those accesses to tier 1.

### Dispatch, calls and returns

There are 0.4 to 3.9 calls or returns per 100 guest instructions. A predicted call
and return costs 42 host instructions and 6.0 cycles. With the ring pointer
in a register it is 16 instructions and 3.0 cycles; inlined into the caller it
is 9 and 1.1 (microbenchmark, same core).

### Flags, memory and state

Share of instructions in the hottest blocks by purpose, a static estimate:

- integer code (shellsort, pathfind, entities, 7-Zip): 29 to 42% computing,
  20 to 25% guest loads and stores, 9 to 10% the instruction counter, 7 to 10%
  interrupt polls and 7 to 10% loading constants;
- x87 code: 37 to 42% integer work, much of it checks for each operation,
  and only 10 to 14% floating-point arithmetic;
- MMX (blit): 42% moves guest state between memory and registers, because MMX
  registers are never kept in NEON registers.

Guest memory accesses are one ARM instruction. PF and AF add two or three
instructions wherever a flag result leaves a block.

### What tier 2 covers

Share of samples in tier 2 code: shellsort 99%, crc32 93%, raster 89%,
pathfind 84%, mandel 68%, 7-Zip 67%, SciMark 59%, physics 58%, entities 50%,
CoreMark 21%, syscall 10%, blit 3%, process creation 2%.

Its regions stop early. Counting where they end in CoreMark: `RET` 48 times,
`CALL` 20, rotates and 16-bit shifts 46, indirect jumps and calls 16. In the
game tests: `RET` 14, `RET n` 11, indirect jumps 12, `SHR r, CL` 12, 16-bit
`CMOVcc` more than 18, `LEA` with a prefix 11, `FLDCW` 5.

### The kernel

- **Page faults for the guest** leave the VM: 224,000 a second in the page
  fault test, where the exit path takes 34% of samples. In process creation it
  is 27,000 a second and 6%.
- **SYSENTER and SYSEXIT** switch the shadow tree with a `TTBR0` write and an
  `ISB`, about 8% of the syscall test.
- **Booting XP** takes 26 s to an idle desktop. Of that, 5.8 s run inside the
  VM. Translation takes 1.8 s (420,000 blocks, about 4 us each). About 4.5 s is
  the interpreter while XP polls the parallel port, and probably depends on
  the guest's clock rather than on us. The rest was not broken down.

## Prototypes

Two changes hold the experiments. They pass the CPU tests in XP, and the second
passes the JIT's own tests, but they are not meant to be merged.

- `xpwytnoq`: `FCMOVcc` without the unordered forms, `CMOVcc r16`, and tier 2
  refusing the APIC page. Its results are in "With the two fixes" above.
- `xzqlpums`: the return ring's pointer lives in `x29`, tags lose their epoch,
  and a change of address space clears the ring instead. Compared with
  `xpwytnoq`:

| Test | Host/guest | Time |
| --- | --- | --- |
| entities | 3.86 to 3.59 (-7%) | 0.239 s to 0.234 s (-2%) |
| CoreMark | 3.00 to 2.65 (-12%) | no change |
| process creation | 7.30 to 6.60 (-10%) | no difference that can be told from noise |
| syscall | | no change |

One pair showed process creation 11% faster, but three more rounds did not
repeat it. Medians by run were 0.31, 0.37, 0.34 and 0.32 s before, and 0.27,
0.38, 0.37 and 0.31 s after: this test varies by 15% from one start of the
guest to the next. A real gain there may exist and be smaller than that.

`xzqlpums` also has a switch, `PCSLOP_TSO=1`, that turns on the hardware's x86
memory order for a guest with one CPU, as guests with several CPUs always have
it. The game tests took 6% and 3% longer in two interleaved pairs. 7-Zip was 8%
slower in one pair and 7% faster in the other, so its cost is not known.
That is little enough to leave alone.


## Proposals, in order

Gains marked "measured" come from the prototypes. The others are estimates
from the profiles above, with the reasoning given.

### 1. Close the holes (tier 1 and tier 2, local)

`FCMOVcc`, `CMOVcc r16`, the inline TPR path in tier 2, `FLDL2E`/`FLDLN2` and
arithmetic on inexact 80-bit constants, then tier 2's own list: rotates, 16-bit
shifts, `SHR r, CL`, `CMOVcc r16`, `LEA` with a prefix, `FLDCW`.

- **Gain:** measured: xform 26 times, Linpack 7.5, CoreMark 1.9, syscall 1.4,
  ping-pong 1.3. Whetstone is not measured, but should gain several times.
- **Cost and risk:** small. Constants that are not exact doubles must be
  rounded when they are cached, which departs from 80-bit results as tier 2
  already may.
- **Also:** log interpreter exits by opcode in every benchmark run, so the next
  hole shows by itself, and try a shorter `INTERP_RUN_TAIL` for instructions
  that can never be translated. The second was not tested.

### 2. MMX and x87 values in registers across a region

Keep MMX registers in NEON registers as x87 values are today. In tier 2, check
TOP, tags and control word once at the region's entry and then treat stack
slots as plain double registers, as jit-tier2.md already plans. FEX does the
stack part for one block at a time (`x87StackOptimizationPass.cpp`).

- **Gain:** estimate. Blit is 8.4 times slower than native and 42% of its hot
  code only moves state: 2 times is realistic for MMX. Physics, SciMark and Linpack
  run at an IPC of 6.4 to 7.6 and only 10 to 14% of their hot code is
  floating point: 1.5 to 2 times.
- **Cost:** medium, in tier 2's IR and back end and in the side tables for faults.
- **Risk:** medium. MMX and x87 share registers, and a fault must rebuild both.

### 3. Regions that follow calls, returns and indirect jumps

Let a region continue into a callee, and compare the return address on the way
out. Give indirect jumps an inline compare with the most frequent target
before the lookup. Allow several pages, with a check of the mapping at the
entry and the region dropped when one of its pages changes.

- **Gain:** estimate, and uncertain. A third of the region ends in CoreMark are
  returns, and tier 2 covers only 21% of it. Code it covers well runs at 1.5 to
  2.1 host instructions per guest instruction, against CoreMark's 2.65 to 3.0.
  If instructions were all that mattered this would be 1.2 to 1.5 times; the
  return ring result says to expect the lower end or less. For entities, the call
  cost alone allows up to 11%, and the ring got 2% of it.
- **First step:** a prototype that inlines one level of small leaf callees on the
  same page, timed on entities and CoreMark. Stop there if it gains under 5%.
- **Cost:** large. Region selection needs edge counts, and invalidation has to
  know several pages for each region.
- **Risk:** medium: code growth, and self-modifying code on any of the pages.
- **Order:** after 1, because rotates and shifts end as many regions as `RET`.

### 4. Guest page faults delivered inside the VM

The EL1 handler already walks the guest's page table. It could push the frame
and enter the guest's handler itself when the interrupt gate is an ordinary one.

- **Gain:** estimate. An exit costs about 0.7 us, so 224,000 a second is 16% of the
  page fault test at the least, and 34% of its samples are there. About 2 to 6% for process
  creation.
- **Cost:** medium, in hand-written assembly. **Risk:** medium: the rare forms
  (task gates, a fault on the stack, a double fault) must still go to the host.
- **For AMD64:** the frame and the four-level walk differ, so write this once
  the AMD64 paging design is settled.

### 5. Return ring pointer in a register

- **Gain:** measured: 7 to 12% fewer host instructions, but no more than 2% of
  time on entities and nothing certain elsewhere. The 3 cycles it saves per
  call and return mostly overlap with other work.
- **Cost:** small; the prototype exists. It uses `x29`, the last free register.
- **Risk:** low to medium. Each path that changes the address space must clear
  the ring, or a return lands in the wrong process. Only a one-CPU guest was
  tested.
- **For AMD64:** this is the reason to do it. A 64-bit return address leaves no
  spare bits for an epoch in the tag, so clearing is the natural design there.

### 6. Register allocation across blocks, and loop-invariant code

Today tier 2 puts each guest register back into its home register at every
memory access and shares values only within a block. Let side tables describe
where a register is instead, and move constants and state checks out of loops.

- **Gain:** estimate: 0 to 15% on code with a high IPC (raster, physics,
  CoreMark), close to nothing on pathfind, 7-Zip and crc32. Constants and copies
  are 7 to 18% of hot integer code, and most of them cost no cycles.
- **Cost:** large. **Risk:** high: every fault point becomes a place where state
  can be rebuilt wrongly.
- **For AMD64:** with 16 guest registers there is less room to keep other
  values, so the gain is smaller, but spilling cold guest registers inside a
  region becomes useful.

### 7. Tier 2 on a background thread

Planned in jit-tier2.md, but today it compiles on the CPU's own thread. The
gain is smoothness rather than benchmark scores, and it must come before
proposals 3 and 6 make compiling slower. The pause it causes was not measured.

## AMD64 guests

- **Registers.** Eight fixed registers are used for the 32-bit guest, and `w17`,
  `w18`, `w27`, `x28`, `x29` and `x30` have fixed jobs. Sixteen guest registers
  still fit: 16, plus PF, AF, state, ring and link, leaves ten for temporaries.
  FEX does the same (`x64::SRA` in `Arm64Emitter.cpp`: 16 registers, PF and AF).
  The instruction counter can move to memory: in the microbenchmark a counter
  in memory was as fast as one in a register.
- **Temporaries.** Tier 1 now uses up to 17. Going to ten touches most of the
  translator, so new code in proposals 1 to 5 should not assume more than ten.
- **Addresses.** The zero-extended 32-bit address no longer protects the
  runtime. Canonical addresses could still be used unmasked with 48-bit
  spaces on both sides (`T0SZ = T1SZ = 16`): `TTBR0` takes the user half and
  `TTBR1` the kernel half. The runtime can live in `FFFF_0000_0000_0000` to
  `FFFF_7FFF_FFFF_FFFF`, which is not canonical on AMD64, so a correct guest
  never uses it. Other non-canonical addresses fault, as x86 wants. A guest
  kernel at EL1 with a wild pointer could reach the runtime, so this needs
  a decision. Captive masks addresses and swaps tables instead. This layout is
  a design on paper; nothing here was run.
- **32-bit code in long mode** keeps today's scheme.

## Rejected or low value

| Idea | Why |
| --- | --- |
| Remove interrupt polls or the instruction counter | 17 to 20% of the instructions in hot integer code, but no measurable cycles: a loop took 1.00 to 1.08 cycles with either, both or none |
| Counter in a register for speed | The same loop takes 1.00 cycle with the counter in memory |
| Large pages for the shadow tables | Random loads over 64 to 256 MB are 12 to 18% slower with 4 KiB than with 2 MiB mappings (one noisy outlier at 75%), in a test built to be the worst case. Up to 4 MB it is about 20%, but one or two ns. The guest's own pages are scattered, so few could merge |
| Contiguous bit | No gain over 4 KiB pages from 64 MB up; smaller sizes were too noisy to tell |
| 4 KiB stage-2 granule instead of 16 KiB | No consistent difference |
| Persistent code cache | Translation is 1.8 s of a 26 s boot, so at most 7%, for a cache that must be checked against guest memory. FEX and box64 have one, but they start short programs far more often. Reconsider if tier 2 becomes slow to compile |
| One `TTBR0` for both trees, the kernel's at +4 GiB | Would save two `ISB`s (8% of the syscall test) but adds an offset to every kernel address. The AMD64 layout solves it differently |
| Keep a shadow tree for each `CR3` | x86 lets a guest edit page tables and rely on the `CR3` load, so cached trees need write protection on page tables, with a fault for each write. Not tested; look again if a guest with PCIDs matters |
| Translating ahead of time, as Rosetta 2 does | It works on whole signed binaries. A system emulator sees physical pages. Rosetta's speed comes from simple code on a fast core, which tier 1 already has |
| Apple's PF and AF flags in hardware | Not available to code in a Hypervisor.framework VM |
| An LLVM back end | Instrew reports 53% overhead against native on SPEC ([Engelke et al., VEE 2021](https://doi.org/10.1145/3453933.3454022)), but for user mode, with long compile times, and without precise faults. pathfind and crc32 are already closer than that |

## Not measured

- Tier 2's compile time and the pauses it causes.
- Where regions end because of a page boundary.
- pcslop against QEMU with the Ubuntu guest. `scripts/bench-cpu` works
  again and takes a total of 5.9 s in pcslop.

## Reproducing

`scripts/bench-xp`, `scripts/bench-cpu` and `scripts/bench-native` are
described in [bench/README.md](../bench/README.md). With `BENCH_STATE=DIR` a
single test takes about 10 s, which makes interleaved pairs of two builds
practical. Never compare numbers from different hours of a shared machine.
