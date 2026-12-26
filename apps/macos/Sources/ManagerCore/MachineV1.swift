import Foundation

// The machine files that pcslop wrote before they had a version. Only read, to convert them.
struct MachineV1: Decodable {
    var id: UUID
    var name: String
    var os: OSKind?
    var notes: String?
    var config: Config?
    var created: Date?

    struct Config: Decodable {
        var cpu: String?
        var board: String?
        var ide: String?
        var gpu: String?
        var renderer: String?
        var ramMiB: Int?
        var hda: String?
        var hdb: String?
        var cdrom: String?
        var floppyDrive: Bool?
        var fda: String?
        var floppyDriveB: Bool?
        var fdb: String?
        var bootOrder: String?
        var bootMenu: Bool?
        var networkCards: [Card]?
        // Before networkCards existed.
        var network: Bool?
        var hostForwards: [String]?
        var serialPorts: [Port]?
        var hpet: Bool?
        var smc: Bool?
        var usbKeyboard: Bool?
        var rtcBase: Date?
        var audio: Bool?
        var ac97: String?
        var sound: String?
        var battery: Battery?
        var jit: Bool?
        var captureMouse: String?
        var extraArgs: String?
    }

    struct Card: Decodable {
        var model: String?
        var kind: String?
        var hostForwards: [String]?
        var group: String?
        var localAddress: String?
        var mac: String?
    }

    struct Port: Decodable {
        var kind: String
        var target: String
    }

    enum Battery: Decodable {
        case host, none
        case fixed(percent: Int, ac: Bool)
    }

    var machine: Machine {
        Machine(
            id: id, name: name, os: os ?? .other, notes: notes ?? "", config: (config ?? Config()).converted,
            created: created ?? .distantPast)
    }
}

extension MachineV1.Config {
    // The same machine that pcslop was started with from these settings.
    var converted: MachineConfig {
        let radeon = gpu == "radeon"
        var out = MachineConfig()
        out.hardware.board.model = radeon || board == "bx" ? BoardID.bx : BoardID.fx
        out.hardware.cpu = CPUConfig(model: cpu == "core2" ? "core2" : "pentium4")
        out.hardware.board.ide = ide == "ich" ? "ich7" : nil
        out.hardware.board.hpet = hpet == true ? true : nil
        out.hardware.board.smc = smc == true ? true : nil
        out.hardware.memory = [ramMiB ?? 256]
        switch battery {
        case nil, .host: out.hardware.board.battery = .host
        case .some(.none): out.hardware.board.battery = BatteryMode.none
        case .fixed(let percent, let ac): out.hardware.board.battery = .fixed(percent: percent, ac: ac)
        }
        let orders = [
            "hardDisk": ["primary-master", "secondary-master", "floppy-a"],
            "cdrom": ["secondary-master", "primary-master", "floppy-a"],
            "floppy": ["floppy-a", "primary-master", "secondary-master"],
        ]
        let order = bootOrder.flatMap { orders[$0] }
        if order != nil || bootMenu == true {
            out.hardware.board.boot = BootConfig(order: order, menu: bootMenu == true ? true : nil)
        }

        var slots = [radeon ? "agp" : "video": SlotCard(card: radeon ? CardID.radeon : CardID.stdvga)]
        if audio ?? true {
            slots["sound"] = SlotCard(card: sound == "hda" ? "hda-ich7" : ac97 == "ich2" ? "ac97-ich2" : "ac97-ich")
        }
        let cards = networkCards ?? (network == false ? [] : [MachineV1.Card(hostForwards: hostForwards)])
        for (n, card) in cards.prefix(8).enumerated() { slots["pci\(n + 1)"] = card.converted }
        out.hardware.slots = slots

        func path(_ p: String?) -> String? { p?.isEmpty == true ? nil : p }
        var drives = ["secondary-master": Drive(type: .cdrom, image: path(cdrom))]
        if let disk = path(hda) { drives["primary-master"] = Drive(type: .disk, image: disk) }
        if let disk = path(hdb) { drives["primary-slave"] = Drive(type: .disk, image: disk) }
        if floppyDrive == true { drives["floppy-a"] = Drive(type: .floppy, image: path(fda)) }
        if floppyDriveB == true { drives["floppy-b"] = Drive(type: .floppy, image: path(fdb)) }
        out.hardware.drives = drives

        for (n, port) in (serialPorts ?? []).prefix(4).enumerated() {
            guard let kind = SerialKind(rawValue: port.kind), kind != .none else { continue }
            let target = port.target.trimmingCharacters(in: .whitespaces)
            if !target.isEmpty { out.hardware.serial["com\(n + 1)"] = SerialPort(kind: kind, target: target) }
        }
        out.hardware.usb = usbKeyboard == true ? ["keyboard"] : nil
        out.hardware.clock = rtcBase.map { ClockConfig(date: $0) }

        out.host.renderer = radeon ? renderer.flatMap(Renderer.init) : nil
        out.host.captureMouse = captureMouse.flatMap(CaptureMode.init)
        out.host.jit = jit == false ? false : nil
        if let extraArgs {
            // Text that does not split never started; it stays whole so that it can be mended.
            let words = (try? ShellWords.split(extraArgs).get()) ?? [extraArgs]
            let rest = out.takePortsAndCards(from: words, replacingCards: networkCards.map { $0.count == 1 && $0[0].isDefault } ?? true)
            out.host.args = rest.isEmpty ? nil : rest
        }
        return out
    }
}

extension MachineConfig {
    // Extra --serial and --nic arguments used to come after the ports and cards of the settings. In a
    // machine file's arguments they would replace those, so they become ports and cards themselves.
    // The default card was never spelled out, so it gave way to them.
    fileprivate mutating func takePortsAndCards(from words: [String], replacingCards: Bool) -> [String] {
        var ports: [SerialPort] = []
        var cards: [SlotCard] = []
        var rest: [String] = []
        var i = 0
        while i < words.count {
            let parts = words[i].split(separator: "=", maxSplits: 1).map(String.init)
            let apart = parts.count == 1 && i + 1 < words.count
            let value = parts.count == 2 ? parts[1] : apart ? words[i + 1] : nil
            if parts.first == "--serial", let value {
                ports.append(SerialPort(argument: value))
            } else if let name = parts.first, ["--nic", "--net"].contains(name), let card = value.flatMap(SlotCard.init(argument:)) {
                cards.append(card)
            } else {
                rest.append(words[i])
                i += 1
                continue
            }
            i += apart ? 2 : 1
        }
        let used = (1...4).last { hardware.serial["com\($0)"] != nil } ?? 0
        for (n, port) in ports.enumerated() { hardware.serial["com\(used + n + 1)"] = port }
        if !cards.isEmpty {
            if replacingCards { for slot in networkSlots { hardware.slots[slot] = nil } }
            let first = networkSlots.count + 1
            for (n, card) in cards.enumerated() { hardware.slots["pci\(first + n)"] = card }
        }
        return rest
    }
}

extension SerialPort {
    fileprivate init(argument: String) {
        if argument == "none" {
            self.init()
        } else if argument == "-" || argument == "stderr" {
            self.init(kind: .stderr)
        } else if argument.hasPrefix("tcp:") {
            self.init(kind: .tcp, target: String(argument.dropFirst(4)))
        } else {
            self.init(kind: .file, target: argument.hasPrefix("file:") ? String(argument.dropFirst(5)) : argument)
        }
    }
}

extension SlotCard {
    fileprivate init?(argument: String) {
        let parts = argument.split(separator: ",").map(String.init)
        guard let kind = parts.first, ["user", "socket"].contains(kind) else { return nil }
        self.init(card: CardID.rtl8139, network: NetworkConfig(kind: kind == "user" ? .user : .hub))
        for part in parts.dropFirst() {
            let option = part.split(separator: "=", maxSplits: 1).map(String.init)
            guard option.count == 2 else { return nil }
            switch option[0] {
            case "model": card = option[1] == "ne2k_pci" ? CardID.ne2k : CardID.rtl8139
            case "mac": mac = option[1]
            case "hostfwd": network?.forward.append(option[1])
            case "mcast": network?.group = option[1]
            case "localaddr": network?.localAddress = option[1]
            default: return nil
            }
        }
    }
}

extension MachineV1.Card {
    fileprivate var isDefault: Bool {
        let c = converted
        return c.card == CardID.rtl8139 && c.mac == nil && c.network?.kind == .user && (hostForwards ?? []).isEmpty
            && (group ?? NetworkConfig.defaultGroup) == NetworkConfig.defaultGroup && localAddress?.isEmpty ?? true
    }

    var converted: SlotCard {
        func text(_ s: String?) -> String? {
            let t = s?.trimmingCharacters(in: .whitespaces)
            return t?.isEmpty == true ? nil : t
        }
        var network = NetworkConfig(kind: kind == "hub" ? .hub : .user)
        if network.kind == .hub {
            network.group = text(group) ?? NetworkConfig.defaultGroup
            network.localAddress = text(localAddress)
        } else {
            network.forward = (hostForwards ?? []).compactMap(text)
        }
        return SlotCard(card: model == "ne2k_pci" ? CardID.ne2k : CardID.rtl8139, mac: text(mac), network: network)
    }
}
