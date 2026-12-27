import Foundation

public struct Firmware: Sendable, Hashable {
    public var bios: String
    public var vgaBIOS: String?
    // Nil lets pcslop look in the ROM folders.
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
    public static func arguments(
        for config: MachineConfig, file: URL, firmware: Firmware, control: String, load: URL? = nil
    ) -> [String] {
        var args = ["--machine", file.path, "--seabios", firmware.bios]
        if let vga = firmware.vgaBIOS, !vga.isEmpty { args += ["--vgabios", vga] }
        if config.displayCard == CardID.radeon, let rom = firmware.radeonROM, !rom.isEmpty { args += ["--vga-rom", rom] }
        if let load { args += ["--load", load.path] }
        return args + ["--control", control]
    }

    // The SMC's key goes in the environment, since anyone can list a process's arguments.
    public static func environment(
        for config: MachineConfig, board: HardwareCatalog.Board?, firmware: Firmware,
        base: [String: String] = ProcessInfo.processInfo.environment
    ) -> [String: String] {
        var env = base
        env["PCSLOP_SMC_OSK"] = config.hardware.board.smc == true || board?.ownSMC == true ? firmware.smcKey : nil
        return env
    }

    // sun_path holds 104 bytes on macOS.
    public static func socketPath(in folder: URL = FileManager.default.temporaryDirectory, id: String) -> String {
        let name = "pcslop-\(id.prefix(8)).sock"
        let path = folder.appendingPathComponent(name).path
        return path.utf8.count < 100 ? path : "/tmp/\(name)"
    }
}
