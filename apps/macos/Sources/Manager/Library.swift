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
    private(set) var thumbnailVersion = 0
    var lastError: String?

    init(store: MachineStore) {
        self.store = store
        let loaded = store.load()
        machines = loaded.machines
        if !loaded.problems.isEmpty { lastError = loaded.problems.joined(separator: "\n") }
        for machine in machines { states[machine.id] = store.states(of: machine.id) }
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

    func duplicate(_ machine: Machine) -> Machine {
        var copy = machine
        copy.id = UUID()
        copy.name = "\(machine.name) copy"
        copy.created = .now
        save(copy, after: machine.id)
        return copy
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
