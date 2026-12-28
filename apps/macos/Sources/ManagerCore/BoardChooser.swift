// Moves a machine between boards while its user tries them out, so that going back brings back the parts that did not fit.
public struct BoardChooser: Sendable {
    public struct Change: Sendable, Hashable {
        // Cards, ports and drives that the new board has no place for.
        public var dropped: [String]
        public var cpu: Bool
        public var memory: Bool

        public var isEmpty: Bool { dropped.isEmpty && !cpu && !memory }
    }

    // The parts as the user last set them, which every untouched move starts from.
    private var chosen: HardwareConfig
    private var moved: HardwareConfig
    private var seen: [String: HardwareConfig] = [:]
    public private(set) var change: Change?

    public init(_ config: MachineConfig) {
        chosen = config.hardware
        moved = config.hardware
        seen[chosen.board.model] = chosen
    }

    public mutating func move(_ config: inout MachineConfig, to next: HardwareCatalog.Board, in catalog: HardwareCatalog) {
        let current = config.hardware
        guard next.id != current.board.model else { return }
        if current != moved {
            chosen = current
            seen[current.board.model] = current
        }
        let from = chosen
        if var known = seen[next.id] {
            let here = catalog.board(current.board.model)
            known.drives = known.drives.filter { here?.drives.contains($0.key) == false }.merging(current.drives) { $1 }
                .filter { next.drives.contains($0.key) }
            known.usb = Self.usb(known.usb ?? [], changedOn: here, to: current.usb ?? [], next: next)
            known.clock = current.clock
            config.hardware = known
            chosen = known
            seen[next.id] = known
        } else {
            config.hardware = from
            config.move(to: next)
        }
        moved = config.hardware
        let change = Self.change(from: from, to: moved, in: catalog)
        self.change = change.isEmpty ? nil : change
    }

    // What the user has plugged in by now, with the devices that the board in between had no port for.
    private static func usb(
        _ known: [USBDevice], changedOn here: HardwareCatalog.Board?, to current: [USBDevice], next: HardwareCatalog.Board
    ) -> [USBDevice]? {
        let kept = here?.plugged(known) ?? []
        let back = known.compactMap { device in
            current.first { $0.isSameKind(as: device) } ?? (kept.contains(device) ? nil : device)
        }
        return next.plugged(back + current.filter { device in !known.contains { $0.isSameKind(as: device) } })
    }

    private static func change(from old: HardwareConfig, to new: HardwareConfig, in catalog: HardwareCatalog) -> Change {
        var kept = new.slots.values.map(\.card)
        var cards = old.slots.sorted { $0.key < $1.key }.map(\.value.card).filter { card in
            guard let i = kept.firstIndex(of: card) else { return true }
            kept.remove(at: i)
            return false
        }
        // The board's own chip that took over a network card's cable.
        let networkCards = Set(catalog.boards.flatMap(\.slots).flatMap(\.networkCards))
        for _ in kept.filter(networkCards.contains) {
            if let i = cards.firstIndex(where: networkCards.contains) { cards.remove(at: i) }
        }
        let ports = old.serial.keys.filter { new.serial[$0] == nil }.sorted().map { $0.uppercased() }
        let drives = old.drives.keys.filter { new.drives[$0] == nil }.sorted().map { bay in
            catalog.drives.first { $0.id == bay }?.name ?? bay
        }
        let usb = (old.usb ?? []).filter { device in !(new.usb ?? []).contains { $0.isSameKind(as: device) } }.map(catalog.name)
        let options = [
            old.board.hpet == true && new.board.hpet != true ? "HPET" : nil,
            old.board.smc == true && new.board.smc != true ? "Apple SMC" : nil,
        ].compactMap { $0 }
        return Change(
            dropped: cards.map(catalog.cardName) + ports + drives + usb + options, cpu: old.cpu?.model != new.cpu?.model || old.cpu?.count != new.cpu?.count,
            memory: old.memory.reduce(0, +) != new.memory.reduce(0, +))
    }
}
