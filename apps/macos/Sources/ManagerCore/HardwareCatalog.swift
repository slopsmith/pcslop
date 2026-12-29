import Foundation

// The boards pcslop has and what fits on each, as `pcslop --list-hardware` prints them.
public struct HardwareCatalog: Sendable, Hashable, Decodable {
    public struct Named: Sendable, Hashable, Decodable, Identifiable {
        public var id: String
        public var name: String
    }

    public struct Card: Sendable, Hashable, Decodable, Identifiable {
        public var id: String
        public var name: String
        // Whether the ROM folder has its video BIOS; nil for a card that needs none.
        public var hasBIOS: Bool?
    }

    public struct Slot: Sendable, Hashable, Decodable, Identifiable {
        public var id: String
        public var name: String
        public var cards: [String]

        public var networkCards: [String] {
            HardwareCatalog.isNetworkSlot(id) ? cards.filter { !HardwareCatalog.otherCards.contains($0) } : []
        }
    }

    public struct Memory: Sendable, Hashable, Decodable {
        public var slots: Int
        // Nil when one module of any size fits.
        public var modules: [Int]?
    }

    public struct Board: Sendable, Hashable, Decodable, Identifiable {
        public var id: String
        public var name: String
        public var cpus: [String]
        public var sockets: Int
        public var memory: Memory
        public var slots: [Slot]
        public var serial: [String]
        public var drives: [String]
        public var options: [String]
        public var freeUSBPorts: Int
        public var ownBIOS: Bool
        public var ownSound: Bool
        // Whether the board has an Apple SMC of its own.
        public var ownSMC: Bool
        // A game console, whose BIOS has no setup.
        public var console: Bool
        public var hasBIOS: Bool

        // The first display card that fits: the chip on the board where it has one.
        var defaultDisplay: String { displayCards.first ?? CardID.stdvga }

        public func slot(for card: String) -> String? {
            slots.first { $0.cards.contains(card) }?.id
        }

        public var displayCards: [String] { HardwareCatalog.displayCards.filter { slot(for: $0) != nil } }

        // A real board always has drive A connected, because its BIOS stops at every start without it.
        public var hasFixedFloppy: Bool { ownBIOS && drives.contains("floppy-a") }
        public var networkSlots: [Slot] { slots.filter { HardwareCatalog.isNetworkSlot($0.id) } }
        public var takesVoodoo2: Bool { slot(for: CardID.voodoo2) != nil }
        public var takesUSBKeyboard: Bool { options.contains("usbKeyboard") }

        // Those of the devices that the board has ports for, the first ones first.
        func plugged(_ devices: [USBDevice]?) -> [USBDevice]? {
            let fit = devices?.filter { $0 != .keyboard || takesUSBKeyboard }.prefix(freeUSBPorts) ?? []
            return fit.isEmpty ? nil : Array(fit)
        }

        public var soundCards: [String] { slots.first { $0.id == "sound" }?.cards ?? [] }
    }

    public var boards: [Board]
    public var cpus: [Named]
    public var cards: [Card]
    public var drives: [Named]
    public var printers: [Named]

    public static let empty = HardwareCatalog(boards: [], cpus: [], cards: [], drives: [], printers: [])
    public static let displayCards = [CardID.stdvga, CardID.radeon, CardID.geforce3, CardID.x300, CardID.x1600, CardID.nv2a]

    // Cards that share the PCI slots with the network cards.
    public static let otherCards = [CardID.voodoo2, CardID.sblive]

    // "lan" is the network chip on the board, and "pcie1" is for graphics.
    static func isNetworkSlot(_ id: String) -> Bool { id == "lan" || id.hasPrefix("pci") && !id.hasPrefix("pcie") }

    public func board(_ id: String) -> Board? { boards.first { $0.id == id } }
    public func cpuName(_ id: String) -> String { cpus.first { $0.id == id }?.name ?? id }
    public func card(_ id: String) -> Card? { cards.first { $0.id == id } }
    public func cardName(_ id: String) -> String { card(id)?.name ?? id }

    public func printerName(_ id: String) -> String { printers.first { $0.id == id }?.name ?? id }

    func name(of device: USBDevice) -> String {
        switch device {
        case .keyboard: "USB keyboard"
        case .named(let name): name
        case .printer(let id, _): printerName(id)
        }
    }

    public static func ask(_ pcslop: URL) throws -> HardwareCatalog {
        let child = Process()
        child.executableURL = pcslop
        child.arguments = ["--list-hardware"]
        child.standardInput = FileHandle.nullDevice
        child.standardError = FileHandle.nullDevice
        let pipe = Pipe()
        child.standardOutput = pipe
        try child.run()
        // Not waitUntilExit: it runs the run loop, so views would redraw while they wait for this.
        let data = pipe.fileHandleForReading.readDataToEndOfFile()
        return try JSONDecoder().decode(HardwareCatalog.self, from: data)
    }
}

extension MachineConfig {
    public var cpuCount: Int { hardware.cpu?.count ?? 1 }

    public func hasFloppyA(on board: HardwareCatalog.Board?) -> Bool {
        hardware.drives["floppy-a"] != nil || board?.hasFixedFloppy == true
    }

    public var displayCard: String {
        HardwareCatalog.displayCards.first { id in hardware.slots.values.contains { $0.card == id } } ?? CardID.stdvga
    }

    public mutating func setDisplay(_ card: String, on board: HardwareCatalog.Board) {
        guard let slot = board.slot(for: card) else { return }
        hardware.slots = hardware.slots.filter { !HardwareCatalog.displayCards.contains($0.value.card) }
        hardware.slots[slot] = SlotCard(card: card)
    }

    public func slot(of card: String) -> String? { hardware.slots.first { $0.value.card == card }?.key }

    // The slot that the card would go into: the last free one, because network cards fill them from the first.
    public func freeSlot(for card: String, on board: HardwareCatalog.Board) -> String? {
        board.slots.last { hardware.slots[$0.id] == nil && $0.cards.contains(card) }?.id
    }

    public mutating func plug(_ card: String, on board: HardwareCatalog.Board) {
        guard slot(of: card) == nil, let slot = freeSlot(for: card, on: board) else { return }
        hardware.slots[slot] = SlotCard(card: card)
    }

    public mutating func unplug(_ card: String) {
        hardware.slots = hardware.slots.filter { $0.value.card != card }
    }

    // Moves a network card out of the card's way, such as to the board's own network chip.
    private mutating func makeRoom(for card: String, on board: HardwareCatalog.Board) {
        for slot in board.slots where slot.cards.contains(card) {
            guard let other = hardware.slots[slot.id],
                let free = board.networkSlots.first(where: { hardware.slots[$0.id] == nil && $0.cards.contains(other.card) })
            else { continue }
            hardware.slots[free.id] = other
            hardware.slots[slot.id] = nil
            return
        }
    }

    // Gives the cable of a network card that does not fit on the board to another one that does.
    private mutating func connectOwnChip(like card: SlotCard, on board: HardwareCatalog.Board) {
        let free = board.networkSlots.first { hardware.slots[$0.id] == nil && !$0.networkCards.isEmpty }
        guard let free, let own = free.networkCards.first, !free.cards.contains(card.card) else { return }
        guard free.id == "lan" || !board.networkSlots.contains(where: { hardware.slots[$0.id] != nil }) else { return }
        hardware.slots[free.id] = SlotCard(card: own, mac: card.mac, network: card.network)
    }

    // Puts the machine's parts on another board, without those that do not fit there.
    public mutating func move(to board: HardwareCatalog.Board) {
        let display = displayCard
        let sound = hardware.slots["sound"]
        let had = hardware.board
        hardware.board = BoardConfig(model: board.id)
        if board.options.contains("ide") { hardware.board.ide = had.ide }
        if board.options.contains("hpet") { hardware.board.hpet = had.hpet }
        if board.options.contains("smc") { hardware.board.smc = had.smc }
        if board.options.contains("boot") { hardware.board.boot = had.boot }
        if board.options.contains("battery") { hardware.board.battery = had.battery ?? .host }
        let cpus = min(cpuCount, board.sockets)
        if let cpu = hardware.cpu?.model, !board.cpus.contains(cpu) { hardware.cpu = board.cpus.first.map { CPUConfig(model: $0) } }
        hardware.cpu?.count = cpus > 1 ? cpus : nil
        let others = HardwareCatalog.otherCards.filter { slot(of: $0) != nil }
        let cards = networkSlots.compactMap { id in hardware.slots[id].map { (id, $0) } }
        hardware.slots = hardware.slots.filter { slot, card in
            board.networkSlots.contains { $0.id == slot && $0.cards.contains(card.card) }
        }
        for (slot, card) in cards where hardware.slots[slot] == nil {
            let free = board.networkSlots.first { hardware.slots[$0.id] == nil && $0.cards.contains(card.card) }
            if let free { hardware.slots[free.id] = card } else { connectOwnChip(like: card, on: board) }
        }
        for card in others where slot(of: card) == nil {
            if freeSlot(for: card, on: board) == nil { makeRoom(for: card, on: board) }
            plug(card, on: board)
        }
        setDisplay(board.slot(for: display) == nil ? board.defaultDisplay : display, on: board)
        if let card = sound?.card ?? (others.contains(CardID.sblive) ? nil : board.soundCards.first), board.soundCards.contains(card) {
            hardware.slots["sound"] = SlotCard(card: card)
        }
        hardware.serial = hardware.serial.filter { board.serial.contains($0.key) }
        hardware.drives = hardware.drives.filter { board.drives.contains($0.key) }
        hardware.usb = board.plugged(hardware.usb)
        hardware.memory = board.memory.modules.map { Self.modules($0, slots: board.memory.slots, near: ramMiB) } ?? [ramMiB]
    }

    // The largest modules that together hold no more than `mib`, or one of the smallest.
    static func modules(_ sizes: [Int], slots: Int, near mib: Int) -> [Int] {
        var left = mib
        var out: [Int] = []
        while out.count < slots, let size = sizes.last(where: { $0 <= left }) {
            out.append(size)
            left -= size
        }
        return out.isEmpty ? sizes.prefix(1).map { $0 } : out
    }
}
