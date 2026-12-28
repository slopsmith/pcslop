import Foundation
import ManagerCore
import Observation

@MainActor
@Observable
final class Library {
    let store: MachineStore
    private(set) var machines: [Machine] = []
    private(set) var layout = SidebarLayout()
    private(set) var states: [Machine.ID: [SavedState]] = [:]
    private(set) var snapshots: [Machine.ID: [MachineSnapshot]] = [:]
    private(set) var thumbnailVersion = 0
    var lastError: String?

    init(store: MachineStore) {
        self.store = store
        let loaded = store.load()
        machines = loaded.machines
        if !loaded.problems.isEmpty { lastError = loaded.problems.joined(separator: "\n") }
        for machine in machines { refreshStates(of: machine.id) }
        let saved = store.loadLayout()
        layout = saved.reconciled(with: machines)
        if layout != saved { saveLayout() }
    }

    func machine(_ id: Machine.ID?) -> Machine? {
        machines.first { $0.id == id }
    }

    func save(_ machine: Machine) {
        save(machine, after: nil)
    }

    private func save(_ machine: Machine, after neighbour: Machine.ID?) {
        do {
            try store.save(machine)
        } catch {
            lastError = "Cannot save \(machine.name): \(error.localizedDescription)"
            return
        }
        if let i = machines.firstIndex(where: { $0.id == machine.id }) {
            machines[i] = machine
        } else {
            machines.append(machine)
        }
        machines.sort { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
        if layout.place(of: machine.id) == nil {
            updateLayout { $0.add(machine.id, after: neighbour) }
        }
    }

    func duplicate(_ machine: Machine, sessions: Sessions) async {
        let copy = await withDisks(of: machine, "Duplicating", sessions) { store in
            try store.duplicate(machine, named: "\(machine.name) copy")
        }
        if let copy { save(copy, after: machine.id) }
    }

    func takeSnapshot(of machine: Machine, named name: String, sessions: Sessions) async -> Bool {
        let taken = await withDisks(of: machine, "Taking a snapshot of", sessions) { store in
            try store.takeSnapshot(of: machine, named: name)
        }
        refreshStates(of: machine.id)
        return taken != nil
    }

    func restore(_ snapshot: MachineSnapshot, to machine: Machine, sessions: Sessions) async {
        let restored = await withDisks(of: machine, "Restoring", sessions) { store in
            try store.restore(snapshot, to: machine)
        }
        if let restored { save(restored) }
    }

    func delete(_ snapshot: MachineSnapshot, of id: Machine.ID) {
        do {
            try store.deleteSnapshot(snapshot)
        } catch {
            lastError = "Cannot delete \(snapshot.name): \(error.localizedDescription)"
        }
        refreshStates(of: id)
    }

    // Off the main thread, since images on another volume take a while to copy.
    private func withDisks<T: Sendable>(
        of machine: Machine, _ what: String, _ sessions: Sessions, _ work: @escaping @Sendable (MachineStore) throws -> T
    ) async -> T? {
        guard sessions.reserve(machine.id, for: "\(what) \(machine.name)…") else { return nil }
        defer { sessions.release(machine.id) }
        let store = self.store
        do {
            return try await Task.detached { try work(store) }.value
        } catch {
            lastError = "\(what) \(machine.name) failed: \(error.localizedDescription)"
            return nil
        }
    }

    func delete(_ id: Machine.ID) {
        do {
            try store.delete(id)
        } catch {
            lastError = "Cannot delete the machine: \(error.localizedDescription)"
            return
        }
        machines.removeAll { $0.id == id }
        states[id] = nil
        snapshots[id] = nil
        updateLayout { $0 = $0.reconciled(with: machines) }
    }

    func updateLayout(_ change: (inout SidebarLayout) -> Void) {
        var next = layout
        change(&next)
        guard next != layout else { return }
        layout = next
        saveLayout()
    }

    private func saveLayout() {
        do {
            try store.saveLayout(layout)
        } catch {
            lastError = "Cannot save the sidebar: \(error.localizedDescription)"
        }
    }

    func refreshStates(of id: Machine.ID) {
        states[id] = store.states(of: id)
        snapshots[id] = store.snapshots(of: id)
    }

    func delete(_ state: SavedState, of id: Machine.ID) {
        do {
            try store.deleteState(state)
        } catch {
            lastError = "Cannot delete \(state.name): \(error.localizedDescription)"
        }
        refreshStates(of: id)
    }

    // pcslop writes screenshots on a thread of its own after answering `shot`.
    func thumbnailsChanged() {
        Task {
            try? await Task.sleep(for: .seconds(1))
            thumbnailVersion += 1
        }
    }
}
