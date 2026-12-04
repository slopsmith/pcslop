import Foundation

public struct Firmware: Sendable, Hashable {
    public var bios: String
    public var vgaBIOS: String?
    public var radeonROM: String?
    public var smcKey: String?

    public init(bios: String, vgaBIOS: String? = nil, radeonROM: String? = nil, smcKey: String? = nil) {
        self.bios = bios
        self.vgaBIOS = vgaBIOS
        self.radeonROM = radeonROM
        self.smcKey = smcKey
    }
}

public enum LaunchCommand {
    // pcslop's --load conflicts with --hda and --hdb: the snapshot brings its own disk.
    // Snapshots leave floppy disks out, so the drive and its disk go along either way.
    public static func arguments(
        for config: MachineConfig, firmware: Firmware, control: String, load: URL? = nil
    ) throws(ShellWordsError) -> [String] {
        var args = ["--bios", firmware.bios]
        if config.cpu != .p4 { args += ["--cpu", config.cpu.rawValue] }
        if config.ide != .piix3 { args += ["--ide", config.ide.rawValue] }
        switch config.gpu {
        case .stdvga:
            args += ["--board", config.board.rawValue]
            if let vga = firmware.vgaBIOS, !vga.isEmpty { args += ["--vgabios", vga] }
        case .radeon:
            args += ["--board", Board.bx.rawValue, "--gpu", "radeon"]
            if let rom = firmware.radeonROM, !rom.isEmpty { args += ["--vga-rom", rom] }
            args += ["--gpu-3d", config.renderer.rawValue]
        }
        args += ["--ram", String(config.ramMiB)]
        if let load {
            args += ["--load", load.path]
        } else {
            for (flag, path) in [("--hda", config.hda), ("--hdb", config.hdb), ("--cdrom", config.cdrom)] {
                if let path, !path.isEmpty { args += [flag, path] }
            }
        }
        if config.floppyDrive {
            args.append("--fda")
            if let fda = config.fda, !fda.isEmpty { args.append(fda) }
        }
        if config.floppyDriveB {
            args.append("--fdb")
            if let fdb = config.fdb, !fdb.isEmpty { args.append(fdb) }
        }
        if let order = config.bootOrder.argument { args += ["--boot", order] }
        if config.bootMenu { args.append("--boot-menu") }
        if config.networkCards.isEmpty {
            args.append("--no-net")
        } else if config.networkCards != [NetworkCard()] {
            for card in config.networkCards.prefix(NetworkCard.maxCount) { args += ["--nic", card.argument] }
        }
        let ports = config.serialPorts.prefix(SerialPort.maxCount)
        if let last = ports.lastIndex(where: { $0.argument != "none" }) {
            for port in ports[...last] { args += ["--serial", port.argument] }
        }
        if config.hpet { args.append("--hpet") }
        if config.smc, let key = firmware.smcKey, !key.isEmpty { args += ["--smc-osk", key] }
        if config.usbKeyboard { args.append("--usb-keyboard") }
        if let base = config.rtcBase { args += ["--rtc-base", rtcArgument(base)] }
        if !config.audio {
            args.append("--no-audio")
        } else if config.sound != .ac97 {
            args += ["--sound", config.sound.rawValue]
        } else if config.ac97 != .ich {
            args += ["--ac97", config.ac97.rawValue]
        }
        switch config.battery.argument {
        case nil: args.append("--no-battery")
        case "host": break
        case let value?: args += ["--battery", value]
        }
        if !config.jit { args.append("--no-jit") }
        args += ["--capture-mouse", config.captureMouse.rawValue]
        args += ["--control", control]
        args += try ShellWords.split(config.extraArgs).get()
        return args
    }

    // pcslop reads the date as the guest's local time, which is this Mac's.
    static func rtcArgument(_ date: Date) -> String {
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.calendar = Calendar(identifier: .gregorian)
        f.timeZone = .current
        f.dateFormat = "yyyy-MM-dd'T'HH:mm:ss"
        return f.string(from: date)
    }

    // sun_path holds 104 bytes on macOS.
    public static func socketPath(in folder: URL = FileManager.default.temporaryDirectory, id: String) -> String {
        let name = "pcslop-\(id.prefix(8)).sock"
        let path = folder.appendingPathComponent(name).path
        return path.utf8.count < 100 ? path : "/tmp/\(name)"
    }
}
