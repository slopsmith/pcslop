import AppKit
import ManagerCore
import SwiftUI

enum SettingsPage: String, CaseIterable, Identifiable {
    case information, system, display, network, serial, sound, input, usb, power, drives, advanced

    var id: String { rawValue }

    var title: String {
        switch self {
        case .information: "Information"
        case .system: "System"
        case .display: "Display"
        case .network: "Network"
        case .serial: "Serial Ports"
        case .sound: "Sound"
        case .input: "Input"
        case .usb: "USB"
        case .power: "Power"
        case .drives: "Disks and CD"
        case .advanced: "Advanced"
        }
    }

    var symbol: String {
        switch self {
        case .information: "info.circle"
        case .system: "cpu"
        case .display: "display"
        case .network: "network"
        case .serial: "cable.connector"
        case .sound: "speaker.wave.2"
        case .input: "computermouse"
        case .usb: "printer"
        case .power: "battery.75percent"
        case .drives: "internaldrive"
        case .advanced: "wrench.and.screwdriver"
        }
    }
}

struct MachineSettings: View {
    @State var machine: Machine
    let save: (Machine) -> Void
    // Undoes what was made for a new machine that is not kept. Nil when editing one.
    private let discard: ((Machine) -> Void)?
    @Environment(\.dismiss) private var dismiss
    @State private var page: SettingsPage? = ManagerApp.argument("--page").flatMap(SettingsPage.init) ?? .information
    // Text fields that hold a list keep their text here, so that typing a separator works.
    @State private var forwards: [String: String]
    @State private var extraArgs: String
    @State private var boards: BoardChooser
    private let savedBoard: String
    @Environment(Library.self) private var library
    @AppStorage(Defaults.smcKey) private var smcKey = ""

    init(newMachine: Machine, save: @escaping (Machine) -> Void, discard: @escaping (Machine) -> Void) {
        self.init(machine: newMachine, save: save, discard: discard)
    }

    init(machine: Machine, save: @escaping (Machine) -> Void) {
        self.init(machine: machine, save: save, discard: nil)
    }

    private init(machine: Machine, save: @escaping (Machine) -> Void, discard: ((Machine) -> Void)?) {
        _machine = State(initialValue: machine)
        _forwards = State(initialValue: Self.forwards(of: machine.config))
        _extraArgs = State(initialValue: ShellWords.join(machine.config.host.args ?? []))
        _boards = State(initialValue: BoardChooser(machine.config))
        savedBoard = machine.config.hardware.board.model
        self.save = save
        self.discard = discard
    }

    private static func forwards(of config: MachineConfig) -> [String: String] {
        config.hardware.slots.compactMapValues { $0.network?.forward.joined(separator: " ") }
    }

    private var catalog: HardwareCatalog { Hardware.shared.catalog }
    private var board: HardwareCatalog.Board? { catalog.board(machine.config.hardware.board.model) }
    private func has(_ option: String) -> Bool { board?.options.contains(option) ?? true }

    private var edited: Machine {
        var result = machine
        result.name = result.name.trimmingCharacters(in: .whitespaces)
        for (slot, text) in forwards {
            result.config.hardware.slots[slot]?.network?.forward = text.split(whereSeparator: { $0 == " " || $0 == "," }).map(String.init)
        }
        for slot in result.config.hardware.slots.keys where result.config.hardware.slots[slot]?.mac?.trimmingCharacters(in: .whitespaces).isEmpty == true {
            result.config.hardware.slots[slot]?.mac = nil
        }
        let args = (try? ShellWords.split(extraArgs).get()) ?? []
        result.config.host.args = args.isEmpty ? nil : args
        return result
    }

    private var problems: [String] {
        var out = edited.config.problems(on: Hardware.shared.mac)
        if case .failure(let error) = ShellWords.split(extraArgs) { out.append("Extra arguments: \(error.message)") }
        if let error = Hardware.shared.error { out.append(error) }
        return out
    }

    var body: some View {
        HStack(spacing: 0) {
            sidebar
                .frame(width: 200)
            Divider()
            VStack(spacing: 0) {
                Form {
                    pageContent
                }
                .formStyle(.grouped)
                .scrollContentBackground(.hidden)
                Divider()
                footer
            }
        }
        .frame(width: 740, height: 500)
        .onAppear { Hardware.shared.refresh() }
    }

    private var sidebar: some View {
        List(selection: $page) {
            Section {
                row(.information)
                row(.system)
            }
            Section("Devices") {
                row(.display)
                if board?.networkSlots.isEmpty != true { row(.network) }
                if board?.serial.isEmpty != true { row(.serial) }
                row(.sound)
                row(.input)
                if board?.freeUSBPorts != 0 { row(.usb) }
                if has("battery") { row(.power) }
            }
            Section("Drives") {
                row(.drives)
            }
            Section {
                row(.advanced)
            }
        }
        .listStyle(.sidebar)
    }

    private func row(_ page: SettingsPage) -> some View {
        Label(page.title, systemImage: page.symbol)
            .tag(page)
    }

    private var footer: some View {
        HStack {
            if !problems.isEmpty {
                Label(problems.count == 1 ? problems[0] : "\(problems.count) problems", systemImage: "exclamationmark.triangle.fill")
                    .foregroundStyle(.orange)
                    .lineLimit(1)
                    .truncationMode(.tail)
                    .help(problems.joined(separator: "\n"))
            }
            Spacer()
            Button("Cancel", role: .cancel) {
                discard?(machine)
                dismiss()
            }
            .keyboardShortcut(.cancelAction)
            Button(discard == nil ? "Save" : "Create") {
                save(edited)
                dismiss()
            }
            .buttonStyle(.glassProminent)
            .keyboardShortcut(.defaultAction)
            .disabled(!canSave)
        }
        .padding(14)
    }

    private var canSave: Bool {
        guard case .success = ShellWords.split(extraArgs) else { return false }
        return !machine.name.trimmingCharacters(in: .whitespaces).isEmpty
    }

    @ViewBuilder private var pageContent: some View {
        switch page ?? .information {
        case .information: information
        case .system: system
        case .display: display
        case .network: network
        case .serial: serial
        case .sound: sound
        case .input: input
        case .usb: usb
        case .power: power
        case .drives: drives
        case .advanced: advanced
        }
    }

    private var information: some View {
        Section {
            TextField("Name", text: $machine.name)
            LabeledContent("System") {
                OSPicker(selection: $machine.os)
            }
            TextField("Notes", text: $machine.notes, prompt: Text("Anything worth remembering"), axis: .vertical)
                .lineLimit(5...10)
        } footer: {
            HStack(spacing: 10) {
                OSIcon(os: machine.os, size: 32)
                Text(machine.config.summary).foregroundStyle(.secondary)
            }
            .padding(.top, 6)
        }
    }

    private var clockEnabled: Binding<Bool> {
        Binding(
            get: { machine.config.hardware.clock != nil },
            set: { machine.config.hardware.clock = $0 ? ClockConfig(date: machine.config.hardware.clock?.date ?? Date()) : nil })
    }

    private func flag(_ path: WritableKeyPath<MachineConfig, Bool?>) -> Binding<Bool> {
        Binding(get: { machine.config[keyPath: path] == true }, set: { machine.config[keyPath: path] = $0 ? true : nil })
    }

    private var boardChoice: Binding<String> {
        Binding(
            get: { machine.config.hardware.board.model },
            set: { id in
                guard let next = catalog.board(id) else { return }
                machine.config = edited.config
                boards.move(&machine.config, to: next, in: catalog)
                forwards = Self.forwards(of: machine.config)
            })
    }

    private var boardChange: String? {
        var parts: [String] = []
        if let change = boards.change {
            if !change.dropped.isEmpty { parts.append("Left out because it does not fit: \(change.dropped.formatted(.list(type: .and))).") }
            if change.cpu {
                let count = machine.config.cpuCount
                parts.append("Processor changed to \(count > 1 ? "\(count) × " : "")\(catalog.cpuName(machine.config.hardware.cpu?.model ?? "")).")
            }
            if change.memory { parts.append("Memory changed to \(machine.config.memorySummary).") }
        }
        if machine.config.hardware.board.model != savedBoard, library.store.hasNVRAM(machine.id) {
            parts.append("Saving clears the BIOS settings of the \(catalog.board(savedBoard)?.name ?? savedBoard).")
        }
        return parts.isEmpty ? nil : parts.joined(separator: " ")
    }

    private func cpuCount(on board: HardwareCatalog.Board) -> Binding<Int> {
        Binding(
            get: { machine.config.cpuCount },
            set: { n in
                guard let model = machine.config.hardware.cpu?.model ?? board.cpus.first else { return }
                machine.config.hardware.cpu = CPUConfig(model: model, count: n > 1 ? n : nil)
            })
    }

    private var system: some View {
        Group {
            Section {
                Picker("Board", selection: boardChoice) {
                    ForEach(catalog.boards) { Text($0.name.firstUppercased).tag($0.id) }
                }
                if let boardChange {
                    Label(boardChange, systemImage: "info.circle").font(.callout).foregroundStyle(.secondary)
                }
                if let board, !board.hasBIOS {
                    SettingsLink { Text("Add the board's BIOS…") }
                }
                if board?.ownBIOS == true, discard == nil {
                    ClearNVRAMButton(machineID: machine.id)
                }
                Picker("Processor", selection: Binding(
                    get: { machine.config.hardware.cpu?.model ?? board?.cpus.first ?? "" },
                    set: { machine.config.hardware.cpu = CPUConfig(model: $0, count: machine.config.hardware.cpu?.count) })
                ) {
                    ForEach(board?.cpus ?? [], id: \.self) { Text(catalog.cpuName($0)).tag($0) }
                }
                if let board, board.sockets > 1 {
                    Picker("Number of processors", selection: cpuCount(on: board)) {
                        ForEach([1, 2, 4, 8].filter { $0 <= board.sockets }, id: \.self) { Text("\($0)").tag($0) }
                    }
                }
            } footer: {
                if board?.console == true {
                    Text("A console runs its own BIOS, which needs files from a real one in the ROM folder, and a hard disk with its dashboard.")
                } else if board?.ownBIOS == true {
                    Text("A real board runs its maker's BIOS and takes only parts that fit on it. Its first start stops in the BIOS setup; pcslop keeps the settings you save there until you clear the NVRAM or change the board. Windows installed on another board may not start on this one.")
                } else {
                    Text("Virtual boards run SeaBIOS and take almost any processor. Mac OS X needs the Core 2 Duo: it uses PAE, SSE3 and SSSE3.")
                }
            }
            if let modules = board?.memory.modules {
                Section {
                    ForEach(0..<(board?.memory.slots ?? 0), id: \.self) { n in
                        Picker("Memory slot \(n + 1)", selection: module(n)) {
                            if n > 0 { Text("Empty").tag(0) }
                            ForEach(modules, id: \.self) { Text(MachineConfig.memory($0)).tag($0) }
                        }
                        .disabled(n > machine.config.hardware.memory.count)
                    }
                } footer: {
                    Text("\(MachineConfig.memory(machine.config.ramMiB)) in all.")
                }
            } else {
                Section {
                    MemoryField(mib: Binding(get: { machine.config.ramMiB }, set: { machine.config.hardware.memory = [$0] }))
                } footer: {
                    Text("Windows XP runs well with 512 MB. More than 3 GB does not fit below the PCI hole.")
                }
            }
            if has("ide") {
                Section {
                    Picker("IDE controller", selection: Binding(
                        get: { machine.config.hardware.board.ide ?? "piix3" }, set: { machine.config.hardware.board.ide = $0 })
                    ) {
                        ForEach(["piix3", "ich7"], id: \.self) { Text(IDEController.name($0)).tag($0) }
                    }
                } footer: {
                    Text("Mac OS X uses DMA only on the ICH7; on the PIIX3 its disk access is very slow.")
                }
            }
            Section {
                Toggle("Start the clock at a fixed date", isOn: clockEnabled)
                if let base = machine.config.hardware.clock?.date {
                    DatePicker(
                        "Date", selection: Binding(get: { base }, set: { machine.config.hardware.clock = ClockConfig(date: $0) }),
                        in: Date(timeIntervalSince1970: -2_208_988_800)...)
                }
            } footer: {
                Text("The clock starts there on every boot and runs on, for betas that expire on a fixed date. Turn off the guest's internet time sync too.")
            }
            if has("hpet") || has("smc") {
                Section("Mac hardware") {
                    Toggle("HPET", isOn: flag(\.hardware.board.hpet))
                    Toggle("Apple SMC", isOn: flag(\.hardware.board.smc))
                    if machine.config.hardware.board.smc == true, smcKey.count != MachineConfig.smcKeyLength {
                        SettingsLink { Text("Enter the SMC's OSK in Settings…") }
                    }
                }
            }
            if board?.ownSMC == true, smcKey.count != MachineConfig.smcKeyLength {
                Section("Mac hardware") {
                    SettingsLink { Text("Enter the SMC's OSK in Settings…") }
                    Text("Mac OS X stops during startup without it. Windows does not need it.").foregroundStyle(.secondary)
                }
            }
            Section {
                Toggle("Run guest code with the JIT", isOn: Binding(
                    get: { machine.config.host.jit ?? true }, set: { machine.config.host.jit = $0 ? nil : false }))
                Picker("Memory for translated code", selection: $machine.config.host.jitCache) {
                    Text("Automatic").tag(Int?.none)
                    ForEach(jitCacheSizes, id: \.self) { Text(MachineConfig.memory($0)).tag(Int?.some($0)) }
                }
                .disabled(machine.config.host.jit == false)
            } footer: {
                Text("Without the JIT, pcslop interprets every instruction: much slower, but useful when chasing a bug. Each processor of the guest keeps up to this much translated code. More helps large programs such as web browsers.")
            }
        }
    }

    private var jitCacheSizes: [Int] {
        Set(HostConfig.jitCacheSizes + [machine.config.host.jitCache].compactMap { $0 }).sorted()
    }

    private func module(_ n: Int) -> Binding<Int> {
        Binding(
            get: { n < machine.config.hardware.memory.count ? machine.config.hardware.memory[n] : 0 },
            set: { size in
                var modules = machine.config.hardware.memory
                if n < modules.count { modules[n] = size } else { modules.append(size) }
                machine.config.hardware.memory = modules.filter { $0 > 0 }
            })
    }

    private var displayChoice: Binding<String> {
        Binding(
            get: { machine.config.displayCard },
            set: { card in
                if let board { machine.config.setDisplay(card, on: board) }
            })
    }

    private var display: some View {
        let cards = (board?.displayCards ?? []).compactMap(catalog.card)
        let missing = cards.filter { !Hardware.shared.mac.hasVideoBIOS(for: $0.id) }
        return Group {
            Section {
                if cards.count == 1 {
                    LabeledContent("Graphics card", value: cards[0].name)
                } else {
                    Picker("Graphics card", selection: displayChoice) {
                        ForEach(cards) { card in
                            Text(card.hasBIOS == nil ? card.name : "\(card.name), with 3D").tag(card.id)
                                .disabled(missing.contains(card) && machine.config.displayCard != card.id)
                        }
                    }
                    .pickerStyle(.radioGroup)
                }
            } footer: {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(missing) { Text("The \($0.name) needs a copy of a real card's video BIOS in the ROM folder.") }
                    if !missing.isEmpty { SettingsLink { Text("Open Settings…") } }
                }
            }
            voodoo2
            if machine.config.displayDraws3D {
                Section {
                    Picker("3D rendering", selection: Binding(
                        get: { machine.config.host.renderer ?? .metal }, set: { machine.config.host.renderer = $0 })
                    ) {
                        Text("Metal").tag(Renderer.metal)
                        Text("CPU").tag(Renderer.cpu)
                    }
                    .pickerStyle(.segmented)
                } footer: {
                    Text("Metal draws on this Mac's GPU. The CPU renderer is much slower and only useful for comparing against Metal.")
                }
            }
        }
    }

    @ViewBuilder private var voodoo2: some View {
        if let board, board.takesVoodoo2 {
            let slot = machine.config.slot(of: CardID.voodoo2)
            let full = slot == nil && machine.config.freeSlot(for: CardID.voodoo2, on: board) == nil
            Section {
                Toggle(catalog.cardName(CardID.voodoo2), isOn: Binding(
                    get: { machine.config.slot(of: CardID.voodoo2) != nil }, set: { $0 ? machine.config.plug(CardID.voodoo2, on: board) : machine.config.unplug(CardID.voodoo2) }))
                    .disabled(full)
                if let slot {
                    Picker("Slot", selection: Binding(get: { slot }, set: { move(slot, to: $0) })) {
                        ForEach(board.slots.filter {
                            $0.id == slot || machine.config.hardware.slots[$0.id] == nil && $0.cards.contains(CardID.voodoo2)
                        }) {
                            Text($0.name).tag($0.id)
                        }
                    }
                }
            } footer: {
                Text(
                    full
                        ? "Every PCI slot holds a network card. Remove one on the Network page to make room."
                        : "A second card, only for 3D, for Glide games. While a game uses it, its picture replaces the graphics card's. The guest needs 3dfx's driver.")
            }
        }
    }

    private var freeSlots: [HardwareCatalog.Slot] {
        (board?.networkSlots ?? []).filter { machine.config.hardware.slots[$0.id] == nil }
    }

    private var slotUsers: [String] {
        HardwareCatalog.otherCards.filter { machine.config.slot(of: $0) != nil }.map(catalog.cardName)
    }

    private var network: some View {
        Group {
            ForEach(machine.config.networkSlots, id: \.self) { networkCard($0) }
            Section {
                Button("Add Network Card", systemImage: "plus") {
                    guard let free = freeSlots.first, let card = free.networkCards.first else { return }
                    let slot = free.id
                    let kind: NetworkKind = machine.config.networkSlots.isEmpty ? .user : .hub
                    machine.config.hardware.slots[slot] = SlotCard(card: card, network: NetworkConfig(kind: kind))
                    forwards[slot] = ""
                }
                .disabled(freeSlots.isEmpty)
            } footer: {
                Text(
                    freeSlots.isEmpty && !slotUsers.isEmpty
                        ? "No PCI slot is free. In use by: \(slotUsers.joined(separator: ", "))." :
                    machine.config.networkSlots.isEmpty
                        ? "The machine has no network card."
                        : "User mode reaches the internet through this Mac. A hub joins every machine, here or elsewhere on this network, that uses the same group, as an Ethernet hub would; give each one its own MAC address. QEMU's -nic socket,mcast= joins it too."
                )
            }
        }
    }

    private func move(_ slot: String, to next: String) {
        guard next != slot else { return }
        machine.config.hardware.slots[next] = machine.config.hardware.slots.removeValue(forKey: slot)
        forwards[next] = forwards.removeValue(forKey: slot)
    }

    private func networkCard(_ slot: String) -> some View {
        let card = Binding(
            get: { machine.config.hardware.slots[slot] ?? SlotCard(card: CardID.rtl8139) },
            set: { machine.config.hardware.slots[slot] = $0 })
        let here = board?.slots.first { $0.id == slot }
        return Section {
            Picker("Slot", selection: Binding(get: { slot }, set: { move(slot, to: $0) })) {
                ForEach((board?.networkSlots ?? []).filter {
                    $0.id == slot || machine.config.hardware.slots[$0.id] == nil && $0.cards.contains(card.wrappedValue.card)
                }) {
                    Text($0.name).tag($0.id)
                }
            }
            Picker("Model", selection: card.card) {
                ForEach(here?.networkCards ?? [], id: \.self) { Text(catalog.cardName($0)).tag($0) }
            }
            Picker("Connected to", selection: Binding(
                get: { card.wrappedValue.network?.kind },
                set: { kind in
                    var network = card.wrappedValue.network ?? NetworkConfig()
                    if let kind { network.kind = kind }
                    card.wrappedValue.network = kind == nil ? nil : network
                })
            ) {
                Text("User-mode network").tag(NetworkKind?.some(.user))
                Text("Hub shared with other machines").tag(NetworkKind?.some(.hub))
                Text("Nothing").tag(NetworkKind?.none)
            }
            switch card.wrappedValue.network?.kind {
            case .user:
                LabeledContent("Port forwards") {
                    TextField(
                        "Port forwards", text: Binding(get: { forwards[slot] ?? "" }, set: { forwards[slot] = $0 }),
                        prompt: Text("tcp::2222-:22")
                    )
                    .labelsHidden()
                    .font(.body.monospaced())
                }
            case .hub:
                LabeledContent("Group") {
                    TextField(
                        "Group", text: Binding(get: { card.wrappedValue.network?.group ?? "" }, set: { card.wrappedValue.network?.group = $0 }),
                        prompt: Text(NetworkConfig.defaultGroup)
                    )
                    .labelsHidden()
                    .font(.body.monospaced())
                }
                LabeledContent("Interface address") {
                    TextField(
                        "Interface address",
                        text: Binding(
                            get: { card.wrappedValue.network?.localAddress ?? "" },
                            set: { card.wrappedValue.network?.localAddress = $0.isEmpty ? nil : $0 }),
                        prompt: Text("Automatic")
                    )
                    .labelsHidden()
                    .font(.body.monospaced())
                }
            case nil:
                EmptyView()
            }
            LabeledContent("MAC address") {
                TextField(
                    "MAC address", text: Binding(get: { card.wrappedValue.mac ?? "" }, set: { card.wrappedValue.mac = $0.isEmpty ? nil : $0 }),
                    prompt: Text(defaultMAC(slot))
                )
                .labelsHidden()
                .font(.body.monospaced())
            }
        } header: {
            HStack {
                Text("Network card in \(here?.name ?? slot)")
                Spacer()
                Button("Remove", role: .destructive) {
                    machine.config.hardware.slots[slot] = nil
                    forwards[slot] = nil
                }
                .buttonStyle(.borderless)
                .font(.callout)
            }
        } footer: {
            VStack(alignment: .leading, spacing: 4) {
                if card.wrappedValue.network?.kind == .user {
                    Text("Port forwards are separated by spaces, as [tcp|udp]:[HOSTADDR]:HOSTPORT-[GUESTADDR]:GUESTPORT.")
                }
                Text("Windows sees a card in another slot as a new one.")
            }
        }
    }

    private func defaultMAC(_ slot: String) -> String {
        String(format: "52:54:00:12:34:%02x", 0x55 + (Int(slot.dropFirst(3)) ?? 1))
    }

    private var serial: some View {
        Section {
            ForEach(board?.serial ?? [], id: \.self) { serialPort($0) }
        } footer: {
            Text(
                "A log file records what the guest sends; relative paths start in the machine's folder. A TCP client connects to HOST:PORT, and connects again whenever the line drops."
                    + (board?.ownBIOS == true ? "" : " COM1 is always there; COM2 to COM4 appear up to the last port in use.")
            )
        }
    }

    private func serialPort(_ id: String) -> some View {
        let port = Binding(
            get: { machine.config.hardware.serial[id] ?? SerialPort() },
            set: { machine.config.hardware.serial[id] = $0.kind == .none ? nil : $0 })
        let name = id.uppercased()
        return LabeledContent(name) {
            HStack {
                Picker(name, selection: port.kind) {
                    Text("Not connected").tag(SerialKind.none)
                    Text("Log file").tag(SerialKind.file)
                    Text("TCP client").tag(SerialKind.tcp)
                    Text("Output pane").tag(SerialKind.stderr)
                }
                .labelsHidden()
                .fixedSize()
                if [.file, .tcp].contains(port.wrappedValue.kind) {
                    TextField(
                        "Target", text: port.target,
                        prompt: Text(port.wrappedValue.kind == .file ? "\(id).log" : "127.0.0.1:5300")
                    )
                    .labelsHidden()
                    .font(.body.monospaced())
                }
            }
        }
    }

    @ViewBuilder private var sound: some View {
        Section {
            if let cards = board?.soundCards, !cards.isEmpty {
                Picker("Sound card", selection: Binding(
                    get: { machine.config.hardware.slots["sound"]?.card ?? "" },
                    set: { machine.config.hardware.slots["sound"] = $0.isEmpty ? nil : SlotCard(card: $0) })
                ) {
                    Text("None").tag("")
                    ForEach(cards, id: \.self) { Text(catalog.cardName($0)).tag($0) }
                }
            } else if board?.ownSound == true {
                LabeledContent("Sound card", value: "On the board")
            } else if machine.config.slot(of: CardID.sblive) == nil {
                LabeledContent("Sound card", value: "None, only the PC speaker")
            }
            Toggle("Play through this Mac", isOn: Binding(
                get: { machine.config.host.audio != .silent }, set: { machine.config.host.audio = $0 ? nil : .silent }))
        } footer: {
            if board?.soundCards.isEmpty == false {
                Text("HD Audio is an ICH7 controller with the SigmaTel codec of the first Intel Macs, for guests without AC'97 drivers. Mac OS X's AC'97 driver needs the ICH2.")
            }
        }
        soundBlaster
    }

    @ViewBuilder private var soundBlaster: some View {
        if let board, board.slot(for: CardID.sblive) != nil {
            let slot = machine.config.slot(of: CardID.sblive)
            let full = slot == nil && machine.config.freeSlot(for: CardID.sblive, on: board) == nil
            Section {
                Toggle(catalog.cardName(CardID.sblive), isOn: Binding(
                    get: { machine.config.slot(of: CardID.sblive) != nil },
                    set: { if $0 { machine.config.plug(CardID.sblive, on: board) } else { machine.config.unplug(CardID.sblive) } }))
                    .disabled(full)
                if let slot {
                    Picker("Slot", selection: Binding(get: { slot }, set: { move(slot, to: $0) })) {
                        ForEach(board.slots.filter {
                            $0.id == slot || machine.config.hardware.slots[$0.id] == nil && $0.cards.contains(CardID.sblive)
                        }) {
                            Text($0.name).tag($0.id)
                        }
                    }
                }
            } footer: {
                Text(
                    full
                        ? "Every PCI slot is in use. Remove a network card on the Network page to make room."
                        : "A PCI card beside any sound on the board. Windows XP and Linux have a driver for it; Windows 98 needs Creative's.")
            }
        }
    }

    private var input: some View {
        Section {
            Picker("Capture the mouse", selection: Binding(
                get: { machine.config.host.captureMouse ?? .key }, set: { machine.config.host.captureMouse = $0 })
            ) {
                Text("Only with Control-Option-G").tag(CaptureMode.key)
                Text("On a click in the window").tag(CaptureMode.click)
                Text("On a click, until the guest's tablet driver loads").tag(CaptureMode.auto)
            }
            .pickerStyle(.radioGroup)
        } footer: {
            Text("With a USB tablet driver, Windows follows the Mac's pointer without capturing it.")
        }
    }

    @ViewBuilder private var usb: some View {
        let ports = board?.freeUSBPorts ?? 2
        let full = (machine.config.hardware.usb?.count ?? 0) >= ports
        if board?.takesUSBKeyboard != false {
            Section {
                Toggle("USB keyboard", isOn: $machine.config.usbKeyboard)
                    .disabled(full && !machine.config.usbKeyboard)
            } footer: {
                Text("Keys go to the USB keyboard while the guest uses it, and to the PS/2 keyboard otherwise; Mac OS X has no PS/2 driver.")
            }
        }
        Section {
            Picker("Printer", selection: Binding(
                get: { machine.config.printer?.id },
                set: { id in machine.config.printer = id.map { ($0, machine.config.printer?.folder ?? "") } })
            ) {
                Text("None").tag(String?.none)
                ForEach(printers, id: \.self) { Text(catalog.printerName($0)).tag(String?.some($0)) }
            }
            .disabled(full && machine.config.printer == nil)
            if machine.config.printer != nil {
                FileField(
                    title: "Save PDFs to", path: Binding(
                        get: { machine.config.printer?.folder }, set: { machine.config.printer?.folder = $0 ?? "" }),
                    placeholder: "No folder", message: "Choose a folder for the printer's PDFs.", directory: true)
            }
        } footer: {
            Text(
                full && machine.config.printer == nil
                    ? "The USB keyboard has the only free port. Turn it off to connect a printer."
                    : "Every print becomes a PDF in the folder. This needs Ghostscript on the Mac; without it, the printer saves PostScript files."
                        + (ports == 1 ? " The board has one free port, for a keyboard or a printer." : ""))
        }
    }

    // A printer that only the file knows stays available.
    private var printers: [String] {
        let ids = catalog.printers.map(\.id)
        return ids + [machine.config.printer?.id].compactMap { $0 }.filter { !ids.contains($0) }
    }

    private var power: some View {
        Section {
            Picker("Battery", selection: batteryKind) {
                Text("Mirror this Mac's battery").tag(0)
                Text("No battery").tag(1)
                Text("Fixed level").tag(2)
            }
            .pickerStyle(.radioGroup)
            if case .fixed(let percent, let ac) = machine.config.hardware.board.battery {
                LabeledContent("Level") {
                    HStack {
                        Slider(
                            value: Binding(
                                get: { Double(percent) },
                                set: { machine.config.hardware.board.battery = .fixed(percent: Int($0), ac: ac) }),
                            in: 0...100, step: 5)
                        Text("\(percent)%").monospacedDigit().frame(width: 44, alignment: .trailing)
                    }
                }
                Toggle(
                    "On AC power",
                    isOn: Binding(get: { ac }, set: { machine.config.hardware.board.battery = .fixed(percent: percent, ac: $0) }))
            }
        }
    }

    private func image(_ bay: String, _ type: DriveKind) -> Binding<String?> {
        Binding(get: { machine.config.image(bay) }, set: { machine.config.setImage(bay, type, $0) })
    }

    private func drive(_ bay: String, _ type: DriveKind) -> Binding<Bool> {
        Binding(
            get: { machine.config.hardware.drives[bay] != nil },
            set: { machine.config.hardware.drives[bay] = $0 ? Drive(type: type) : nil })
    }

    private static let bootOrders = [
        ["primary-master", "secondary-master", "floppy-a"], ["secondary-master", "primary-master", "floppy-a"],
        ["floppy-a", "primary-master", "secondary-master"],
    ]

    private var drives: some View {
        Group {
            Section("Hard disks") {
                DiskField(title: "Primary", path: image("primary-master", .disk), machineID: machine.id)
                DiskField(title: "Secondary", path: image("primary-slave", .disk), machineID: machine.id)
            }
            Section {
                Toggle("CD-ROM drive", isOn: drive("secondary-master", .cdrom))
                if machine.config.hardware.drives["secondary-master"] != nil {
                    FileField(
                        title: "CD", path: image("secondary-master", .cdrom), placeholder: "Empty", kinds: FileKind.cdImage,
                        message: "Choose a CD image.")
                }
            } footer: {
                Text("Starting from a saved state uses the disk saved with it, so these disks stay as they were.")
            }
            if board?.drives.contains("floppy-a") != false {
                Section {
                    ForEach([("floppy-a", "A:"), ("floppy-b", "B:")], id: \.0) { bay, letter in
                        let fixed = bay == "floppy-a" && board?.hasFixedFloppy == true
                        if !fixed { Toggle("Floppy drive \(letter)", isOn: drive(bay, .floppy)) }
                        if fixed || machine.config.hardware.drives[bay] != nil {
                            FileField(
                                title: "Floppy disk \(letter)", path: image(bay, .floppy), placeholder: "Empty",
                                kinds: FileKind.floppyImage, message: "Choose a floppy disk image.")
                        }
                    }
                } footer: {
                    Text("Raw images from 160 KB to 2.88 MB. A saved state keeps the drive, not the disk in it.")
                }
            }
            if has("boot") {
                Section {
                    Picker("Boot from", selection: Binding(
                        get: { machine.config.hardware.board.boot?.order },
                        set: { setBoot(order: $0, menu: machine.config.hardware.board.boot?.menu) })
                    ) {
                        Text("BIOS default").tag([String]?.none)
                        ForEach(bootOrders, id: \.self) { Text(bootName($0)).tag([String]?.some($0)) }
                    }
                    Toggle("Offer the boot menu", isOn: Binding(
                        get: { machine.config.hardware.board.boot?.menu == true },
                        set: { setBoot(order: machine.config.hardware.board.boot?.order, menu: $0 ? true : nil) }))
                } footer: {
                    Text("The boot menu waits three seconds for Esc before the machine boots.")
                }
            }
        }
    }

    // An order that only the file can hold stays available.
    private var bootOrders: [[String]] {
        let own = machine.config.hardware.board.boot?.order
        return Self.bootOrders + [own].compactMap { $0 }.filter { !Self.bootOrders.contains($0) }
    }

    private func bootName(_ order: [String]) -> String {
        switch Self.bootOrders.firstIndex(of: order) {
        case 0: "Hard disk first"
        case 1: "CD-ROM first"
        case 2: "Floppy first"
        default: order.map { bay in catalog.drives.first { $0.id == bay }?.name ?? bay }.joined(separator: ", ")
        }
    }

    private func setBoot(order: [String]?, menu: Bool?) {
        machine.config.hardware.board.boot = order == nil && menu == nil ? nil : BootConfig(order: order, menu: menu)
    }

    private var advanced: some View {
        Section {
            LabeledContent("Extra arguments") {
                TextField("Extra arguments", text: $extraArgs, prompt: Text("--vnc 5900"))
                    .labelsHidden()
                    .font(.body.monospaced())
            }
            ForEach(problems, id: \.self) { problem in
                Label(problem, systemImage: "exclamationmark.triangle.fill")
                    .foregroundStyle(.orange)
            }
        } footer: {
            Text("Extra arguments go to pcslop as they are. Relative paths start in the machine's folder.")
        }
    }

    private var batteryKind: Binding<Int> {
        Binding(
            get: {
                switch machine.config.hardware.board.battery {
                case .host: 0
                case nil, .some(.none): 1
                case .fixed: 2
                }
            },
            set: { kind in
                switch kind {
                case 0: machine.config.hardware.board.battery = .host
                case 1: machine.config.hardware.board.battery = BatteryMode.none
                default: machine.config.hardware.board.battery = .fixed(percent: 80, ac: false)
                }
            })
    }
}

struct MemoryField: View {
    @Binding var mib: Int

    var body: some View {
        LabeledContent("Memory") {
            HStack(alignment: .firstTextBaseline, spacing: 10) {
                VStack(spacing: 2) {
                    Slider(
                        value: Binding(
                            get: { Double(MemorySize.nearestStep(to: mib)) },
                            set: { mib = MemorySize.steps[Int($0.rounded())] }),
                        in: 0...Double(MemorySize.steps.count - 1), step: 1
                    )
                    HStack {
                        Text(MachineConfig.memory(MemorySize.range.lowerBound))
                        Spacer()
                        Text(MachineConfig.memory(MemorySize.range.upperBound))
                    }
                    .font(.caption)
                    .foregroundStyle(.tertiary)
                }
                .frame(minWidth: 200)
                TextField(
                    "MB", value: Binding(get: { mib }, set: { mib = MemorySize.clamped($0) }), format: .number
                )
                .labelsHidden()
                .multilineTextAlignment(.trailing)
                .monospacedDigit()
                .frame(width: 64)
                Text("MB").foregroundStyle(.secondary)
            }
        }
    }
}

struct DiskField: View {
    let title: String
    @Binding var path: String?
    let machineID: Machine.ID
    @Environment(Library.self) private var library
    @State private var error: String?

    var body: some View {
        FileField(title: title, path: $path, message: "Choose a raw or VHD disk image.", detail: fileSize(path))
            .contextMenu {
                Menu("New Blank Disk") { sizes }
            }
        if path?.isEmpty ?? true {
            LabeledContent("") {
                Menu("New Blank Disk…") { sizes }
                    .fixedSize()
            }
            .alert(
                "Cannot make the disk image",
                isPresented: Binding(get: { error != nil }, set: { if !$0 { error = nil } })
            ) {
                Button("OK") {}
            } message: {
                Text(error ?? "")
            }
        }
    }

    @ViewBuilder private var sizes: some View {
        ForEach([2, 4, 8, 16, 32, 64] as [UInt64], id: \.self) { gib in
            Button("\(gib) GB") { makeDisk(gib: gib) }
        }
    }

    private func makeDisk(gib: UInt64) {
        do {
            path = try library.store.createDisk(for: machineID, mebibytes: gib * 1024).path
        } catch {
            self.error = error.localizedDescription
        }
    }
}

private struct ClearNVRAMButton: View {
    let machineID: Machine.ID
    @Environment(Library.self) private var library
    @Environment(Sessions.self) private var sessions
    @State private var asking = false
    @State private var isEmpty = false
    @State private var error: String?

    var body: some View {
        LabeledContent("NVRAM") {
            Button(isEmpty ? "Empty" : "Clear…", role: .destructive) { asking = true }
                .disabled(isEmpty || sessions.isRunning(machineID))
        }
        .onAppear { isEmpty = !library.store.hasNVRAM(machineID) }
        .alert("Clear the NVRAM?", isPresented: $asking) {
            Button("Clear", role: .destructive, action: clear)
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("This erases the BIOS settings and any BIOS update made in the guest. It happens right away, even if you cancel the other changes.")
        }
        .alert(
            "Cannot clear the NVRAM",
            isPresented: Binding(get: { error != nil }, set: { if !$0 { error = nil } })
        ) {
            Button("OK") {}
        } message: {
            Text(error ?? "")
        }
    }

    private func clear() {
        do {
            try library.store.clearNVRAM(of: machineID)
            isEmpty = true
        } catch {
            self.error = error.localizedDescription
        }
    }
}

struct OSPicker: View {
    @Binding var selection: OSKind

    var body: some View {
        LazyVGrid(columns: Array(repeating: GridItem(.fixed(78), spacing: 6), count: 5), spacing: 6) {
            ForEach(OSKind.all, id: \.self) { os in
                Button {
                    selection = os
                } label: {
                    VStack(spacing: 5) {
                        OSIcon(os: os, size: 34)
                        Text(os.label)
                            .font(.caption)
                            .lineLimit(1)
                            .minimumScaleFactor(0.8)
                    }
                    .frame(width: 74, height: 64)
                    .background(
                        selection == os ? Color.accentColor.opacity(0.18) : .clear,
                        in: .rect(cornerRadius: 10, style: .continuous)
                    )
                    .overlay {
                        RoundedRectangle(cornerRadius: 10, style: .continuous)
                            .strokeBorder(selection == os ? Color.accentColor : .clear, lineWidth: 1.5)
                    }
                    .contentShape(.rect(cornerRadius: 10))
                }
                .buttonStyle(.plain)
                .accessibilityAddTraits(selection == os ? .isSelected : [])
            }
        }
    }
}
