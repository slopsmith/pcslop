import Foundation
import Testing

@testable import ManagerCore

struct MachineStoreTests {
    private let store = MachineStore(
        root: FileManager.default.temporaryDirectory
            .appendingPathComponent("pcslop-manager-tests-\(UUID().uuidString)", isDirectory: true))

    @Test func emptyWhenNothingWasSaved() {
        #expect(store.loadAll().isEmpty)
    }

    @Test func machinesSurviveAReloadSortedByName() throws {
        defer { try? FileManager.default.removeItem(at: store.root) }
        let b = Machine(name: "beta", created: Date(timeIntervalSince1970: 1))
        let a = Machine(name: "Alpha", created: Date(timeIntervalSince1970: 2))
        try store.save(b)
        try store.save(a)
        #expect(MachineStore(root: store.root).loadAll() == [a, b])
    }

    @Test func newDisksGoInTheMachineFolderWithoutReplacingOthers() throws {
        defer { try? FileManager.default.removeItem(at: store.root) }
        let id = UUID()
        let first = try store.createDisk(for: id, mebibytes: 1)
        let second = try store.createDisk(for: id, mebibytes: 2)
        #expect(first.deletingLastPathComponent() == store.folder(of: id))
        #expect(second.deletingLastPathComponent() == store.folder(of: id))
        #expect(first != second)
        #expect(try first.resourceValues(forKeys: [.fileSizeKey]).fileSize == 1 << 20)
    }

    @Test func deletingAMachineDeletesItsDisks() throws {
        defer { try? FileManager.default.removeItem(at: store.root) }
        let m = Machine(name: "m")
        try store.save(m)
        let disk = try store.createDisk(for: m.id, mebibytes: 1)
        try store.delete(m.id)
        #expect(!FileManager.default.fileExists(atPath: disk.path))
    }

    @Test func anotherBoardStartsWithEmptyNVRAM() throws {
        defer { try? FileManager.default.removeItem(at: store.root) }
        var m = Machine(name: "m")
        m.config.hardware.board.model = "bp6"
        try store.save(m)
        let nvram = store.folder(of: m.id).appendingPathComponent("nvram")
        try FileManager.default.createDirectory(at: nvram, withIntermediateDirectories: true)
        try Data([1]).write(to: nvram.appendingPathComponent("cmos.bin"))
        m.name = "renamed"
        try store.save(m)
        #expect(store.hasNVRAM(m.id))
        m.config.hardware.board.model = "p3bf"
        try store.save(m)
        #expect(!store.hasNVRAM(m.id))
        #expect(store.loadAll() == [m])
    }

    @Test func savingAgainReplacesTheMachine() throws {
        defer { try? FileManager.default.removeItem(at: store.root) }
        var m = Machine(name: "one")
        try store.save(m)
        m.name = "two"
        try store.save(m)
        #expect(store.loadAll().map(\.name) == ["two"])
    }

    @Test func corruptMachineFilesAreSkipped() throws {
        defer { try? FileManager.default.removeItem(at: store.root) }
        let good = Machine(name: "good")
        try store.save(good)
        let bad = store.folder(of: UUID())
        try FileManager.default.createDirectory(at: bad, withIntermediateDirectories: true)
        try Data("{".utf8).write(to: bad.appendingPathComponent("machine.json"))
        #expect(store.loadAll() == [good])
    }

    @Test func deleteRemovesTheMachineAndItsStates() throws {
        defer { try? FileManager.default.removeItem(at: store.root) }
        let m = Machine(name: "gone")
        try store.save(m)
        try makeState(store.newStateFolder(of: m.id))
        try store.delete(m.id)
        #expect(store.loadAll().isEmpty)
        #expect(store.states(of: m.id).isEmpty)
    }

    @Test func statesListNewestFirstAndSkipUnfinishedSaves() throws {
        defer { try? FileManager.default.removeItem(at: store.root) }
        let id = UUID()
        let old = store.newStateFolder(of: id, date: Date(timeIntervalSince1970: 1_000))
        try makeState(old, date: Date(timeIntervalSince1970: 1_000))
        let new = store.newStateFolder(of: id, date: Date(timeIntervalSince1970: 2_000))
        try makeState(new, date: Date(timeIntervalSince1970: 2_000))
        try FileManager.default.createDirectory(
            at: store.newStateFolder(of: id), withIntermediateDirectories: true)
        #expect(store.states(of: id).map(\.folder.lastPathComponent) == [new.lastPathComponent, old.lastPathComponent])
    }

    @Test func newStateFoldersNeverReuseAName() throws {
        defer { try? FileManager.default.removeItem(at: store.root) }
        let id = UUID()
        let date = Date(timeIntervalSince1970: 5_000)
        let first = store.newStateFolder(of: id, date: date)
        try makeState(first)
        let second = store.newStateFolder(of: id, date: date)
        #expect(first != second)
        #expect(!FileManager.default.fileExists(atPath: second.path))
    }

    @Test func deleteStateRemovesItsFolder() throws {
        defer { try? FileManager.default.removeItem(at: store.root) }
        let id = UUID()
        try makeState(store.newStateFolder(of: id))
        let state = try #require(store.states(of: id).first)
        try store.deleteState(state)
        #expect(store.states(of: id).isEmpty)
    }

    private func makeState(_ folder: URL, date: Date = .now) throws {
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let file = folder.appendingPathComponent("state.bin")
        try Data("PCSLOP".utf8).write(to: file)
        try FileManager.default.setAttributes([.modificationDate: date], ofItemAtPath: file.path)
    }

    @Test func imagesInTheMachineFolderAreRelativeInTheFile() throws {
        defer { try? FileManager.default.removeItem(at: store.root) }
        var m = Machine(name: "m")
        let disk = try store.createDisk(for: m.id, mebibytes: 1).path
        m.config.setImage("primary-master", .disk, disk)
        m.config.setImage("secondary-master", .cdrom, "/isos/xp.iso")
        m.config.printer = ("hp-color-laserjet-4550", store.folder(of: m.id).appendingPathComponent("Prints").path)
        try store.save(m)
        let text = try String(contentsOf: store.file(of: m.id), encoding: .utf8)
        #expect(text.contains(#""image" : "disk.img""#) && text.contains(#""image" : "/isos/xp.iso""#))
        #expect(text.contains(#""folder" : "Prints""#))
        #expect(store.loadAll().first?.config.printer?.folder.hasSuffix("/\(m.id.uuidString)/Prints") == true)
        #expect(store.loadAll().first?.config.image("primary-master").map { URL(fileURLWithPath: $0).resolvingSymlinksInPath() }
            == URL(fileURLWithPath: disk).resolvingSymlinksInPath())
        var copy = m
        copy.id = UUID()
        try store.save(copy)
        #expect(try String(contentsOf: store.file(of: copy.id), encoding: .utf8).contains(disk), "a copy still uses the disk of the first")
    }

    @Test func newerFilesAreLeftAloneAndReported() throws {
        defer { try? FileManager.default.removeItem(at: store.root) }
        let id = UUID()
        let data = Data(#"{"version": 3, "info": {}}"#.utf8)
        try FileManager.default.createDirectory(at: store.folder(of: id), withIntermediateDirectories: true)
        try data.write(to: store.file(of: id))
        let loaded = store.load()
        #expect(loaded.machines.isEmpty && loaded.problems.count == 1)
        #expect(try Data(contentsOf: store.file(of: id)) == data)
    }
}

struct MachineV1Tests {
    private let store = MachineStore(
        root: FileManager.default.temporaryDirectory
            .appendingPathComponent("pcslop-manager-tests-\(UUID().uuidString)", isDirectory: true))
    private let id = "6F9619FF-8B86-D011-B42D-00C04FC964FF"

    private func convert(_ config: String, os: String = "Windows XP") throws -> Machine {
        let json = #"{"id": "\#(id)", "name": "Old", "os": "\#(os)", "config": \#(config)}"#
        return try MachineStore.decoder.decode(MachineV1.self, from: Data(json.utf8)).machine
    }

    @Test func theOriginalFileIsKeptAndTheNewOneLoadsTheSame() throws {
        defer { try? FileManager.default.removeItem(at: store.root) }
        let folder = store.folder(of: UUID(uuidString: id)!)
        let old = Data(#"{"id": "\#(id)", "name": "Old", "notes": "n", "config": {"hda": "\#(folder.path)/disk.img"}, "created": "2026-12-02T17:59:06Z"}"#.utf8)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        try old.write(to: folder.appendingPathComponent("machine.json"))
        let first = store.load()
        #expect(first.problems.isEmpty && first.machines.map(\.name) == ["Old"])
        #expect(try Data(contentsOf: folder.appendingPathComponent("machine.v1.json")) == old)
        #expect(try String(contentsOf: folder.appendingPathComponent("machine.json"), encoding: .utf8).contains(#""version" : 2"#))
        let second = store.loadAll()
        #expect(second.first?.config.hardware.slots == first.machines.first?.config.hardware.slots)
        #expect(second.first?.notes == "n" && second.first?.created == first.machines.first?.created)

        let other = Data(String(decoding: old, as: UTF8.self).replacingOccurrences(of: "Old", with: "Older").utf8)
        try other.write(to: folder.appendingPathComponent("machine.json"))
        #expect(store.load().problems.isEmpty)
        #expect(try Data(contentsOf: folder.appendingPathComponent("machine.v1.json")) == old, "a backup is never replaced")
        #expect(try Data(contentsOf: folder.appendingPathComponent("machine.v1-2.json")) == other)
    }

    @Test func aRadeonMachineMovesToTheBoardItRanOn() throws {
        let hw = try convert(#"{"board": "fx", "gpu": "radeon", "renderer": "cpu"}"#).config
        #expect(hw.hardware.board.model == BoardID.bx && hw.displayDraws3D && hw.host.renderer == .cpu)
    }

    @Test func missingKeysTakeTheOldDefaults() throws {
        #expect(try convert(#"{"ramMiB": 64}"#).config.hardware.memory == [64])
        var expected = MachineConfig()
        expected.hardware.board.battery = .host
        #expect(try convert("{}").config == expected)
    }

    @Test func oldNetworkSettingsBecomeACard() throws {
        let on = try convert(#"{"hostForwards": ["tcp::22-:22", " "]}"#).config.hardware.slots["pci1"]
        #expect(on?.network?.kind == .user && on?.network?.forward == ["tcp::22-:22"])
        #expect(try convert(#"{"network": false}"#).config.networkSlots.isEmpty)
    }

    @Test func devicesThatWereOffStayOff() throws {
        let c = try convert(
            #"{"audio": false, "sound": "hda", "battery": {"none": {}}, "floppyDrive": false, "fda": "/f.img", "hda": "", "jit": false, "serialPorts": [{"kind": "none", "target": "x"}, {"kind": "file", "target": ""}]}"#
        ).config
        #expect(c.hardware.slots["sound"] == nil && c.hardware.drives.keys.sorted() == ["secondary-master"])
        #expect(c.hardware.board.battery == BatteryMode.none && c.host.jit == false && c.hardware.serial.isEmpty)
    }

    @Test func fixedBatteriesClocksAndArgumentsConvert() throws {
        let c = try convert(#"{"battery": {"fixed": {"percent": 40, "ac": true}}, "rtcBase": "2001-08-24T13:05:00Z", "extraArgs": "--script 'a b'"}"#).config
        #expect(c.hardware.board.battery == .fixed(percent: 40, ac: true))
        #expect(c.hardware.clock?.date == Date(timeIntervalSince1970: 998_658_300))
        #expect(c.host.args == ["--script", "a b"])
    }

    @Test func extraPortsAndCardsComeAfterTheOwnOnes() throws {
        let extra = #""extraArgs": "--serial - --vnc 1 --nic=socket,mcast=230.0.0.1:9,model=ne2k_pci --serial none --serial tcp:h:1""#
        let own = #""serialPorts": [{"kind": "file", "target": "a.log"}], "networkCards": [{"kind": "hub"}]"#
        let c = try convert("{\(own), \(extra)}").config
        #expect(c.hardware.serial["com1"] == SerialPort(kind: .file, target: "a.log") && c.hardware.serial["com2"]?.kind == .stderr)
        #expect(c.hardware.serial["com4"] == SerialPort(kind: .tcp, target: "h:1"))
        #expect(c.networkSlots == ["pci1", "pci2"] && c.hardware.slots["pci2"]?.network?.group == "230.0.0.1:9")
        #expect(c.host.args == ["--vnc", "1"])
        #expect(try convert("{\(extra)}").config.networkSlots == ["pci1"], "the default card gives way")
    }

    @Test(arguments: [
        ("windows-xp", "Windows XP"), ("windows-2000", "Windows 98"), ("windows-vista", "Windows 7"), ("linux", "Linux"),
        ("other", "Other"), ("BeOS", "BeOS"),
    ])
    func systemsKeepTheirNames(old: String, new: String) throws {
        #expect(try convert("{}", os: old).os == OSKind(new))
    }
}
