# References

Nothing listed here is committed. Run `scripts/fetch-references.sh` (add `--tests` for the hardware-generated CPU test suites, `--gpu` for the ATI GPU references) to clone the source trees into `references/src/`. Spec PDFs go in `references/docs/`. Both directories are gitignored.

**Ground rule:** code copied from, or closely modelled on, any of these projects carries a comment naming the project, the file, the upstream revision, and the original authors where known. Each such use is also listed under [Code we use](#code-we-use).

## Source trees

| Project | License | Can we copy code? | What we want from it |
| --- | --- | --- | --- |
| [SeaBIOS](https://github.com/coreboot/seabios) | LGPL-3.0 | Not copied; we run it as a separate ROM | Firmware we boot. `src/fw/paravirt.c` (fw_cfg), `src/fw/pciinit.c`, `src/hw/` show which devices it expects |
| [QEMU](https://gitlab.com/qemu-project/qemu) | GPL-2.0 (some files GPL-2.0+, LGPL, BSD) | Yes, with attribution; check each file's header | `hw/i386`, `hw/isa`, `hw/ide`, `hw/display/vga*`, `hw/display/ati*` (Rage 128 and RV100, GPL-2.0+), `hw/nvram/fw_cfg.c`; `target/i386/tcg` as the baseline we compete with, and run by `scripts/amd64-test` to compare results; `target/arm/hvf` for HVF usage |
| [Bochs](https://github.com/bochs-emu/Bochs) | LGPL-2.1+ | Yes, with attribution | The most readable x86 semantics reference: `bochs/cpu/` (flags, exceptions, task switches, x87) |
| [86Box](https://github.com/86Box/86Box) | GPL-2.0+ | Yes, with attribution | Period-accurate chipset and device models (i440FX, PIIX, period VGA cards) |
| [box64](https://github.com/ptitSeb/box64) | MIT | Yes, with attribution | x86 → ARM64 dynarec: flag handling, x87/SSE on NEON (`src/dynarec/arm64`) |
| [FEX](https://github.com/FEX-Emu/FEX) | MIT | Yes, with attribution | x86 → ARM64 JIT with IR, TSO handling, FlagM usage |
| [Berkeley SoftFloat 3](https://github.com/ucb-bar/berkeley-softfloat-3) | BSD-3-Clause | Yes, with attribution | `extF80` for an accurate x87 mode |
| [test386.asm](https://github.com/barotto/test386.asm) | GPL-3.0 | **No**: it would force GPLv3 on the project, which clashes with GPL-2.0-only QEMU code | Assemble it and run the resulting binary as an external test ROM |
| [SingleStepTests/80386](https://github.com/SingleStepTests/80386) | MIT (code); data is public domain | Yes | Per-instruction register/memory before-and-after tests captured from real hardware (real mode for now). `crates/cputest` runs them |
| [dbalsom/moo](https://github.com/dbalsom/moo) | MIT | Yes, with attribution | Specification of the MOO test file format (`doc/moo_format_v1.md`) |
| [dougallj/applecpu](https://github.com/dougallj/applecpu) | No license | **No**, read only | Firestorm/Icestorm instruction latencies and ports, for codegen decisions |
| [AsahiLinux/docs](https://github.com/AsahiLinux/docs) | CC-BY-3.0 | Text with attribution | Apple CPU implementation-defined registers and features |
| [Mesa](https://gitlab.freedesktop.org/mesa/mesa) | MIT (r300 driver) | Yes, with attribution | `src/gallium/drivers/r300/`: shader encodings (`compiler/`), state to register mapping, texture formats and tiling. See [gpu.md](gpu.md) |
| [Linux](https://github.com/torvalds/linux) `drivers/gpu/drm/radeon/` | MIT for the radeon files (the kernel overall is GPL-2.0-only) | Yes, with attribution; check each file's header | Command-stream checker, COMBIOS tables, legacy mode setting, CP and PCI GART setup, register headers; `avivod.h`, `rv515d.h`, `rs600d.h` and the ATOM code for the X1600. Fetched as a sparse clone |
| [FreeBSD](https://github.com/freebsd/freebsd-src) `lib/msun/src/` | Sun Microsystems notice (fdlibm): keep the notice | Yes, with attribution | `crates/x86/src/trig.rs`: the kernels and coefficients of sin, cos, tan, atan2, 2^x - 1 (`s_expm1.c`) and log2 (`k_log.h`, `e_log2.c`) |
| [Linux 2.6.24](https://github.com/torvalds/linux/tree/v2.6.24) `drivers/char/drm/`, `drivers/video/aty/` | MIT for the radeon DRM files; radeonfb is GPL-2.0-only | DRM files yes, with attribution; radeonfb only for reading, since our GPL-2.0-or-later code cannot take GPL-2.0-only code | The UMS radeon DRM and radeonfb that Ubuntu 8.04 runs. Fetched as a sparse clone |
| [xf86-video-ati](https://gitlab.freedesktop.org/xorg/driver/xf86-video-ati) | MIT | Yes, with attribution | Checked out at 6.14.6, the last release with UMS: mode setting, BIOS parsing, XAA and EXA 2D acceleration |

## Apple Silicon and Hypervisor.framework

- Hypervisor.framework headers in the macOS SDK (`Hypervisor.framework/Headers/hv_vcpu_types.h`, `hv_vm_config.h`). These are the authoritative source for `HV_SYS_REG_ACTLR_EL1` (EnTSO only), IPA size, the 4 KiB IPA granule, and EL2.
- [Apple developer docs: Hypervisor](https://developer.apple.com/documentation/hypervisor)
- Dougall Johnson, ["Why is Rosetta 2 fast?"](https://dougallj.wordpress.com/2022/11/09/why-is-rosetta-2-fast/): FlagM, inverted carry, AXFLAG, TSO.
- Used in [jit-performance.md](jit-performance.md), ideas and numbers only: Tom Spink, Harry Wagstaff and Björn Franke, ["A Retargetable System-Level DBT Hypervisor"](https://www.usenix.org/conference/atc19/presentation/spink) (Captive, USENIX ATC 2019); Alexis Engelke, Dominik Okwieka and Martin Schulz, ["Efficient LLVM-Based Dynamic Binary Translation"](https://doi.org/10.1145/3453933.3454022) (Instrew, VEE 2021); ptitSeb's [box64, QEMU, FEX and Rosetta 2 comparison](https://box86.org/2022/03/box86-box64-vs-qemu-vs-fex-vs-rosetta2/) (2022); QEMU's [`CF_PCREL`](https://git.cs.tu-dortmund.de/SYS-OSS/FRET-qemu/commit/5b6dfc6c9b56372b674ceeabde26f1260c663645) change; Ding-Yong Hong et al., ["HQEMU"](https://cs.nthu.edu.tw/~ychung/conference/2012-CGO-HQEMU.pdf) (CGO 2012); Haoran Xu and Fredrik Kjolstad, ["Copy-and-Patch Compilation"](https://arxiv.org/abs/2011.13127) (OOPSLA 2021); James C. Dehnert et al., ["The Transmeta Code Morphing Software"](https://courses.cs.washington.edu/courses/cse548/08wi/papers/transmeta.pdf) (CGO 2003); the disk caches of [box64 0.3.8](https://box86.org/2025/10/new-box64-v0-3-8-released/) and [FEX 2609](https://phoronix.com/news/FEX-2609-Released).
- [marcan's notes on Apple TSO/ACTLR](https://gist.github.com/marcan/9ab73ca0614864bea0eea9e953c074d3)
- Apple's Linux patch for guest TSO toggling: [linux-arm-kernel, 2024-05](https://lists.infradead.org/pipermail/linux-arm-kernel/2024-May/926375.html)
- Reverse-engineered notes on Apple's private PF/AF flag extension (APFLG). It is not available under HVF, but useful to understand: [aurora-silicon/linux#868](https://github.com/aurora-silicon/linux/pull/868), [#898](https://github.com/aurora-silicon/linux/pull/898)
- [Hyperpom](https://github.com/impalabs/hyperpom) (Impalabs): an HVF-based fuzzer with 4 KiB stage-1 tables and A/D tracking through faults. Its vectors exit on every exception, which is the design we avoid.

## x86 and PC hardware

`scripts/fetch-docs.sh` downloads these into `references/docs/`. Almost none of them may be redistributed, so they stay local.

| Topic | Document | Notes |
| --- | --- | --- |
| CPU | Intel 64 and IA-32 SDM, combined (325462) | The main reference. Intel lets you download it but not redistribute it |
| CPU | Intel Optimization Reference Manual (248966) | Optional |
| CPU | Intel 80386 Programmer's Reference (1986), i486 Programmer's Reference (1990) | Simpler to read than the SDM for the base ISA; bitsavers scans |
| CPU | [felixcloutier.com/x86](https://www.felixcloutier.com/x86/), [sandpile.org](https://www.sandpile.org/) | Quick per-instruction lookup; sandpile covers opcode maps, CPUID, MSRs |
| Chipset | Intel 440FX PCIset 82441FX/82442FX (290549) | Host bridge, PAM registers (shadow BIOS) |
| Chipset | Intel 440BX AGPset 82443BX (290633) | Host bridge with AGP: the aperture, GART and AGP bridge registers |
| Chipset | Intel PIIX3 82371SB (290550), PIIX4 82371AB (290562) | ISA bridge, IDE, USB, PIIX4 power management |
| Chipset | Intel 82845MP/MZ MCH (250687) | The 845 host bridge the ASUS P4B has: SDRAM setup, SMRAM, AGP |
| Chipset | Intel 82801BA ICH2 (290687) | The P4B's south bridge: LPC, power management and SMIs, SMBus, USB, IDE, AC'97 |
| Chipset | Intel 865PE/865P MCH (252523), 82801EB ICH5 (252516) | The ASUS P4P800's memory controller hub and south bridge |
| Chipset | Mobile Intel 945 Express (309219-006), ICH7 (307013) | The memory controller hub and south bridge of the AOpen i945GTm-VHL and the iMac4,1 |
| Chipset | [coreboot 4.19](https://coreboot.org) `src/northbridge/intel/i945` and `src/southbridge/intel/i82801gx`, by the coreboot developers | GPL-2.0-only, so facts only and no code: the order of the 945's memory setup and registers that the datasheets leave out |
| Chipset | Intel 82815 GMCH (290688) | The Sony VAIO PCV-RX360DS's host bridge |
| Chipset | VIA VT8363 (KT133), VT8363A (KT133A) and VT82C686A datasheets | The A7V133's bridges. The 686B is close to the 686A |
| CPU | AMD64 Architecture Programmer's Manual [volume 2](https://kib.kiev.ua/x86docs/AMD/AMD64/24593_APM_v2-r3.11.pdf) (24593) and [volume 3](https://kib.kiev.ua/x86docs/AMD/AMD64/24594_APM_v3-r3.11.pdf) (24594), revision 3.11 | Long mode: paging, interrupts, system calls, and what each instruction does in 64-bit code |
| CPU | AMD [Revision Guide for the Athlon 64 and Opteron](https://kib.kiev.ua/x86docs/AMD/AMD64/25759.pdf) (25759) | CPUID signatures and features of the K8's revisions, for `athlon64` |
| Chipset | AMD [BIOS and Kernel Developer's Guide for the K8](https://ftp.icm.edu.pl/packages/NetBSD/misc/cegger/hw_manuals/amd/bkdg_k8_pub_26094.pdf) (26094, revision 3.30) | The GA-K8N51GMF's processor: northbridge functions, HyperTransport, MSRs |
| Chipset | coreboot `src/southbridge/nvidia/ck804` and `mcp55`, by the coreboot developers | GPL-2.0, facts only and no code: what the MCP51's relatives do |
| Chipset | Linux 2.6.24 `drivers/i2c/busses/i2c-nforce2.c`, by Hans-Frieder Vogt, Thomas Leibold and Patrick Dreker | GPL-2.0+. The MCP51's SMBus controller |
| USB | [OHCI 1.0a](https://www.usb.org/sites/default/files/documents/hcir1_0a.pdf) | The MCP51's USB 1.1 controller |
| USB | xboxdevwiki: [input devices](https://xboxdevwiki.net/Xbox_Input_Devices), [memory unit](https://xboxdevwiki.net/Xbox_Memory_Unit) | Descriptors of the Xbox controller, its hub and its memory unit, and which root port each controller port is |
| USB | [`lsusb -v` of an Apple IR receiver](https://lkml.iu.edu/hypermail/linux/kernel/1311.0/02887.html), posted by James Henstridge | The descriptors of 05AC:8240 |
| USB | [Descriptors of a CH340S cable](https://bugs.launchpad.net/ubuntu/+source/cups/+bug/910272/comments/35) and USB Printing Devices 1.1 | The USB to parallel cable |
| Printer | HP PJL Technical Reference Manual (5021-0380), Adobe Document Structuring Conventions 3.0 (5001) | The LaserJet's answers |
| Printer | [Red Hat bug 139799](https://bugzilla.redhat.com/show_bug.cgi?id=139799) | The device ID of a real Color LaserJet 4550 |
| Network | Linux 2.6.24 `drivers/net/sky2.c`, by Stephen Hemminger | GPL-2.0, facts only and no code: what the driver expects of the iMac4,1's Marvell 88E8053, for which there is no public manual |
| Chipset | Intel 82093AA I/O APIC (290566), MultiProcessor Spec 1.4 (242016) | |
| Chipset | PCI Local Bus Spec 2.2 | PCI-SIG copyright; bitsavers copy, strictly local |
| Legacy | 8259A PIC, 82C54 PIT, 8237A DMA, MC146818A RTC, PC16550D UART | MIT 6.828 / Stanford Pintos mirrors |
| Legacy | 8742 (8042 family) datasheet, UPI-41A User's Manual | Keyboard controller |
| Firmware | ACPI 1.0b, ACPI 2.0c | Wayback copies of acpi.info |
| Firmware | BIOS Boot Specification 1.01, El Torito 1.0 | |
| Firmware | Ralf Brown's Interrupt List, release 61 | Free to redistribute unmodified; [HTML version](https://www.delorie.com/djgpp/doc/rbinter/) |
| Storage | ATA/ATAPI-6 (T13 1410D r3a), ATA/ATAPI-7 vol 1 and 2 (1532D r4b) | T13 working drafts |
| Storage | SFF-8020i rev 2.6 (ATAPI CD-ROM), SFF-8038i (bus-master IDE DMA) | The SFF-8020i copy comes from a forum upload, but the content checks out |
| Video | VESA BIOS Extension 3.0 | |
| Video | [FreeVGA](http://www.osdever.net/FreeVGA/home.htm) | VGA registers; no free IBM VGA technical reference exists |
| GPU | AMD R3xx 3D Registers, R5xx Acceleration v1.5 ([X.org](https://www.x.org/docs/AMD/old/)) | Released by AMD in 2008. 3D registers and shader formats; CP, PM4 packets and 2D engine |
| GPU | AMD [M56 Register Reference Guide](https://www.x.org/docs/AMD/old/RRG-216M56-03oOEM.pdf) (`r500/m56-rrg.pdf`) | The Radeon X1600's registers: display, memory controller, PCI Express, I2C |
| GPU | ATI R3xx databook (`ati-r300/r3xx_databook.pdf`) | Shared privately; no public source found yet, so it stays local |
| GPU | Radeon 9700 Pro video BIOS (`ati-r300/ATI.9700NP.128.Infineon.021216.rom`) | ATI's copyrighted firmware, COMBIOS, PCI ID `1002:4E44`. Never committed or shipped |
| GPU | Radeon X300 video BIOS, 128 MB, 2005-08-08 (`references/bios/ati-x300/13105.rom`), from [TechPowerUp](https://www.techpowerup.com/vgabios/13105/13105) | ATI's copyrighted firmware, COMBIOS, PCI ID `1002:5B60`. Never committed or shipped |
| GPU | Radeon X1600 video BIOSes: Sapphire X1600 Pro (`references/bios/sapphire-x1600-pro/`) and the iMac4,1's (`references/bios/apple-imac41/video/`) | ATI's copyrighted firmware, ATOM BIOS, PCI IDs `1002:71C2` and `1002:71C5`. Never committed here or shipped |
| GPU | Linux 2.6.24 `include/video/radeon.h`, by Ani Joshi, Benjamin Herrenschmidt and others | GPL-2.0. The name of `DP_SRC_ENDIAN`, which AMD's guides leave out |
| GPU | OpenGL `ARB_vertex_program`, `ARB_fragment_program` specs ([Khronos registry](https://registry.khronos.org/OpenGL/index_gl.php)) | The semantics R300's shader units were designed around |
| GPU | [envytools](https://github.com/envytools/envytools), by Marcelina Kościelnicka and others | MIT. The GeForce 3's registers, FIFO, instance memory and 2D classes: `rnndb/` and `docs/hw/` |
| GPU | Linux `drivers/gpu/drm/nouveau` (MIT), by Ben Skeggs and others, and `drivers/video/fbdev/nvidia` (GPL-2.0), by Mark Vojkovich and Antonino Daplas | What drivers for the GeForce 3 expect: contexts, interrupts, modes, the pointer, the overlay |
| GPU | [xemu](https://github.com/xemu-project/xemu) `hw/xbox/nv2a`, by espes, Jannik Vogel, Matt Borgerson and others | LGPL-2.0+ and GPL-2.0+. The Xbox's relative of the GeForce 3 |
| GPU | VisionTek GeForce 3 video BIOS 3.20.00.10.02 (`references/bios/geforce3/`) | NVIDIA's and VisionTek's copyrighted firmware, PCI ID `10de:0200`. Never committed or shipped |
| 3dfx | [Glide 2.x and 3.x sources](https://github.com/sezero/glide), by 3dfx Interactive | 3dfx Glide Source Code General Public License. Facts only: how Glide probes and programs the card |
| 3dfx | Linux `drivers/video/fbdev/sstfb.c`, by Ghozlane Toumi and others | GPL-2.0. How a driver finds the DAC and sets a mode |
| Firmware | ASUS P3B-F BIOS 1008 beta 004 (`references/bios/1008.004.bin`) | ASUS's and Award's copyrighted firmware. Never committed here or shipped |
| Firmware | ABIT BP6 BIOS RU (`references/bios/abit-bp6/BP6_RU.BIN`, from the bp6.com archive's `bp6ru.exe`) | ABIT's and Award's copyrighted firmware. Never committed here or shipped |
| Firmware | ASUS A7V133 BIOS 1009 (`references/bios/asus-a7v133/1009.bin`) | ASUS's and Award's copyrighted firmware. Never committed here or shipped |
| Firmware | ASUS P4B BIOS 1012 (`references/bios/asus-p4b/1012.bin`) | ASUS's and Award's copyrighted firmware. Never committed here or shipped |
| Firmware | ASUS P4P800 BIOS 1019 (`references/bios/asus-p4p800/P4P81019.rom`) | ASUS's and AMI's copyrighted firmware. Never committed here or shipped |
| Firmware | Sony VAIO PCV-RX360DS BIOS 1004 (`references/bios/asus-cusl2-lv/lv1004.bin`, from Sony's `soa004xdbu.exe`) | Sony's, ASUS's and Award's copyrighted firmware. Never committed here or shipped |
| Firmware | AOpen i945GTm-VHL BIOS 1.05 (`references/bios/aopen-i945gtm-vhl/A15/IBA15.BIN`) | AOpen's and Award's copyrighted firmware. Never committed here or shipped |
| Firmware | Apple iMac4,1 EFI IM41.0055.B08 (`references/bios/apple-imac41/LOCKED_IM41_0055_08B.fd`, from Apple's iMac EFI Firmware Update 1.1) | Apple's and Insyde's copyrighted firmware. Never committed here or shipped |
| Firmware | Gigabyte GA-K8N51GMF BIOS F9 (`references/bios/gigabyte-ga-k8n51gmf/n51gmf.f9`) | Gigabyte's and Award's copyrighted firmware. Never committed here or shipped |
| Firmware | Microsoft Xbox boot ROMs 1.0 and 1.1 and BIOSes 3944 to 5838 | Microsoft's copyrighted firmware with its keys. Users supply them; they are in none of our repositories |
| Sound | Cirrus Logic CS4299 (DS319) | The VAIO's AC'97 codec |
| Sound | VIA [VT1612A](https://bitsavers.mirrorservice.org/components/viaTechnologies/VT1612A_Stereo_AC97_Codec_with_SPDIF_200210.pdf), revision 1.0 | The A7V133's AC'97 codec. The controller is in the VT82C686A datasheet |
| Sound | Linux 2.6.24 `sound/pci/via82xx.c` | GPL-2.0+. How a driver uses VIA's AC'97 controller |
| Sound | Linux 2.6.24 `sound/pci/intel8x0.c`, by Jaroslav Kysela | GPL-2.0+. NVIDIA's S/PDIF bus master |
| Sound | Linux `sound/pci/emu10k1/`, `include/sound/emu10k1.h` and `include/uapi/sound/emu10k1.h`, by Jaroslav Kysela, Lee Revell, James Courtier-Dutton, Oswald Buddenhagen and Creative Labs | GPL-2.0+. The Sound Blaster Live's registers, and how its voices, cache and DSP behave |
| Sound | 86Box `src/sound/snd_emu8k.c`, by Miran Grca, Fred N. van Kempen, TheCollector1995 and the 86Box team | GPL-2.0+. The filter and the envelope timing of the EMU8000, the EMU10K1's predecessor |
| Sound | The [as10k1 manual](https://emu10k1.sourceforge.net/as10k1-manual/) and its `explog.c`, by Daniel Bertrand | `explog.c` is in the public domain. The FX8010's instructions; the manual is only for reading |
| Host | Arm Architecture Reference Manual, A-profile (DDI 0487 M.d) | 129 MB |
| General | [OSDev wiki](https://wiki.osdev.org/) | Pages on PIC, PIT, CMOS, PS/2, APIC, PCI, ATA, ATAPI, VGA |

Not found as free, trustworthy copies: PCI BIOS Spec 2.1, PCI Local Bus 2.3, the IBM VGA Technical Reference.

## Code we use

| Where | What | Source | License |
| --- | --- | --- | --- |
| `crates/pc/src/rtc.rs` | `civil_from_days` / `days_from_civil` date conversions | Howard Hinnant, [chrono-compatible low-level date algorithms](https://howardhinnant.github.io/date_algorithms.html) | Public domain |
| `crates/cputest/src/moo.rs` | MOO reader, written from the format spec (no code copied) | Daniel Balsom, [moo_format_v1.md](https://github.com/dbalsom/moo/blob/main/doc/moo_format_v1.md) | MIT |
| `crates/voodoo` | Pixel pipeline, texture units, register map, command FIFO, setup unit and frame buffer formats | MAME `src/devices/video/voodoo*.cpp`, by Aaron Giles | BSD-3-Clause (`LICENSE.mame`) |
| `crates/voodoo` | The 2D engine, the DAC's timing and the clip and y-origin order | [86Box](https://github.com/86Box/86Box) `src/video/vid_voodoo*.c`, by Sarah Walker and others | GPL-2.0+ |
| `crates/net/src/rtl8139.rs`, `crates/net/src/eeprom.rs` | RTL8139C+ registers, receive ring, transmit descriptors, C+ rings and offloads, 93C46 EEPROM; the multicast hash follows `net_crc32` in `net/net.c` | QEMU `hw/net/rtl8139.c`, Igor Kovalenko with Mark Malakanov, Juergen Lock, Frediano Ziglio, Benjamin Poirier and others | MIT |
| `crates/pc/src/chipset/mcpx.rs`, `crates/pc/src/xbox_eeprom.rs`, `crates/pc/src/boards/xbox.rs` | PCI identities, interrupt wiring, the management controller's registers and the EEPROM's layout, written anew; no code copied | xemu [`hw/xbox`](https://github.com/xemu-project/xemu/tree/master/hw/xbox) by Espen Tveit, Jannik Vogel, Matt Borgerson and the xemu and XQEMU authors; [xboxdevwiki](https://xboxdevwiki.net) | LGPL-2.0+ and GPL-2.0+ |
| `crates/ide/src/xbox.rs` | The security sector's layout and the dialogue that unlocks an Xbox disc, written anew and checked against the kernel's behaviour; no code copied | xboxdevwiki's [Xbox Game Disc](https://xboxdevwiki.net/Xbox_Game_Disc), Mike Melanson's [Xbox Sphinx Protocol](https://multimedia.cx/eggs/xbox-sphinx-protocol/) and Ryan Wendland's [xemu patch](https://github.com/xemu-project/xemu/pull/1659) | LGPL-2.0+ (the patch) |
| `crates/net/src/nvnet.rs` | Register names and behaviour of the nForce's Ethernet controller, written anew; no code copied | [xemu](https://github.com/xemu-project/xemu) `hw/xbox/mcpx/nvnet` by espes and Matt Borgerson; Linux [`forcedeth`](https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/tree/drivers/net/ethernet/nvidia/forcedeth.c) by Manfred Spraul, Andrew de Quincey, Carl-Daniel Hailfinger and NVIDIA | LGPL-2.0+, GPL-2.0+ |
| `crates/apu` | The MCPX's audio processor: registers, voices, envelopes, the DMA blocks and the order of events, written anew | xemu [`hw/xbox/mcpx/apu`](https://github.com/xemu-project/xemu/tree/master/hw/xbox/mcpx/apu) by espes, Jannik Vogel and Matt Borgerson; [xboxdevwiki](https://xboxdevwiki.net) | LGPL-2.0+ |
| `crates/apu/src/dsp` | The opcode table of a DSP56300, how its instructions behave and the tests that compare them with an Xbox | [dsp56300](https://github.com/mborgerson/dsp56300) by Matt Borgerson | MIT |
| `crates/usb/src/gamepad.rs` | Requests and reports of the Xbox controller, written anew; no code copied | xemu `hw/xbox/xid.c` and `xid-gamepad.c` by espes, Jannik Vogel and Matt Borgerson | LGPL-2.0+ |
| `crates/usb/src/hub.rs` | How the port states of a USB hub change, written anew | QEMU [`hw/usb/dev-hub.c`](https://gitlab.com/qemu-project/qemu/-/blob/master/hw/usb/dev-hub.c) by Fabrice Bellard | MIT |
| `crates/pcslop/src/pads.rs` | The keyboard layout for the gamepad | xemu | GPL-2.0+ |
| `crates/net/src/yukon2.rs` | Register names, bits and list elements of the 88E8053, written anew from the header; no code copied | FreeBSD [`sys/dev/msk`](https://cgit.freebsd.org/src/tree/sys/dev/msk): `if_mskreg.h` by Marvell, Bill Paul and Nathan L. Binkert, `if_msk.c` also by Pyun YongHyeon | BSD (Marvell's and Bill Paul's), ISC |
| `crates/pc/src/firewire.rs` | Register names and what drivers rely on, no code copied | Linux 2.6.39 [`drivers/firewire/ohci.c`, `ohci.h`](https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/tree/drivers/firewire?h=v2.6.39), Kristian Hoegsberg | GPL-2.0-or-later |
| `crates/net/src/slirp.rs` | Links libslirp (not copied) and declares the parts of `libslirp.h` it calls | [libslirp](https://gitlab.freedesktop.org/slirp/libslirp) | BSD-3-Clause |
| `crates/jit/src/translate/sse.rs` | The PMOVMSKB bit gathering and the PMADDUBSW products | [sse2neon](https://github.com/DLTcollab/sse2neon) contributors | MIT |
| `crates/x86/src/trig.rs` and its copy in translated code, `crates/jit/src/translate/x87.rs` | Kernels, reductions and coefficients of sin, cos, tan, atan, 2^x - 1 and log2 | fdlibm by Sun Microsystems, from [FreeBSD msun](https://cgit.freebsd.org/src/tree/lib/msun/src) | fdlibm licence (in the file) |
