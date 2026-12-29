# pcslop

An x86-32 PC emulator for Apple Silicon Macs. The goal is to run Windows XP faster than QEMU's TCG, by running translated code inside a Hypervisor.framework VM where x86 paging maps onto the ARM MMU.

- [Architecture](docs/architecture.md)
- [Machine files](docs/machine-format.md)
- [Roadmap](docs/roadmap.md)
- [References](docs/references.md)

## Download

Nightly builds of the Mac app (macOS 26, Apple Silicon) are at https://github.com/slopsmith/pcslop/releases/tag/nightly; https://github.com/slopsmith/pcslop/releases/download/nightly/pcslop-macos-arm64.zip is always the newest. See [apps/macos/README.md](apps/macos/README.md#nightly-builds).

## Setup

```sh
scripts/fetch-references.sh   # reference source trees -> references/src (gitignored)
scripts/fetch-docs.sh         # spec PDFs -> references/docs (gitignored)
experiments/hvf-probe/run.sh  # checks HVF, TSO, exit and exception costs on this Mac
nix build .#packages.x86_64-linux.seabios --out-link references/seabios
nix build .#packages.x86_64-linux.seavgabios --out-link references/seavgabios
```

## Running

```sh
cargo run --release -p pcslop
cargo run --release -p cputest -- references/src/SingleStepTests-80386/v1_ex_real_mode
```

The two Nix builds above are the firmware of the virtual boards and of the stdvga. A pcslop run from a checkout finds them there; `--seabios` and `--vgabios` name other files.

SeaBIOS's debug output (port 0x402) goes to stdout. `pcslop -h` lists every option, and `--help` explains them, with the boards and CPUs to choose from.

The board always has a CD-ROM drive, empty unless `--cdrom ISO` is given. Swap discs while the guest runs through the control socket (`--control SOCKET`, driven by `scripts/ctl SOCKET COMMAND`): `cdrom ISO` inserts one, `cdrom` alone shows the current one and `eject` empties the drive. The guest sees a medium change, as on a real drive. With Microsoft's BIOSes the Xbox also needs the disc's [security sector](docs/architecture.md#microsoft-xbox).

`--fda IMG` and `--fdb IMG` add floppy drives A: and B: with a raw 160 KB to 2.88 MB image in each; `--fda` alone adds an empty drive. The control socket's `fda IMG` / `fdb IMG` swap disks and `eject fda` takes one out. An image you cannot write to is write-protected.

`--boot ORDER` sets the boot order with QEMU's letters: `a`/`b` for the floppy drives, `c`/`e` for the primary master/slave disks and `d` for the CD-ROM, e.g. `--boot dc`. Drives left out come after. `--boot-menu` has SeaBIOS offer its boot menu (Esc) for three seconds.

`save DIR` on the control socket snapshots the running machine into a directory, with an APFS clone of the disk image; `load DIR` goes back to it, and `--load DIR` starts from it instead of booting. Start with the same `--ram`, sound, network and firmware options as when saving. See [Save states](docs/architecture.md#save-states).

By default the guest runs translated code in the VM and gets an AC'97 sound card, an RTL8139 network card (or the board's own network chip) and a battery that mirrors the Mac's. Turn them off with `--no-jit`, `--no-audio`, `--no-net` and `--battery off`. Sound plays on the Mac's default output device; `--audio-wav out.wav` also records it and `--audio-silent` plays nothing. `--sound sblive` puts a Sound Blaster Live! into a PCI slot, beside any sound on the board. Every machine has a PC speaker, which plays there too, so BIOS beeps and DOS games are heard without a sound card.

`--board` picks the board. `fx` and `bx` are virtual 440FX and 440BX boards that run SeaBIOS (`--seabios`) and take every option. The others are real ones that run their maker's own BIOS: `p3bf` is an ASUS P3B-F with an Intel 440BX and a Pentium III (or a Pentium II with `--cpu p2`), `bp6` an ABIT BP6 with the same chipset and one or two 533 MHz Celerons (`--cpus 2`), `a7v133` an ASUS A7V133 with a VIA KT133A and an Athlon XP (or an earlier Athlon with `--cpu athlon`), `p4b` an ASUS P4B with an Intel 845 and a 2.4 GHz Pentium 4, `p4p800` an ASUS P4P800 with an Intel 865PE, DDR memory and a 2.8 GHz Pentium 4 (or a 2.4 GHz one with `--cpu p4-400`, or a 3 GHz one with Hyper-Threading with `--cpu p4-ht`), `rx360ds` a Sony VAIO PCV-RX360DS with an Intel 815E, a 1 GHz Pentium III and a built-in network chip, `i945gtm` an AOpen i945GTm-VHL with an Intel 945GT, PCI Express, Serial ATA and a 2.16 GHz Core Duo, `k8n51gmf` a Gigabyte GA-K8N51GMF with an NVIDIA nForce 410 and a 1.6 GHz Sempron 2800+ (or a 2.2 GHz Athlon 64 3200+ with `--cpu athlon64`), `imac41` Apple's iMac4,1 with the same CPU, a built-in Radeon X1600 and Apple's EFI firmware, and `xbox` Microsoft's Xbox, whose boot ROM and BIOS you have to supply:

```sh
cargo run --release -p pcslop -- --board p4b --nvram p4b-nvram
```

`--cpu athlon64` also works on the virtual boards and is the one CPU that runs 64-bit systems. The JIT translates their integer and SSE code but not x87 and MMX. [docs/amd64.md](docs/amd64.md) has the details.

A real board finds its BIOS in the ROM folders: each `--roms DIR`, the folders in `PCSLOP_ROMS`, and `~/Library/Application Support/pcslop/roms`. Files are recognized by their contents. [pcslop-roms](https://github.com/slopsmith/pcslop-roms) has the images; clone it into the last of those folders. `--nvram DIR` keeps the CMOS and flash chip, so that BIOS settings last; with `--machine` they go to `nvram` next to the file. On its first start the P4B asks for the CPU speed: pick 2400MHz, then F10 to save. The P3B-F, the BP6, the A7V133, the VAIO, the i945GTm-VHL and the GA-K8N51GMF report a CMOS checksum error once: press F1. On the P4P800 press F2, which loads the defaults. The BP6 leaves the CD-ROM drive out until you set Secondary Master to Auto under Standard CMOS Setup. If you save its settings, pick 533(66) as the speed under CPU Soft Menu, too, or it complains about the CPU on every start. Boot order is in the BIOS setup (Del). The iMac has no setup and starts the disk or CD that it finds. Mac OS X on it needs the SMC's key in `PCSLOP_SMC_OSK` (or `--smc-osk`).

`--gpu radeon` swaps the stdvga for an ATI Radeon 9700 Pro on the AGP bus of `bx` (the default with it), `p3bf`, `bp6`, `a7v133`, `p4b`, `p4p800` or `rx360ds`, running the card's own video BIOS from the ROM folders or `--vga-rom ROM`. It must come from a 9700 Pro (PCI device `4E44`): with a plain Radeon 9700's video BIOS (`4E45`) the machine never shows a picture. `--gpu-trace PATH` logs the card's register accesses, and `--gpu-3d cpu` draws its 3D engine on the CPU instead of with Metal. `--gpu x300` is an ATI Radeon X300, the 9700's small PCI Express relative, and `--gpu x1600` an ATI Radeon X1600. Both go into the PCI Express slot of `i945gtm` (the default with them) or `k8n51gmf`: the X300 with ATI's 128 MB video BIOS of 2005-08-08, the X1600 with a Sapphire X1600 Pro's or an iMac4,1's video BIOS. `--gpu geforce3` is an NVIDIA GeForce 3 with 64 MB for the same AGP boards as the Radeon 9700 Pro, with VisionTek's video BIOS. `--voodoo2` adds a 3dfx Voodoo 2 to a PCI slot, next to any display card. See [docs/gpu.md](docs/gpu.md).

The network card sits on a user-mode network (no host privileges needed), with QEMU's addresses: the guest is 10.0.2.15 and the gateway 10.0.2.2. `--nic user,hostfwd=tcp::2222-:22` forwards a host port into the guest. It needs libslirp, so build inside `nix develop`, which provides it through pkg-config. A plain `cargo build` still works, but leaves the network card out.

`--nic` takes QEMU's `-nic` syntax and may repeat, up to eight cards. Each one is `user[,hostfwd=...]` or `socket,mcast=230.0.0.1:1234[,localaddr=ADDR]`, followed by `model=rtl8139` (the default) or `model=ne2k_pci` (an RTL8029, which DOS, Windows 95 and NT 4 drive) and optionally `mac=52:54:00:12:34:57`. Without `mac=`, each card gets QEMU's 52:54:00:12:34:56 plus its index. The built-in network chips of `rx360ds` (`rtl8139`) and `imac41` (`model=yukon2`, a Marvell Gigabit Ethernet chip) take the first `--nic`, and the iMac has no room for another. `--nic none` leaves out the default card, and `--net` is an alias for `--nic`. All the `socket,mcast=` cards on one multicast group share one Ethernet hub: run two VMs with `--nic socket,mcast=230.0.0.1:1234,mac=...` (each with its own MAC) and they see each other. The hub reaches other hosts on the same LAN segment too (TTL 1), and anyone there can join it. `localaddr=` picks the interface. QEMU on Linux can join the same group; QEMU on macOS receives but cannot send, because it binds the multicast address.

`--serial` connects COM1 and, when repeated, COM2 to COM4: a file path, `-` for stderr, `none`, or `tcp:HOST:PORT`, which dials a TCP server and dials again whenever the line drops. `--serial - --serial tcp:127.0.0.1:5300` puts a modem from `softmodem wire --tcp 127.0.0.1:5300` on COM2. TCP carries no modem control lines, so the guest always sees DCD, DSR and CTS asserted.

`--printer DIR` connects an HP Color LaserJet 4550 to a USB port and saves every print as a PDF in `DIR`. It needs [Ghostscript](https://ghostscript.com) (`brew install ghostscript`, or the dev shell's); without it, the printer saves PostScript files. XP installs its driver by itself.

`--cpus N` gives `fx` and `bx` up to eight CPUs, each on a thread of its own on the Mac. Windows chooses between its single- and multiprocessor kernels when it is installed, so install it with the CPUs it is to use.

`--machine machine.json` runs the machine that a file describes: board, CPU, memory modules, cards in their slots, drives and ports. The Mac app keeps its machines in the same format, so `pcslop --machine ~/Library/Application\ Support/pcslop/machines/UUID/machine.json` runs one of them. Options on the command line change the file's machine for one run, and `--set 'hardware.memory=[512]'` changes any single value. `--print-machine` prints the machine that the other options describe, and `--list-hardware` prints what each board takes. See [Machine files](docs/machine-format.md).

```sh
pcslop --print-machine --hda xp.img --ram 512 --nic user,hostfwd=tcp::3389-:3389 > machine.json
pcslop --machine machine.json --seabios seabios/bios.bin --vgabios seabios/vgabios.bin
```

The window resizes itself to each new guest resolution, scaled down to fit the screen, unless it is maximized or in full screen. Its green button puts it in macOS full screen, with the picture centred between black bars. Keys map by position on a US layout; Cmd is the Windows key, and holding a key repeats it in the guest at the Mac's key repeat rate. Cmd+Q and Cmd+H go to the guest too, so close the window to quit.

In the window, the mouse drives the guest's USB tablet, so the pointer moves in and out of the window freely. Games that read relative motion, such as first-person shooters, need the mouse captured instead: press Ctrl+Option+G to hide and lock the Mac's cursor and send the mouse's motion, buttons and wheel to the guest's PS/2 mouse. Ctrl+Option+G again, or switching to another app, releases it; the title bar says when the mouse is captured. `--capture-mouse click` also captures on a click in the window, and `--capture-mouse auto` does so only while the guest has no tablet driver. The control socket's `capture on|off|toggle` does the same and, without a window, makes the guest ignore `tablet` commands, so `mouse DX DY [BUTTONS [WHEEL]]` is its only pointer. Capturing needs no extra macOS permissions.

To watch and drive the VM from another machine, add `--vnc 5900` (with or without `--headless`) and connect a VNC client to port 5900. The server listens on 127.0.0.1 unless given an address, as in `--vnc 0.0.0.0:5900`. Set `PCSLOP_VNC_PASSWORD` to require a password; macOS Screen Sharing needs one. VNC authentication does not encrypt anything, so reach the port through SSH (`ssh -L 5900:localhost:5900 mac`) or a VPN. Over a slow link, pick ZRLE or Tight in the client if it does not already prefer one.

Licensed under GPL-2.0-or-later.
