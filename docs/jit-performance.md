# JIT performance: where the time goes and what to do next

Measured on 2026-12-27 on an M4 Pro at `ypvyoqtq`, plus the change `lwmmrxto`
where it says so. The machine was shared and busy (load 8 to 18). Short tests
repeat within about 3% and file and process tests within 15 to 20%. Host
instructions per guest instruction barely depend on load, so prefer them when
checking a claim from here. The translators are described in
[architecture.md](architecture.md), [jit-tier2.md](jit-tier2.md) and
[amd64.md](amd64.md).

## Summary

- **Steady user code is in good shape.** It runs at 0.4 to 1 cycle per guest
  instruction. Making tier 2 cover more of it changed nothing that could be
  measured.
- **Code that runs in a new place was slow.** Linux loads its libraries at a
  random address in every process, and blocks belonged to one linear address, so
  each process translated them again. Since proposal 1 they do not: `/bin/true`
  takes 0.4 ms instead of 1.5 ms, and Ubuntu boots with 31% less CPU time.
- **Cold code is slow.** Loading a page in a browser spends 9.3 s of 22 s CPU
  time in 1.66 million misses, half of whose blocks run fewer than 8 times. One
  miss costs 5.7 us, of which the translator is 3.4 us.
- **The translator can be made a third faster** without changing what it emits.
  A prototype takes 1.29 us a block instead of 2.00 us.
- **Guest page faults left the VM**, at about 1 us each: 22% of the time of
  Linux process creation and 47% of the page fault test. They stay in it since
  proposal 3; the tables below are from before.

## Current results

pcslop with `lwmmrxto`, one run of `scripts/bench-xp` on `--board k8n51gmf`
(memcpy: 16 samples, because it is short).
The other columns are from an earlier round on the same Mac and are not part of
that run.

| Test | pcslop | Native ARM64 | Rosetta 2 | QEMU TCG |
| --- | --- | --- | --- | --- |
| crc32, s | 0.187 | 0.127 | 0.154 | 0.212 |
| shellsort, s | 0.667 | 0.330 | 0.375 | 4.75 |
| memcpy, s | 0.022 to 0.033 | 0.008 | 0.016 | 0.626 |
| mandel x87, s | 0.202 | 0.063 | 0.058 (SSE2) | 11.5 |
| mandel SSE2, s | 0.059 | 0.063 | 0.058 | 0.159 |
| xform x87, s | 0.017 | 0.001 | 0.002 (SSE2) | 0.298 |
| blit MMX, s | 0.077 | 0.022 | 0.028 | 0.448 |
| pathfind, s | 0.253 | 0.199 | 0.223 | 1.157 |
| entities, s | 0.233 | 0.108 | 0.141 | 0.810 |
| raster, s | 0.220 | 0.106 | 0.131 | 1.956 |
| physics x87, s | 0.119 | 0.045 | 0.054 (SSE2) | 4.823 |
| CoreMark, iterations/s | 29,100 | 48,200 | 34,700 | 7,010 |
| SciMark 2, Mflops | 1,455 | 3,750 | 4,130 (SSE2) | 20.7 |
| Linpack, MFLOPS | 2,120 | 8,230 | 7,320 (SSE2) | 21 |
| Whetstone, MWIPS | 6,450 | 26,500 | left out | 156 |
| 7-Zip, total rating | 4,170 | not built | | 1,341 |
| syscall, s | 0.016 | | | 0.263 |
| file create, s | 0.571 | | | 6.950 |
| page faults, s | 0.221 | | | 0.513 |
| thread ping-pong, s | 0.035 | | | 0.873 |
| process creation, s | 0.504 | | | 3.527 |

- **Native** (`scripts/bench-native`) is the same C code built for ARM64 by the
  same GCC version, without vectorising or fused multiply-add. It has 31
  registers and uses doubles for x87, so it is a bound and not a target.
- **Rosetta 2** runs 64-bit user code built by Clang, with SSE2 where the guest
  uses x87. Its Whetstone figure is above native, probably because Clang removed
  part of the test.
- **QEMU** 11.1.2 runs the same XP disk on its own `pc` machine. It computes x87
  in 80-bit software floats, where pcslop uses doubles.

## Where the time goes

Host instructions, instructions per cycle (IPC) and cycles come from the Mac's
counters and include time inside the VM. "Misses" is host time spent on code
that had no translation. These runs had profiling on, which costs up to 15%.

| Workload | Host/guest | IPC | Cycles/guest | In the VM | Misses | Interpreter | Faults |
| --- | --- | --- | --- | --- | --- | --- | --- |
| CoreMark | 2.7 | 5.3 | 0.51 | 1.2 s | 0.06 s | 0.01 s | |
| Python in Ubuntu | 4.6 | 7.3 | 0.63 | 1.7 s | 0.05 s | | |
| SciMark 2 | 2.7 | 4.9 | 0.55 | 3.2 s | 0.07 s | 0.02 s | |
| physics | 3.3 | 4.6 | 0.72 | 1.3 s | 0.07 s | 0.01 s | |
| entities | 3.4 | 3.7 | 0.93 | 1.9 s | 0.07 s | 0.02 s | |
| 7-Zip | 2.2 | 2.3 | 0.95 | 8.2 s | 0.14 s | 0.05 s | 0.03 s |
| XP process creation | 6.9 | 2.4 | 2.9 | 3.0 s | 0.2 s | 0.06 s | 0.06 s |
| XP page faults | 18.7 | 2.2 | 8.4 | 2.2 s | 0.06 s | 0.3 s | 0.3 s |
| Browser page, cold | 21.4 | 2.5 | 8.7 | 10.5 s | 9.2 s | 0.6 s | 0.09 s |
| Ubuntu, `/bin/true` 1,500 times | 60 | 2.1 | 29 | 3.3 s | 3.8 s | 0.07 s | 0.1 s |
| XP boot | 36 | 3.1 | 11.6 | 6.6 s | 1.5 s | 6.7 s | 0.1 s |
| 64-bit Linux, shell loop | 3.6 | 7.1 | 0.51 | 2.5 s | | | |
| 64-bit Linux, `/bin/true` 1,500 times | 12.7 | 2.2 | 5.9 | 1.0 s | 0.02 s | 0.2 s | 0.04 s |

All rows but the browser's used the faster translator prototype, so with the
current one their misses take about a third longer.

Time "in the VM" also includes entering and leaving it. Every exit reads and
writes `FPSR`, 10 and 12 cycles, next to a round trip of about 0.7 us.

### Misses

Per miss, from timers around each step, before proposal 2 and before the changes
under "Programs that run a lot of cold code":

| | Browser page | 64-bit Linux boot |
| --- | --- | --- |
| Misses | 1.66 million | 70,000 |
| Whole miss | 5.7 us | 5.5 us |
| Translate | 3.4 us | 2.9 us |
| Look for a dead copy of the page | 0.9 us | 0.4 us |
| Side tables | 1.1 us | 0.6 us |
| Write the code, link | 0.3 us | 0.07 us |

Of the browser's blocks, 1% never ran, 18% ran once and 49% fewer than 8 times.
These 49% are 0.15% of all executed instructions. The 5% that ran 1,024 times or
more are 92%.

Before proposal 2, the same blocks translated again in a loop outside the VM,
where the caches are warm, took 2.00 us each for 10.6 x86 instructions: 37,600 host instructions and
22 allocations. Every instruction was decoded two or three times (flag liveness,
liveness behind each side exit, code), one byte per call. Growing vectors was 20%
and freeing them 15%. The macOS allocator reads the clock in `free`, which alone
was 10%. Finding the rotation of a bitmask immediate by trying each was 6%.

Tier 2 compiled 50 to 60 regions in the browser test, 70 to 85 us each, 0.4 ms at
most and 5 ms in total. That is no reason for a background thread.

### Randomised addresses

Before proposal 1, every block's key had the linear page in it, because the code
contained EIP values: return addresses, targets of side exits, and the EIP for
each exit. With 1,000 processes, in three interleaved rounds:

| | Randomised | Guest with `randomize_va_space` at 0 |
| --- | --- | --- |
| Current translator | 3.3 to 3.6 s | 0.7 s |
| Faster translator | 2.5 to 2.7 s | not run |

Each process translates about 610 blocks. The pages are the same physical pages
every time. Windows picks library addresses once per boot, so it is hardly
affected. 64-bit distributions do the same as this Ubuntu. The 64-bit test here
has a static busybox at a fixed address and does not show it.

### Kernel work

Share of samples in the runtime and in exits, with `lwmmrxto`:

| | Fault exits to the host | Other exits | Exception entry | Dispatcher | In-VM fills |
| --- | --- | --- | --- | --- | --- |
| XP page faults | 47% | 19% | 9% | | 3% |
| Linux processes, addresses fixed | 22% | 29% | 4% | 3% | 2% |
| XP process creation | 6% | 14% | 4% | 4% | 2% |
| XP file creation | 4% | 13% | 3% | 3% | 1% |
| XP system calls | 1% | 16% | 2% | 8% | |

"Other exits" includes misses at the start of each run and the work the host does
for them.

XP raises its interrupt level with `MOV DWORD [FFFE0080], imm32`. The inline path
for the APIC's task priority knew only register moves, so each of these took an
exception inside the VM: 30% of the samples of the system call test. `lwmmrxto`
translates it inline. In four interleaved pairs a system call went from 0.030 to
0.016 s, 1.9 times as fast, and in two pairs file creation took 12 to 15% fewer
cycles.

### Tier 2

One pair for each test, tier 2 on against off:

| physics | CoreMark | entities | raster | shellsort | process creation |
| --- | --- | --- | --- | --- | --- |
| 1.9 times | 1.20 | 1.13 | 1.07 | 1.05 | 1.04 |

A region ends before a conditional branch to another page or past the limit of 32
blocks. What is left then starts with that branch, which tier 2 refuses, so it
stays in tier 1 for good. `lolvqlmq` lets the region go on. Python's hottest
tier 1 block moved to tier 2, but Python, CoreMark, entities, physics and 7-Zip all
stayed within 1%, the noise.

A block that leaves the code cache may go through tier 2 again when it comes back.
One that is dropped for another reason, because its code changed, is still never
tried again. The cost of that was not measured.

### 64-bit guests

Tier 1 code for the shell loop runs at an IPC of 7. In the process test 59,000
exits take 14% of the time. By count: `MOV` to a segment register 33%, `INVLPG`
18%, `MOV CR3` 15%, `FXSAVE` and `FXRSTOR` 14%, `WRMSR` 9%, `FNCLEX` 8%.

### Booting XP

25 to 26 s to an idle desktop. The 6.7 s of interpreter time are not a cost of
ours: XP's HAL (`806EB6E8` in the test image) polls bit 7 of the clock chip's
register A, to calibrate its timers against real seconds. The guest would wait as
long on a faster emulator.

### Mac OS X

The 32-bit kernels of 10.5 and 10.6 have an address space of their own: each
system call loads CR3 twice, loads all data segments, and copies through a
segment that is not flat. Nanoseconds for a system call by the number of pages
that the program and the kernel each touch (`time_of_system_calls` in
`crates/jit/src/tests/spaces.rs`):

| Pages | Before | Segment loads in the VM | Address spaces kept | Kept by the table |
|---:|---:|---:|---:|---:|
| 1 | 4,838 | 1,653 | 142 | 153 |
| 8 | 6,944 | 3,445 | 177 | 178 |
| 32 | 14,109 | 11,205 | 294 | 255 |
| 128 | 40,633 | 38,737 | 734 | 482 |
| 256 | 77,381 | 76,205 | 1,318 | 808 |

The Leopard disc on the iMac board, both builds side by side. The counts are for 72 s
from power on, the times for the last 60 s of them:

| | Before | After |
|---|---:|---:|
| Time in the VM | 19.9 s | 12.7 s |
| Time in the interpreter | 1.63 s | 0.67 s |
| Shadow fills in the VM | 21.6 M | 2.9 M |
| MMIO exits | 5.97 M | 1.52 M |
| Page faults the host delivered | 75,500 | 20,000 |

- **How many pages to keep.** The first version kept an address space only while it
  had at most 512 leaves. The kernel of 10.6 uses about 480 pages all the time and
  another 100 now and then, so it was dropped every 36 loads: 97% of the fills put
  back an entry that had just been thrown away. A limit of 2,048 leaves gave no gain,
  as each load then checked 1,000 of them one by one at 2.6 ns. Checking by the table
  and dropping an address space for the work its checks have cost gave this in an
  installed 10.6 (best of 2 or 3, on a shared Mac):

| | 512 leaves | By the table |
|---|---:|---:|
| Fills in the VM | 45.8 M | 6.8 M |
| `getppid` in Perl | 1.31 us | 0.62 us |
| `stat` | 3.12 us | 2.43 us |
| `fork` and `wait` | 1,004 us | 496 us |
| Creating a file | 65.9 us | 55.8 us |
| Running `/usr/bin/true` 200 times | 1.00 s | 0.41 s |
| Unpacking 17,000 small files with `tar` | 13.7 s | 6.8 s |

- On other guests (3 pairs): `bench-cpu` 5.56 s to 5.03 s, of which md5sum takes 0.39 s
  instead of 0.76 s. In `bench-xp`, creating files is 29% faster and starting processes 7%.
  An XP system call takes 4 ns more, as loading FS now also keeps its limits.
- What still leaves the VM is port I/O, `MONITOR` and `MWAIT`, and an `LDMXCSR`
  that changes control bits.
- The MMIO exits that went away are a driver's loop that polls all of the
  APIC's IRR and ISR. They read 0 in the VM while no interrupt is there.
- **Waiting for the board** with two CPUs: Ubuntu 8.04 logging in waits 6% of
  each CPU's time, 91% of it behind translations, which hold the board for 2.9 us each.
  A translation needs it only to read the guest's code. The Leopard disc waits 2%.

## Programs that run a lot of cold code

Measured on `ypvyoqtq`, before the page faults of proposal 3.

A large program that starts is the opposite of a benchmark: Mypal 68 in Windows
XP runs about half a million different blocks in its first ten seconds, a
quarter of them only once. The numbers here are a cold start of Mypal on a local
page (`--board k8n51gmf --cpu athlon64 --gpu x1600`, 2 GB, one saved state,
headless), from the launch until the guest is idle. The Mac was shared, so they
vary by about 10%.

| Build | Until idle | Host time in misses | Translations |
| --- | --- | --- | --- |
| Before | 18.8 to 20.5 s | 8.3 to 8.9 s | 1.45 M |
| Translate at the 2nd visit | 17.6 s | 6.8 s | 0.86 M |
| at the 4th | 15.3 s | 5.5 s | 0.51 M |
| at the 8th | 15.0 s | 4.8 s | 0.27 M |
| 4th, cache emptied by chunks | 13.3 to 14.4 s | 4.0 s | 0.33 M |
| and pages no longer change hands | 11.0 to 12.4 s | 2.7 s | 0.32 M |
| Now: 2nd visit, faster translator | 9.0 to 10.8 s | 2.0 to 2.4 s | 0.39 M |

- **Pages that changed hands.** Relocated DLL pages have a private copy in each
  process. `revive` moved all blocks of such a page to the process that ran
  last, on every switch: 12,000 page moves and 1.5 million block moves in one
  start. The profiler counted each as a translation, which made a few stubs look
  like code that is translated thousands of times.
- **Code cache size.** With 32 MiB the start takes 24.4 s, 64 MiB 15.0 s, 96 MiB
  12.2 s, 128 MiB 10.3 s, 256 MiB 10.3 s and 512 MiB 10.2 s. It fills about 121
  MiB. The default is 512 MiB divided by the number of CPUs, but at least 96 and
  at most 256 MiB for each.
- **Warm-up count.** See proposal 5 for the count today. Once pages stay put and the translator is faster, the count
  matters little for time: 1 gives 10.5 to 10.9 s, 2 gives 10.3 to 10.8 s, 3
  gives 11.0 to 11.6 s and 8 gives 12.6 s. 2 translates a quarter less code than
  1.
- **After the start.** An animated page got 2.4 times more guest work done in 20
  s. Loading the page again in the running browser takes 1.5 to 1.9 s, before
  1.7 to 4.4 s.
- **`rt+0xa80` in the PC samples** is the `hvc` on the exit path. A sample that
  arrives while the host handles an exit is counted there, so its share is host
  time plus the cost of leaving and entering the VM, not slow runtime code.

Tried or estimated, and left out:

- Interpreting on through code that is already translated, to save exits: 12, 24
  and 48 instructions took 3.6, 4.2 and 5.4 s in misses, against 2.7 s.
- Translating ahead on another host thread. Not built. Translation itself is 1.2
  to 1.5 s of the start by estimate, so it could save 12% at most, and page
  tables, blocks and links would have to be shared between threads.
- Smaller tier 1 code. Not built. An average block has 315 bytes; with no
  evictions at the default size, only the instruction cache would gain.

What is left in this start, by estimate: about 1.2 s for 1.2 million exits
(750,000 of them misses), about 1 s in the interpreter, which walks the page
tables and decodes again for every cold instruction (90 ns each), and 4.4
million shadow page fills inside the VM, some of them for the 618,000 entries
that TLB flushes dropped.

## What to do, in order

Ranked by gain and breadth against cost and risk. "Measured" gains come from the
prototypes, all others are estimates.

### 1. Blocks that work at any linear address

Done for flat 32-bit code at CPL 3, see "Code at any address" in
[architecture.md](architecture.md). The idea is QEMU's
[`CF_PCREL`](https://git.cs.tu-dortmund.de/SYS-OSS/FRET-qemu/commit/5b6dfc6c9b56372b674ceeabde26f1260c663645).
The page is in `x29`, which 32-bit code did not use, and not in `State`, so an EIP
costs one or two `ADD`s and no load. Tier 2 does it, too.

The same build with `PCSLOP_JIT_MOVE` on and off, in turns, medians:

| | Off | On | |
| --- | --- | --- | --- |
| Ubuntu 8.04, `/bin/true` 1,500 times, four rounds | 2.32 s | 0.60 s | 3.9 times as fast |
| translations in it | 290,000 | 8,100 | |
| Ubuntu 8.04, first 100 s, two rounds, host CPU | 41.2 s | 28.5 s | -31% |
| translations in it | 1.98 M | 0.42 M | |
| code cache in it | full, 66 evictions | 92 MiB | |
| Mypal with an empty tab, five rounds | 5.7 s | 5.4 s | about the noise |
| Vista DVD to Setup, one pair, host CPU | 14.2 s | 14.2 s | equal |
| 64-bit Linux, `/bin/true` 1,500 times, two rounds | 0.61 s | 0.63 s | not used there |

Windows picks library addresses once per boot, so it has nothing to gain. What
steady code pays for it:

| | |
| --- | --- |
| `bench-cpu`, five rounds, total | +1.8% |
| of which Python's loop | +6%, and +4% over many address layouts |
| bzip2, gzip | +2.6%, +1.9% |
| `bench-xp`, four rounds, total | +0.3% |
| of which process creation | +3%, within the noise |
| games total | +0.7% |
| CoreMark, SciMark 2, Linpack | -1.4%, +0.9%, -4.3% in speed |

Hot code did not get longer. What is left is probably latency: each return and
each jump to another page takes the page from the address before it, where constants did
not depend on anything. Regions of tier 2 that belong to one address would avoid
it, but need an entry for each address.

Not covered:

- **64-bit code.** `x29` is taken there, and operands relative to RIP are folded
  into constants. A distribution with randomised programs should gain as Ubuntu
  does here.
- **Kernel code.** Its addresses do not change while it runs.
- **Dead pages.** `revive` still looks for a copy of a changed page at the same
  linear address only.

### 2. A faster translator

Done, from the prototype `ozqovkqx` and further. The decoder works from tables and
takes a window of 16 code bytes at once, each instruction is decoded once per
translation (`code.rs`), the buffers stay with the thread, and the rotation of a
bitmask immediate is computed. The emitted code is the same as before, byte for
byte, over 459,000 recorded blocks: 400,000 of a browser in XP, 48,000 of a 64-bit
Linux boot and 11,000 of a Windows 98 CD boot (segmented code).

| Translate one block, caches warm | Before | After | Allocations |
| --- | --- | --- | --- |
| Browser | 1.83 us, 34,300 host instructions | 1.15 us, 19,300 | 14.8, now 0.4 |
| 64-bit Linux | 1.84 us, 33,700 | 1.06 us, 18,500 | 13.6, now 0.5 |
| Segmented code | 1.33 us, 26,500 | 0.90 us, 17,800 | 16.5, now 3.7 |

| Per miss in the guest | Browser before | After | 64-bit Linux boot before | After |
| --- | --- | --- | --- | --- |
| Whole miss | 3.9 us | 2.6 us | 3.4 us | 2.6 us |
| Translate | 2.6 us | 1.4 us | 2.3 us | 1.3 us |
| Look for a dead copy of the page | 0.12 us | 0.12 us | 0.5 us | 0.5 us |
| Side tables | 0.65 us | 0.6 us | 0.45 us | 0.55 us |
| Write the code, link | 0.47 us | 0.35 us | 0.16 us | 0.17 us |

Both columns have the same warm-up count of 2. With a count of 1 (proposal 5), a
miss in the browser takes 2.2 to 2.4 us.

Proposal 2 and the warm-up rule of proposal 5 together, interleaved:

| | Before | After |
| --- | --- | --- |
| Mypal with an empty tab, until idle, six rounds | 6.4 to 7.6 s | 4.9 to 6.1 s |
| of which misses | 1.7 to 1.9 s | 0.92 to 1.03 s |
| Ubuntu, `/bin/true` 1,500 times, five rounds | 3.0 to 3.6 s | 2.0 to 2.2 s |
| XP process creation, five rounds | 0.41 to 0.53 s | 0.33 to 0.39 s |
| 64-bit Linux, `/bin/true` 1,500 times, five rounds | 0.56 to 0.61 s | 0.55 to 0.60 s |

The static busybox of the 64-bit test finds its blocks again and hardly misses.
The other tests of `bench-xp` and `bench-cpu` are equal within the noise.

- **Search for a dead page:** the 0.9 us in the table above was the price of pages
  that changed hands. Now the search costs time only where it finds something:
  about 6 us for each page in the Linux boot.
- **Side tables:** of the 0.6 us, 0.2 us is the list of keys of the physical page
  and 0.19 us the copy of the source bytes. The first is two cache misses, since
  the guest has used the caches in between. One allocation for all lists of a
  block instead of up to four gained nothing. Keeping the first jump into a block
  in the map itself, without a vector, took 0.1 us off linking.
- **What is left of translation:** decoding and finding decoded instructions 30%,
  the loop over the instructions 13%, `Emit::insn` 13%, the flag effects of each
  instruction 8%, constants 4%.

### 3. Guest page faults delivered inside the VM

Done, see [architecture.md](architecture.md). Interleaved runs before and after,
medians, on the busy Mac:

| | Before | After | |
| --- | --- | --- | --- |
| XP page fault test | 0.184 s | 0.103 s | -44% |
| Ubuntu, `/bin/true` 1,500 times, addresses fixed | 1.06 s | 0.63 s | -41% |
| 64-bit Linux, `/bin/true` 3,000 times | 2.09 s | 1.84 s | -12% |
| XP process creation | 0.368 s | 0.348 s | -5%, about the noise |
| XP file creation | 0.42 s | 0.42 s | equal |

In these tests 99% of the page faults stay in the VM, and 91% over a whole Ubuntu
boot. The rest are mostly the first one at each translated instruction, so code
that is translated again for each process gains less: with addresses randomised,
the Ubuntu test went from 6.8 s to 6.0 s for 1,000 processes, three runs between
5.9 and 7.1 s. Accesses with x87, MMX or SSE state in registers leave, too.

### 4. The system instructions of 64-bit kernels

Done, see [amd64.md](amd64.md#exits-to-the-interpreter): segment registers,
`INVLPG`, `MOV CR3`, `FXSAVE`, `FXRSTOR`, the base MSRs, `LDMXCSR`, `STMXCSR`, and
x87 and MMX code. On top of proposal 3, 64-bit Linux runs `/bin/true` 1,500 times
in 0.34 s instead of 0.53 s (-36%). That is more than the exits themselves took.

### 5. Interpret cold code first

Done, and tuned again for the faster translator: a block is translated the first
time it is reached, and once the code cache has been full, the second time
(`WARMUP_FULL`). `PCSLOP_JIT_WARMUP` sets a fixed count.

Start of Mypal with an empty tab, two to three rounds for each count. The cache
never fills:

| Count | VM, misses and interpreter | Misses | Translations | Code |
| --- | --- | --- | --- | --- |
| 1 | 5.6 to 6.3 s | 1.0 to 1.1 s | 414,000 | 128 MiB |
| 2 | 6.4 s | 1.4 to 1.5 s | 323,000 | 102 MiB |
| 3 | 6.4 to 6.7 s | 1.6 s | 287,000 | 90 MiB |
| 4 | 6.8 to 7.3 s | 1.9 s | 261,000 | 83 MiB |
| 6 | 7.7 to 7.8 s | 2.2 s | 237,000 | 75 MiB |

The first 100 s of Ubuntu 8.04, up to an idle desktop. Randomised addresses give
every process new blocks, and the cache fills:

| Count | Host CPU | Translations | Evicted blocks |
| --- | --- | --- | --- |
| 1 | 44.7, 45.2, 46.8 s | 3.0 M | 1.7 M |
| 2 | 43.3, 43.4, 44.4 s | 1.6 M | 0.54 M |
| 1, then 2 | 43.4, 43.4, 44.7 s | 2.0 M | 0.88 M |
| Before proposal 2, count 2 | 45.7, 46.3, 47.5 s | 1.6 M | 0.54 M |

In an earlier pair of rounds a count of 4 took 0.6 s more than 2.

In the browser a count of 2 saves a translation for the 22% of blocks that run
once. All others pay for an exit and 0.75 us in the interpreter first, for 1.7
stretches of code each, because translated blocks go on past conditional branches
and the interpreter's do not. It would have to be more than twice as fast to
break even. A cache of decoded instructions cannot do that, since at a count of 2
no code runs there twice.

With proposal 1 the interpreter path no longer pays off anywhere it was measured:

| | Count 1 | Count 2 | 1, then 2 (default) |
| --- | --- | --- | --- |
| Ubuntu, first 100 s, two rounds, host CPU | 29.9, 30.0 s | 30.3, 30.6 s | same as 1 |
| Mypal with an empty tab, five rounds, median | 5.4 s | 6.4 s | same as 1 |
| Ubuntu with `--jit-cache 32` | 30.1, 30.7 s | | 30.1, 30.7 s |
| Mypal with `--jit-cache 32`, three rounds, busy | 13.6 to 13.9 s | | 13.7 to 14.0 s |

`WARMUP_FULL`, `Heat` and the count could go, unless a guest turns up that fills
256 MiB with code that runs once. 64-bit guests with randomised programs may be
one until they have proposal 1, too.

### 6. Small ones

- `TEST` or `CMP` with 0 before `JZ` or `JNZ` as one `CBZ` or `CBNZ`, when nothing
  else needs the flags. It drops 2 to 4 instructions. `CFINV` itself costs only
  about 0.3 cycles.
- PF and AF worked out in the side exit that needs them and not on the main path.
- One constant loaded twice for one `CMP` in tier 2.
- `lolvqlmq`, if x87 or SSE regions gain from it.

Expect 0 to 3% from all of these together.

### 7. Tier 2 for 64-bit code

- **Gain:** estimate from the 32-bit table: 5 to 20% for integer code. The 1.9 of
  physics is x87, which 64-bit programs rarely use.
- **Cost:** large. **Order:** after 1 and 4.

### Packages

| Package | Proposals | Can start | Conflicts |
| --- | --- | --- | --- |
| D | 1 for 64-bit code | now | `translate/long.rs`, `runtime/long.rs` |
| E | 6, then 7 | any time | `translate/tier2` only, apart from `CBZ` |

## The earlier proposals

| Proposal | State |
| --- | --- |
| Close the holes in tier 1 and tier 2 | Done. Interpreter time is under 2% in all 32-bit tests outside boot and page faults. The priority register store above was the last large one found |
| MMX and x87 values in registers across a region | Done, except for MMX in tier 2 |
| Regions that follow calls, returns and indirect jumps | Done within a page. Going across pages is worth less than was thought, see `lolvqlmq` |
| Guest page faults inside the VM | Done, see proposal 3 |
| Return ring pointer in a register | Valid but small: at most 2% measured |
| Register allocation across blocks, loop-invariant code | Low value: better coverage and fewer instructions no longer show in the time |
| Tier 2 on a background thread | Not needed at 5 ms in total and 0.4 ms at most |

## Ideas that were weighed

| Idea | Verdict |
| --- | --- |
| Background threads that translate ahead or optimise, as [HQEMU](https://cs.nthu.edu.tw/~ychung/conference/2012-CGO-HQEMU.pdf) does for hot traces | Optimising: no, tier 2 is not a bottleneck. Translating the successors of a block ahead of time: half of the browser's blocks run fewer than 8 times, so most of it would be wasted. Look again after 2 and 5 |
| [Copy-and-patch](https://arxiv.org/abs/2011.13127) or another template translator as the first tier | Rejected for now. An interpreter for cold code costs nothing up front, and decoding, tables and the exit remain either way |
| Code cache on disk, as in [box64](https://box86.org/2025/10/new-box64-v0-3-8-released/) and [FEX](https://phoronix.com/news/FEX-2609-Released) | Later. Proposal 1 removed the addresses from 32-bit user code, which it needs. It would help the second start of a browser, not the first |
| Keeping a copy of each block per address and patching its EIP constants | Not needed after proposal 1. It would leave the VM once for each block |
| Interpreter, then translator, then retranslation where assumptions fail, as in [Transmeta's CMS](https://courses.cs.washington.edu/courses/cse548/08wi/papers/transmeta.pdf) | Already the plan with `jit-warmup` |
| Recognising `memcpy`, `strlen` or CRC loops | Not tested. No such loop was among the hottest blocks of these workloads, except in the tests written for them |
| Detecting wait loops | Not tested. XP's clock chip loop could sleep instead of spinning, which saves power but no time |
| Making the clock chip run faster while XP polls it | Rejected: XP calibrates its timers against it |
| Shorter `INTERP_RUN_TAIL` | Little left to gain: the interpreter is under 2% outside boot |
| Large pages in the shadow tables, contiguous bit, 4 KiB stage-2 granule | Rejected by measurement: 12 to 18% in the worst case for large pages, nothing for the others |
| Removing interrupt polls or the instruction counter | Rejected by measurement: no cycles gained |
| One `TTBR0` for both trees | Would save two `ISB`s for each system call but adds an offset to every kernel address |
| A shadow tree kept for each `CR3` | Done differently: the leaves of eight address spaces are kept and compared with the x86 entries on the way back, see [Mac OS X](#mac-os-x) |
| An LLVM back end | Rejected. [Instrew](https://doi.org/10.1145/3453933.3454022) has 53% overhead against native in user mode, with long compile times and no precise faults |
| Apple's PF and AF in hardware | Not available in a Hypervisor.framework VM |

## Not measured

- Guests with several CPUs: requests between CPUs and what an invalidation
  costs there.
- Interrupt latency and waking up from HLT.
- Misses of the instruction cache, the TLBs and the branch predictor, one by one.
  Only IPC was taken.
- Memory for side tables. By their fields they take roughly 0.5 KiB for a block,
  twice its 272 bytes of code.
- A 64-bit guest with randomised programs, and 64-bit Windows.
- The interpreter's own speed.

## Reproducing

`scripts/bench-xp`, `scripts/bench-cpu` and `scripts/bench-native` are described
in [bench/README.md](../bench/README.md). With `BENCH_STATE=DIR` a single test
takes about 10 s, which makes interleaved pairs of two builds practical. Never
compare numbers from different hours of a shared machine.

The change `mxoxulor` has the tools for translation cost and is not meant to be
merged. `PCSLOP_JIT_CORPUS=FILE` records every block that is translated,
`cargo run --release -p jit --example xlate FILE` translates them again and
prints time, host instructions, allocations and a hash of the output, and the
control command `profile phases` splits the misses.
