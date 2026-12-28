import Foundation
import Testing

@testable import ManagerCore

struct MachineSnapshotTests {
    private let fm = FileManager.default
    private let base = FileManager.default.temporaryDirectory
        .appendingPathComponent("pcslop-snapshot-tests-\(UUID().uuidString)", isDirectory: true)
    private var store: MachineStore { MachineStore(root: base.appendingPathComponent("machines")) }

    /// A machine with a disk in its folder, one elsewhere, a CD and NVRAM.
    private func makeMachine() throws -> Machine {
        var m = Machine(name: "XP", created: Date(timeIntervalSince1970: 1))
        try store.save(m)
        let own = try store.createDisk(for: m.id, mebibytes: 1)
        let other = base.appendingPathComponent("other.vhd")
        let cd = base.appendingPathComponent("cd.iso")
        for (url, text) in [(own, "own"), (other, "other"), (cd, "cd")] { try Data(text.utf8).write(to: url) }
        m.config.setImage("primary-master", .disk, own.path)
        m.config.setImage("primary-slave", .disk, other.path)
        m.config.setImage("secondary-master", .cdrom, cd.path)
        try store.save(m)
        try writeNVRAM("setup", of: m)
        return m
    }

    private func writeNVRAM(_ text: String, of m: Machine) throws {
        try fm.createDirectory(at: store.nvram(of: m.id), withIntermediateDirectories: true)
        try Data(text.utf8).write(to: store.nvram(of: m.id).appendingPathComponent("cmos.bin"))
    }

    private func nvram(of m: Machine) -> String? {
        try? String(contentsOf: store.nvram(of: m.id).appendingPathComponent("cmos.bin"), encoding: .utf8)
    }

    private func contents(_ m: Machine, _ bay: String) throws -> String {
        try String(contentsOfFile: #require(m.config.image(bay)), encoding: .utf8)
    }

    @Test func restoringPutsDisksNVRAMAndSettingsBack() throws {
        defer { try? fm.removeItem(at: base) }
        let m = try makeMachine()
        let snapshot = try store.takeSnapshot(of: m, named: "clean")
        var changed = m
        changed.name = "renamed"
        changed.config.hardware.board.model = "p3bf"
        changed.config.setImage("primary-slave", .disk, nil)
        try store.save(changed)
        try Data("broken".utf8).write(to: URL(fileURLWithPath: #require(m.config.image("primary-master"))))
        try Data("broken".utf8).write(to: base.appendingPathComponent("other.vhd"))
        try writeNVRAM("other board", of: m)

        let back = try store.restore(snapshot, to: changed)
        #expect(back.name == "renamed")
        #expect(back.config == m.config)
        #expect(try contents(back, "primary-master") == "own")
        #expect(try contents(back, "primary-slave") == "other")
        #expect(nvram(of: m) == "setup")
        #expect(store.loadAll() == [back])
        #expect(store.snapshots(of: m.id).map(\.name) == ["clean"], "a snapshot can be restored again")
    }

    @Test func aSnapshotWithoutNVRAMRestoresToNone() throws {
        defer { try? fm.removeItem(at: base) }
        let m = try makeMachine()
        try store.clearNVRAM(of: m.id)
        let snapshot = try store.takeSnapshot(of: m, named: "new")
        try writeNVRAM("setup", of: m)
        _ = try store.restore(snapshot, to: m)
        #expect(!store.hasNVRAM(m.id))
    }

    @Test func aFailedRestoreChangesNothing() throws {
        defer { try? fm.removeItem(at: base) }
        let m = try makeMachine()
        let snapshot = try store.takeSnapshot(of: m, named: "damaged")
        try Data("new".utf8).write(to: URL(fileURLWithPath: #require(m.config.image("primary-master"))))
        try fm.removeItem(at: snapshot.folder.appendingPathComponent("primary-slave.vhd"))
        #expect(throws: CocoaError.self) { try store.restore(snapshot, to: m) }
        #expect(try contents(m, "primary-master") == "new")
        let left = try fm.contentsOfDirectory(atPath: store.folder(of: m.id).path) + fm.contentsOfDirectory(atPath: base.path)
        #expect(!left.contains { $0.hasPrefix(".restoring") })
    }

    @Test func aSnapshotOfAMissingDiskLeavesNothingBehind() throws {
        defer { try? fm.removeItem(at: base) }
        let m = try makeMachine()
        try fm.removeItem(at: base.appendingPathComponent("other.vhd"))
        #expect(throws: CocoaError.self) { try store.takeSnapshot(of: m, named: "no") }
        #expect(store.snapshots(of: m.id).isEmpty)
        #expect(try fm.contentsOfDirectory(atPath: store.folder(of: m.id).appendingPathComponent("snapshots").path).isEmpty)
    }

    @Test func aDuplicateHasItsOwnHardDisksAndNVRAM() throws {
        defer { try? fm.removeItem(at: base) }
        var m = try makeMachine()
        m.config.hardware.slots["pci2"] = SlotCard(card: "rtl8139", mac: "52:54:00:12:34:77")
        try store.save(m)
        let copy = try store.duplicate(m, named: "XP copy")
        #expect(copy.id != m.id)
        #expect(copy.config.hardware.slots["pci2"]?.mac != "52:54:00:12:34:77")
        #expect(copy.config.image("secondary-master") == m.config.image("secondary-master"), "both can read one CD image")
        for (bay, text) in [("primary-master", "own"), ("primary-slave", "other")] {
            let path = try #require(copy.config.image(bay))
            #expect(path.hasPrefix(store.folder(of: copy.id).path))
            #expect(try contents(copy, bay) == text)
        }
        try store.delete(m.id)
        #expect(try contents(copy, "primary-master") == "own")
        #expect(nvram(of: copy) == "setup")
        #expect(store.loadAll().map(\.config) == [copy.config])
    }
}
