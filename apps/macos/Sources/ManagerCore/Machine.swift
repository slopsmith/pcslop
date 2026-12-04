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

public enum Board: String, Sendable, Hashable, Codable, CaseIterable {
    case fx, bx
}

public enum CPUModel: String, Sendable, Hashable, Codable, CaseIterable {
    case p4, core2

    public var name: String {
        switch self {
        case .p4: "Intel Pentium 4"
        case .core2: "Intel Core 2 Duo E6700, one core"
        }
    }
}

public enum IDEController: String, Sendable, Hashable, Codable, CaseIterable {
    case piix3, ich

    public var name: String {
        switch self {
        case .piix3: "Intel PIIX3"
        case .ich: "Intel ICH7"
        }
    }
}

public enum AC97Controller: String, Sendable, Hashable, Codable, CaseIterable {
    case ich, ich2

    public var name: String {
        switch self {
        case .ich: "Intel ICH"
        case .ich2: "Intel ICH2"
        }
    }
}

public enum SoundCard: String, Sendable, Hashable, Codable, CaseIterable {
    case ac97, hda

    public var name: String {
        switch self {
        case .ac97: "AC'97"
        case .hda: "HD Audio"
        }
    }
}

public enum GPU: String, Sendable, Hashable, Codable, CaseIterable {
    case stdvga, radeon
}

public enum Renderer: String, Sendable, Hashable, Codable, CaseIterable {
    case metal, cpu
}

public enum CaptureMode: String, Sendable, Hashable, Codable, CaseIterable {
    case key, click, auto
}

public enum BootOrder: String, Sendable, Hashable, Codable, CaseIterable {
    case firmware, hardDisk, cdrom, floppy

    public init(from decoder: Decoder) throws {
        let raw = try decoder.singleValueContainer().decode(String.self)
        self = BootOrder(rawValue: raw) ?? .firmware
    }

    // pcslop's --boot letters: a is floppy A:, c the primary disk, d the CD-ROM.
    public var argument: String? {
        switch self {
        case .firmware: nil
        case .hardDisk: "cda"
        case .cdrom: "dca"
        case .floppy: "acd"
        }
    }
}

public enum NICModel: String, Sendable, Hashable, Codable, CaseIterable {
    case rtl8139
    case ne2kPCI = "ne2k_pci"

    public var name: String {
        switch self {
        case .rtl8139: "Realtek RTL8139"
        case .ne2kPCI: "NE2000 PCI (Realtek RTL8029)"
        }
    }
}

public enum NetworkKind: String, Sendable, Hashable, Codable, CaseIterable {
    case user
    case hub
}

public struct NetworkCard: Sendable, Hashable, Codable {
    public var model: NICModel = .rtl8139
    public var kind: NetworkKind = .user
    public var hostForwards: [String] = []
    public var group = NetworkCard.defaultGroup
    // Empty lets the system pick the hub's interface.
    public var localAddress = ""
    // Empty gives pcslop's default, 52:54:00:12:34:56 plus the card's index.
    public var mac = ""

    public static let defaultGroup = "230.0.0.1:1234"
    public static let maxCount = 8

    public init(model: NICModel = .rtl8139, kind: NetworkKind = .user) {
        self.model = model
        self.kind = kind
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let d = NetworkCard()
        model = try c.decodeIfPresent(NICModel.self, forKey: .model) ?? d.model
        kind = try c.decodeIfPresent(NetworkKind.self, forKey: .kind) ?? d.kind
        hostForwards = try c.decodeIfPresent([String].self, forKey: .hostForwards) ?? d.hostForwards
        group = try c.decodeIfPresent(String.self, forKey: .group) ?? d.group
        localAddress = try c.decodeIfPresent(String.self, forKey: .localAddress) ?? d.localAddress
        mac = try c.decodeIfPresent(String.self, forKey: .mac) ?? d.mac
    }

    public var argument: String {
        var parts: [String]
        switch kind {
        case .user:
            let rules = hostForwards.map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
            parts = ["user"] + rules.map { "hostfwd=\($0)" }
        case .hub:
            parts = ["socket", "mcast=\(group.trimmingCharacters(in: .whitespaces))"]
            let local = localAddress.trimmingCharacters(in: .whitespaces)
            if !local.isEmpty { parts.append("localaddr=\(local)") }
        }
        if model != .rtl8139 { parts.append("model=\(model.rawValue)") }
        let mac = mac.trimmingCharacters(in: .whitespaces)
        if !mac.isEmpty { parts.append("mac=\(mac)") }
        return parts.joined(separator: ",")
    }

    public var problems: [String] {
        var out: [String] = []
        if kind == .hub {
            let parts = group.trimmingCharacters(in: .whitespaces).split(separator: ":")
            let octets = parts.first.map { $0.split(separator: ".").compactMap { UInt8($0) } } ?? []
            if parts.count != 2 || UInt16(parts[1]) == nil || octets.count != 4 || !(224...239).contains(octets[0]) {
                out.append("The hub's group \(group) is not a multicast ADDR:PORT, such as \(Self.defaultGroup).")
            }
        }
        let mac = mac.trimmingCharacters(in: .whitespaces)
        if !mac.isEmpty {
            let bytes = mac.split(separator: ":", omittingEmptySubsequences: false).map { UInt8($0, radix: 16) }
            if bytes.count != 6 || bytes.contains(nil) || (bytes[0] ?? 0) & 1 != 0 {
                out.append("The MAC address \(mac) is not six hex bytes of a unicast address, such as 52:54:00:12:34:57.")
            }
        }
        return out
    }
}

public enum SerialKind: String, Sendable, Hashable, Codable, CaseIterable {
    case none, file, tcp
}

public struct SerialPort: Sendable, Hashable, Codable {
    public var kind: SerialKind = .none
    // A log file's path, or HOST:PORT for TCP.
    public var target = ""

    public static let maxCount = 4

    public init(kind: SerialKind = .none, target: String = "") {
        self.kind = kind
        self.target = target
    }

    public var argument: String {
        let t = target.trimmingCharacters(in: .whitespaces)
        switch kind {
        case .none: return "none"
        case .file: return t.isEmpty ? "none" : "file:\(t)"
        case .tcp: return "tcp:\(t)"
        }
    }

    public func problem(name: String) -> String? {
        guard kind == .tcp else { return nil }
        let t = target.trimmingCharacters(in: .whitespaces)
        guard let colon = t.lastIndex(of: ":"), colon != t.startIndex, UInt16(t[t.index(after: colon)...]) != nil else {
            return "\(name): enter the HOST:PORT to connect to."
        }
        return nil
    }
}

public enum BatteryMode: Sendable, Hashable, Codable {
    case host
    case none
    case fixed(percent: Int, ac: Bool)

    public var argument: String? {
        switch self {
        case .host: "host"
        case .none: nil
        case .fixed(let percent, let ac): ac ? "\(percent):ac" : "\(percent)"
        }
    }
}

public struct MachineConfig: Sendable, Hashable, Codable {
    public var cpu: CPUModel = .p4
    public var board: Board = .fx
    public var ide: IDEController = .piix3
    public var gpu: GPU = .stdvga
    public var renderer: Renderer = .metal
    public var ramMiB: Int = 256
    public var hda: String?
    public var hdb: String?
    public var cdrom: String?
    public var floppyDrive = false
    public var fda: String?
    public var bootOrder: BootOrder = .firmware
    public var bootMenu = false
    public var floppyDriveB = false
    public var fdb: String?
    public var networkCards: [NetworkCard] = [NetworkCard()]
    public var serialPorts: [SerialPort] = []
    public var hpet = false
    public var smc = false
    public var usbKeyboard = false
    public var rtcBase: Date?
    public var audio = true
    public var ac97: AC97Controller = .ich
    public var sound: SoundCard = .ac97
    public var battery: BatteryMode = .host
    public var jit = true
    public var captureMouse: CaptureMode = .key
    public var extraArgs = ""

    public init() {}

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let d = MachineConfig()
        cpu = try c.decodeIfPresent(CPUModel.self, forKey: .cpu) ?? d.cpu
        board = try c.decodeIfPresent(Board.self, forKey: .board) ?? d.board
        ide = try c.decodeIfPresent(IDEController.self, forKey: .ide) ?? d.ide
        gpu = try c.decodeIfPresent(GPU.self, forKey: .gpu) ?? d.gpu
        renderer = try c.decodeIfPresent(Renderer.self, forKey: .renderer) ?? d.renderer
        ramMiB = try c.decodeIfPresent(Int.self, forKey: .ramMiB) ?? d.ramMiB
        hda = try c.decodeIfPresent(String.self, forKey: .hda)
        hdb = try c.decodeIfPresent(String.self, forKey: .hdb)
        cdrom = try c.decodeIfPresent(String.self, forKey: .cdrom)
        floppyDrive = try c.decodeIfPresent(Bool.self, forKey: .floppyDrive) ?? d.floppyDrive
        fda = try c.decodeIfPresent(String.self, forKey: .fda)
        bootOrder = try c.decodeIfPresent(BootOrder.self, forKey: .bootOrder) ?? d.bootOrder
        bootMenu = try c.decodeIfPresent(Bool.self, forKey: .bootMenu) ?? d.bootMenu
        floppyDriveB = try c.decodeIfPresent(Bool.self, forKey: .floppyDriveB) ?? d.floppyDriveB
        fdb = try c.decodeIfPresent(String.self, forKey: .fdb)
        if let cards = try c.decodeIfPresent([NetworkCard].self, forKey: .networkCards) {
            networkCards = cards
        } else {
            let old = try decoder.container(keyedBy: LegacyKeys.self)
            if try old.decodeIfPresent(Bool.self, forKey: .network) == false {
                networkCards = []
            } else {
                var card = NetworkCard()
                card.hostForwards = try old.decodeIfPresent([String].self, forKey: .hostForwards) ?? []
                networkCards = [card]
            }
        }
        serialPorts = try c.decodeIfPresent([SerialPort].self, forKey: .serialPorts) ?? d.serialPorts
        hpet = try c.decodeIfPresent(Bool.self, forKey: .hpet) ?? d.hpet
        smc = try c.decodeIfPresent(Bool.self, forKey: .smc) ?? d.smc
        usbKeyboard = try c.decodeIfPresent(Bool.self, forKey: .usbKeyboard) ?? d.usbKeyboard
        rtcBase = try c.decodeIfPresent(Date.self, forKey: .rtcBase)
        audio = try c.decodeIfPresent(Bool.self, forKey: .audio) ?? d.audio
        ac97 = try c.decodeIfPresent(AC97Controller.self, forKey: .ac97) ?? d.ac97
        sound = try c.decodeIfPresent(SoundCard.self, forKey: .sound) ?? d.sound
        battery = try c.decodeIfPresent(BatteryMode.self, forKey: .battery) ?? d.battery
        jit = try c.decodeIfPresent(Bool.self, forKey: .jit) ?? d.jit
        captureMouse = try c.decodeIfPresent(CaptureMode.self, forKey: .captureMouse) ?? d.captureMouse
        extraArgs = try c.decodeIfPresent(String.self, forKey: .extraArgs) ?? d.extraArgs
    }

    // Machines saved before networkCards existed.
    private enum LegacyKeys: String, CodingKey {
        case network, hostForwards
    }

    public func problems(
        radeonROM: String?, smcKey: String? = nil, fileExists: (String) -> Bool = { FileManager.default.fileExists(atPath: $0) }
    ) -> [String] {
        var out: [String] = []
        if gpu == .radeon, radeonROM?.isEmpty ?? true {
            out.append("The Radeon 9700 Pro needs its video BIOS. Choose it in Settings, or switch to standard VGA.")
        }
        if ramMiB < 4 { out.append("The machine needs at least 4 MiB of RAM.") }
        let files: [(String, String?)] = [
            ("Radeon video BIOS", gpu == .radeon ? radeonROM : nil), ("primary disk", hda),
            ("secondary disk", hdb), ("CD-ROM image", cdrom), ("floppy image", floppyDrive ? fda : nil),
            ("floppy image for B:", floppyDriveB ? fdb : nil),
        ]
        for (what, path) in files {
            if let path, !path.isEmpty, !fileExists(path) {
                out.append("The \(what) \(path) is missing.")
            }
        }
        if smc, smcKey?.count != MachineConfig.smcKeyLength {
            out.append("The Apple SMC needs the \(MachineConfig.smcKeyLength)-character OSK. Enter it in Settings, or turn the SMC off.")
        }
        if networkCards.count > NetworkCard.maxCount {
            out.append("At most \(NetworkCard.maxCount) network cards fit.")
        }
        for (n, card) in networkCards.enumerated() {
            out += card.problems.map { networkCards.count > 1 ? "Network card \(n + 1): \($0)" : $0 }
        }
        for (n, port) in serialPorts.prefix(SerialPort.maxCount).enumerated() {
            if let problem = port.problem(name: "COM\(n + 1)") { out.append(problem) }
        }
        if case .failure(let error) = ShellWords.split(extraArgs) {
            out.append("Extra arguments: \(error.message)")
        }
        return out
    }
}

extension MachineConfig {
    public static let smcKeyLength = 64
}

public struct Machine: Sendable, Hashable, Codable, Identifiable {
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

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(UUID.self, forKey: .id)
        name = try c.decode(String.self, forKey: .name)
        os = try c.decodeIfPresent(OSKind.self, forKey: .os) ?? .other
        notes = try c.decodeIfPresent(String.self, forKey: .notes) ?? ""
        config = try c.decodeIfPresent(MachineConfig.self, forKey: .config) ?? MachineConfig()
        created = try c.decodeIfPresent(Date.self, forKey: .created) ?? .distantPast
    }

    public func matches(_ query: String) -> Bool {
        let q = query.trimmingCharacters(in: .whitespaces)
        return q.isEmpty || name.localizedCaseInsensitiveContains(q) || os.label.localizedCaseInsensitiveContains(q)
    }
}
