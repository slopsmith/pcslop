import Foundation

public struct SidebarFolder: Sendable, Hashable, Codable, Identifiable {
    public var id: UUID
    public var name: String
    public var machines: [Machine.ID]
    public var isExpanded: Bool

    public init(id: UUID = UUID(), name: String, machines: [Machine.ID] = [], isExpanded: Bool = true) {
        self.id = id
        self.name = name
        self.machines = machines
        self.isExpanded = isExpanded
    }
}

public enum SidebarItem: Sendable, Hashable, Identifiable, Codable {
    case machine(Machine.ID)
    case folder(SidebarFolder)

    public var id: UUID {
        switch self {
        case .machine(let id): id
        case .folder(let folder): folder.id
        }
    }

    // A machine is saved as its id alone, a folder as an object.
    public init(from decoder: Decoder) throws {
        let c = try decoder.singleValueContainer()
        if let id = try? c.decode(UUID.self) {
            self = .machine(id)
        } else {
            self = .folder(try c.decode(SidebarFolder.self))
        }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        switch self {
        case .machine(let id): try c.encode(id)
        case .folder(let folder): try c.encode(folder)
        }
    }
}

public struct SidebarLayout: Sendable, Hashable, Codable {
    public enum Place: Sendable, Hashable {
        case top
        case folder(SidebarFolder.ID)
    }

    public var items: [SidebarItem]

    public init(items: [SidebarItem] = []) {
        self.items = items
    }

    public var folders: [SidebarFolder] {
        items.compactMap { if case .folder(let f) = $0 { f } else { nil } }
    }

    public var machineIDs: [Machine.ID] {
        items.flatMap { item -> [Machine.ID] in
            switch item {
            case .machine(let id): [id]
            case .folder(let f): f.machines
            }
        }
    }

    public func folder(_ id: SidebarFolder.ID) -> SidebarFolder? {
        folders.first { $0.id == id }
    }

    public func place(of machine: Machine.ID) -> Place? {
        if items.contains(.machine(machine)) { return .top }
        return folders.first { $0.machines.contains(machine) }.map { .folder($0.id) }
    }

    public func reconciled(with machines: [Machine]) -> SidebarLayout {
        let known = Set(machines.map(\.id))
        var out = self
        out.items = items.compactMap { item in
            switch item {
            case .machine(let id): return known.contains(id) ? item : nil
            case .folder(var f):
                f.machines.removeAll { !known.contains($0) }
                return .folder(f)
            }
        }
        let placed = Set(out.machineIDs)
        let missing = machines.filter { !placed.contains($0.id) }
            .sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
        out.items += missing.map { .machine($0.id) }
        return out
    }

    public mutating func move(fromOffsets source: IndexSet, toOffset destination: Int, in place: Place) {
        switch place {
        case .top:
            items.move(fromOffsets: source, toOffset: destination)
        case .folder(let id):
            updateFolder(id) { $0.machines.move(fromOffsets: source, toOffset: destination) }
        }
    }

    // `index` counts the machines still in place, as a List drop reports it.
    public mutating func insert(_ machines: [Machine.ID], into place: Place, at index: Int) {
        if case .folder(let id) = place, folder(id) == nil { return }
        var index = index
        for machine in machines {
            if self.place(of: machine) == place, let old = position(of: machine, in: place), old < index {
                index -= 1
            }
            remove(machine)
        }
        switch place {
        case .top:
            items.insert(contentsOf: machines.map { .machine($0) }, at: min(max(index, 0), items.count))
        case .folder(let id):
            updateFolder(id) { $0.machines.insert(contentsOf: machines, at: min(max(index, 0), $0.machines.count)) }
        }
    }

    public mutating func insert(_ machines: [Machine.ID], before target: UUID) {
        guard !machines.contains(target) else { return }
        if let i = items.firstIndex(where: { $0.id == target }) {
            insert(machines, into: .top, at: i)
        } else if case .folder(let id) = place(of: target), let i = position(of: target, in: .folder(id)) {
            insert(machines, into: .folder(id), at: i)
        }
    }

    public mutating func moveFolder(_ id: SidebarFolder.ID, to index: Int) {
        guard let i = items.firstIndex(where: { $0.id == id }) else { return }
        items.move(fromOffsets: [i], toOffset: index)
    }

    public mutating func add(_ machine: Machine.ID, after neighbour: Machine.ID?) {
        guard place(of: machine) == nil else { return }
        guard let neighbour, let place = place(of: neighbour), let i = position(of: neighbour, in: place) else {
            items.append(.machine(machine))
            return
        }
        insert([machine], into: place, at: i + 1)
    }

    @discardableResult
    public mutating func addFolder(named name: String, containing machines: [Machine.ID]) -> SidebarFolder.ID {
        let folder = SidebarFolder(name: name)
        let anchor = machines.first.flatMap { m in items.firstIndex(where: { $0.id == m || containsMachine($0, m) }) }
        items.insert(.folder(folder), at: anchor ?? items.count)
        insert(machines, into: .folder(folder.id), at: 0)
        return folder.id
    }

    public mutating func removeFolder(_ id: SidebarFolder.ID) {
        guard let i = items.firstIndex(where: { $0.id == id }), case .folder(let f) = items[i] else { return }
        items.replaceSubrange(i...i, with: f.machines.map { .machine($0) })
    }

    public mutating func renameFolder(_ id: SidebarFolder.ID, to name: String) {
        updateFolder(id) { $0.name = name }
    }

    public mutating func setExpanded(_ expanded: Bool, folder id: SidebarFolder.ID) {
        updateFolder(id) { $0.isExpanded = expanded }
    }

    private func containsMachine(_ item: SidebarItem, _ machine: Machine.ID) -> Bool {
        if case .folder(let f) = item { f.machines.contains(machine) } else { false }
    }

    private func position(of machine: Machine.ID, in place: Place) -> Int? {
        switch place {
        case .top: items.firstIndex(of: .machine(machine))
        case .folder(let id): folder(id)?.machines.firstIndex(of: machine)
        }
    }

    private mutating func remove(_ machine: Machine.ID) {
        items.removeAll { $0 == .machine(machine) }
        for i in items.indices {
            if case .folder(var f) = items[i], f.machines.contains(machine) {
                f.machines.removeAll { $0 == machine }
                items[i] = .folder(f)
            }
        }
    }

    private mutating func updateFolder(_ id: SidebarFolder.ID, _ change: (inout SidebarFolder) -> Void) {
        guard let i = items.firstIndex(where: { $0.id == id }), case .folder(var f) = items[i] else { return }
        change(&f)
        items[i] = .folder(f)
    }
}

extension MachineStore {
    static let layoutFile = "sidebar.json"

    public func loadLayout() -> SidebarLayout {
        guard let data = try? Data(contentsOf: root.appendingPathComponent(Self.layoutFile)) else { return SidebarLayout() }
        return (try? Self.decoder.decode(SidebarLayout.self, from: data)) ?? SidebarLayout()
    }

    public func saveLayout(_ layout: SidebarLayout) throws {
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        try Self.encoder.encode(layout).write(to: root.appendingPathComponent(Self.layoutFile), options: .atomic)
    }
}

extension Array {
    mutating func move(fromOffsets source: IndexSet, toOffset destination: Int) {
        let moving = source.filter { indices.contains($0) }.map { self[$0] }
        let target = destination - source.count { $0 < destination }
        for i in source.sorted(by: >) where indices.contains(i) { remove(at: i) }
        insert(contentsOf: moving, at: Swift.min(Swift.max(target, 0), count))
    }
}
