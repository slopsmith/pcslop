---
name: emulator
description: How to build, run, drive and debug the pcslop emulator from an agent session - background runs with scripts/vm, the control socket, guest disk images, booting Ubuntu, measuring and profiling. Use it before running any guest, testing an emulator change, timing a boot or chasing a hang.
---

# Working with the pcslop emulator

## Never block on a guest

- **Never open an emulator window**, not even for a smoke test: the user works on this Mac and windows pop up in front of them. `scripts/vm start` runs headless; leave anything that needs a real window or mouse to the user as manual steps.
- **Run every guest in the background** with `scripts/vm start`. Each tool call should come back within a minute or two. Don't use one long `sleep` or a `timeout` of 5+ minutes in the foreground.
- **Check in with short calls:** `scripts/vm status`, `scripts/vm shot` or `scripts/vm wait-text` (bounded, 60 s by default). Repeat them as often as needed. A long install is many short check-ins, not one long call.
- **Every wait loop needs a limit.** An `until [ -S sock ]` with no count hung for minutes once when the emulator failed to start.
- **Watch memory.** `scripts/vm start` stops a run whose memory footprint passes `VM_MAX_MEM_GB` (default 6) and logs why; a leaking run once took 21 GB and ran the Mac out of memory. Run one guest at a time unless you need two.
- **`scripts/vm start` sets a backstop**, `VM_TIMEOUT` (default 1800 s), so a forgotten guest dies on its own. Stop runs you're done with: `scripts/vm stop NAME`.

## Build

```sh
scripts/vm build        # nix develop + cargo into target/work, signed copy at target/vm/pcslop
```

- **Build inside `nix develop`.** It provides libslirp; without it the guest has no network card.
- **Run only your own signed copy.** Never build into or run `target/release`, `target/vic` or another agent's `target/<name>`; the user runs those. `VM_BIN` picks a different binary.
- **`target/` may get cleaned.** If the binary is missing, rebuild.

## Run and drive

```sh
scripts/vm start xp --hda "$img"                    # headless, no sound, socket in the per-user temp dir
scripts/vm shot xp                                  # prints the PNG path; look at it with Read
scripts/vm ctl xp "key enter" "type hello" status   # any control-socket commands
scripts/vm wait-text xp "boot:" 90                  # text-mode screens only
scripts/vm log xp                                   # emulator stdout/stderr (SeaBIOS debug, panics)
scripts/vm stop xp
```

**Control socket commands:**
- `screen`, `status`, `regs`, `mem HEXADDR [LEN [CR3|phys]]` (CR3 picks the address space, `phys` reads physical memory; `regs` can be stale while the JIT runs)
- `dump HEXADDR HEXLEN PATH [CR3]` writes guest memory to a host file (unmapped bytes read as `cc`); `poke HEXADDR HEXBYTES [CR3]` writes bytes, write protection ignored, so a process's copy-on-write data and code can be patched for an experiment
- `profile on|off`, `pause`, `resume`
- `shot PATH`, `type TEXT`, `serial LINE`, `key NAME[+NAME]`, `down NAME`, `up NAME` (hold a key between them); `type`, `key`, `down` and `up` share one queue paced at 25 ms per key event and answer only once their keys reached the guest, so `type dir` then `key enter` stay in order
- `mouse DX DY [BUTTONS]`, `tablet X Y [BUTTONS [WHEEL]]`
- `pad NAME[+NAME]` taps controls of Xbox controller 1, `pad NAME down|up|VALUE` leaves them there (`pad start down`, `pad lx 32767`), and `pad 2 ...` means controller 2. Names: `up down left right start back ls rs` (on or off), `a b x y black white lt rt` (0 to 255), `lx ly rx ry` (-32768 to 32767, up and right are positive). They share the queue of `key`.
- `pad` alone shows what each controller holds, how hard it rumbles and its memory units. `pad plug [N]` and `pad unplug [N]` work on any board with a free USB port, and `pad [N] insert SLOT PATH` and `pad [N] eject SLOT` change its memory units (slots 1 and 2, a missing file becomes a new 8 MB one). On a machine without a keyboard, `key` and the window's keys drive controller 1.
- `power`, `battery [host|off|PERCENT[:ac]]`
- `cdrom [ISO]`, `fda [IMG]`, `fdb [IMG]`, `eject [cdrom|fda|fdb]`, `save DIR`, `load DIR`, `quit`
- `stall MS EVERY_MS` (`stall 0` stops): sleeps the emulation thread, to test devices under load

**Rules that bit agents before:**
- **Always use your own socket.** `scripts/ctl` without a socket argument talks to the newest emulator on the machine, which may be another agent's or the user's. Keys, `shot`, and once a `quit`, landed in other sessions that way. `scripts/vm` always passes the socket.
- **Keep socket paths under about 100 bytes**, or binding fails and nothing says so.
- **`shot` with a relative path** writes into the emulator's working directory, which may be the repo root. Use absolute paths; `scripts/vm shot` does.
- **Kill only your own runs.** `scripts/vm stop` kills by socket path. Never `pkill -f pcslop` or anything broad.
- **Defaults.** The JIT, AC'97 sound, the RTL8139 network card and the battery mirror are on by default. `scripts/vm start` adds `--no-audio`, so tests don't play sound on the user's Mac; set `VM_AUDIO=1` to keep sound. To check what the guest plays without sound, pass `--audio-silent --audio-wav PATH`: the WAV is what the speaker would play, gaps included, and `status` shows how often the host ring ran dry. Opt-outs: `--no-jit`, `--no-net`, `--battery off`. `pcslop -h` lists everything, `--help` explains it.

## Several VMs, NICs and serial ports

- `--nic` repeats (QEMU's `-nic` syntax): `--nic user --nic socket,mcast=230.0.0.1:1234,model=ne2k_pci`. Two VMs on one `mcast=` group share a hub. A copy loaded from the same snapshot has the same MAC, so pass it `mac=52:54:00:12:34:57` on the `--nic` and run `ifconfig eth0 hw ether 52:54:00:12:34:57` in the guest; frames with a card's own MAC are dropped.
- Use a group nobody else uses for tests (e.g. `239.255.86.x`), because the hub reaches the whole LAN segment and the user's own VMs.
- `--serial` repeats for COM2 to COM4; `tcp:HOST:PORT` dials a server. On macOS `nc -l` closes on stdin EOF, so use a small Python listener.
- `--machine FILE` runs a JSON machine file (`docs/machine-format.md`), which is also what the Mac app writes; options change it for the run, and `--set hardware.memory=[512]` changes one value. A file has only what it lists: no default sound or network card. To use one of the user's machines, copy its folder first (`cp -c -R`), because relative disks and `nvram/` sit next to the file.

## Save states: skip repeated boots

- **Save:** `scripts/vm ctl NAME "save $SCRATCH/snap"` takes about 0.2 s. It writes `state.bin` plus an APFS clone of the disk (`hda.img`).
- **Start from it:** `scripts/vm start NAME2 --load $SCRATCH/snap`. Each load runs on a fresh copy of `hda.img`, so one snapshot can be restored any number of times. `load DIR` on the control socket restores into a running emulator.
- **When to use it:** before a long reproduction, save just before the interesting moment (a driver loading, an install step), then re-run from there instead of booting each time.
- **Limits:**
  - The guest clock resumes as if no time passed.
  - Open network connections reset.
  - A snapshot only loads into a build whose devices have the same layout; rebuilding after device changes makes old snapshots refuse to load.

## Guest images

- **Never modify `~/xp-nomp.img`, `~/xp-acpi.img` or any ISO.** Run on an APFS clone and delete it afterwards:
  `img=$SCRATCH/x.img; cp -c ~/xp-acpi.img "$img"`
- **`~/xp-nomp.img`:** (no longer on this Mac; `target/bench` of the main checkout has XP images) XP SP3 with the "Standard PC" HAL (8259 PIC, no ACPI). Runs at 1440x900.
- **`~/xp-acpi.img`:** XP SP3 with the "ACPI Uniprocessor PC" HAL (APIC, ACPI). Runs at 800x600. Needed to test ACPI, APIC or battery behaviour in XP.
- **First boot of a clone with new hardware.** Every fresh clone sees new hardware (network card, sound card, a different board) on its first boot and installs drivers during it. That makes it slower and can show a restart prompt. Pass `--no-net`/`--no-audio` when you need comparable boot times.
- **Ubuntu 8.04.4 live:** `--cdrom /Volumes/SSD/ISOs/ubuntu-8.04.4-desktop-i386.iso --ram 512`. The default menu entry reaches the GNOME desktop in about 2 minutes under the JIT.
  - **For a kernel console and a shell on serial:** in the graphical menu press `key esc`, then `key enter` (leave the graphical menu), then type the *whole* line at `boot:`:
    `/casper/vmlinuz file=/cdrom/preseed/ubuntu.seed boot=casper initrd=/casper/initrd.gz console=tty0 console=ttyS0,115200`
    Options typed after `live` land after `--`, so the kernel never sees them.
  - **Serial in and out:** start with `--serial "$SCRATCH/serial.log"`. Type into COM1 with `ctl NAME "serial dmesg | grep -i acpi"` and read the log. Commands that aren't busybox applets may be missing in the initramfs shell.
- **Several CPUs:** `--cpus N` on the virtual boards. `status` and `regs` have a line for each CPU after the first. Windows needs an installation made with more than one CPU; Ubuntu 8.04's kernel uses all of them. A guest with N busy CPUs keeps N of the Mac's cores busy, so do not run several of them next to a benchmark.
- **Radeon 9700 Pro:** `--gpu radeon --vga-rom references/docs/ati-r300/ATI.9700NP.128.Infineon.021216.rom` (a 9700 Pro ROM; a plain 9700's ROM gives no picture; `scripts/vm` finds it by itself; implies the 440BX board unless `--board p4b`; `references/` is in the main checkout, see `scripts/main-checkout`). The ROM is the user's copyrighted firmware: never copy it into the repo, a test or the Nix store. `--gpu-trace FILE` logs every register access and collapses repeats into `... N more times`. The tail of the trace shows what a driver is spinning on.
  - The 3D engine draws with Metal; `--gpu-3d cpu` (or `PCSLOP_R3D=cpu`) uses the CPU reference path. `status` prints a `radeon:` line with 3D draws, `flips` (CRTC_OFFSET writes, so two samples give a page-flipping app's frame rate), Metal draws, CPU fallbacks and waits.
  - The command processor runs on its own thread (`cp thread` at the end of the `radeon:` line). `--gpu-thread off` (or `PCSLOP_GPU_THREAD=off`) runs it on the emulation thread again, to rule the thread out when chasing a GPU bug.
  - XP's first boot with the card installs the ATI driver and asks to restart: answer with a `tablet` click and let it reboot. Killing the run mid-install left agp440 broken (Code 39) and XP on VgaSave at 1280x1024; the ATI desktop is 1440x900. Save a state at that desktop and load it instead of booting.
- **GeForce 3:** `--gpu geforce3 --vga-rom references/bios/geforce3/VisionTek.GeForce3.3.20.00.10.02.rom` on `bx` or a real AGP board. `status` prints a `geforce:` line with the mode, methods, unknown methods, 3D draws (`cpu` counts those Metal could not do) and what the FIFO waits for. `ignored` appears there if a guest uses a form of method 0x1828 we don't know. `--gpu-trace FILE` logs registers and every method; one second of 3D is tens of MB.
- **3dfx Voodoo 2:** `--voodoo2`, on any board with a PCI slot. `status` prints a `voodoo2:` line that says whether the card is on the monitor and counts triangles, pixels and swaps. In an XP guest, `FX_GLIDE_SWAPINTERVAL=0` turns vsync off. On the BP6, use a disk of a few GB: its BIOS stalls on a 200 MB one, with or without the card.
- **Radeon X300:** `--gpu x300` on the GA-K8N51GMF or the AOpen, the card for 64-bit Windows (`--board k8n51gmf --cpu athlon64`). The ROM comes from `references/bios/ati-x300`. The picture goes black for up to 20 s when Windows Setup starts its driver.
- **Radeon X1600:** `--gpu x1600` on the AOpen (`--board i945gtm` is the default with it). The ROM comes from the ROM folders (`references/bios/sapphire-x1600-pro`). `target/bench/xp-aopen-ati.img` with `xp-aopen-ati.nvram` is an XP with Catalyst 10.2 for it: clone both. `references/catalyst` has the driver, and `target/bench/sm3` a Direct3D 9 Shader Model 3 test (`mk.sh`, `iso.sh`) that prints pass or fail for each shader on COM1.
- **ASUS P4B (its own Award BIOS):** `scripts/vm start p4b --board p4b --ram 512 --nvram "$SCRATCH/nv"`. The BIOS comes from the ROM folders: `references/bios`, or a clone of github.com/slopsmith/pcslop-roms in `~/Library/Application Support/pcslop/roms`. Same rules as the Radeon ROM. Works with `--gpu radeon`, too.
  - **First start with an empty `--nvram`:** it stops at the JumperFree menu. `wait-text p4b 2300MHz`, press `key down` 16 times about 0.1 s apart, `key enter` (the screen shows `[2400MHz]`), `key f10`, `key enter`. Then copy that directory for later runs: they boot straight through.
  - The BIOS tries the floppy before the CD. Insert a disk that cannot boot (such as an answer file for Windows Setup) with `ctl NAME "fda IMG"` once the CD has started.
  - **ASUS P3B-F:** `--board p3bf` (`--cpu p2` for the Pentium II). The first start stops at a CMOS checksum error: `key f1`. Windows needs an installation made on this board (PIC HAL). One installed with the APIC HAL hangs in hal.dll.
  - **ABIT BP6:** `--board bp6 --cpus 2`. `key f1` on the first start. The defaults leave the CD-ROM out: in Setup (`key delete`) set Secondary Master to Auto and Boot Sequence to CDROM,C,A, and pick 533(66) under CPU Soft Menu, or every start stops at "CPU is unworkable". Copy that `--nvram` directory for later runs. Boots XP with the MPS multiprocessor HAL. ACPI is off in the defaults (Setup: Power Management, ACPI function), so guests stop at "safe to turn off".
  - **ASUS A7V133:** `--board a7v133` (`--cpu athlon` for the Athlon before the XP). `key f1` on the first start, too, and Windows needs a PIC HAL as well.
  - **ASUS P4P800:** `--board p4p800` (`--cpu p4-400` for the slower bus, `--cpu p4-ht` for Hyper-Threading, which Windows needs a multiprocessor installation for). The first start stops at "CMOS Settings Wrong": `key f2` loads the defaults. The BIOS draws in graphics mode, so `screen` and `wait-text` do not see it; about 12 s after the start is late enough. Boots XP with the APIC HAL.
  - **Sony VAIO PCV-RX360DS:** `--board rx360ds`. `key f1` on the first start. At most 2x256 MB, and Windows needs a PIC HAL.
  - **AOpen i945GTm-VHL:** `--board i945gtm`, always with two CPUs. `key f1` on the first start. `--hda` is a SATA disk and `--cdrom` a parallel ATA drive. Boots XP with the ACPI multiprocessor HAL and turns off by itself. XP has no driver for its HD Audio codec.
  - **Gigabyte GA-K8N51GMF:** `--board k8n51gmf`. `key f1` on the first start. `--hda` is a SATA disk and `--cdrom` a parallel ATA drive. Works with `--gpu x300` and `--gpu x1600`. `target/bench/xp-k8n51.img` with `xp-k8n51.nvram` is an XP for it (ACPI APIC HAL): clone both.
  - **64-bit guests:** `--cpu athlon64` on this board and the virtual ones, the only CPU with long mode. The JIT runs the guest up to there, then the interpreter takes over at about 20 MIPS (`status` says `mode interp`). `scripts/amd64-linux-iso OUT.iso` builds a Linux CD that reaches a shell on COM1 in about two minutes. `scripts/amd64-test` compares random 64-bit instructions with QEMU; run it after any change to the interpreter. See `docs/amd64.md`.
  - **Apple iMac4,1:** `--board imac41`, always with two CPUs, its own X1600 and USB input. Starts a bootable CD or disk by itself in about 12 s. Leopard's installer takes 60 s to its first window and needs the user's OSK in `PCSLOP_SMC_OSK`: without it, it stays at the beach ball. Never write the OSK to a file. XP has no driver for its Ethernet chip: Microsoft's Update Catalog has Marvell's for `PCI\VEN_11AB&DEV_4362`. An XP installed on another board first asks about new hardware and takes no USB input until that is answered, so put the driver into the image on the AOpen (`--usb-keyboard`), which has PS/2.
  - **Microsoft Xbox:** `--board xbox --bios /Volumes/Projects/pcslop-roms/local/xbox/bios/5838.bin` (or another version; without `--bios` it takes the newest). `pad` drives the controller. `--hda` takes an image with Microsoft's or xemu's dashboard. `PCSLOP_TRACE_FAULTS=1` shows why a kernel stopped.
  - **Traces for BIOS work:** `PCSLOP_PORT_TRACE` (ports nobody answers), `PCSLOP_PCI_TRACE` (configuration space), `PCSLOP_SMC_TRACE` (keys), `PCSLOP_SMM_TRACE` (`=io` adds what the SMI handler reads and writes), `PCSLOP_SMBUS_TRACE`, `PCSLOP_FLASH_TRACE`, `PCSLOP_CMOS_TRACE`, `PCSLOP_MCH_TRACE` (the 945's memory-mapped registers), `PCSLOP_MCP_TRACE` (the nForce's system control ports), `PCSLOP_NIC_TRACE` (the registers of the iMac's or the Xbox's Ethernet chip), each `=1`. `status` shows the PCI functions that hold their interrupt line, the last POST code and whether the CPU is in SMM.
- **Firmware:** `references/seabios` and `references/seavgabios` are Nix out-links. After changing the SeaBIOS part of `flake.nix`, run `nix build .#packages.x86_64-linux.seabios --out-link references/seabios` (or `seavgabios`). That needs the flake changes committed in jj (`jj new` first).

## Measure and debug

- **`status`:**
  - guest MIPS, and how host time splits between JIT, interpreter and halted;
  - exits per second by kind (interp, miss, fault, mmio);
  - in-VM TPR rate, translations/s, guest #PF/s;
  - APIC and NIC rates.
  Exits cost about 0.7 µs each, so a high exit rate is usually the first thing to look at.
- **Profiling:** start with `PCSLOP_JIT_PROFILE=1` (pass it as an env var to `scripts/vm start`), then `ctl NAME "profile on"`, wait, then `ctl NAME status profile`. That gives time per exit kind, interpreter exits by opcode, and PC samples.
  - **Exits by opcode:** one line for each instruction form: exits, share, how often it was interpreted right after another exit, and the form as `crates/jit/coverage.txt` writes it, e.g. `66 0f ad m` or `f7 /5 r`. A register x87 form ends in its whole ModRM byte, e.g. `d9 fe` = `fsin`. `scripts/bench-xp` and `scripts/bench-cpu` print the top ones with `BENCH_PROFILE=DIR`.
  - **PC samples:** `rt+0xa80` is the `hvc` at the end of the runtime's exit path, i.e. time spent in the host handling exits, not in guest code.
- **Memory:** `footprint PID` splits the total by kind, `heap -s PID` counts allocations by size, and both work on a release build. They suspend the VM for a few seconds.
  - Start with `MallocStackLogging=lite` in the environment and run `malloc_history PID -allBySize` to see which code allocated what. Compare two snapshots: only what keeps growing is a leak.
  - `leaks PID` reports hashbrown tables, because it doesn't know their pointers. Those are not leaks.
  - Rule out a filling JIT cache first: `--jit-cache 32` makes its bookkeeping level off soon.
- **Hangs:** sample `ctl NAME status` a few times. `regs` gives EIP and registers, and `mem ADDR LEN` dumps guest memory at linear addresses, enough to disassemble a busy loop. Add `--gpu-trace` for the Radeon, or `--serial` for Linux.
- **Following code:** `PCSLOP_TRACE_EXEC=LO-HI` (hex linear addresses) logs each instruction that runs there with its registers and the top of the stack, and works under the JIT (add `PCSLOP_JIT_TIER2=off`). Traced on a function's entry, the stack shows its caller and arguments.
- **Exceptions and interrupts:** `PCSLOP_TRACE_FAULTS=1` logs every exception but #PF to the run's log (`=all` adds #PF), with CS:EIP and registers; `PCSLOP_TRACE_INTS=1` logs IRQs and `INT n`. Both work under the JIT (tracing interrupts turns off its in-VM real-mode `INT`). A guest that dies with a blank screen usually shows its first fault here; the faults after it are often a broken handler chain.
- **Resets:** every guest-requested reset is logged with registers. `PCSLOP_PAUSE_ON_RESET=1` pauses the machine there instead, so `mem`/`dump` can read the state before the BIOS overwrites it.
- **JIT correctness:**
  - `PCSLOP_JIT_VERIFY=1` runs each block against the interpreter for its first executions and panics on the first difference; `=new` checks only recent translations, `=seg` only segmented (real, V86, 16-bit protected mode) blocks.
  - `PCSLOP_JIT_AUDIT=N` audits the shadow page tables every Nth run.
  - Both are slow, so run them on a short reproduction.
  - A JIT panic names FAR, ELR and ESR. ELR in the code cache means translated code faulted.
- **Boot time:**
  - Time "launch to desktop" with screenshots, or "launch until the CPU goes idle". They differ, so say which one you used.
  - Compare like with like: same image, same flags, and fresh clones, with first-boot driver installs in mind.
  - XP typically takes about 8-10 s to the desktop.
- **Reproducing a race:** run the same thing 4-8 times in a row. Several bugs here showed up in only half the runs.
