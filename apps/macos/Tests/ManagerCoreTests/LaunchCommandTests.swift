import Foundation
import Testing

@testable import ManagerCore

struct LaunchCommandTests {
    private let firmware = Firmware(bios: "/fw/bios.bin", vgaBIOS: "/fw/vgabios.bin", radeonROM: "/roms/r300.rom")

    private func args(_ config: MachineConfig, load: URL? = nil) throws -> [String] {
        try LaunchCommand.arguments(for: config, firmware: firmware, control: "/tmp/c.sock", load: load)
    }

    @Test func defaultMachineSpellsOutItsHardware() throws {
        #expect(
            try args(MachineConfig()) == [
                "--bios", "/fw/bios.bin", "--board", "fx", "--vgabios", "/fw/vgabios.bin", "--ram", "256",
                "--capture-mouse", "key", "--control", "/tmp/c.sock",
            ])
    }

    @Test func radeonForcesTheBXBoardAndSkipsTheStdvgaBIOS() throws {
        var config = MachineConfig()
        config.board = .fx
        config.gpu = .radeon
        config.renderer = .cpu
        let argv = try args(config)
        #expect(!argv.contains("--vgabios"))
        #expect(
            argv.contains(sequence: [
                "--board", "bx", "--gpu", "radeon", "--vga-rom", "/roms/r300.rom", "--gpu-3d", "cpu",
            ]))
    }

    @Test func core2CPUBecomesAFlag() throws {
        var config = MachineConfig()
        config.cpu = .core2
        #expect(try args(config).contains(sequence: ["--cpu", "core2"]))
    }

    @Test func ichIDEControllerBecomesAFlag() throws {
        var config = MachineConfig()
        config.ide = .ich
        #expect(try args(config).contains(sequence: ["--ide", "ich"]))
    }

    @Test func ich2AC97ControllerBecomesAFlag() throws {
        var config = MachineConfig()
        config.ac97 = .ich2
        #expect(try args(config).contains(sequence: ["--ac97", "ich2"]))
        config.audio = false
        #expect(!(try args(config).contains("--ac97")))
    }

    @Test func hdAudioBecomesAFlag() throws {
        var config = MachineConfig()
        config.sound = .hda
        #expect(try args(config).contains(sequence: ["--sound", "hda"]))
    }

    @Test func noSoundCardLeavesTheModelOut() throws {
        var config = MachineConfig()
        config.audio = false
        config.sound = .hda
        let argv = try args(config)
        #expect(argv.contains("--no-audio"))
        #expect(!argv.contains("--sound"))
    }

    @Test func drivesBecomeFlags() throws {
        var config = MachineConfig()
        config.hda = "/d/xp.img"
        config.hdb = "/d/data.img"
        config.cdrom = "/d/cd.iso"
        let argv = try args(config)
        #expect(argv.contains(sequence: ["--hda", "/d/xp.img", "--hdb", "/d/data.img", "--cdrom", "/d/cd.iso"]))
    }

    @Test func floppyDriveGoesInWithItsDisk() throws {
        var config = MachineConfig()
        config.floppyDrive = true
        config.fda = "/d/boot.img"
        #expect(try args(config).contains(sequence: ["--fda", "/d/boot.img"]))
    }

    @Test func emptyFloppyDriveIsABareFlag() throws {
        var config = MachineConfig()
        config.floppyDrive = true
        let argv = try args(config)
        #expect(argv.contains("--fda"))
        #expect(argv[argv.firstIndex(of: "--fda")! + 1].hasPrefix("--"))
    }

    @Test func floppyStaysWhenLoadingAState() throws {
        var config = MachineConfig()
        config.floppyDrive = true
        config.fda = "/d/boot.img"
        #expect(try args(config, load: URL(fileURLWithPath: "/m/s")).contains(sequence: ["--fda", "/d/boot.img"]))
    }

    @Test func bootOrderAndMenuBecomeFlags() throws {
        var config = MachineConfig()
        config.bootOrder = .cdrom
        config.bootMenu = true
        let argv = try args(config)
        #expect(argv.contains(sequence: ["--boot", "dca"]))
        #expect(argv.contains("--boot-menu"))
        #expect(!(try args(MachineConfig())).contains("--boot"))
    }

    @Test func emptyDrivePathsAreLeftOut() throws {
        var config = MachineConfig()
        config.hda = ""
        config.cdrom = ""
        let argv = try args(config)
        #expect(!argv.contains("--hda"))
        #expect(!argv.contains("--cdrom"))
    }

    @Test func loadingAStateLeavesTheDrivesToTheSnapshot() throws {
        var config = MachineConfig()
        config.hda = "/d/xp.img"
        config.hdb = "/d/data.img"
        config.cdrom = "/d/cd.iso"
        let argv = try args(config, load: URL(fileURLWithPath: "/m/states/one"))
        #expect(argv.contains(sequence: ["--load", "/m/states/one"]))
        #expect(!argv.contains("--hda"))
        #expect(!argv.contains("--hdb"))
        #expect(!argv.contains("--cdrom"))
    }

    @Test func hostForwardsJoinIntoOneNicSpec() throws {
        var config = MachineConfig()
        config.networkCards[0].hostForwards = ["tcp::2222-:22", " ", "udp::5353-:53 "]
        #expect(try args(config).contains(sequence: ["--nic", "user,hostfwd=tcp::2222-:22,hostfwd=udp::5353-:53"]))
    }

    @Test func eachNetworkCardBecomesANic() throws {
        var config = MachineConfig()
        var hub = NetworkCard(model: .ne2kPCI, kind: .hub)
        hub.localAddress = "192.168.1.5"
        hub.mac = "52:54:00:12:34:57"
        config.networkCards.append(hub)
        let argv = try args(config)
        #expect(argv.contains(sequence: [
            "--nic", "user", "--nic", "socket,mcast=230.0.0.1:1234,localaddr=192.168.1.5,model=ne2k_pci,mac=52:54:00:12:34:57",
        ]))
    }

    @Test func serialPortsGoUpToTheLastOneInUse() throws {
        var config = MachineConfig()
        config.serialPorts = [SerialPort(), SerialPort(kind: .tcp, target: "127.0.0.1:5300"), SerialPort()]
        let argv = try args(config)
        #expect(argv.contains(sequence: ["--serial", "none", "--serial", "tcp:127.0.0.1:5300"]))
        #expect(argv.filter { $0 == "--serial" }.count == 2)
        config.serialPorts = [SerialPort(kind: .file, target: "com1.log")]
        #expect(try args(config).contains(sequence: ["--serial", "file:com1.log"]))
        config.serialPorts = [SerialPort(), SerialPort()]
        #expect(!(try args(config).contains("--serial")))
    }

    @Test func macHardwareBecomesFlags() throws {
        var config = MachineConfig()
        config.hpet = true
        config.smc = true
        config.usbKeyboard = true
        let key = String(repeating: "k", count: MachineConfig.smcKeyLength)
        let withKey = Firmware(bios: "/fw/bios.bin", smcKey: key)
        let argv = try LaunchCommand.arguments(for: config, firmware: withKey, control: "/tmp/c.sock")
        #expect(argv.contains("--hpet"))
        #expect(argv.contains(sequence: ["--smc-osk", key]))
        #expect(argv.contains("--usb-keyboard"))
        #expect(!(try args(config).contains("--smc-osk")))
    }

    @Test func rtcBaseGoesInAsLocalTime() throws {
        var config = MachineConfig()
        #expect(!(try args(config).contains("--rtc-base")))
        config.rtcBase = Calendar(identifier: .gregorian).date(
            from: DateComponents(timeZone: .current, year: 2001, month: 8, day: 24, hour: 13, minute: 5))
        #expect(try args(config).contains(sequence: ["--rtc-base", "2001-08-24T13:05:00"]))
    }

    @Test func floppyDriveBGoesInWithItsDisk() throws {
        var config = MachineConfig()
        config.floppyDriveB = true
        config.fdb = "/d/b.img"
        #expect(try args(config).contains(sequence: ["--fdb", "/d/b.img"]))
    }

    @Test func switchedOffDevicesUseTheirNoFlags() throws {
        var config = MachineConfig()
        config.networkCards = []
        config.audio = false
        config.jit = false
        config.battery = .none
        let argv = try args(config)
        #expect(argv.contains("--no-net"))
        #expect(!argv.contains("--net"))
        #expect(argv.contains("--no-audio"))
        #expect(argv.contains("--no-jit"))
        #expect(argv.contains("--no-battery"))
    }

    @Test(arguments: [
        (BatteryMode.host, [String]()),
        (.fixed(percent: 40, ac: false), ["--battery", "40"]),
        (.fixed(percent: 100, ac: true), ["--battery", "100:ac"]),
    ])
    func batteryModes(mode: BatteryMode, expected: [String]) throws {
        var config = MachineConfig()
        config.battery = mode
        let argv = try args(config)
        if expected.isEmpty {
            #expect(!argv.contains("--battery"))
        } else {
            #expect(argv.contains(sequence: expected))
        }
    }

    @Test func extraArgumentsGoLastWithTheirQuotesRemoved() throws {
        var config = MachineConfig()
        config.extraArgs = #"--serial "/tmp/com 1.log" --screenshot 5:shot.png"#
        #expect(Array(try args(config).suffix(4)) == ["--serial", "/tmp/com 1.log", "--screenshot", "5:shot.png"])
    }

    @Test func unbalancedExtraArgumentsThrow() {
        var config = MachineConfig()
        config.extraArgs = "--serial 'oops"
        #expect(throws: ShellWordsError.self) { try args(config) }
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
