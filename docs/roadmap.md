# Roadmap

What comes next for boards and graphics cards, in order. Finished boards are in [architecture.md](architecture.md#boards-chipsets-and-devices).

The main goal is the **iMac4,1** (early 2006). Its Core Duo is a 32-bit CPU, its chipset is a laptop version of a common PC one, and its Radeon X1600 is related to the Radeon 9700 Pro we already have. The steps before it bring in its parts one at a time, on a board with an ordinary BIOS.

## 1. Pentium 4 with Hyper-Threading on the ASUS P4P800

In progress: an 800 MT/s Pentium 4 whose two threads the BIOS starts by itself.

## 2. A desktop board for the Core Duo

| Board | Chipset | BIOS |
| --- | --- | --- |
| AOpen i945GTm-VHL (first choice) | 945GT, ICH7-M DH, Winbond W83627THF | Award, 1.05, 512 KiB |
| ASUS N4L-VM DH | 945GM, ICH7-M DH | AMI, 0907, 1 MiB |

The AOpen has the same Super I/O chip as the P4P800, and most of our boards run an Award BIOS already.

New work:

- Core Duo CPU model (CPUID, MSRs), two cores in one package
- 945 north bridge with its memory controller setup
- PCI Express: memory-mapped configuration space, root ports, MSI
- ICH7 beyond its IDE controller: SATA, USB 2.0, HD Audio, power management

The board's own Intel graphics stay off or are limited to VGA.

## 3. Radeon X1600

The card goes into the PCIe slot of that board and is tested with Windows XP and Linux before any Mac needs it.

- 3D engine: Shader Model 3, on top of our R300 code
- A new display engine
- PCIe instead of AGP
- The ATOM BIOS, which drivers interpret for mode setting

It should also give Leopard hardware acceleration: the 10.5 disc has an OpenGL driver for the 9700 only for PowerPC.

## 4. iMac4,1

Apple's iMac EFI Firmware Update 1.1 contains a complete 2 MiB flash image, `LOCKED_IM41_0055_08B.fd`, with a reset vector, ATI's EFI graphics driver and the video BIOS for the X1600 (`1002:71c5`).

New work:

- 32-bit EFI from the reset vector on, and its variables in the flash chip
- An SMC with the keys that this model reads, beyond the few we have
- USB keyboard and mouse as the only input
- FireWire, Ethernet, AirPort and the camera as far as the firmware and Mac OS X insist on them

The SMC key stays out of every repository.

## 5. Gigabyte GA-K8N51GMF

Socket 754 with an nForce 410 and a GeForce 6100, Award BIOS F9 (512 KiB). A Radeon in the PCIe slot replaces the GeForce, which we do not emulate.

New work:

- AMD K8 with its built-in memory controller and HyperTransport. A Sempron without AMD64 keeps it within 32-bit
- nForce 410: IDE, SATA, network, SMBus, sound, power management

NVIDIA never published documentation for this chipset. The sources are the BIOS itself, coreboot's code for the related CK804 and MCP55, and the Linux drivers. The biggest risk is the chipset setup during POST.

## Later or on the side

- **Tyan Tiger MP:** two Athlon MPs on an AMD-760MP. Reuses the K7 and the SMP work, so it is small and fits between any two steps.
- **ThinkPad T60:** close to the iMac4,1, with coreboot as a reference. Needs an embedded controller.
- **Mac Pro 1,1:** Intel 5000X and a Radeon X1900 XT. Its Xeons are 64-bit, which the guest would not see.

## Material

Hashes are SHA-256. The files are not in this repository.

| What | Source | Hash |
| --- | --- | --- |
| AOpen i945GTm-VHL BIOS 1.05, `IBA15.BIN` | [The Retro Web](https://theretroweb.com/motherboards/s/aopen-i945gtm-vhl) | `5a3b333463c28865dcb74f9dd40a45f5e138c090ebd410bfc88f071cd441fe18` |
| ASUS N4L-VM DH BIOS 0907 | [The Retro Web](https://theretroweb.com/motherboards/s/asus-n4l-vm-dh) | `96ad11affd6fdcddc1b7405746be2623fdec5524da6f074bc7a5c8db41c43c79` |
| iMac4,1 firmware IM41.0055.B08 | [Apple](https://support.apple.com/en-ca/106744) | `d6846a84bc5f8dc31afc381d8a14000c928b5af92613e933fbe74e469c516d1c` |
| GA-K8N51GMF BIOS F9 | [The Retro Web](https://theretroweb.com/motherboards/s/gigabyte-ga-k8n51gmf) | `d7997eab70cc61e6dc266bdb5c9511d8a8b4848815eff3f79a8e853454b06ea2` |
| Mobile Intel 945 datasheet, 309219-006 | [RS](https://docs.rs-online.com/9980/0900766b80d8bc46.pdf) | `fdeda88761cd4c6b855770ed965771c226b09a9c8f434f7ae71e904aab355e3f` |
| Intel ICH7 datasheet, 307013 | Intel, archived | `91aa50bae098bf9f26af2f08d0ece66f3fd6bb838efcb2e565cf0ca1a9dafbfd` |
| M56 (Radeon X1600) register reference | [X.Org](https://www.x.org/docs/AMD/old/RRG-216M56-03oOEM.pdf) | `3b9b518ab8f7a04f48523998ab6ece6f64f42f20743591d8602358c6badba9ee` |
| AMD K8 BIOS and Kernel Developer's Guide, 26094 | [ICM](https://ftp.icm.edu.pl/packages/NetBSD/misc/cegger/hw_manuals/amd/bkdg_k8_pub_26094.pdf) | `292289981b77abe7de888c152f87b17934203d725aecb9de3024998cc0c0b361` |
