# Machine files

A machine file is JSON that describes one machine: its hardware and how the Mac runs it. `pcslop --machine machine.json` runs it, and the Mac app keeps one for each machine in its library. The command line's options are shorthand for changes to such a file, so both take the same checks.

```json
{
  "version": 2,
  "info": { "name": "Windows XP on a P4B" },
  "hardware": {
    "board": { "model": "asus-p4b" },
    "cpu": { "model": "pentium4-400" },
    "memory": [256, 256],
    "slots": {
      "agp": { "card": "radeon-9700-pro" },
      "pci1": { "card": "rtl8139", "network": { "type": "user", "forward": ["tcp::3389-:3389"] } }
    },
    "drives": {
      "primary-master": { "type": "disk", "image": "disk.img" },
      "secondary-master": { "type": "cdrom" }
    },
    "serial": { "com1": { "type": "tcp", "address": "127.0.0.1:5300" } }
  },
  "host": { "captureMouse": "auto" }
}
```

- **What a file leaves out is not in the machine:** no `slots.sound`, no sound card. Only `version`, `hardware.board.model`, `hardware.memory` and a display card are required.
- **Relative paths** start at the file's folder.
- **Unknown keys and parts that do not fit are errors**, with the key in the message.
- `pcslop --list-hardware` prints every board with the CPUs, memory modules, slots, cards and options it takes.
- `pcslop --print-machine` with any other options prints the machine they describe as a file. A default PC is a good start: `pcslop --print-machine --hda xp.img > machine.json`.

## Changing values for one run

`--set KEY=VALUE` changes one value; keys are joined with dots, and `null` removes the value. Values are JSON, or plain text when they are not valid JSON:

```sh
pcslop --machine machine.json --set 'hardware.memory=[512]' --set hardware.slots.agp.card=stdvga --set hardware.serial=null
```

Later sources win: the file, then its `host.args`, then the command line's options, then `--set`. An option that may repeat, such as `--nic` or `--serial`, replaces everything of its kind in the file. Paths in options start at the current folder; paths in `--set` start at the file's folder.

## Keys

**`version`** is 2. The app converts older files when it starts and keeps the original next to the new one as `machine.v1.json`. pcslop itself refuses them.

**`info`** belongs to the app: `id`, `name`, `os`, `notes`, `created`. pcslop ignores it.

### `hardware`

| Key | Value |
| --- | --- |
| `board.model` | `virtual-i440fx`, `virtual-i440bx`, `asus-p3b-f`, `abit-bp6`, `asus-a7v133`, `asus-p4b`, `asus-p4p800`, `sony-pcv-rx360ds`, `aopen-i945gtm-vhl`, `gigabyte-ga-k8n51gmf`, `apple-imac41` or `microsoft-xbox` |
| `board.ide` | `piix3` (default) or `ich7` |
| `board.hpet`, `board.smc` | `true` adds an HPET or an Apple SMC. The SMC's key is not in the file: it comes from `PCSLOP_SMC_OSK` or `--smc-osk`. The `apple-imac41` has its own SMC, which takes the key from there if there is one |
| `board.battery` | `"host"` mirrors the Mac's battery, `"none"` (default), or `{ "percent": 40, "ac": true }` |
| `board.boot` | `order`, a list of drives such as `["secondary-master", "primary-master"]`, and `menu`, which offers SeaBIOS's boot menu |
| `cpu` | `model`: `pentium2`, `pentium3`, `pentium3-133`, `pentium4`, `pentium4-400`, `pentium4-ht`, `core-duo`, `core2`, `athlon`, `athlon-xp`, `sempron`, `athlon64` or `xbox-pentium3`, and `count`, how many of them: 1 to 8 on the virtual boards, 1 or 2 on the BP6 and 1 on the others. A `pentium4-ht` or `core-duo` is one of them but two CPUs to the guest. The `athlon64` is the only one with 64-bit code ([amd64.md](amd64.md)) and runs on the virtual boards and the GA-K8N51GMF. Without `cpu`, the board's usual CPU |
| `memory` | The size of each memory module in MiB. Virtual boards take one of any size |
| `slots` | A card for each slot, below |
| `drives` | `floppy-a`, `floppy-b` (`"type": "floppy"`), `primary-master`, `primary-slave` (`"disk"`), `secondary-master` (`"cdrom"`), each with an `image`. Floppy and CD-ROM drives may be empty. On the `aopen-i945gtm-vhl`, `gigabyte-ga-k8n51gmf` and `apple-imac41` the disks are on Serial ATA ports 0 and 2 and the CD-ROM drive is the parallel ATA master |
| `serial` | `com1` to `com4`: `{ "type": "none" }`, `"stderr"`, `"file"` with a `path`, or `"tcp"` with an `address` to dial |
| `usb` | A list of devices: `"keyboard"`, and `{ "printer": "hp-color-laserjet-4550", "folder": "Prints" }`, which saves every print as a PDF in the folder. `--list-hardware` tells how many a board has ports for |
| `clock.start` | Local date and time at which the guest's clock starts, such as `1999-12-31T23:59` |

The keys under `board` other than `model` are for the virtual boards. A real board has the parts it was built with, and its boot order is in its BIOS setup.

A slot holds `{ "card": ... }`:

| Slot | Cards |
| --- | --- |
| `agp` (440BX and the real boards without PCI Express) | `radeon-9700-pro`, `geforce3`, and on the real boards `stdvga` |
| `pcie1` (`aopen-i945gtm-vhl`, `gigabyte-ga-k8n51gmf`) | `radeon-x300`, `radeon-x1600`, `stdvga` |
| `graphics` (`apple-imac41`, `microsoft-xbox`) | `radeon-x1600` and `nv2a`, which are built in |
| `video` (virtual boards) | `stdvga` |
| `sound` (virtual boards) | `ac97-ich`, `ac97-ich2`, `hda-ich7` |
| `lan` (the built-in network chip) | `rtl8139` on the `sony-pcv-rx360ds`, `yukon2` on the `apple-imac41` |
| `pci1`, `pci2`, ... | `rtl8139`, `ne2k-pci`, and one each of `voodoo2` and `sblive` |

The Sound Blaster Live! (`sblive`) works beside the card in `sound` or the sound chip on the board, and the Mac plays both. `--sound sblive` puts it into the last free PCI slot, because network cards fill them from the first.

Network cards also take a `mac` and a `network`: `{ "type": "user", "forward": ["tcp::2222-:22"] }` for a private network behind the Mac, or `{ "type": "hub", "group": "230.0.0.1:1234", "localAddress": "192.168.1.5" }` for an Ethernet hub shared by every machine on that multicast group. Without `network` the card has no cable. Without `mac` the address is 52:54:00:12:34:56 in `pci1` and one more in each slot after it.

### `host`

| Key | Value |
| --- | --- |
| `renderer` | `metal` or `cpu`, which draws the graphics card's 3D |
| `captureMouse` | `key`, `click` or `auto`, as `--capture-mouse` |
| `audio` | `play` (default) or `silent` |
| `jit` | `false` interprets every instruction |
| `jitCache` | MiB of translated code that each CPU keeps, 32 to 512, as `--jit-cache`. Without it, 256 with one or two CPUs, 128 with four and 96 with eight |
| `args` | More command-line options, one word per entry |

## What the machine keeps

A board with a vendor BIOS keeps its CMOS and flash chip in the folder `nvram` next to the machine file, unless `--nvram` names another. The file holds the hardware, and that folder holds what the guest wrote to it. The Mac app deletes the folder when the machine gets another board.
