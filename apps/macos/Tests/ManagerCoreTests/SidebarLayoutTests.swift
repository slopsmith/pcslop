import Foundation
import Testing

@testable import ManagerCore

struct SidebarLayoutTests {
    private let a = UUID(), b = UUID(), c = UUID(), d = UUID()

    private func machine(_ id: UUID, _ name: String) -> Machine { Machine(id: id, name: name) }

    @Test func newLayoutsListMachinesByName() {
        let layout = SidebarLayout().reconciled(with: [machine(b, "beta"), machine(a, "Alpha")])
        #expect(layout.items == [.machine(a), .machine(b)])
    }

    @Test func reconcilingDropsGoneMachinesAndAppendsNewOnes() {
        var layout = SidebarLayout(items: [.machine(c), .machine(a)])
        layout.addFolder(named: "F", containing: [c])
        let all = [machine(a, "a"), machine(b, "b"), machine(d, "d")]
        let reconciled = layout.reconciled(with: all)
        #expect(reconciled.machineIDs == [a, b, d])
        #expect(reconciled.folders.first?.machines == [])
    }

    @Test func movingWithinTheTopLevelReorders() {
        var layout = SidebarLayout(items: [.machine(a), .machine(b), .machine(c)])
        layout.move(fromOffsets: [0], toOffset: 3, in: .top)
        #expect(layout.items == [.machine(b), .machine(c), .machine(a)])
    }

    @Test func movingWithinAFolderReorders() {
        var layout = SidebarLayout(items: [.machine(a), .machine(b), .machine(c)])
        let f = layout.addFolder(named: "F", containing: [a, b, c])
        layout.move(fromOffsets: [2], toOffset: 0, in: .folder(f))
        #expect(layout.folder(f)?.machines == [c, a, b])
    }

    @Test func insertingMovesAMachineOutOfItsOldPlace() {
        var layout = SidebarLayout(items: [.machine(a), .machine(b), .machine(c)])
        let f = layout.addFolder(named: "F", containing: [b])
        layout.insert([b], into: .top, at: 0)
        #expect(layout.items.first == .machine(b))
        #expect(layout.folder(f)?.machines == [])
        layout.insert([c], into: .folder(f), at: 0)
        #expect(layout.folder(f)?.machines == [c])
        #expect(layout.place(of: c) == .folder(f))
    }

    @Test func insertingLaterInTheSameListCountsTheGapLeftBehind() {
        var layout = SidebarLayout(items: [.machine(a), .machine(b), .machine(c)])
        layout.insert([a], into: .top, at: 2)
        #expect(layout.items == [.machine(b), .machine(a), .machine(c)])
    }

    @Test func droppingOnAMachineTakesItsPlaceInItsList() {
        var layout = SidebarLayout(items: [.machine(a), .machine(b), .machine(c)])
        let f = layout.addFolder(named: "F", containing: [b, c])
        layout.insert([a], before: c)
        #expect(layout.folder(f)?.machines == [b, a, c])
        layout.insert([c], before: f)
        #expect(layout.items.map(\.id) == [c, f])
    }

    @Test func droppingOnItselfChangesNothing() {
        let before = SidebarLayout(items: [.machine(a), .machine(b)])
        var layout = before
        layout.insert([b], before: b)
        #expect(layout == before)
    }

    @Test func foldersMoveAmongTheTopLevelItems() {
        var layout = SidebarLayout(items: [.machine(a), .machine(b), .machine(c)])
        let f = layout.addFolder(named: "F", containing: [a])
        layout.moveFolder(f, to: 3)
        #expect(layout.items.map(\.id) == [b, c, f])
        layout.moveFolder(f, to: 0)
        #expect(layout.items.map(\.id) == [f, b, c])
    }

    @Test func insertingPastTheEndAppends() {
        var layout = SidebarLayout(items: [.machine(a), .machine(b)])
        let f = layout.addFolder(named: "F", containing: [])
        layout.insert([a], into: .folder(f), at: 99)
        #expect(layout.folder(f)?.machines == [a])
    }

    @Test func insertingIntoAMissingFolderChangesNothing() {
        let before = SidebarLayout(items: [.machine(a)])
        var layout = before
        layout.insert([a], into: .folder(UUID()), at: 0)
        #expect(layout == before)
    }

    @Test func aNewFolderTakesThePlaceOfItsFirstMachine() {
        var layout = SidebarLayout(items: [.machine(a), .machine(b), .machine(c)])
        let f = layout.addFolder(named: "F", containing: [b, c])
        #expect(layout.items.map(\.id) == [a, f])
        #expect(layout.folder(f)?.machines == [b, c])
    }

    @Test func anEmptyNewFolderGoesAtTheEnd() {
        var layout = SidebarLayout(items: [.machine(a)])
        let f = layout.addFolder(named: "F", containing: [])
        #expect(layout.items.map(\.id) == [a, f])
    }

    @Test func removingAFolderKeepsItsMachinesWhereItWas() {
        var layout = SidebarLayout(items: [.machine(a), .machine(b), .machine(c)])
        let f = layout.addFolder(named: "F", containing: [b, c])
        layout.insert([a], into: .top, at: 2)
        layout.removeFolder(f)
        #expect(layout.items == [.machine(b), .machine(c), .machine(a)])
    }

    @Test func aCopyGoesRightAfterItsOriginal() {
        var layout = SidebarLayout(items: [.machine(a), .machine(b)])
        let f = layout.addFolder(named: "F", containing: [a])
        layout.add(c, after: a)
        layout.add(d, after: b)
        #expect(layout.folder(f)?.machines == [a, c])
        #expect(layout.items.map(\.id) == [f, b, d])
    }

    @Test func aMachineWithoutAPlaceGoesAtTheEnd() {
        var layout = SidebarLayout(items: [.machine(a)])
        layout.add(b, after: nil)
        layout.add(a, after: nil)
        #expect(layout.items == [.machine(a), .machine(b)])
    }

    @Test func layoutsSurviveAReload() throws {
        let store = MachineStore(
            root: FileManager.default.temporaryDirectory
                .appendingPathComponent("pcslop-manager-tests-\(UUID().uuidString)", isDirectory: true))
        defer { try? FileManager.default.removeItem(at: store.root) }
        var layout = SidebarLayout(items: [.machine(a), .machine(b), .machine(c)])
        let f = layout.addFolder(named: "Windows", containing: [b])
        layout.setExpanded(false, folder: f)
        try store.saveLayout(layout)
        #expect(store.loadLayout() == layout)
    }

    @Test func aMissingOrBrokenLayoutFileGivesAnEmptyLayout() throws {
        let store = MachineStore(
            root: FileManager.default.temporaryDirectory
                .appendingPathComponent("pcslop-manager-tests-\(UUID().uuidString)", isDirectory: true))
        defer { try? FileManager.default.removeItem(at: store.root) }
        #expect(store.loadLayout() == SidebarLayout())
        try FileManager.default.createDirectory(at: store.root, withIntermediateDirectories: true)
        try Data("{".utf8).write(to: store.root.appendingPathComponent("sidebar.json"))
        #expect(store.loadLayout() == SidebarLayout())
    }

    @Test func theLayoutFileIsNotTakenForAMachine() throws {
        let store = MachineStore(
            root: FileManager.default.temporaryDirectory
                .appendingPathComponent("pcslop-manager-tests-\(UUID().uuidString)", isDirectory: true))
        defer { try? FileManager.default.removeItem(at: store.root) }
        let m = machine(a, "m")
        try store.save(m)
        try store.saveLayout(SidebarLayout(items: [.machine(a)]))
        #expect(store.loadAll() == [m])
    }
}
