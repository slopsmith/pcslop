import Foundation
import Testing

@testable import ManagerCore

struct LaunchCommandTests {
    private let firmware = Firmware(
        bios: "/fw/bios.bin", vgaBIOS: "/fw/vgabios.bin", radeonROM: "/roms/r300.rom", smcKey: "secret")
    private let file = URL(fileURLWithPath: "/m/machine.json")

    private func args(_ config: MachineConfig, load: URL? = nil) -> [String] {
        LaunchCommand.arguments(for: config, file: file, firmware: firmware, control: "/tmp/c.sock", load: load)
    }

    @Test func theMachineFileDescribesTheMachine() {
        #expect(
            args(MachineConfig()) == [
                "--machine", "/m/machine.json", "--seabios", "/fw/bios.bin", "--vgabios", "/fw/vgabios.bin",
                "--control", "/tmp/c.sock",
            ])
    }

    @Test func onlyARadeonGetsItsVideoBIOS() {
        var config = MachineConfig()
        config.hardware.slots = ["agp": SlotCard(card: CardID.radeon)]
        #expect(args(config).contains(sequence: ["--vga-rom", "/roms/r300.rom"]))
        #expect(!args(MachineConfig()).contains("--vga-rom"))
    }

    @Test func aSavedStateGoesAlong() {
        #expect(args(MachineConfig(), load: URL(fileURLWithPath: "/m/s")).contains(sequence: ["--load", "/m/s"]))
    }

    @Test func theSMCKeyStaysOutOfTheArguments() {
        var config = MachineConfig()
        config.hardware.board.smc = true
        #expect(!args(config).contains { $0.contains("secret") })
        #expect(LaunchCommand.environment(for: config, board: nil, firmware: firmware, base: ["A": "b"]) == ["A": "b", "PCSLOP_SMC_OSK": "secret"])
        #expect(LaunchCommand.environment(for: MachineConfig(), board: nil, firmware: firmware, base: [:]).isEmpty)
        let imac = HardwareCatalogTests.catalog.board("apple-imac41")
        #expect(LaunchCommand.environment(for: MachineConfig(), board: imac, firmware: firmware, base: [:]) == ["PCSLOP_SMC_OSK": "secret"])
    }

    @Test func socketPathsFitInSunPath() {
        let deep = URL(fileURLWithPath: "/" + String(repeating: "x", count: 120))
        let path = LaunchCommand.socketPath(in: deep, id: "0123456789abcdef")
        #expect(path.utf8.count < 104)
        #expect(path.hasSuffix("pcslop-01234567.sock"))
    }
}

extension Array where Element: Equatable {
    func contains(sequence: [Element]) -> Bool {
        guard sequence.count <= count else { return false }
        return (0...(count - sequence.count)).contains { Array(self[$0..<($0 + sequence.count)]) == sequence }
    }
}
