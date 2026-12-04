import Foundation
import Testing

@testable import ManagerCore

struct MachineTests {
    @Test func everySettingSurvivesAJSONRoundTrip() throws {
        var config = MachineConfig()
        config.board = .bx
        config.gpu = .radeon
        config.renderer = .cpu
        config.ramMiB = 768
        config.hda = "/a.img"
        config.hdb = "/b.img"
        config.cdrom = "/c.iso"
        config.networkCards = [NetworkCard(model: .ne2kPCI, kind: .hub)]
        config.networkCards[0].mac = "52:54:00:00:00:02"
        config.serialPorts = [SerialPort(kind: .tcp, target: "localhost:5300")]
        config.floppyDriveB = true
        config.fdb = "/b.img"
        config.hpet = true
        config.smc = true
        config.usbKeyboard = true
        config.rtcBase = Date(timeIntervalSince1970: 998_658_300)
        config.audio = false
        config.battery = .fixed(percent: 55, ac: true)
        config.jit = false
        config.captureMouse = .auto
        config.extraArgs = "--serial -"
        let machine = Machine(
            name: "XP", os: .windowsXP, notes: "SP3", config: config,
            created: Date(timeIntervalSince1970: 1_700_000_000))
        let data = try MachineStore.encoder.encode(machine)
        #expect(try MachineStore.decoder.decode(Machine.self, from: data) == machine)
    }

    @Test func missingKeysTakeTheDefaults() throws {
        let json = #"{"id": "6F9619FF-8B86-D011-B42D-00C04FC964FF", "name": "Old", "config": {"ramMiB": 64}}"#
        let machine = try MachineStore.decoder.decode(Machine.self, from: Data(json.utf8))
        var expected = MachineConfig()
        expected.ramMiB = 64
        #expect(machine.config == expected)
        #expect(machine.os == .other)
    }

    @Test func oldNetworkSettingsBecomeACard() throws {
        let on = #"{"id": "6F9619FF-8B86-D011-B42D-00C04FC964FF", "name": "M", "config": {"hostForwards": ["tcp::22-:22"]}}"#
        let card = try MachineStore.decoder.decode(Machine.self, from: Data(on.utf8)).config.networkCards
        #expect(card.count == 1 && card[0].kind == .user && card[0].hostForwards == ["tcp::22-:22"])
        let off = #"{"id": "6F9619FF-8B86-D011-B42D-00C04FC964FF", "name": "M", "config": {"network": false}}"#
        #expect(try MachineStore.decoder.decode(Machine.self, from: Data(off.utf8)).config.networkCards.isEmpty)
    }

    @Test func badHubsMacsSerialTargetsAndMissingOSKAreProblems() {
        var config = MachineConfig()
        var card = NetworkCard(kind: .hub)
        card.group = "10.0.0.1:1234"
        card.mac = "01:00:00:00:00:00"
        config.networkCards = [card]
        config.serialPorts = [SerialPort(kind: .tcp, target: "5300")]
        config.smc = true
        let problems = config.problems(radeonROM: nil, smcKey: "short", fileExists: { _ in true })
        #expect(problems.count == 4, "\(problems)")
        config.networkCards = [NetworkCard(kind: .hub)]
        config.serialPorts = [SerialPort(kind: .tcp, target: "127.0.0.1:5300")]
        let key = String(repeating: "k", count: MachineConfig.smcKeyLength)
        #expect(config.problems(radeonROM: nil, smcKey: key, fileExists: { _ in true }).isEmpty)
    }

    private func os(_ raw: String) throws -> OSKind {
        let json = #"{"id": "6F9619FF-8B86-D011-B42D-00C04FC964FF", "name": "M", "os": "\#(raw)"}"#
        return try MachineStore.decoder.decode(Machine.self, from: Data(json.utf8)).os
    }

    @Test func systemsKeepTheirNamesForLogosAddedLater() throws {
        #expect(try os("BeOS") == OSKind("BeOS"))
        #expect(try os("Windows 7") == OSKind("Windows 7"))
    }

    @Test func oldSystemIDsBecomeLogoNames() throws {
        #expect(try os("windows-xp") == .windowsXP)
        #expect(try os("windows-2000") == OSKind("Windows 98"))
        #expect(try os("windows-vista") == OSKind("Windows 7"))
        #expect(try os("linux") == OSKind("Linux"))
        #expect(try os("other") == .other)
    }

    @Test func theRadeonWithoutAVideoBIOSIsAProblem() {
        var config = MachineConfig()
        config.gpu = .radeon
        #expect(config.problems(radeonROM: nil, fileExists: { _ in true }).count == 1)
        #expect(config.problems(radeonROM: "", fileExists: { _ in true }).count == 1)
    }

    @Test func theRadeonWithAVideoBIOSHasNoProblems() {
        var config = MachineConfig()
        config.gpu = .radeon
        #expect(config.problems(radeonROM: "/r.rom", fileExists: { _ in true }).isEmpty)
    }

    @Test func aMissingVideoBIOSFileIsAProblem() {
        var config = MachineConfig()
        config.gpu = .radeon
        #expect(config.problems(radeonROM: "/gone.rom", fileExists: { _ in false }).count == 1)
    }

    @Test func standardVGAIgnoresTheRadeonVideoBIOS() {
        #expect(MachineConfig().problems(radeonROM: "/gone.rom", fileExists: { _ in false }).isEmpty)
    }

    @Test func missingDriveFilesAreProblems() {
        var config = MachineConfig()
        config.hda = "/gone.img"
        config.cdrom = "/here.iso"
        let problems = config.problems(radeonROM: nil, fileExists: { $0 == "/here.iso" })
        #expect(problems.count == 1)
    }

    @Test func aDefaultMachineHasNoProblems() {
        #expect(MachineConfig().problems(radeonROM: nil, fileExists: { _ in false }).isEmpty)
    }
}

struct ShellWordsTests {
    @Test(arguments: [
        ("", [String]()),
        ("  a  b ", ["a", "b"]),
        (#"'a b' "c d""#, ["a b", "c d"]),
        (#"a\ b"#, ["a b"]),
        (#""a\"b""#, [#"a"b"#]),
        ("''", [""]),
        (#"x'y'"z""#, ["xyz"]),
    ])
    func splits(text: String, words: [String]) throws {
        #expect(try ShellWords.split(text).get() == words)
    }

    @Test(arguments: ["'open", #""open"#, #"end\"#])
    func rejectsUnfinishedText(text: String) {
        #expect(throws: ShellWordsError.self) { try ShellWords.split(text).get() }
    }
}
