# Architecture

pcslop emulates a 2003-era x86-32 PC well enough to run Windows XP SP3, and aims to beat `qemu-system-i386 -accel tcg` on the same machine. It targets macOS on Apple Silicon only. Linux (Ubuntu 8.04) is a second guest, mainly as a more lenient test for the GPU.

## Big picture

```
 macOS process (Rust)                      Hypervisor.framework ARM64 VM
+-------------------------------+         +-------------------------------------+
| device models (chipset, IDE,  |  hvc /  | EL1 runtime (hand-written asm):     |
|   VGA, PIT, PIC, ...)         | <-----> |   exception vectors, shadow-page    |
| x86 decoder + translator      |  exits  |   fault handler, dispatcher         |
| code cache manager            |         | translated code (EL1)               |
| interpreter (reference/slow)  |         | x86 RAM, mapped in two places       |
+-------------------------------+         +-------------------------------------+
```

Translated ARM64 code does not run in the macOS process. It runs inside a Hypervisor.framework VM that we fully own. We provide the VM's exception vectors and stage-1 page tables, so:

- **x86 paging becomes ARM paging.** TTBR0 covers exactly 4 GiB (`T0SZ = 32`) and holds a *shadow* of the x86 page tables. A guest load or store compiles to a single ARM load or store at the x86 linear address. The hardware TLB does the translation, with no software TLB lookup like TCG's.
- **x86 page faults are cheap.** A missing shadow entry raises an ARM data abort, which our EL1 handler takes without leaving the VM. It walks the x86 page table, fills the shadow entry, and returns. If the x86 entry is not present, it delivers `#PF` to the guest instead.
- **Memory ordering is free when we need it.** The `ACTLR_EL1.EnTSO` bit gives x86-TSO in hardware. A guest with one CPU only has to be ordered against our device threads, so we leave TSO off for it: it doubles the cost of an exception (see below). Guests with several CPUs run with it on.

TTBR1 (the high half) holds what the guest must never reach: the runtime, the code cache, CPU state, and a linear map of x86 physical RAM for the page walker. Translated code always forms addresses as zero-extended 32-bit values, so it can never touch the high half.

### Measured on this M4 Pro (`experiments/hvf-probe`)

| What | Cost |
| --- | --- |
| VM exit round trip (`hvc` → `hv_vcpu_run` returns → re-enter) | ~700 ns |
| Exception taken and returned inside the guest, TSO off | ~17 ns |
| Same, TSO on | ~31 ns |
| Message-passing litmus test, 400 M reads, TSO off / on | ~190 M reorderings / 0 |

Other facts we checked:

- Max IPA size is 40 bits.
- Stage-1 tables support a 4 KiB granule, and stage-2 does too with `hv_vm_config_set_ipa_granule` (macOS 26+).
- `HAFDBS = 0`, so the hardware does not set Accessed/Dirty bits. We emulate x86 A/D bits by mapping pages read-only first and taking the write fault.
- Apple's private parity/adjust flag extension (`ACTLR_EL1.EnAPFLG`) is **not** exposed under HVF. We compute PF and AF in software, lazily.

Design rule from these numbers: **anything hot must be handled inside the VM**. A VM exit costs about as much as 40 in-guest exceptions.

## CPU model

- **Models** (`x86/src/cpuid.rs`): Pentium II, Pentium III, Pentium 4 (Northwood) and Core 2, each with one core. `pentium4-ht` has two threads, which the emulator runs as two CPUs (`Model::threads`). A model has its own CPUID, MSRs (`msr.rs`) and SIMD extensions (`isa.rs`): instructions it lacks raise #UD, and the JIT leaves them to the interpreter. The Athlon 64 is the one with long mode; see [amd64.md](amd64.md). XP needs at most PSE, `CMPXCHG8B`, `SYSENTER`, `FXSAVE`, and SSE/SSE2.
- **Privilege mapping:** all translated code runs at ARM EL1. CPL 0 and CPL 3 have a shadow page table tree each, and the one for CPL 3 has only x86 user pages. CR0.WP decides whether a leaf in the tree for CPL 0 is read-only. Changing CPL means switching trees (`TTBR0`), which costs about 12 ns.
- **Segmentation:** XP uses flat 4 GiB segments, except FS (the TEB in user mode, the KPCR in kernel mode). Flat code (32-bit protected mode at CPL 0 or 3, flat CS, SS, DS and ES) costs nothing, and FS gets a base add. Everything else Windows 98 runs is *segmented code*, translated through a general path (`translate/seg.rs`): real mode, V86 mode, 16-bit protected mode, and 32-bit protected mode with segment bases or limits, which is how Windows 98 runs Win32 code (DS, ES and SS on an expand-down segment above 64 KiB that catches null pointers). See "Segmented code" below.
- **Flags:** arithmetic flags live in ARM NZCV wherever possible, using FlagM (`CFINV`, `RMIF`, `SETF8/16`) and storing the carry inverted for subtraction, as Rosetta 2 does. PF and AF come from a saved result and operands only when something reads them. Flag-liveness analysis inside a block removes dead flag work.
- **FPU:** x87 runs on 64-bit doubles in NEON registers (agreed default), and an accurate 80-bit mode built on SoftFloat 3 may come later. FEAT_AFP covers the x86 denormal and flush-to-zero cases. SSE/SSE2 maps onto NEON.
- **Interrupts:** the host raises an interrupt by writing a "pending" word in shared memory. Translated code checks it at block ends and on backward branches (one `ldr` + `cbnz`). `hv_vcpus_exit` is the fallback when the guest is halted or stuck.

## Translator

1. An x86 decoder (shared with the interpreter) reads each instruction of a block once, however often the passes over it ask (`code.rs`), and produces a small IR per basic block, which later grows into traces and superblocks.
2. The eight x86 GPRs stay in fixed ARM registers for the whole block, and EFLAGS and segment state get registers of their own.
3. The ARM64 emitter is hand-written. LLVM and Cranelift translate too slowly for a JIT like this.
4. The translator runs in the host process. A missing block costs an exit plus translation time, and that happens rarely once the guest is warm. Block chaining patches branches directly in the code cache, which is shared host/guest memory.
5. **Self-modifying code:** a physical page with translated code gets a read-only shadow mapping. A write to it faults, which invalidates that page's blocks; the faulting instruction then finishes in the interpreter, so the rest of a block that rewrote itself is translated again. Writes by the interpreter and by DMA reach the JIT through a per-page watch in the board. Any mapping that replaces a valid shadow entry also invalidates its TLB entry; otherwise a stale writable TLB entry lets code change unnoticed.
6. **Pages rewritten often** (four invalidations) switch to self-checking blocks instead: they stay writable, and every block compares its own code bytes on entry and asks to be retranslated when they differ. An instruction that straddles a page end is translated too, with a run-time check of its bytes on the second page.
7. **Copies of a code page:** each block remembers the guest bytes it was translated from. The blocks of an invalidated page are kept, and a miss at the same linear address on another physical page reuses their code when those bytes match. A copy that is still live moves over too, as when a program is started again, until a page that lost its blocks this way has run again twice: then processes take turns with copies of their own, and every copy gets its own translation. XP gives every process a private copy-on-write copy of the code page holding an executable's import table, which otherwise means translating it again per process.
8. **Code that runs once:** a block is translated the first time it is reached, until the code cache has been full. From then on it is the second time (`WARMUP_FULL`), and the interpreter runs the block before that, so that code of no further use does not push out other code. `Heat` counts visits by block key in a table of fixed size. Long string instructions are left to translated code even then, and with several CPUs locked ones are, too. `PCSLOP_JIT_WARMUP=N` sets a fixed count; 1 always translates at once.
9. **The code cache** (`crates/jit/src/cache.rs`) is a ring of up to 4 MiB chunks. When the current one is full, the next one, which has the oldest code, is emptied: its blocks leave the lookup tables and the lists of their pages, jumps into them go back to their slow path, and the epoch bump makes predicted returns and the dispatcher's cache forget them. The rest stays. This happens only while no translated code runs, since that code returns to its caller by address. A recorded jump site carries the number of times its chunk had been emptied, so one that is gone is never patched. `--jit-cache` or `host.jitCache` sets the size, 32 to 512 MiB for each CPU. A branch reaches 128 MiB: blocks further from the runtime than that get there through a few jumps at the start of their chunk, and blocks too far from each other through the dispatcher. Everything is dropped at once only for a restored snapshot, at the start and end of long mode, and when the profiler's counters run out. `status` shows evictions and how full the cache is.

### Interpreter

A plain host-side interpreter comes first, for three reasons:

- It is the correctness oracle. We check it against the SingleStepTests suites and test386, and its 64-bit code against QEMU (`scripts/amd64-test`), and then use it to differential-test the JIT.
- It is the fallback for rare instructions and odd modes (CPL 1 and 2, task switches, privilege changes).
- [Long mode](amd64.md) has a translator, a runtime and an address space of its own in the JIT.
- It boots firmware before the JIT exists.

## Platform and firmware (LLE)

- **Firmware:** SeaBIOS + SeaVGABIOS run as real firmware. We do not emulate BIOS calls at a high level. SeaBIOS is LGPLv3 and runs as a separate ROM image, so its license does not affect ours.
- **Board:** a virtual i440FX + PIIX3/PIIX4 board, the one SeaBIOS knows best. It copies QEMU's "pc" machine, not a real product. `--board bx` swaps in a 440BX with an AGP port for the Radeon or the GeForce 3 (see [gpu.md](gpu.md#bus-agp-on-a-440bx)); our SeaBIOS build carries a small patch for it.
- **Configuration:** goes through QEMU's `fw_cfg` interface (I/O ports `0x510`/`0x511`), so SeaBIOS can run its QEMU code path unchanged.
- **ACPI:** current SeaBIOS no longer builds ACPI tables itself. We build ACPI 1.0b tables (RSDP, RSDT, FADT, FACS and a DSDT encoded by a small AML builder in `crates/pc/src/acpi`) and pass them through `fw_cfg` as QEMU does: `etc/acpi/tables`, `etc/acpi/rsdp`, and the linker/loader script `etc/table-loader`. The DSDT has the PCI root with `_PRT` and PIRQ link devices, the ISA devices, a control-method power button on GPE0 bit 0, and `\_S5`.
  - A PIIX4 power management function at 00:01.3 holds PM1 event and control, the PM timer and GPE0 at I/O 0x600 (where SeaBIOS puts them when a table loader exists), with the SCI on IRQ 9. Writing SLP_EN with the S5 sleep type ends the run, and the control socket's `power` presses the power button.
  - A control-method battery `\_SB.BAT0` (`PNP0C0A`) and AC adapter `\_SB.AC` (`ACPI0003`) mirror the Mac's power state. A helper thread reads IOKit's power-source API and the `AppleSmartBattery` registry entry every 2 s; capacities are in mAh, and the remaining capacity follows the percentage macOS shows. The AML reads twelve 32-bit registers at I/O 0x640..0x66F:

    | Offset | Field | Contents |
    |---|---|---|
    | 0x00 | PSTS | bit 0 battery present, bit 1 AC online |
    | 0x04 | PEVT | pending events, write 1 to clear: bit 0 AC, bit 1 battery status, bit 2 battery info |
    | 0x08 | BSTA | `_BST` state: bit 0 discharging, bit 1 charging, bit 2 critical |
    | 0x0C | BRAT | present rate (mA), 0xFFFFFFFF if unknown |
    | 0x10 | BRCP | remaining capacity (mAh) |
    | 0x14 | BPVL | present voltage (mV) |
    | 0x18 | BDCP | design capacity (mAh) |
    | 0x1C | BFCP | last full charge capacity (mAh) |
    | 0x20 | BDVL | design voltage (mV) |
    | 0x24 | BWRN | warning capacity (10% of full) |
    | 0x28 | BLOW | low capacity (2% of full) |
    | 0x2C | BGRN | granularity (1% of full) |

    A change in AC state, charge state, presence, capacity or whole percent sets PEVT bits and raises GPE0 bit 1, and `\_GPE._E01` sends `Notify(AC, 0x80)`, `Notify(BAT0, 0x80)` or `Notify(BAT0, 0x81)` for each bit. `--battery host|off|PERCENT[:ac]` picks the source at start (`off` means no battery, on AC), and the control socket's `battery` shows it or changes it with the same argument.
  - XP was installed with **no ACPI and no MP table** ("Standard PC" HAL, PIC + PIT). An installed XP keeps its HAL, so neither the ACPI tables nor the MP table SeaBIOS now builds changes it.
  - With the APICs present, a MADT lists the local APIC, the I/O APIC, IRQ 0 on input 2 and level-triggered IRQs 5, 9, 10 and 11, and the DSDT declares the CPU as `\_PR.CPU0`. A fresh XP install picks the ACPI Uniprocessor HAL (halaacpi), and the processor object loads intelppm.sys, which reads `MSR_EBC_FREQUENCY_ID` (0x2C) on any family 15 CPU.
- **Floppy:** an 82077AA at 0x3F0 on IRQ 6 with up to two drives, moving sectors over ISA DMA channel 2 (two 8237s at 0x00 and 0xC0, page registers at 0x81-0x8F). A command moves all its sectors at once and raises the interrupt straight away. CMOS 0x10 and 0x14 tell SeaBIOS which drives exist. Without `--fda`/`--fdb` the controller still answers, with no drives, so Windows' floppy driver does not wait out its timeout. The disk images are not cloned into snapshots; the drives keep the images given on the command line.
- **Boot order:** the `bootorder` fw_cfg file lists SeaBIOS device paths (`/pci@i0cf8/isa@1/fdc@03f0/floppy@0` and so on); the boot menu is fw_cfg key 0x0e plus `etc/boot-menu-wait`.
- **Interrupt controllers:** two 8259s, a local APIC at `0xFEE00000` and an 82093AA I/O APIC at `0xFEC00000`. ISA IRQs drive both the 8259s and the I/O APIC (IRQ 0 on input 2, as in QEMU); PIRQA..D also drive I/O APIC inputs 16..19. The 8259 reaches the CPU through LINT0 set up as ExtINT, which SeaBIOS does. The APIC timer runs from a 100 MHz bus clock and is polled with the other timers. SeaBIOS builds the MP table from what it reads back.
- **Clock ticks:** the APIC HALs keep Windows' clock by counting RTC periodic interrupts, and the Standard PC HAL by counting PIT ticks. The RTC and the PIT both remember ticks that came due while the emulation thread was busy and deliver them one per acknowledgement (the PIC or I/O APIC taking IRQ 0, a read of RTC register C), up to 1000, so the guest's clock keeps pace with the PM timer and the TSC.
- **Serial:** 16550A UARTs: COM1 at `0x3F8` (IRQ 4) always, and COM2 `0x2F8` (IRQ 3), COM3 `0x3E8` (IRQ 4) and COM4 `0x2E8` (IRQ 3) for each further `--serial`. Ports that share an IRQ OR their lines together. Each port present has a `PNP0501` device in the DSDT, and SeaBIOS finds them by probing. The control socket's `serial LINE` types into COM1. Linux takes `console=ttyS0`.
  - A `tcp:HOST:PORT` port dials from a thread of its own, dials again a second after a hangup, and hands received bytes to the emulation thread as events. What the guest sends goes through a channel to a writer thread, so a slow peer never stalls the vCPU; bytes sent while the line is down are lost.
- **Hot MMIO and ports, handled inside the VM:** APIC TPR, PIC EOI, and PIT counter reads. Everything else exits to the host.
  - The ACPI HAL touches the TPR on every IRQL change, about 400k times a second while booting. The host leaves the linear page that maps the APIC unmapped in the shadow tables and records it in the CPU state block; the fault handler then serves 32-bit TPR loads and stores at CPL 0 from a copy of the TPR there. The host also publishes the priority class of the highest request that only the TPR holds back, and a TPR store below it sets the pending word.
  - The other registers come from `ApicImage`, which the host fills before each entry. Reads of registers that only the host changes, and writes of the value a register has, need no exit. An EOI stays in the VM when it ends a single edge-triggered interrupt and nothing else waits. A write of the timer's initial count is kept with the time it was made. The host does both at the next exit.
- **IDE disk I/O:** bus master transfers and FLUSH CACHE of drives backed by image files run their `pread`, `pwrite` and flush on a thread of their own (`ide::worker`), as a host disk read takes tens of microseconds and a flush up to milliseconds. On macOS a flush is `F_BARRIERFSYNC`, so after a power cut the image may miss the newest writes but is consistent. The emulation thread walks the PRD table and gathers the data of a write when the engine starts, then returns to the guest with the bus master active and DRQ set (BSY for a flush). When the worker finishes it unparks the emulation thread and kicks the vCPU; `Board::tick`, or the next read of an IDE port, copies read data into guest RAM through the same path as before (so the JIT's code watch sees it), sets the status bits and raises the interrupt. A write to the channel's ports, a medium change and a snapshot wait for the worker first, so snapshots never hold a transfer in flight. `PCSLOP_IDE_SYNC=1` keeps all I/O on the emulation thread, which is also what the unit tests use unless they start the worker.
- **PC speaker** (`crates/sound/src/speaker.rs`): the PIT reports each change of what drives the speaker (channel 2 through port 0x61) with its time. The player renders it a little later, on top of the sound card, averaging the line over each sample, so that speech played by pulse width works too. On the P4B, writes to port 0xE1, with which Award BIOSes time their beeps, take a microsecond around a beep.
- **Sound:** an Intel 82801AA AC'97 controller (8086:2415) at 00:04.0 on PIRQD, with a codec that reports itself as a SigmaTel STAC9700 and supports variable-rate audio. It follows QEMU's `hw/audio/ac97.c`. `--no-audio` leaves it out. XP binds its built-in `ac97intc` driver (`wdma_int.inf` matches `PCI\VEN_8086&DEV_2415` with any subsystem ID), and Linux uses `snd-intel8x0`.
  - The bus masters run on a thread of their own (`ac97::Worker`), every millisecond, so they keep time while the emulation thread is busy with JIT exits, MMIO or GPU work. The controller sits behind a mutex that the guest's NAM/NABM accesses, the worker, `reset` and save states share; INTA# is mirrored in an atomic that the board reads when it routes PCI interrupts. When the worker raises INTA# it unparks the emulation thread and kicks the vCPU out of the VM, and the next `Board::tick` delivers the interrupt. The worker reads and writes guest RAM directly; pages it writes go to the JIT's code watch on the next tick. `PCSLOP_AUDIO_SYNC=1` keeps the old model, with `Board::tick` running the bus masters, which is also what the unit tests use.
  - PCM out runs at its sample rate in host time, so CIV and PICB advance smoothly (about 48 frames a millisecond at 48 kHz) and buffer-completion interrupts come on time. It feeds a ring that the AudioUnit render callback drains on CoreAudio's thread, resampling linearly to the device rate. The ring is held at a fixed latency, `--audio-latency MS` (60 by default): whenever it falls below three quarters of that, as at the start or after the guest fell behind, the bus master tops it up from guest memory at once, and otherwise it runs up to 0.5% fast or slow to hold the level, which absorbs drift between the host clock and the device clock without changing pitch. A ring at twice the latency holds playback. An empty ring plays silence and never stalls the guest; a guest that runs out of buffers gets DCH, CELV and LVBCI as on hardware, and raising LVI resumes from the next buffer.
  - A stall of the emulation thread is covered by the ring plus what the guest has queued past CIV, since the worker keeps playing the guest's buffers while the guest cannot refill them. XP's driver queues 20 to 40 ms; Half-Life with 60 ms stalls every 250 ms plays without a gap at the default latency. Longer stalls need a longer `--audio-latency`, at the cost of delay.
  - PCM in and the mic record silence at their sample rate in host time.
  - The AudioUnit API is used directly, through a few lines of FFI, rather than `cpal`: it needs no dependencies, and the DefaultOutput unit follows changes of the default output device.
  - `--audio-wav PATH` records what the player takes from the ring, silence for an empty ring included, at the first sample rate it uses, so underruns show up as gaps. `--audio-silent` plays nothing but keeps real-time pacing, using a wall-clock thread in place of CoreAudio. `status` reports the ring's level and how often it ran dry, and the control command `stall MS EVERY_MS` sleeps the emulation thread to test this under load.
- **Sound Blaster Live! Value** (`crates/emu10k1`): Creative's CT4830 (1102:0002, subsystem 1102:8026) for any PCI slot, with its game port (1102:7002) as the second function and no joystick connected. XP's built-in `emu10k1m.sys` and Linux's `snd-emu10k1` load by themselves.
  - Each of the 64 voices reads its samples from guest memory through the page table, and has the cache, pitch, envelopes, LFOs, filter and loops of the chip. XP plays both PCM and MIDI on them. Voices are rendered 16 frames at a time.
  - The FX8010 interpreter runs the driver's own microcode once per frame, with internal and external TRAM. The driver's program is what mixes the voices, so without it the card is silent.
  - The chip runs at 48 kHz on a worker thread like the other sound cards. After the outputs have been silent for as long as the delay lines are, voices and DSP rest until the driver writes a register.
  - A machine can have this card and other sound. Each source has its own ring, and the player adds them.
  - Only the front outputs are heard. The rear and digital outputs go nowhere, the recording engines record silence, and the MIDI port only acknowledges commands. The chip can catch accesses to the ports of a Sound Blaster 16 for DOS without Windows, which is not emulated.
- **Xbox controller** (`usb::XboxController`): a USB hub (`hub.rs`) with a Controller S (`gamepad.rs`) on its first port and two slots for memory units (`memory_unit.rs`, USB mass storage over a file). Snapshots plug controllers in and out to match, and name a memory unit's file without holding its contents. The `pad` command drives it on any board. Tested with Linux 2.6.24's `xpad` behind the nForce 410's OHCI controller.
- **nForce Ethernet** (`net::Nvnet`): the Xbox's 10DE:01C3 with an ICS1893 PHY. It is only ever built in. Tested with Linux 2.6.24's `forcedeth`. Later nForce chips with other descriptors are not covered.
- **Printer:** `--printer DIR` plugs an HP Color LaserJet 4550 into a free USB port through a USB to parallel cable, and each job becomes a PDF in `DIR`.
  - The cable (`usb::ParallelCable`) has the descriptors of a WCH CH340S cable. It holds any `parallel::Peripheral`: a device seen as bytes, status lines and an IEEE 1284 device ID, which knows nothing of USB. An emulated parallel port could hold the same one, doing the strobe and acknowledge lines and nibble mode itself.
  - The printer (`crates/printer`) answers PJL and PostScript query jobs, and ends a job at a UEL, a Ctrl+D or after 60 seconds of silence. As on the real one, binary PostScript has to quote its Ctrl+Ds (TBCP). `models.rs` describes the models.
  - Windows makes its hardware ID from a checksum of the manufacturer and model in the device ID, and by the genuine ones XP picks its PCL driver. XP and Vista compare only the first three letters of MFG and MDL and use the last field, so `MFG_PS` and `MDL_PS` lead XP to its PostScript driver while Linux and Mac OS X read the genuine fields. Vista's PostScript driver wants another checksum, so there the driver has to be picked by hand.
  - One thread writes each job to a file at once, and another has Ghostscript (`--ghostscript`, the `PATH`, Homebrew or Nix) turn it into a PDF in its SAFER mode, with limits on time, memory and disk. If that fails, takes more than 2 seconds after the machine stops, or there is no Ghostscript, the `.ps` file stays. PCL jobs are saved as they are.
- **Network:** up to eight cards, in slots 3, 5, 6, 8, 9, 10, 11 and 12 in `--nic` order, each on its own INTA#. The default is one Realtek RTL8139C+ (10EC:8139, revision 0x20) at 00:03.0, with the same registers behind an I/O BAR and a memory BAR, on PIRQC (IRQ 11 or I/O APIC input 18). `--no-net` leaves it out. `model=ne2k_pci` is a Realtek RTL8029AS (10EC:8029), a DP8390 with 16 KiB of buffer RAM behind a remote DMA data port and only an I/O BAR, after QEMU's `hw/net/ne2000.c`. The card is a port of QEMU's `hw/net/rtl8139.c`: the receive ring and four transmit descriptors that XP's built-in `rtl8139.sys` (`netrtsnt.inf`) and Linux's 8139too use, and the C+ descriptor rings with checksum, segmentation and VLAN offloads that Linux's 8139cp uses.
  - Behind the card is libslirp, the stack under QEMU's `-netdev user`, with QEMU's layout: the guest gets 10.0.2.15 by DHCP, the gateway 10.0.2.2 is the host's loopback, and 10.0.2.3 forwards DNS. `hostfwd=tcp::2222-:22` forwards a host port (on 127.0.0.1 unless an address is given) into the guest.
  - `socket,mcast=` is QEMU's multicast hub: every datagram on the group is one Ethernet frame. The socket binds `0.0.0.0:PORT` with SO_REUSEPORT, since macOS cannot send from a socket bound to the group address, joins the group with loopback on and TTL 1, and a thread queues what arrives and wakes the emulation thread. Frames with the card's own source MAC are its own coming back through loopback, and are dropped.
  - libslirp is not thread-safe, so it gets its own thread, which sleeps in poll(2) on its sockets and a wake-up pipe. Guest frames go into a queue and wake that thread; frames for the guest go into another queue that `Board::tick` drains into the card. When that queue fills from empty, the network thread unparks the emulator thread if it sleeps in HLT and kicks the vCPU, so a frame does not wait for the next timer. The vCPU never blocks on the network.
  - Every register access is a VM exit. Pulling 100 MB from a host web server: Ubuntu 8.04 gets 11 to 12 MB/s with either driver, its CPU saturated, at 3.9 register accesses per frame with 8139too (port I/O) and 0.9 with 8139cp (MMIO); XP gets about 40 MB/s at 3.5 per frame.
- **Hot MMIO and ports, handled inside the VM:** APIC TPR (if we move to an APIC HAL), PIC EOI, and PIT counter reads. Everything else exits to the host.
- **Device threads:** the board and its devices live on the emulation thread. Some devices hand work to threads of their own: the network card (libslirp, above), the AC'97 output (CoreAudio's render thread) and the Radeon's command processor, which runs the ring, the 2D and 3D engines and Metal encoding on a worker so a `CP_RB_WPTR` write returns at once (see [gpu.md](gpu.md#command-processor-thread)). The GeForce 3 has the same kind of worker. Each wakes the emulation thread and kicks the vCPU when it needs an interrupt raised; the board raises it at its next `tick`.

## Window

The window runs on the main thread, as AppKit requires; the emulation thread publishes each changed frame (`0x00RRGGBB` pixels) in `Shared.frame` and wakes the window's event loop through a winit `EventLoopProxy`. Otherwise the loop sleeps, waking twice a second to put the MIPS rate in the title.

- **Window and input:** winit 0.30 (`crates/pcslop/src/window`). There is no menu bar, so every Cmd chord reaches the guest. The window fits itself to each new guest resolution with `request_inner_size`, keeping its top-left corner, unless it is maximized or in full screen; the size is the picture's own, scaled down to 95% x 90% of the screen.
- **Drawing:** a `CAMetalLayer` backs the window's NSView, with `displaySyncEnabled`, the window's backing scale as `contentsScale` and a drawable as large as the view in pixels. A new frame is copied into a BGRA8 texture (the frame's bytes are B, G, R, unused), and a full-screen triangle draws it into a viewport that letterboxes it with black bars. When a whole-number scale fills at least 99% of the space, the picture is drawn at that scale with nearest-neighbour sampling, so an 800x600 desktop in an 800x600-point window on a Retina screen stays pixel-sharp; any other scale is filtered linearly. The layer is tagged sRGB, so colours look the same on wide-gamut displays. Nothing is drawn unless a frame, the size or the scale changed.
- **Keyboard:** winit's physical key codes map to PS/2 set-1 scancodes for a US layout (`keys.rs`), Cmd as the Windows key. macOS key repeat goes to the guest as repeated make codes, as a PS/2 keyboard's typematic repeat would. Caps Lock sends a whole keystroke for each change, because macOS reports it as a toggle. When the window loses focus, every key the guest still sees held is released.
- **Game controllers:** `window/gamepads.rs` reads them through Apple's GameController framework and runs their motors through Core Haptics. Controller 1 is the guest's gamepad 1. The shoulder buttons are white (left) and black (right). `pads.rs` adds the keyboard to gamepad 1 on a machine that has an Xbox controller and no keyboard, in xemu's layout: A, B, X, Y, arrows for the D-pad, Return for Start, Backspace for Back, 1 and 2 for white and black, 3 and 4 for the sticks' buttons, E, S, D, F and I, J, K, L for the sticks, W and O for the triggers. More game controllers plug in gamepads 2 to 4 there.
- **Pointer:** absolute cursor positions go through the same letterbox as the drawing to the USB tablet; the guest falls back to PS/2 motion while it has no tablet driver. Wheel line deltas count as detents and trackpad pixel deltas as one detent per 20 points, with the remainder carried.
- **Mouse capture:** Ctrl+Option+G, a click (`--capture-mouse click|auto`) or the `capture` command captures; the toggle, the click and focus loss are decided in `capture::decide`. Capturing warps the cursor to the window's centre, locks it with `CursorGrabMode::Locked` and hides it; motion comes from winit's raw `DeviceEvent::MouseMotion`, so no event tap or Input Monitoring permission is involved. The click that captured is kept from the guest until it is released.

## Remote display (VNC)

`--vnc [ADDR:]PORT` starts an RFB 3.8 server beside the window or `--headless`. It serves the frame that the window shows and `shot` saves. Updates carry only the 32x32 tiles that changed since the client's last update. Each client gets whichever of ZRLE, Tight (lossless: fill, two-colour, palette and full-colour rectangles) and Raw comes first in its SetEncodings list, and keeps its zlib streams for the whole connection. A full 1440x900 XP desktop is about 5.2 MB in Raw and 1.1 to 1.9 MB in ZRLE or Tight, depending on how much of the photographic wallpaper shows. Typing costs about 80 bytes a character in ZRLE. When the guest changes mode, clients that support DesktopSize get the new size; other clients keep their first size, cropped or padded. Keysyms map to PS/2 scancodes for a US layout. The pointer drives the USB tablet, or PS/2 relative motion until the guest's tablet driver runs. `PCSLOP_VNC_PASSWORD` turns on classic VNC authentication (a DES challenge on the first 8 password bytes). It does not encrypt the session.

## Boards, chipsets and devices

`crates/pc` splits a machine into layers, so that a new board is one file that picks parts and wires them:

- **`core.rs`:** what every board has and devices share: guest RAM with its written-code tracking, the clock, the interrupt controllers, the PCI bus, ISA DMA, the A20 gate, the firmware ROM with its shadowing, and the AGP aperture.
- **`device.rs`:** the `Device` trait. A device says which ports and addresses it claims and gets `&mut Core` with each access, tick and reset. The board keeps devices behind typed handles, so host-side code can still reach a particular one.
- **`address_map.rs`:** finds the device behind a port or address from the claims, and is rebuilt when the guest moves a BAR. Ranges that follow a PCI register win over fixed ones.
- **`pci_bus.rs`:** the PCI functions, the buses behind bridges, and the way from an interrupt pin through a board's wiring and its chipset's router to an IRQ.
- **`chipset/`:** the host bridges and south bridges, with the registers that change how the rest of the board behaves (PAM, PIRQ routing, AGP).
- **`boards/`:** one file for each board family, saying which chipset, devices and slots it has.
  `boards/mod.rs` has a `Spec` per board (its ROMs, CPUs, memory slots, card slots and serial ports) and refuses parts that do not fit. The virtual boards run SeaBIOS and take anything we have; a real board takes what its slots and sockets take.
- **`seabios.rs`:** what SeaBIOS needs from a board and a vendor BIOS does not: the `fw_cfg` files, ACPI tables and CMOS contents.
- **`roms.rs`:** finds ROM images in the ROM folders by length and SHA-256, so file names do not matter.
- **`nonvolatile.rs`:** keeps what a real board has while it is off, as files in the `--nvram` directory: CMOS, standby state, and the flash chip once the guest changed it. A file is written within a second of a change. A run that continues from a snapshot keeps nothing.
- **`board.rs`:** the assembled board. It implements the CPU's `Bus` and what the host does to a machine: keys, disks, frames, save states.

**From a file to a board:** `crates/pcslop/src/machine.rs` reads [machine files](machine-format.md). The file, the options and `--set` all become changes to one JSON value, which is then checked once against the board's `Spec`. `--list-hardware` prints the same specs, and the Mac app builds its settings from that, so a new board shows up there without Swift code.

### ASUS P3B-F

`--board p3bf` is an Intel 440BX (82443BX, PIIX4E) board for the Pentium II and III, running ASUS's Award BIOS 1008 beta 004 unmodified. It has no I/O APIC and no sound, so Windows needs an installation with the PIC HAL.

- **SMM** (`chipset/piix4.rs`): a write to the APM port raises an SMI even while EOS is clear, which the BIOS relies on to move SMBASE. EOS only holds back causes that are still pending and USB legacy requests. The BIOS also reads and writes its flash chip from SMM.
- **SMBus** (`boards/as99127f.rs`, `boards/clock_gen.rs`): SPD EEPROMs, the AS99127F hardware monitor with its two temperature sensors, one of which can reset the board, and the ICS9250-08 clock generator.
- **DRAM setup** (`chipset/i440.rs`): the BIOS tries DRAM types and row sizes until memory answers. Our RAM always answers, so the row boundaries and the DRAM type are fixed to what fits the modules, as in 86Box.
- **Keyboard controller** (`i8042.rs`): AMI's firmware, whose extra commands the BIOS waits for.

### ABIT BP6

`--board bp6` is an Intel 440BX (82443BX, PIIX4E) board with two sockets for the Celeron, running ABIT's Award BIOS RU unmodified. It shares the bridges with the P3B-F and adds an I/O APIC, so Windows can use both CPUs. `boards/abit_bp6.rs` follows 86Box's machine.

- **SMM:** SMI# goes to CPU 0 alone. The BIOS gives every CPU that enters SMM the same SMBASE, so two of them would share one save area.
- **Timers during delay loops** (`Bus::time_passed`): the BIOS arms the PIT and expects its interrupt within one `loop` instruction, which we run as a single delay.
- **ACPI** (off by default in ABIT's Setup): the tables put PM1_CNT at port 0x4040, which no chip decodes. The PIIX4's device monitor 13 (`chipset/piix4.rs`) raises an SMI for it, and the BIOS's handler repeats the access on the real register with the value from the saved EAX.
- **Resets:** the BIOS restarts the board with a write to port 0xD90.
- **Second IDE controller** (`hpt366.rs`): the HighPoint HPT366, with nothing connected to it.
- **Super I/O** (`super_io.rs`): the BIOS turns the serial and parallel ports off and reports a conflict if they still answer.
- **Flash chip** (`flash.rs`): a Winbond W29C020, which is written in pages of 128 bytes. The BIOS writes it below 1 MiB, too.

### ASUS A7V133

`--board a7v133` is a VIA KT133A (VT8363A, VT82C686B) board for Socket A Athlons, running ASUS's Award BIOS 1009 unmodified. It has no I/O APIC. The BIOS never touches the local APIC, which an Athlon starts with switched off in `APIC_BASE`, so Windows needs an installation with the PIC HAL. The Promise IDE controller of some A7V133s and the south bridge's modem function are left out.

- **Memory below 1 MiB** (`msr.rs`): an Athlon itself decides what reaches RAM between A0000 and FFFFF, with two bits in each byte of its fixed-range MTRRs, and hides SMRAM with `SMM_MASK`. The CPU tells the board through `Bus::set_legacy_memory`, and that goes before the chipset's shadow registers. The BIOS switches single 4 KiB pages. Only 16 KiB that are RAM throughout get mapped into the VM, and the JIT drops its blocks there when the routing changes.
- **DRAM setup** (`chipset/vt8363.rs`): the BIOS finds each side of a module by moving it to an address of its own. While the bank registers leave gaps, the board decodes RAM rank by rank and everything runs in the interpreter (`Bus::ram_in_place`).
- **South bridge** (`chipset/vt82c686.rs`): ISA bridge with a Super I/O, IDE, two USB controllers, power management with SMIs, SMBus and a hardware monitor.
- **SMBus:** SPD EEPROMs, a clock generator and the same AS99127F as on the P3B-F. The BIOS switches the board off when that is missing.
- **Sound** (`crates/ac97/src/via.rs`): the south bridge's own AC'97 controller (1106:3058, function 5) on PIRQC with a VIA VT1612A codec. Its registers differ from Intel's: the codec sits behind one command register, and playback pauses after a table entry with the FLAG bit until the guest clears the status. Playback makes up for that wait from the host's queue. The BIOS can hide the function (bit 2 of register 0x85 in the ISA bridge). XP brings its own `VIAudio` driver, and Linux uses `snd-via82xx`. The capture stream records silence, the FM stream runs unheard, and the Sound Blaster, FM, MIDI and game ports are left out.

### ASUS P4B

`--board p4b` is an Intel 845 (82845 MCH, ICH2) board running ASUS's Award BIOS 1012 unmodified. The BIOS finds everything by probing, so the board has what it probes for:

- **SMBus** (`boards/asus_p4b.rs`): SPD EEPROMs that describe the machine's memory modules as PC133 DIMMs, the clock generator that JumperFree programs, the ASB100 hardware monitor, and ASUS's own ASIC. The ASIC remembers in standby that the board has booted; without that the BIOS assumes a new CPU and stops at its CPU speed menu. The BIOS's SMI handler also cuts the power through it at the end of an ACPI shutdown.
- **SMM** (`x86::smm`): SMIs come from the APM port, from sleep requests and from the USB controllers. The BIOS takes the USB interrupts as SMIs through the USB legacy support register (0xC0), which also turns their INTx off. SMM code runs in the interpreter, and SMRAM is the RAM behind the VGA window.
- **Flash** (`flash.rs`): the BIOS keeps its ESCD in the ROM chip and reprograms it with SST's command sequences.
- **Super I/O** (`super_io.rs`): the configuration registers that the BIOS and the ACPI methods use to describe the ports. The ports themselves are fixed.
- **Interrupts:** the BIOS's `$PIR` table says which PIRQ each slot has. In APIC mode the SCI goes to I/O APIC input 22, by ACPI_CNTL.
- **Clock change:** after JumperFree programs a new speed it halts with interrupts off and waits for a reset. The board resets a CPU that halts like that.

### ASUS P4P800

`--board p4p800` is an Intel 865PE (82865PE MCH, ICH5) board with DDR memory, running ASUS's AMI BIOS 1019 unmodified. ICH5 is close enough to the P4B's ICH2 that `chipset/ich5.rs` only says where they differ. The 3Com network chip is left out and the Serial ATA ports are empty. `--cpu p4-ht` is a 3.0 GHz Pentium 4 with an 800 MT/s bus and Hyper-Threading.

- **CPU-only reset** (`chipset/i865.rs`): the BIOS sets a bit in the MCH's hidden device 6 and halts. The chipset then resets the CPU, and only that, to give it new power-on settings.
- **Bus speed** (`boards/asus_p4p800.rs`): the BIOS programs the clock generator, then halts until its watchdog resets the board. It compares the speed that the CPU asks for in three places, which have to agree: the MCH, the clock generator and the CPU's `EBC_FREQUENCY_ID` MSR.
- **Hyper-Threading:** SMI# goes to both threads, except to one that waits for its STARTUP. The BIOS moves the second thread's SMBASE with an SMI that the thread sends itself, to 0x98200, so the save areas of the two overlap in one 64 KB segment. It starts the thread and gives it 1 ms, measured with port 0x61, before it looks whether the thread is done. Such delays therefore take real time while another CPU is busy (`CpuBus::wait_for_port`). The CPU-only reset takes both threads along, which keeps their time-stamp counters together.
- **SMBus:** SPD EEPROMs that describe DDR333 modules. The BIOS reads the clock generator through ICH5's 32-byte block buffer.
- **USB** (`ehci.rs`): four UHCI controllers and an EHCI controller whose ports have nothing in them, so devices stay on the UHCI ones.
- **Refresh signal** (`pit.rs`): the BIOS halts if bit 4 of port 0x61 is not high and low for about the same number of reads. Reads of that port take 1 µs, as on the real bus, and the signal moves on by no more than that between two reads, so a pause of the emulator does not show.

### Sony VAIO PCV-RX360DS

`--board rx360ds` is ASUS's CUSL-LV, an Intel 815E (82815 GMCH, ICH2) board that ASUS built for Sony, running Sony's Award BIOS 1004 unmodified. The built-in graphics (`chipset/i815.rs` has the GMCH in its AGP mode) and the FireWire controller are left out. The BIOS never uses the I/O APIC, so Windows needs an installation with the PIC HAL.

- **Clock ratio** (`chipset/ich2.rs`): the BIOS writes the CPU's clock ratio to FREQ_STRAP in the LPC bridge and resets the board until it reads the value back. The battery keeps that register over resets.
- **Super I/O** (`super_io.rs`, `boards/w83627thf.rs`): a W83627HF, whose hardware monitor scales the negative voltages differently from the P4P800's W83627THF. The BIOS reports an error if one is out of range.
- **Network** (`Board::add_onboard_lan`): an RTL8139 that is always on the PCI bus. Without a card in the machine's `lan` slot it has no cable in it.
- **Sound** (`crates/ac97/src/codec.rs`): the ICH2's AC'97 controller with a Crystal CS4299, whose subsystem IDs the BIOS fills in.

### AOpen i945GTm-VHL

`--board i945gtm` is a desktop board for the Core Duo, with an Intel 945GT (82945GT GMCH, ICH7-M DH) and DDR2 memory, running AOpen's Award BIOS 1.05 unmodified. Hard disks are on Serial ATA and the CD-ROM drive is on the one parallel ATA channel. The VGA, a [Radeon X300](gpu.md#radeon-x300-rv370) or a [Radeon X1600](gpu.md#radeon-x1600-rv530) sits in the PCI Express x16 slot. The chipset's own graphics, the network chips and FireWire are left out.

- **PCI Express** (`pci_bus.rs`): PCIEXBAR puts the configuration space of all functions, 4 KB each, into a window in memory. The six root ports of the ICH7 have nothing on their links.
- **Memory controller** (`chipset/i945.rs`): the BIOS looks for the edges of the data strobes by moving the receive enable signal in small steps, so the MCH works out from the delay registers what the strobes look like at that moment. `PCSLOP_MCH_TRACE=1` logs its registers.
- **TSEG:** 1 MiB at the top of RAM holds the SMM handler, and only code in SMM reaches it. `SharedVm::set_hidden_ram` unmaps it, so that translated code goes to the bus. SMM also ignores the A20 gate: the BIOS takes SMIs while A20 is masked.
- **SMM save area** (`x86::smm`): the BIOS wants revision 3.0007h and reads from the I/O state field which port access raised the SMI.
- **Chipset configuration registers** (`chipset/ich7.rs`): a block of memory that switches functions of the hub off, routes their interrupts and turns the HPET on.
- **Disk channels** (`storage.rs`): a channel answers at the usual ports, at its BARs or not at all, as its configuration registers say.
- **Sound:** HD Audio with the Mac mini's STAC9221 in place of the board's Realtek ALC882.
- **Not there:** SATA's combined mode and AHCI, the lock bit of SMRAM, and XD and VMX in the CPU.

### Gigabyte GA-K8N51GMF

`--board k8n51gmf` is a Socket 754 board with NVIDIA's GeForce 6100 (C51) and nForce 410 (MCP51), DDR memory and a 1.6 GHz Sempron 2800+ whose core has no AMD64, or a 2.2 GHz Athlon 64 3200+ with `--cpu athlon64` (see [amd64.md](amd64.md)), running Gigabyte's Award BIOS F9 unmodified. Hard disks are on Serial ATA and the CD-ROM drive is on the first of two parallel ATA channels. The VGA, a Radeon X300 or a Radeon X1600 sits in the PCI Express x16 slot. The chipset's own graphics, its network controller and FireWire are left out. NVIDIA published no manual, so what the chipset does comes from the BIOS's code and ACPI tables, from dumps of real boards and from Linux's drivers.

- **Processor** (`chipset/k8.rs`): a K8 brings its own northbridge, four PCI functions on device 18h with the HyperTransport links, the address map and the DRAM controller. Memory is in one piece from 0 on whatever the BIOS programs, except for the hole below 4 GB.
- **HyperTransport** (`chipset/hypertransport.rs`): both NVIDIA chips are on one chain, and the BIOS moves them to other device numbers through their capabilities.
- **Interrupts** (`chipset/mcp51.rs`): most functions have an interrupt link of their own. The links go to the 8259s or to the I/O APIC's pins 16 to 23. The PCI functions and the slots take the links that the ACPI tables name.
- **System control ports** (`chipset/mcp51.rs`): four blocks of I/O ports hold power management, SMIs, general-purpose pins and NVIDIA's own switches. `PCSLOP_MCP_TRACE=1` logs them.
- **USB** (`usb::ohci`, `ehci.rs`): an OHCI controller with eight ports, and an EHCI controller whose ports have nothing in them, so devices stay on the OHCI one.
- **Disk channels** (`storage.rs`): NVIDIA's bus master registers for parallel ATA, and Serial ATA that behaves like it, with its status registers in a memory BAR.
- **Sound** (`crates/ac97`): an Intel-like controller with a fourth bus master for S/PDIF, and a Realtek ALC850. The surround outputs are not mixed in.
- **Tested:** Windows XP SP3 with the ACPI APIC HAL and the X1600, and Ubuntu 8.04, both with sound and turning themselves off.

### Apple iMac4,1

`--board imac41` is the first Intel iMac (early 2006, 17-inch), here with the 2.16 GHz Core Duo that Apple offered in the larger one, a Mobile Intel 945 and a built-in [Radeon X1600](gpu.md#radeon-x1600-rv530). It runs Apple's own firmware, version IM41.0055.B08: 32-bit EFI with a PC BIOS module (CSM) for Windows. Hard disks are on Serial ATA and the CD-ROM drive is on parallel ATA. The keyboard and the pointer are USB devices, since there is no keyboard controller, no floppy controller and no serial port. AirPort, Bluetooth and the camera are left out.

- **SPI flash** (`spi_flash.rs`, `chipset/ich7.rs`): the firmware is in an SPI chip behind the ICH7's SPI controller, and keeps its EFI variables there. `--nvram` keeps the chip's contents.
- **UUID:** a new flash chip gets a random `platform-uuid` variable, which Mac OS X uses as the machine's hardware UUID. Machines with their own `--nvram` keep it.
- **SMC** (`smc.rs`): the keys that this model's firmware and Mac OS X read, as fixed values. The OSK is not among them. Mac OS X's own programs need it, Windows does not.
- **Embedded controller** (`embedded_controller.rs`): Apple's ACPI tables talk to one at ports 62h and 66h, and Windows restarts and turns off only if it answers.
- **Ethernet** (`crates/net/src/yukon2.rs`): a Marvell Yukon 88E8053 (11AB:4362) behind the ICH7's first root port, always there like the graphics chip. Without a card in the machine's `lan` slot it has no cable in it.
  - It works through rings of 8-byte list elements, one to send, one to receive and one where the chip reports on both. Checksums, TCP segmentation, VLAN tags and jumbo frames are the chip's work, as drivers ask for them.
  - The firmware and all drivers read the MAC address from the chip's registers, so `mac` decides it everywhere. There is no EEPROM behind it.
  - What comes in through a root port reaches the I/O APIC's pins 16 to 19 by a fixed rule. The ICH7's route registers only cover the ports' own interrupts.
  - `PCSLOP_NIC_TRACE=1` logs every register access.
  - Tested with Linux 2.6.24's `sky2` over MSI, with Marvell's driver 10 for Windows XP over the shared interrupt line, and with Mac OS X 10.5.7's `AppleYukon2`, which gets its address by DHCP.
- **FireWire** (`firewire.rs`): an Agere FW323 (11C1:5811), an OHCI 1394 controller with nothing plugged in. The machine is the only node on its bus: a bus reset ends with its own self-ID packet, and requests to other nodes get no acknowledgement. Isochronous transfers never move, since they would need a device.
- **Infrared receiver** (`crates/usb/src/ir_receiver.rs`): Apple's 05AC:8240 on the last UHCI controller. It has the real one's descriptors and never reports a button.
- **Fast timer:** the EFI runs the PIT at 4 kHz, so the emulator interrupts the CPU as often as the board's timer needs (`Board::timer_period_ns`).
- **MONITOR and MWAIT:** the firmware parks the second core with interrupts masked, where it sleeps until its memory is written.
- **Pointer:** Mac OS X leaves out the outer 15% of an absolute pointer's range. Once the guest has read the OSK, `Board::tablet` moves the whole screen into the rest.
- **Startup keys:** hold Option while the machine starts for the Startup Manager. The USB keyboard reports keys that went down before the firmware set it up.
- **Built-in display:** its EDID says digital, and Mac OS X then starts in 1440x900.
- **Not there:** I/O trap SMIs, `NTOK` interrupts of the SMC, sensors and fans that change.

Leopard starts with a pause of 5 seconds that is its own: before it mounts the start disk it looks for a disk named `root_device`, which no Mac has, until `IOBSDIsMediaEjectable` gives up.

Tested: Windows XP SP3 installs from its CD and shuts down, and Mac OS X 10.5.7's installer runs with hardware acceleration.

### Microsoft Xbox

`--board xbox` is the console of 2001: a Pentium III at 733 MHz with half the usual L2 cache, NVIDIA's MCPX as the south bridge, and the NV2A, which draws from the CPU's 64 MB of RAM (128 MB as in development kits). It runs Microsoft's own boot chain: the 512-byte boot ROM in the MCPX decrypts the second boot loader from the BIOS, and that one decrypts the kernel. All of it is the user's: `pcslop-roms/README.md` says where the files go.

- **Boot ROM** (`Core::rom_view`, `chipset/mcpx.rs`): it covers the end of the BIOS until software turns it off. Version 1.0 fits the BIOSes 3944 and 4034, version 1.1 the later ones, and pcslop picks it. A modified BIOS gets 1.0 if that decrypts its second boot loader, else 1.1, and `--boot-rom` overrides both. The BIOS repeats through the top 16 MB, and translated code reads it directly (`SharedVm::set_rom`). Until the boot ROM is off, writes stay there too, because early code keeps its data in the CPU's cache.
- **RAM without a hole** (`Core::flat_ram`): there is no legacy video memory or ROM below 1 MB.
- **Clocks:** the PIT runs at 1.125 MHz and the power management timer at 3.375 MHz with 32 bits. The clock chip (`rtc::Kind::Mcpx`) keeps UTC, has the century at 0x7F and reaches 256 bytes through the index at port 0x72. The kernel keeps a 55/AA pattern there and asks for the time when it is gone.
- **Idle loop:** the kernel has no HLT and spins while it waits. `Cpu::halts_in_xbox_idle` recognizes the loop and sleeps until the next interrupt when no deferred call is queued and no thread is ready.
- **SMBus** (`chipset/mcpx.rs`): the system management controller (version P01), which holds the power, the tray and the boot challenge, a thermometer, the video encoder and the EEPROM.
- **EEPROM** (`xbox_eeprom.rs`): a new console gets a random one. The kernel only takes it encrypted with Microsoft's key, which pcslop reads from the running kernel. `--nvram` keeps it as `eeprom.bin`, and a copy of a real console's works there too.
- **Hard disk** (`crates/ide/src/security.rs`): the kernel refuses a disk without an ATA password. The disk here asks for one and takes any.
- **Controllers:** the first gamepad is always plugged in. The keyboard and the Mac's game controllers drive it.
- **Two hardware revisions:** the first consoles have a USB hub before the controller ports, and the kernel tells games so. BIOSes 3944 and 4034 always expect it. Later ones do up to revision B3 of the MCPX. The board takes the revision from the boot ROM: 1.0 means B2 and a hub, 1.1 means D4 and none.
- **Sound** (`crates/apu`): the MCPX's audio processor and its AC'97 controller.
- **Discs** (`ide::xbox`): `--cdrom` takes an image of the whole disc or of the game partition alone. The kernel only starts a disc after a dialogue with the drive: challenges from a table in the disc's security sector, which Microsoft has signed for each title. An image does not contain that sector, so the dump's `SS.bin` must lie next to it, or `NAME.ss` or `NAME.ss.bin` for `NAME.iso`. `dvd_layout.bin` works too. Without it a game partition alone counts as a burned disc, which the drive shows at once: Microsoft's BIOSes refuse it, and pcslop says so. A modified BIOS that skips the check starts it. Putting a disc in or taking it out restarts the console, as on a real one.
- **Graphics:** the [NV2A](gpu.md#xbox-nv2a).
- **Widescreen:** with that dashboard setting the kernel sets 704 pixels per line, stretches them to 720 and shows 654 of those, which are 640 of the game's. The picture has these 640 pixels and still looks narrow, as on a 4:3 television.
- **Ethernet:** the MCPX's own, `nvnet`.

`PCSLOP_SMBUS_TRACE=1` and `PCSLOP_PCI_TRACE=1` show how far a BIOS gets. A kernel that gives up halts with interrupts off and its stop code in EAX.

Tested: all seven BIOSes play their boot animation and start Microsoft's dashboard 5960, whose menus work with the controller and keep their settings. All seven also start homebrew from a test disc, signed with a test key that replaced Microsoft's in the guest's RAM. With the modified BIOS Complex 4627, *Conker: Live & Reloaded* runs its demos and menus. Other retail games are untested, and so is Microsoft's BIOS with a retail game.

`PCSLOP_PORT_TRACE=1` logs every access to a port that no device answers, which shows what the BIOS of a new board still looks for.

## Save states

The control socket's `save DIR` writes the running machine to a directory, `load DIR` puts it back, and `--load DIR` starts from one instead of booting. A save takes place between runs of the JIT, when the host holds the whole CPU state, and after the Radeon's command processor thread has run everything posted to it.

- **What a snapshot holds:** the interpreter's `Cpu` (registers, x87, SSE, MSRs, and its software TLB), guest RAM, every board device (PIC, PIT, RTC and CMOS, i8042, UART, FDC, IDE with any PIO or DMA transfer in flight and the ATAPI state, PCI configuration spaces with the PAM registers, local and I/O APIC, the PIIX4 PM function, the 8237 DMA controllers, the battery window, UHCI and the tablet, the stdvga's registers, VBE state and VRAM, the sound cards, and the RTL8139's registers and ring pointers), and a description of the machine: RAM size, board, display, the PCI functions present and hashes of both firmware images.
- **What it leaves out:** the JIT's translations and shadow page tables, which are dropped on restore and rebuilt as the guest runs; host resources such as the disk file handles, audio output and the network backend, which the restoring machine already has; and libslirp's state. After a restore the network card is cabled to a fresh libslirp: DHCP and new connections work, the lease stays valid since slirp hands out the same address, and connections that were open get a reset when the guest next sends on them.
- **Image formats:** a hard disk image is raw or a VHD (`crates/ide/src/vhd.rs`), told apart by contents, since the clones below lose the file's extension. Raw is the default: APFS keeps it sparse, so it grows as well. A growing VHD adds a 2 MiB block when the guest first writes something other than zeros there, and enters it in the block table only after a write barrier. qcow2, VMDK, VHDX, VDI and differencing VHD images are refused rather than overwritten as raw disks.
- **Snapshots of a machine that is off** are the manager's (`MachineSnapshot.swift`): clones of the hard disks, a copy of the NVRAM and the settings, in the machine's `snapshots` folder.
- **Disks:** saving clones the hard disk image into `DIR/hda.img` with `clonefile(2)` after flushing it. Restoring clones that again into `DIR/hda.run.img` and runs on the copy, so a snapshot can be restored any number of times. Both copies share blocks with the original until written. CD images are read-only, so only the path of the ISO in the drive (or none) is recorded. A restore puts the same ISO back without the guest seeing a disc change; `--cdrom` with `--load` inserts another one, which the guest sees as a change.
- **Format:** `DIR/state.bin` is a magic and a format version, then sections: a tag, the schema hash of what it holds, and a length-prefixed body. Devices implement a small `Snap` trait from `crates/snapshot`, mostly through `#[derive(Snap)]`. It writes fields in order as little-endian integers and loads them back into the existing objects, which keeps the host resources they hold; serde would have needed the opposite, building new objects and moving those resources over. The derive also computes a schema hash from field names and types, so a build whose devices changed shape refuses an old snapshot instead of misreading it. Each device's state is stored under its name with its own schema hash, so the refusal names the device. RAM and VRAM are split into 16 MiB chunks that compress and decompress on all cores: a bitmap of the chunk's non-zero 4 KiB pages, then those pages through raw deflate at its fastest level.
- **Time:** the board clock behind the PIT, the local APIC timer, the PM timer, UHCI frames, the AC'97 DMA pacing and the RTL8139 timer carries on from the saved instant, and the TSC is rewritten to its saved value, so the guest sees no time pass while the snapshot sat on disk. The RTC instead follows the host's wall clock (plus whatever offset the guest set), as it always does. Windows keeps its clock from timer interrupts and reads the RTC only at boot, so its clock is behind by the time between save and restore until it next synchronises.
- **Refusals:** `load` refuses a snapshot whose machine differs (pass the same `--ram`, `--no-audio`, `--no-net`, board and firmware as when saving; `--load` takes the snapshot's RAM size unless `--ram` says otherwise). A snapshot of the Radeon holds its registers, PLLs, command processor, 2D engine, I2C and DDC state, its VGA and its 128 MiB of VRAM.

## VM runtime layout

These are the starting decisions for phase 3.

**Guest physical (IPA) map**
- `0 .. 4 GiB` mirrors x86 physical memory. RAM is the same host allocation the board and interpreter use, mapped with `hv_vm_map`. MMIO holes stay unmapped, so an access there is a stage-2 fault: a VM exit that carries the faulting register and access size in ESR (ISV), and the host emulates it.
- `4 GiB and up` holds the runtime: exception vectors, dispatcher, code cache, shadow page tables, CPU state and lookup tables. Guest code cannot form addresses there.

**Stage-1 translation**
- TTBR0 (`T0SZ = 32`, exactly 4 GiB, 4 KiB granule) is the shadow of the x86 page tables. VA equals the x86 linear address, so a guest load is one ARM load at a zero-extended 32-bit address.
- TTBR1 maps the runtime and a linear view of x86 physical memory, for the page walker.
- Shadow entries are filled lazily by the EL1 data-abort handler, which walks the x86 page tables itself, sets Accessed and Dirty as the CPU would, and logs each fill. The host takes the log in at the next exit, for its CR3-switch and self-modifying-code bookkeeping. A missing shadow table, a write to a code page or a full log go to the host instead. `PCSLOP_JIT_NO_VM_FILL` sends every fill to the host. Pages start read-only so the first write can set the x86 Dirty bit (the hardware does no A/D updates here). Pages holding translated code stay read-only to catch self-modifying code. Linear pages in the 440BX's AGP aperture map straight to the RAM page their GATT entry names, until the guest flushes the chipset's GART TLB (see [gpu.md](gpu.md#bus-agp-on-a-440bx)).
- **Guest page faults** are delivered by the same handler (`runtime/fault.rs`): it sets CR2, takes the stack from the TSS, writes the frame through the linear view of RAM, switches the shadow tree and enters the dispatcher at the guest's handler.
  - **The instruction:** `layout::FAULT_SITES` gives the x86 address of a faulting ARM instruction. The host adds an entry when an access faults for the first time, after the interpreter raised the same fault, so that first one leaves the VM. An access with x87, MMX or SSE state newer in registers gets no entry, since only the host can write that state back.
  - **What must hold:** a present 32-bit interrupt or trap gate, and flat segments that are already marked accessed, with the kernel's stack segment right after its code segment in the GDT when the CPL changes. In long mode, a 64-bit gate to SYSCALL's code segment; the interrupt stack table works. The frame has to lie on one page that is present, writable, dirty and without translated code.
  - **Everything else** goes to the host and the interpreter: task and 16-bit gates, V86 and segmented code, double faults, and tables that are not mapped. The handler changes nothing that the guest can see before all checks have passed. `PCSLOP_TRACE_FAULTS=all` and `PCSLOP_JIT_VERIFY` send every page fault there.
- There are two shadow trees, one for CPL 0 and one for CPL 3, each with its own ASID. A CR3 load takes out only the non-global leaves and keeps the tables and global (kernel) entries. A full flush (XP turns CR4.PGE off and on again, Windows 98 reloads CR3 thousands of times a second) clears every leaf and keeps the tables, so the in-VM fill maps pages again. Leaves must go even when their x86 entry still matches: after a flush an OS may point an entry it has not touched since at another page without INVLPG, as Windows 98's pager does with its copy window.
- **Kept address spaces** (`runtime/cr3.rs` and `regions.rs`, 32-bit code with CR4.PGE set). Mac OS X loads CR3 twice for each system call, so the shadow leaves of the last eight CR3 values are kept. Each of these spaces has its own ASIDs, dispatcher epoch and leaf tables. Such a table with what is known of it is a region (`layout::regions`): the leaves of one address space in 2 MiB, the directory entry they came from, and the value of each leaf's x86 entry.
  - **On a CR3 load** the runtime takes the tables of the old space out of the trees and puts those of the new one in, after it has compared the x86 entries with what the fills saw. That is one directory entry for each region, one PTE for each leaf and nothing more for large pages, under half a nanosecond for each. This is what makes write protection of page tables unnecessary: a guest may edit them freely before the load. The leaves that differ are dropped with a `TLBI` for the page, and the space gets a new epoch. Loading the CR3 that is already there runs the same check.
  - **Global pages** have tables that all address spaces share. Once a 2 MiB area has had a page that is not global, every space has regions for it (`region::AWAY` marks its slot when none is in), and the global pages there are checked like the others.
  - **The runtime takes regions** from a free list during a fill. The host makes the first one of an area, and makes room when none is left. Leaves the host made itself have no x86 entry on record and go at the next load.
  - **Pages with code** may have become code while the space was away. `State::code_gen` tells whether any page has; then all writable leaves are looked up in `CODE_BITMAP`.
  - **Leaves pile up**, most of them for pages used once. A space that has had `MAX_CHECKED` leaves compared starts again without any. Loads in the interpreter drop the leaves of the space they leave, and full flushes those of all.
  - **What it assumes:** after a CR3 load, a guest that changes an entry which was present at the load uses INVLPG, even if it has not touched the page since. x86 asks for that, as the CPU may have cached the entry on its own. Windows 98 does not do it, but runs without CR4.PGE, where every leaf still goes.
- Translated code runs at EL1 for both CPLs, so the trees and not the exception level enforce U/S and CR0.WP.
- `PCSLOP_JIT_SPACE=48` starts the JIT in the address space for 64-bit guests instead: both halves have 48-bit addresses, and PAN hides the runtime. See [amd64.md](amd64.md#the-jits-address-space).

**Register assignment in translated code**
- `w19..w26`: EAX, ECX, EDX, EBX, ESP, EBP, ESI, EDI (callee-saved, so runtime calls do not spill them).
- `x27`: base of FS (TEB/KPCR accesses add it).
- `x28`: pointer to the CPU state block.
- `x29`: the linear page of the running code, in flat 32-bit code at CPL 3 (`CODE_PAGE`).
- NZCV: x86 CF, ZF, SF and OF, with carry inverted after subtraction (FlagM `CFINV` fixes it up only when needed). PF and AF come from the last result and operands, saved in the state block when a later instruction might read them.

**Control flow**
- A lookup table in runtime memory maps x86 EIP to translated code: the dispatcher first tries a direct-mapped cache keyed by EIP, the user bit and an epoch, then translates EIP to a physical address by walking the shadow tree and looks the block up in a 2-way table of 2^18 entries indexed by a Fibonacci hash. The host bumps the epoch when a mapping the cache could name goes away, and clears the one slot of a block it removes. Code on x86-global pages (marked by a software bit in the shadow leaf) uses a second epoch that CR3 switches leave alone. A miss makes a VM exit, the host interprets or translates the block, and the guest resumes. The runtime invalidates the instruction cache lines the host wrote (`State::ic_lines`), or all of it when there are many. Jumps within a page are chained directly.
- Returns skip the dispatcher when predicted. A translated CALL enters the callee with `bl`, so x30 and the CPU's return-address predictor point at code in the calling block that continues at the return address. It also pushes that address and the EIP onto a 64-entry ring in runtime memory, tagged like the dispatcher's cache with the user bit and `VEPOCH`. RET pops the ring and, when the tag names the EIP it loaded, jumps there with `ret`. Any mismatch, including after a VEPOCH bump, falls back to the dispatcher.
- **Code at any address.** Flat 32-bit code at CPL 3 runs at every linear address its physical page is mapped at, from one translation: a library that Linux loads at a random address in each process is translated once. Such a block has no linear page in its key. Where it needs an EIP, it adds an offset to `CODE_PAGE`, as QEMU's `CF_PCREL` does with an offset from EIP. The dispatcher, returns and jumps to another page set the register. The host adds it to the EIPs in its own tables, and `FAULT_SITES` marks entries that need it. Branches with a 16-bit operand cut EIP to 64 KiB and are left to the interpreter there. The kernel, segmented code, the 48-bit address space and runs with `PCSLOP_TRACE_EXEC` keep one translation for each address, and `PCSLOP_JIT_MOVE=off` gives it to all.
- x87 values stay in NEON registers until the block leaves. A block that jumps back to its own start with TOP where it began is translated for the x87 state its back edge has, so the loop keeps them in registers; entry from outside loads them and checks the tags first.
- Hot code is to be recompiled by a second, optimising tier through an IR; see [jit-tier2.md](jit-tier2.md).
- 16- and 32-bit reads of a drive's data port stay in the VM. The host lends translated code what the drive has ready (`Bus::port_data`, up to 4 KiB in `State::port_data`), and at the next exit outside such a read it tells the drive how much was taken. The last access of a data block always goes to the drive, which changes its state then.
- Other port I/O, untranslated instructions and mode changes exit to the host. The interpreter runs anything the JIT does not handle: interrupts and IRET outside flat code, INT n through unusual gates, other gates, privilege changes, task switches. `crates/jit/coverage.txt` lists every instruction form left to it, by mode, with the reason; a test (`tests/coverage.rs`) builds the list from the decoder and the translators and fails when it changes. `tests/forms.rs` runs every translated form with random operands against the interpreter.

### Segmented code

- **Contexts.** What a segmented block is translated for is its context: real, V86 or protected mode, 16- or 32-bit code, SP or ESP, and CPL. Translated code works with EIPs (offsets); the dispatcher adds `State::cs_base` to find the linear address for the shadow walk. The code itself depends only on its bytes, EIPs and context, so blocks are keyed by physical address, EIP page and a context word: mode bits, bit 63, and for 16-bit code (whose EIP page fits in 4 bits) the low 12 bits of the CS base, which with the physical address pins the EIP. Chains stay within a block's context. 32-bit segmented code needs a page-aligned CS base.
- **Memory accesses** compute the offset (16-bit addresses wrap), check it against per-segment bounds in the state block (lowest offset and end for reads and for writes, so expand-down segments, read-only data and execute-only code all take one form) and add the base. A failed check leaves for the interpreter, which raises the fault. x87, MMX and SSE code checks the whole operand once and then works with the linear address. The check uses registers that x87 code only needs within an instruction; segment loads use more of them, so they write the block's x87 state back first.
- **32-bit code that loads other segments.** Flat code may load any data segment. When ES or DS is no longer flat, it goes on in the context `state::WINDOW`, which shares flat code's epochs and EIPs, until all of them are flat again. Mac OS X's kernel copies to and from programs through such a segment.
- **Segment loads** run in the VM: real and V86 mode shift the selector, protected mode reads the descriptor through a runtime helper and checks type, privilege, Present and Accessed. The helper's load faults for supervisor tables at CPL 3; the fault handler then walks the x86 page tables itself and reads through the linear view of RAM, as the supervisor access it is on x86. Loaded registers are marked in `State::seg_loaded` for the host to take in.
- **Dispatcher epochs.** The dispatcher's EIP cache and the return predictions are tagged with an epoch. Each segmented context gets its own epoch, above every flat one, so equal EIPs in two contexts never meet: a small index per context plus a generation base (`State::seg_gen`) that each invalidation advances, since Windows 98 flushes the TLB thousands of times a second. Far CALL, JMP and RETF within a privilege level change the context in the VM: they look the new context's index up in `layout::CTX_TABLE`, which the host fills when it first sees a context, and leave for the interpreter when it is missing.
- While A20 is masked, `Jit::run` steps the interpreter: the shadow tables map physical addresses without the wrap at 1 MiB.
- `PCSLOP_JIT_SEG=off` leaves segmented code to the interpreter, and `PCSLOP_JIT_VERIFY=seg` verifies only segmented blocks.
- Interrupts: the host sets a pending word in the state block, which translated code checks on backward branches and block exits.

## Several CPUs

`--cpus N` (`hardware.cpu.count`) gives the virtual boards up to eight CPUs. SeaBIOS starts them and describes them in the MP table, and the MADT and DSDT list them. The BP6 has two sockets, and a Hyper-Threading CPU on the P4P800 or a Core Duo on the i945GTm-VHL counts as two CPUs.

- **A thread and a JIT for each.** CPU 0 runs in the emulation loop, which also looks after the devices. Every other CPU has a thread (`crates/pcslop/src/cpus.rs`) with its own `Jit`: vCPU, translated code, shadow page tables and CPU state, at its own place above 4 GiB, a GiB apart. All of them are vCPUs of one VM (`jit::SharedVm`), so RAM is mapped once. Nothing is shared between code caches: a kernel function is translated once for each CPU that runs it, and each CPU's cache takes memory of its own, so the default size goes down with more than two CPUs.
- **The board belongs to one CPU at a time.** A CPU holds the board from each VM exit to the next entry (`Bus::release` and `Bus::acquire`), in the order in which they asked. Guest memory accesses in translated code do not need it, so CPUs only wait for each other over devices, page faults and translation. `Board::select_cpu` picks whose local APIC answers.
- **Memory order.** vCPUs run with `EnTSO`. The interpreter runs on a host thread, which has no such mode, so `CpuBus` puts fences around its accesses.
- **LOCK and XCHG** become LSE atomics (`translate/locked.rs`), with a compare-and-swap loop for ADC, SBB and NEG. ARM faults on an atomic access that crosses 16 bytes; the interpreter then runs it while every other CPU is stopped (`SharedVm::stop_others`). The page walkers set Accessed and Dirty with a compare-and-swap, since another CPU may be changing the entry.
- **Code that another CPU writes.** `SharedVm` knows which pages hold code and on which CPUs. Before a CPU reads a page to translate it, all others are stopped and write-protect it. A write to it then faults, and every CPU with code from it drops that code at its next block boundary, which is earlier than x86 promises: there the other CPU has to serialise first.
- **Messages between CPUs.** An interrupt for another CPU sets `State::pending` there, which translated code checks at every backward jump, and wakes the thread if it sleeps in HLT. INIT and STARTUP go through `Board::take_signals`.
- **MONITOR and MWAIT.** Nothing tells a sleeping CPU that another one wrote the line it monitors, so it compares the line with what it held, every 10 µs at first and every 320 µs later on.
- **Time-stamp counters** share one origin. With one CPU each RDTSC returns at least one more than the last; with several it may repeat a value, since the host clock ticks only every 42 ns and CPUs that ran ahead of it would disagree.
- **Stopping them.** Save states, resets and `pause` take every CPU's state first (`OtherCpus::with`), so a snapshot has all of them between instructions.
- **Not there:** NMI messages are ignored, and the 8259 interrupts only CPU 0. `PCSLOP_JIT_VERIFY` works with one CPU only.

## Phases

1. **Interpreter + minimal PC:** RAM, ROM, PIC, PIT, CMOS, PCI host bridge, `fw_cfg`, serial debug port. Goal: SeaBIOS prints its banner over the debug port.
2. **VGA + IDE/ATAPI + keyboard:** boot the XP CD into text-mode setup.
3. **HVF runtime:** EL1 runtime, shadow paging, block translator for 32-bit flat code; the interpreter covers everything else.
4. Finish the XP install. **Benchmark** boot time against QEMU TCG.
5. Optimise: traces, flag liveness, in-VM device fast paths, ACPI HAL. Several CPUs with TSO.
6. **GPU:** an emulated ATI Radeon 9700 Pro, X300 or X1600 that draws with Metal, running the stock radeon drivers on Linux and Catalyst on XP. See [gpu.md](gpu.md).

## Open questions

- (Decided) x86 CPL 0 runs at EL1 alongside the runtime; vic agreed that the speed is worth the risk.

- (Decided) Shadow page tables across CR3 switches: one tree per privilege level, kept across switches. The non-global leaves of recent address spaces are kept beside it and checked when they come back.
- I-cache maintenance when the host patches code that the guest executes. `CTR_EL0` traps in macOS user space, so we need to read it inside the VM.
