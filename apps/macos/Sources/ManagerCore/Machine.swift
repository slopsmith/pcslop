import Foundation

// A machine's system, by name: the name of its logo in the app's Logos folder, if it has one.
public struct OSKind: Sendable, Hashable, Codable {
    public var name: String

    public init(_ name: String) {
        self.name = name
    }

    public static let other = OSKind("Other")
    public static let windowsXP = OSKind("Windows XP")
    public static let ubuntu = OSKind("Ubuntu")

    init(guessedFrom fileName: String) {
        let words = Set(fileName.lowercased().split { !$0.isLetter && !$0.isNumber })
        let has = { (word: Substring) in words.contains(word) }
        self = has("xp") || has("winxp") ? .windowsXP : has("ubuntu") ? .ubuntu : .other
    }

    // The ids machines were saved with before systems were named after their logos.
    private static let legacy = [
        "windows-98": "Windows 98", "windows-2000": "Windows 98", "windows-xp": "Windows XP",
        "windows-vista": "Windows 7", "windows-7": "Windows 7", "mac-os-x": "Mac OS X", "ubuntu": "Ubuntu",
        "debian": "Debian", "fedora": "Fedora", "linux": "Linux", "dos": "DOS", "other": "Other",
    ]

    public init(from decoder: Decoder) throws {
        let raw = try decoder.singleValueContainer().decode(String.self)
        name = Self.legacy[raw] ?? raw
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(name)
    }

    public var label: String { name }
}

public enum BoardID {
    public static let fx = "virtual-i440fx"
    public static let bx = "virtual-i440bx"
}

public enum CardID {
    public static let stdvga = "stdvga"
    public static let radeon = "radeon-9700-pro"
    public static let x300 = "radeon-x300"
    public static let x1600 = "radeon-x1600"
    public static let geforce3 = "geforce3"
    public static let nv2a = "nv2a"
    public static let rtl8139 = "rtl8139"
    public static let yukon2 = "yukon2"
    public static let nvnet = "nvnet"
    public static let ne2k = "ne2k-pci"
    public static let voodoo2 = "voodoo2"
    public static let sblive = "sblive"
}

public enum Renderer: String, Sendable, Hashable, Codable, CaseIterable {
    case metal, cpu
}

public enum CaptureMode: String, Sendable, Hashable, Codable, CaseIterable {
    case key, click, auto
}

public enum HostAudio: String, Sendable, Hashable, Codable {
    case play, silent
}

public struct CPUConfig: Sendable, Hashable, Codable {
    public var model: String
    public var count: Int?

    public init(model: String, count: Int? = nil) {
        self.model = model
        self.count = count
    }
}

public struct BootConfig: Sendable, Hashable, Codable {
    public var order: [String]?
    public var menu: Bool?

    public init(order: [String]? = nil, menu: Bool? = nil) {
        self.order = order
        self.menu = menu
    }
}

public enum BatteryMode: Sendable, Hashable, Codable {
    case host
    case none
    case fixed(percent: Int, ac: Bool)

    private enum Keys: String, CodingKey { case percent, ac }

    public init(from decoder: Decoder) throws {
        if let name = try? decoder.singleValueContainer().decode(String.self) {
            switch name {
            case "host": self = .host
            case "none": self = .none
            default:
                throw DecodingError.dataCorrupted(.init(codingPath: decoder.codingPath, debugDescription: "unknown battery \(name)"))
            }
        } else {
            let c = try decoder.container(keyedBy: Keys.self)
            self = .fixed(percent: try c.decode(Int.self, forKey: .percent), ac: try c.decodeIfPresent(Bool.self, forKey: .ac) ?? false)
        }
    }

    public func encode(to encoder: Encoder) throws {
        var name = encoder.singleValueContainer()
        switch self {
        case .host: try name.encode("host")
        case .none: try name.encode("none")
        case .fixed(let percent, let ac):
            var c = encoder.container(keyedBy: Keys.self)
            try c.encode(percent, forKey: .percent)
            try c.encode(ac, forKey: .ac)
        }
    }
}

public struct BoardConfig: Sendable, Hashable, Codable {
    public var model: String
    public var ide: String?
    public var hpet: Bool?
    public var smc: Bool?
    public var battery: BatteryMode?
    public var boot: BootConfig?
}

public enum NetworkKind: String, Sendable, Hashable, Codable, CaseIterable {
    case user, hub
}

public struct NetworkConfig: Sendable, Hashable, Codable {
    public var kind: NetworkKind
    public var forward: [String] = []
    public var group = NetworkConfig.defaultGroup
    // Nil lets the system pick the hub's interface.
    public var localAddress: String?

    public static let defaultGroup = "230.0.0.1:1234"

    public init(kind: NetworkKind = .user) {
        self.kind = kind
    }

    private enum Keys: String, CodingKey { case type, forward, group, localAddress }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: Keys.self)
        kind = try c.decode(NetworkKind.self, forKey: .type)
        forward = try c.decodeIfPresent([String].self, forKey: .forward) ?? []
        group = try c.decodeIfPresent(String.self, forKey: .group) ?? Self.defaultGroup
        localAddress = try c.decodeIfPresent(String.self, forKey: .localAddress)
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: Keys.self)
        try c.encode(kind, forKey: .type)
        switch kind {
        case .user:
            if !forward.isEmpty { try c.encode(forward, forKey: .forward) }
        case .hub:
            try c.encode(group.trimmingCharacters(in: .whitespaces), forKey: .group)
            try c.encodeIfPresent(localAddress?.nonBlank, forKey: .localAddress)
        }
    }
}

public struct SlotCard: Sendable, Hashable, Codable {
    public var card: String
    // Nil gives pcslop's default, 52:54:00:12:34:56 plus the slot's number less one.
    public var mac: String?
    // A network card without one has no cable.
    public var network: NetworkConfig?

    public init(card: String, mac: String? = nil, network: NetworkConfig? = nil) {
        self.card = card
        self.mac = mac
        self.network = network
    }

    public var problems: [String] {
        var out: [String] = []
        if let network, network.kind == .hub {
            let parts = network.group.trimmingCharacters(in: .whitespaces).split(separator: ":")
            let octets = parts.first.map { $0.split(separator: ".").compactMap { UInt8($0) } } ?? []
            if parts.count != 2 || UInt16(parts[1]) == nil || octets.count != 4 || !(224...239).contains(octets[0]) {
                out.append("The hub's group \(network.group) is not a multicast ADDR:PORT, such as \(NetworkConfig.defaultGroup).")
            }
        }
        if let mac = mac?.nonBlank {
            let bytes = mac.split(separator: ":", omittingEmptySubsequences: false).map { UInt8($0, radix: 16) }
            if bytes.count != 6 || bytes.contains(nil) || (bytes[0] ?? 0) & 1 != 0 {
                out.append("The MAC address \(mac) is not six hex bytes of a unicast address, such as 52:54:00:12:34:57.")
            }
        }
        return out
    }
}

public enum DriveKind: String, Sendable, Hashable, Codable {
    case disk, cdrom, floppy
}

public struct Drive: Sendable, Hashable, Codable {
    public var type: DriveKind
    // An absolute path here. In the file, one in the machine's folder is relative to it.
    public var image: String?

    public init(type: DriveKind, image: String? = nil) {
        self.type = type
        self.image = image
    }
}

public enum SerialKind: String, Sendable, Hashable, Codable, CaseIterable {
    case none, stderr, file, tcp
}

public struct SerialPort: Sendable, Hashable, Codable {
    public var kind: SerialKind
    // A log file's path, or HOST:PORT for TCP.
    public var target: String

    public init(kind: SerialKind = .none, target: String = "") {
        self.kind = kind
        self.target = target
    }

    private enum Keys: String, CodingKey { case type, path, address }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: Keys.self)
        kind = try c.decode(SerialKind.self, forKey: .type)
        target =
            switch kind {
            case .none, .stderr: ""
            case .file: try c.decode(String.self, forKey: .path)
            case .tcp: try c.decode(String.self, forKey: .address)
            }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: Keys.self)
        try c.encode(kind, forKey: .type)
        let target = target.trimmingCharacters(in: .whitespaces)
        switch kind {
        case .none, .stderr: break
        case .file: try c.encode(target, forKey: .path)
        case .tcp: try c.encode(target, forKey: .address)
        }
    }

    public func problem(name: String) -> String? {
        let t = target.trimmingCharacters(in: .whitespaces)
        switch kind {
        case .none, .stderr: return nil
        case .file: return t.isEmpty ? "\(name): enter the log file's path." : nil
        case .tcp:
            guard let colon = t.lastIndex(of: ":"), colon != t.startIndex, UInt16(t[t.index(after: colon)...]) != nil else {
                return "\(name): enter the HOST:PORT to connect to."
            }
            return nil
        }
    }
}

public struct ClockConfig: Sendable, Hashable, Codable {
    // The guest's local time, as YYYY-MM-DDTHH:MM:SS.
    public var start: String

    public init(date: Date) {
        start = Self.format.string(from: date)
    }

    public var date: Date? { Self.format.date(from: start) }

    private static var format: DateFormatter {
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.calendar = Calendar(identifier: .gregorian)
        f.timeZone = .current
        f.dateFormat = "yyyy-MM-dd'T'HH:mm:ss"
        return f
    }
}

public enum USBDevice: Sendable, Hashable, Codable {
    // By name, "keyboard" being the only one that pcslop has.
    case named(String)
    // Its PDFs go into the folder, which is an absolute path here, as a drive's image is.
    case printer(id: String, folder: String)

    public static let keyboard = USBDevice.named("keyboard")

    var isPrinter: Bool { if case .printer = self { true } else { false } }
    func isSameKind(as other: USBDevice) -> Bool { self == other || isPrinter && other.isPrinter }

    private enum Keys: String, CodingKey { case printer, folder }

    public init(from decoder: Decoder) throws {
        if let name = try? decoder.singleValueContainer().decode(String.self) {
            self = .named(name)
        } else {
            let c = try decoder.container(keyedBy: Keys.self)
            self = .printer(id: try c.decode(String.self, forKey: .printer), folder: try c.decodeIfPresent(String.self, forKey: .folder) ?? "")
        }
    }

    public func encode(to encoder: Encoder) throws {
        switch self {
        case .named(let name):
            var c = encoder.singleValueContainer()
            try c.encode(name)
        case .printer(let id, let folder):
            var c = encoder.container(keyedBy: Keys.self)
            try c.encode(id, forKey: .printer)
            try c.encode(folder, forKey: .folder)
        }
    }
}

public struct HardwareConfig: Sendable, Hashable, Codable {
    public var board = BoardConfig(model: BoardID.fx, battery: .host)
    public var cpu: CPUConfig? = CPUConfig(model: "pentium4")
    // MiB in each module.
    public var memory = [256]
    public var slots = [
        "video": SlotCard(card: CardID.stdvga),
        "sound": SlotCard(card: "ac97-ich"),
        "pci1": SlotCard(card: CardID.rtl8139, network: NetworkConfig()),
    ]
    public var drives = ["secondary-master": Drive(type: .cdrom)]
    public var serial: [String: SerialPort] = [:]
    public var usb: [USBDevice]?
    public var clock: ClockConfig?

    public init() {}

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        board = try c.decode(BoardConfig.self, forKey: .board)
        cpu = try c.decodeIfPresent(CPUConfig.self, forKey: .cpu)
        memory = try c.decode([Int].self, forKey: .memory)
        slots = try c.decodeIfPresent([String: SlotCard].self, forKey: .slots) ?? [:]
        drives = try c.decodeIfPresent([String: Drive].self, forKey: .drives) ?? [:]
        serial = try c.decodeIfPresent([String: SerialPort].self, forKey: .serial) ?? [:]
        usb = try c.decodeIfPresent([USBDevice].self, forKey: .usb)
        clock = try c.decodeIfPresent(ClockConfig.self, forKey: .clock)
    }

    private enum CodingKeys: String, CodingKey { case board, cpu, memory, slots, drives, serial, usb, clock }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(board, forKey: .board)
        try c.encodeIfPresent(cpu, forKey: .cpu)
        try c.encode(memory, forKey: .memory)
        try c.encode(slots, forKey: .slots)
        try c.encode(drives, forKey: .drives)
        if !serial.isEmpty { try c.encode(serial, forKey: .serial) }
        try c.encodeIfPresent(usb, forKey: .usb)
        try c.encodeIfPresent(clock, forKey: .clock)
    }
}

public struct HostConfig: Sendable, Hashable, Codable {
    public static let jitCacheSizes = [64, 128, 256, 512]

    public var renderer: Renderer?
    public var captureMouse: CaptureMode?
    public var audio: HostAudio?
    public var jit: Bool?
    /// MiB of translated code that each processor keeps, or nil for pcslop's own choice.
    public var jitCache: Int?
    public var args: [String]?

    public init() {}
}

public struct MachineConfig: Sendable, Hashable {
    public static let smcKeyLength = 64

    public var hardware = HardwareConfig()
    public var host = HostConfig()

    public init() {}

    public var displayDraws3D: Bool { displayCard != CardID.stdvga }
    public var ramMiB: Int { hardware.memory.reduce(0, +) }
    public var networkSlots: [String] {
        hardware.slots.filter { HardwareCatalog.isNetworkSlot($0.key) && !HardwareCatalog.otherCards.contains($0.value.card) }.keys.sorted { $0.localizedStandardCompare($1) == .orderedAscending }
    }

    public var usbKeyboard: Bool {
        get { hardware.usb?.contains(.keyboard) == true }
        set { setUSB(newValue ? .keyboard : nil) { $0 == .keyboard } }
    }

    public var printer: (id: String, folder: String)? {
        get {
            for case .printer(let id, let folder) in hardware.usb ?? [] { return (id, folder) }
            return nil
        }
        set { setUSB(newValue.map { .printer(id: $0.id, folder: $0.folder) }) { $0.isPrinter } }
    }

    private mutating func setUSB(_ device: USBDevice?, where isOld: (USBDevice) -> Bool) {
        var all = hardware.usb ?? []
        let at = all.firstIndex(where: isOld) ?? all.endIndex
        all.removeAll(where: isOld)
        if let device { all.insert(device, at: at) }
        hardware.usb = all.isEmpty ? nil : all
    }

    public func image(_ bay: String) -> String? {
        hardware.drives[bay]?.image?.nonBlank
    }

    // A disk goes away with its image; the other drives stay, empty.
    public mutating func setImage(_ bay: String, _ type: DriveKind, _ path: String?) {
        let path = path?.nonBlank
        hardware.drives[bay] = type == .disk && path == nil ? nil : Drive(type: type, image: path)
    }

    public struct Host {
        // A 9700 Pro's video BIOS from outside the ROM folder.
        public var radeonROM: String?
        public var smcKey: String?
        public var catalog: HardwareCatalog
        public var fileExists: (String) -> Bool

        public init(
            radeonROM: String? = nil, smcKey: String? = nil, catalog: HardwareCatalog = .empty,
            fileExists: @escaping (String) -> Bool = { FileManager.default.fileExists(atPath: $0) }
        ) {
            self.radeonROM = radeonROM?.nonBlank
            self.smcKey = smcKey
            self.catalog = catalog
            self.fileExists = fileExists
        }

        public func hasVideoBIOS(for card: String) -> Bool {
            catalog.card(card)?.hasBIOS ?? true || card == CardID.radeon && radeonROM != nil
        }
    }

    public func problems(on mac: Host) -> [String] {
        var out: [String] = []
        if let board = mac.catalog.board(hardware.board.model), !board.hasBIOS {
            out.append("The \(board.name) needs its own BIOS in the ROM folder.")
        }
        if !mac.hasVideoBIOS(for: displayCard) {
            out.append("The \(mac.catalog.cardName(displayCard)) needs its video BIOS in the ROM folder. Add it, or switch to standard VGA.")
        }
        if displayCard == CardID.radeon, let rom = mac.radeonROM, !mac.fileExists(rom) {
            out.append("The Radeon video BIOS \(rom) is missing.")
        }
        if ramMiB < 4 { out.append("The machine needs at least 4 MiB of RAM.") }
        for (bay, drive) in hardware.drives.sorted(by: { $0.key < $1.key }) {
            if let path = drive.image?.nonBlank, !mac.fileExists(path) {
                let what = mac.catalog.drives.first { $0.id == bay }?.name ?? bay
                out.append("The image for \(what), \(path), is missing.")
            }
        }
        if hardware.board.smc == true, mac.smcKey?.count != Self.smcKeyLength {
            out.append("The Apple SMC needs the \(Self.smcKeyLength)-character OSK. Enter it in Settings, or turn the SMC off.")
        }
        for slot in networkSlots {
            out += (hardware.slots[slot]?.problems ?? []).map { "\(slot.uppercased()): \($0)" }
        }
        for (port, config) in hardware.serial.sorted(by: { $0.key < $1.key }) {
            if let problem = config.problem(name: port.uppercased()) { out.append(problem) }
        }
        if let printer, printer.folder.nonBlank == nil { out.append("Choose a folder for the printer's PDFs.") }
        return out
    }
}

extension String {
    var nonBlank: String? {
        let t = trimmingCharacters(in: .whitespaces)
        return t.isEmpty ? nil : t
    }
}

public struct Machine: Sendable, Hashable, Codable, Identifiable {
    static let fileVersion = 2

    public var id: UUID
    public var name: String
    public var os: OSKind
    public var notes: String
    public var config: MachineConfig
    public var created: Date

    public init(
        id: UUID = UUID(), name: String, os: OSKind = .other, notes: String = "",
        config: MachineConfig = MachineConfig(), created: Date = .now
    ) {
        self.id = id
        self.name = name
        self.os = os
        self.notes = notes
        self.config = config
        // The JSON keeps whole seconds only.
        self.created = Date(timeIntervalSince1970: created.timeIntervalSince1970.rounded(.down))
    }

    private enum Keys: String, CodingKey { case version, info, hardware, host }

    // Older managers need an id and a name at the top. Without them they leave the file alone.
    private struct Info: Codable {
        var id: UUID
        var name: String
        var os: OSKind?
        var notes: String?
        var created: Date?
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: Keys.self)
        let info = try c.decode(Info.self, forKey: .info)
        id = info.id
        name = info.name
        os = info.os ?? .other
        notes = info.notes ?? ""
        created = info.created ?? .distantPast
        config = MachineConfig()
        config.hardware = try c.decode(HardwareConfig.self, forKey: .hardware)
        config.host = try c.decodeIfPresent(HostConfig.self, forKey: .host) ?? HostConfig()
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: Keys.self)
        try c.encode(Self.fileVersion, forKey: .version)
        try c.encode(Info(id: id, name: name, os: os, notes: notes, created: created), forKey: .info)
        try c.encode(config.hardware, forKey: .hardware)
        try c.encode(config.host, forKey: .host)
    }

    public static func new(name: String = "New Machine", os: OSKind = .other) -> Machine {
        var machine = Machine(name: name, os: os)
        machine.config.hardware.board.model = BoardID.bx
        machine.config.hardware.memory = [512]
        return machine
    }

    /// A new machine around the first disk image and the first CD image in `files`. Nil if there is neither.
    public static func new(from files: [URL]) -> Machine? {
        func first(_ kinds: [String]) -> URL? { files.first { kinds.contains($0.pathExtension.lowercased()) } }
        let (disk, cd) = (first(["img", "raw", "hdd", "bin", "vhd"]), first(["iso", "cdr"]))
        guard let named = disk ?? cd else { return nil }
        let name = named.deletingPathExtension().lastPathComponent
        var machine = Machine.new(name: name, os: OSKind(guessedFrom: name))
        // The guest on a finished disk was most likely installed on a 440FX, QEMU's usual board.
        if disk != nil { machine.config.hardware.board.model = BoardID.fx }
        machine.config.setImage("primary-master", .disk, disk?.path)
        machine.config.setImage("secondary-master", .cdrom, cd?.path)
        return machine
    }

    public func matches(_ query: String) -> Bool {
        let q = query.trimmingCharacters(in: .whitespaces)
        return q.isEmpty || name.localizedCaseInsensitiveContains(q) || os.label.localizedCaseInsensitiveContains(q)
    }
}
