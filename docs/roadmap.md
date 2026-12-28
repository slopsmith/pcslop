# Roadmap

What comes next for boards and graphics cards, in order. Finished boards are in [architecture.md](architecture.md#boards-chipsets-and-devices).

The main goal is the **iMac4,1** (early 2006). Its Core Duo is a 32-bit CPU, its chipset is a laptop version of a common PC one, and its Radeon X1600 is related to the Radeon 9700 Pro we already have. The steps before it bring in its parts one at a time, on a board with an ordinary BIOS.

## 1. Radeon X1600 (done)

The card goes into the PCIe slot of the [AOpen i945GTm-VHL](architecture.md#aopen-i945gtm-vhl), which has the iMac's CPU and chipset, and is tested with Windows XP and Linux before any Mac needs it. See [gpu.md](gpu.md#radeon-x1600-rv530).

- 3D engine: Shader Model 3, on top of our R300 code
- A new display engine
- PCIe instead of AGP
- The ATOM BIOS, which drivers interpret for mode setting

## 2. iMac4,1 (done)

Apple's iMac EFI Firmware Update 1.1 contains a complete 2 MiB flash image, `LOCKED_IM41_0055_08B.fd`, with a reset vector, ATI's EFI graphics driver and the video BIOS for the X1600 (`1002:71c5`).

See [architecture.md](architecture.md#apple-imac41). It brought:

- 32-bit EFI from the reset vector on, and its variables in the flash chip
- An SMC with the keys that this model reads, beyond the few we have
- USB keyboard and mouse as the only input
- Hardware acceleration in Leopard, whose 10.5 disc has an Intel OpenGL driver for the X1600
- Its built-in Gigabit Ethernet, a FireWire controller with an empty bus, and the infrared receiver

AirPort, Bluetooth and the camera are still missing: neither the firmware nor Mac OS X insists on them. The SMC key stays out of every repository.

## 3. Gigabyte GA-K8N51GMF (done)

Socket 754 with an nForce 410 and a GeForce 6100, Award BIOS F9 (512 KiB). A Radeon in the PCIe slot replaces the GeForce, which we do not emulate. See [architecture.md](architecture.md#gigabyte-ga-k8n51gmf). It brought:

- An AMD K8 with its built-in memory controller and HyperTransport. A Sempron without AMD64 keeps it within 32-bit, and an Athlon 64 runs [64-bit guests](amd64.md) in the interpreter
- The nForce 410: IDE, SATA, SMBus, sound and power management
- An OHCI controller

The nForce network controller is missing.

## Cards

Most boards take the same few cards, so new ones reach more machines than another board does. In order:

1. **3dfx Voodoo 2 (done):** Glide games on the P3B-F, the BP6 and every other board with PCI slots. A 3D-only card whose picture replaces the main card's. See [gpu.md](gpu.md#3dfx-voodoo-2). Direct3D on Windows 98 is untested.
2. **Sound Blaster Live! (PCI)** (done): real sound for the P3B-F and the BP6, which have only the PC speaker. The ports that it catches for DOS without Windows are missing. A Sound Blaster AWE64 for DOS games comes after ISA slots.
3. **GeForce 3 (done):** a second GPU family for the AGP boards. It comes in two crates: `kelvin`, the 3D engine that the Xbox's NV2A shares, and `geforce`, the card with its video BIOS, display, FIFO and 2D engine. See [gpu.md](gpu.md#geforce-3-nv20-the-card). Games and Windows 98 are untested. A GeForce 4 Ti can follow from it.

## Later or on the side

- **Tyan Tiger MP:** two Athlon MPs on an AMD-760MP. Reuses the K7 and the SMP work, so it is small and fits between any two steps.
- **ThinkPad T60:** close to the iMac4,1, with coreboot as a reference. Needs an embedded controller.
- **Xbox (2001):** a Pentium III, an nForce chipset close to parts we have, and the NV2A, a GeForce 3 with a second vertex unit and shared memory. Comes after the GeForce 3. Missing beyond the GPU: the audio processor, the SMC and EEPROM, the network controller and the gamepad. It should run Microsoft's own BIOS versions, starting from the 512-byte boot ROM in the MCPX: ROM 1.0 goes with kernels before 4817, ROM 1.1 with later ones. Users supply those files. For tests without them there are a GPL [boot ROM](https://github.com/SnowyMouse/fancy-mouse-boot-rom) and [Cromwell](https://github.com/XboxDev/cromwell).
- **Mac Pro 1,1:** Intel 5000X and a Radeon X1900 XT. Its Xeons are 64-bit, so it waits for AMD64 support.

## Material

Hashes are SHA-256. The files are not in this repository.

| What | Source | Hash |
| --- | --- | --- |
| iMac4,1 firmware IM41.0055.B08 | [Apple](https://support.apple.com/en-ca/106744) | `d6846a84bc5f8dc31afc381d8a14000c928b5af92613e933fbe74e469c516d1c` |
| GA-K8N51GMF BIOS F9 | [The Retro Web](https://theretroweb.com/motherboards/s/gigabyte-ga-k8n51gmf) | `d7997eab70cc61e6dc266bdb5c9511d8a8b4848815eff3f79a8e853454b06ea2` |
| Mobile Intel 945 datasheet, 309219-006 | [RS](https://docs.rs-online.com/9980/0900766b80d8bc46.pdf) | `fdeda88761cd4c6b855770ed965771c226b09a9c8f434f7ae71e904aab355e3f` |
| Intel ICH7 datasheet, 307013 | Intel, archived | `91aa50bae098bf9f26af2f08d0ece66f3fd6bb838efcb2e565cf0ca1a9dafbfd` |
| M56 (Radeon X1600) register reference | [X.Org](https://www.x.org/docs/AMD/old/RRG-216M56-03oOEM.pdf) | `3b9b518ab8f7a04f48523998ab6ece6f64f42f20743591d8602358c6badba9ee` |
| AMD K8 BIOS and Kernel Developer's Guide, 26094 | [ICM](https://ftp.icm.edu.pl/packages/NetBSD/misc/cegger/hw_manuals/amd/bkdg_k8_pub_26094.pdf) | `292289981b77abe7de888c152f87b17934203d725aecb9de3024998cc0c0b361` |
