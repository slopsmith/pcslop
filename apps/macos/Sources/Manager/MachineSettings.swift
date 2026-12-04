import AppKit
import ManagerCore
import SwiftUI

enum SettingsPage: String, CaseIterable, Identifiable {
    case information, system, display, network, serial, sound, input, power, drives, advanced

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
        case .power: "battery.75percent"
        case .drives: "internaldrive"
        case .advanced: "wrench.and.screwdriver"
        }
    }
}

struct MachineSettings: View {
    @State var machine: Machine
    let save: (Machine) -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var page: SettingsPage? = ManagerApp.argument("--page").flatMap(SettingsPage.init) ?? .information
    @State private var forwards: [String]
    @AppStorage(Defaults.radeonROM) private var radeonROM = ""
    @AppStorage(Defaults.smcKey) private var smcKey = ""

    init(machine: Machine, save: @escaping (Machine) -> Void) {
        var machine = machine
        let ports = machine.config.serialPorts.prefix(SerialPort.maxCount)
        machine.config.serialPorts = ports + Array(repeating: SerialPort(), count: SerialPort.maxCount - ports.count)
        _machine = State(initialValue: machine)
        _forwards = State(initialValue: machine.config.networkCards.map { $0.hostForwards.joined(separator: " ") })
        self.save = save
    }

    private var problems: [String] {
        machine.config.problems(radeonROM: radeonROM.isEmpty ? nil : radeonROM, smcKey: smcKey.isEmpty ? nil : smcKey)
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
    }

    private var sidebar: some View {
        List(selection: $page) {
            Section {
                row(.information)
                row(.system)
            }
            Section("Devices") {
                row(.display)
                row(.network)
                row(.serial)
                row(.sound)
                row(.input)
                row(.power)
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
            Button("Cancel", role: .cancel) { dismiss() }
                .keyboardShortcut(.cancelAction)
            Button("Save") {
                var result = machine
                result.name = result.name.trimmingCharacters(in: .whitespaces)
                for (n, text) in forwards.enumerated() where n < result.config.networkCards.count {
                    result.config.networkCards[n].hostForwards = text.split(whereSeparator: { $0 == " " || $0 == "," }).map(String.init)
                }
                if let last = result.config.serialPorts.lastIndex(where: { $0.kind != .none }) {
                    result.config.serialPorts = Array(result.config.serialPorts[...last])
                } else {
                    result.config.serialPorts = []
                }
                save(result)
                dismiss()
            }
            .buttonStyle(.glassProminent)
            .keyboardShortcut(.defaultAction)
            .disabled(machine.name.trimmingCharacters(in: .whitespaces).isEmpty)
        }
        .padding(14)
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

    private var rtcBaseEnabled: Binding<Bool> {
        Binding(
            get: { machine.config.rtcBase != nil },
            set: { machine.config.rtcBase = $0 ? (machine.config.rtcBase ?? Date()) : nil })
    }

    private var system: some View {
        Group {
            Section {
                Picker("Processor", selection: $machine.config.cpu) {
                    ForEach(CPUModel.allCases, id: \.self) { Text($0.name).tag($0) }
                }
            } footer: {
                Text("Mac OS X needs the Core 2 Duo: it uses PAE, SSE3 and SSSE3.")
            }
            Section {
                Picker("IDE controller", selection: $machine.config.ide) {
                    ForEach(IDEController.allCases, id: \.self) { Text($0.name).tag($0) }
                }
            } footer: {
                Text("Mac OS X uses DMA only on the ICH7; on the PIIX3 its disk access is very slow.")
            }
            Section {
                Picker("Board", selection: boardBinding) {
                    Text("Intel 440FX").tag(Board.fx)
                    Text("Intel 440BX with AGP").tag(Board.bx)
                }
                .pickerStyle(.radioGroup)
                .disabled(machine.config.gpu == .radeon)
            } footer: {
                if machine.config.gpu == .radeon {
                    Text("The Radeon 9700 Pro sits on the 440BX's AGP bus, so the board follows the display.")
                }
            }
            Section {
                MemoryField(mib: $machine.config.ramMiB)
            } footer: {
                Text("Windows XP runs well with 512 MB. More than 3 GB does not fit below the PCI hole.")
            }
            Section {
                Toggle("Start the clock at a fixed date", isOn: rtcBaseEnabled)
                if let base = machine.config.rtcBase {
                    DatePicker(
                        "Date", selection: Binding(get: { base }, set: { machine.config.rtcBase = $0 }),
                        in: Date(timeIntervalSince1970: -2_208_988_800)...)
                }
            } footer: {
                Text("The clock starts there on every boot and runs on, for betas that expire on a fixed date. Turn off the guest's internet time sync too.")
            }
            Section("Mac hardware") {
                Toggle("HPET", isOn: $machine.config.hpet)
                Toggle("Apple SMC", isOn: $machine.config.smc)
                if machine.config.smc, smcKey.count != MachineConfig.smcKeyLength {
                    SettingsLink { Text("Enter the SMC's OSK in Settings…") }
                }
            }
            Section {
                Toggle("Run guest code with the JIT", isOn: $machine.config.jit)
            } footer: {
                Text("Without the JIT, pcslop interprets every instruction: much slower, but useful when chasing a bug.")
            }
        }
    }

    private var display: some View {
        Group {
            Section {
                Picker("Graphics card", selection: $machine.config.gpu) {
                    Text("Standard VGA").tag(GPU.stdvga)
                    Text("ATI Radeon 9700 Pro, with 3D").tag(GPU.radeon)
                        .disabled(radeonROM.isEmpty && machine.config.gpu != .radeon)
                }
                .pickerStyle(.radioGroup)
            } footer: {
                if radeonROM.isEmpty {
                    VStack(alignment: .leading, spacing: 6) {
                        Text("The Radeon 9700 Pro needs a copy of a real 9700 Pro's video BIOS. Choose one in Settings to use it.")
                        SettingsLink { Text("Open Settings…") }
                    }
                }
            }
            if machine.config.gpu == .radeon {
                Section {
                    Picker("3D rendering", selection: $machine.config.renderer) {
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

    private var network: some View {
        Group {
            ForEach(machine.config.networkCards.indices, id: \.self) { n in
                networkCard(n)
            }
            Section {
                Button("Add Network Card", systemImage: "plus") {
                    var card = NetworkCard()
                    if !machine.config.networkCards.isEmpty { card.kind = .hub }
                    machine.config.networkCards.append(card)
                    forwards.append("")
                }
                .disabled(machine.config.networkCards.count >= NetworkCard.maxCount)
            } footer: {
                Text(
                    machine.config.networkCards.isEmpty
                        ? "The machine has no network card."
                        : "User mode reaches the internet through this Mac. A hub joins every machine, here or elsewhere on this network, that uses the same group, as an Ethernet hub would; give each one its own MAC address. QEMU's -nic socket,mcast= joins it too."
                )
            }
        }
    }

    private func networkCard(_ n: Int) -> some View {
        let card = $machine.config.networkCards[n]
        return Section {
            Picker("Model", selection: card.model) {
                ForEach(NICModel.allCases, id: \.self) { Text($0.name).tag($0) }
            }
            Picker("Connected to", selection: card.kind) {
                Text("User-mode network").tag(NetworkKind.user)
                Text("Hub shared with other machines").tag(NetworkKind.hub)
            }
            switch card.wrappedValue.kind {
            case .user:
                LabeledContent("Port forwards") {
                    TextField("Port forwards", text: $forwards[n], prompt: Text("tcp::2222-:22"))
                        .labelsHidden()
                        .font(.body.monospaced())
                }
            case .hub:
                LabeledContent("Group") {
                    TextField("Group", text: card.group, prompt: Text(NetworkCard.defaultGroup))
                        .labelsHidden()
                        .font(.body.monospaced())
                }
                LabeledContent("Interface address") {
                    TextField("Interface address", text: card.localAddress, prompt: Text("Automatic"))
                        .labelsHidden()
                        .font(.body.monospaced())
                }
            }
            LabeledContent("MAC address") {
                TextField("MAC address", text: card.mac, prompt: Text(defaultMAC(n)))
                    .labelsHidden()
                    .font(.body.monospaced())
            }
        } header: {
            HStack {
                Text("Network card \(n + 1)")
                Spacer()
                Button("Remove", role: .destructive) {
                    machine.config.networkCards.remove(at: n)
                    forwards.remove(at: n)
                }
                .buttonStyle(.borderless)
                .font(.callout)
            }
        } footer: {
            if card.wrappedValue.kind == .user {
                Text("Port forwards are separated by spaces, as [tcp|udp]:[HOSTADDR]:HOSTPORT-[GUESTADDR]:GUESTPORT.")
            }
        }
    }

    private func defaultMAC(_ n: Int) -> String {
        String(format: "52:54:00:12:34:%02x", 0x56 + n)
    }

    private var serial: some View {
        Section {
            ForEach(0..<SerialPort.maxCount, id: \.self) { n in
                serialPort(n)
            }
        } footer: {
            Text(
                "A log file records what the guest sends; relative paths start in the machine's folder. A TCP client connects to HOST:PORT, and connects again whenever the line drops. COM1 is always there; COM2 to COM4 appear up to the last port in use."
            )
        }
    }

    private func serialPort(_ n: Int) -> some View {
        let port = $machine.config.serialPorts[n]
        return LabeledContent("COM\(n + 1)") {
            HStack {
                Picker("COM\(n + 1)", selection: port.kind) {
                    Text("Not connected").tag(SerialKind.none)
                    Text("Log file").tag(SerialKind.file)
                    Text("TCP client").tag(SerialKind.tcp)
                }
                .labelsHidden()
                .fixedSize()
                if port.wrappedValue.kind != .none {
                    TextField(
                        "Target", text: port.target,
                        prompt: Text(port.wrappedValue.kind == .file ? "com\(n + 1).log" : "127.0.0.1:5300")
                    )
                    .labelsHidden()
                    .font(.body.monospaced())
                }
            }
        }
    }

    private var sound: some View {
        Section {
            Toggle("Sound card", isOn: $machine.config.audio)
            Picker("Model", selection: $machine.config.sound) {
                ForEach(SoundCard.allCases, id: \.self) { Text($0.name).tag($0) }
            }
            .disabled(!machine.config.audio)
            Picker("AC'97 controller", selection: $machine.config.ac97) {
                ForEach(AC97Controller.allCases, id: \.self) { Text($0.name).tag($0) }
            }
            .disabled(!machine.config.audio || machine.config.sound != .ac97)
        } footer: {
            Text("Plays through this Mac's default output. HD Audio is an ICH7 controller with the SigmaTel codec of the first Intel Macs, for guests without AC'97 drivers. Mac OS X's AC'97 driver needs the ICH2.")
        }
    }

    private var input: some View {
        Section {
            Picker("Capture the mouse", selection: $machine.config.captureMouse) {
                Text("Only with Control-Option-G").tag(CaptureMode.key)
                Text("On a click in the window").tag(CaptureMode.click)
                Text("On a click, until the guest's tablet driver loads").tag(CaptureMode.auto)
            }
            .pickerStyle(.radioGroup)
            Toggle("USB keyboard", isOn: $machine.config.usbKeyboard)
        } footer: {
            Text("With a USB tablet driver, Windows follows the Mac's pointer without capturing it. Keys go to the USB keyboard while the guest uses it, and to the PS/2 keyboard otherwise; Mac OS X has no PS/2 driver.")
        }
    }

    private var power: some View {
        Section {
            Picker("Battery", selection: batteryKind) {
                Text("Mirror this Mac's battery").tag(0)
                Text("No battery").tag(1)
                Text("Fixed level").tag(2)
            }
            .pickerStyle(.radioGroup)
            if case .fixed(let percent, let ac) = machine.config.battery {
                LabeledContent("Level") {
                    HStack {
                        Slider(
                            value: Binding(
                                get: { Double(percent) },
                                set: { machine.config.battery = .fixed(percent: Int($0), ac: ac) }),
                            in: 0...100, step: 5)
                        Text("\(percent)%").monospacedDigit().frame(width: 44, alignment: .trailing)
                    }
                }
                Toggle(
                    "On AC power",
                    isOn: Binding(get: { ac }, set: { machine.config.battery = .fixed(percent: percent, ac: $0) }))
            }
        }
    }

    private var drives: some View {
        Group {
            Section("Hard disks") {
                DiskField(title: "Primary", path: $machine.config.hda, machineID: machine.id)
                DiskField(title: "Secondary", path: $machine.config.hdb, machineID: machine.id)
            }
            Section {
                FileField(
                    title: "CD-ROM", path: $machine.config.cdrom, placeholder: "Empty", kinds: FileKind.cdImage,
                    message: "Choose a CD image.")
            } footer: {
                Text("Starting from a saved state uses the disk saved with it, so these disks stay as they were.")
            }
            Section {
                Toggle("Floppy drive A:", isOn: $machine.config.floppyDrive)
                if machine.config.floppyDrive {
                    FileField(
                        title: "Floppy disk", path: $machine.config.fda, placeholder: "Empty",
                        kinds: FileKind.floppyImage, message: "Choose a floppy disk image.")
                }
                Toggle("Floppy drive B:", isOn: $machine.config.floppyDriveB)
                if machine.config.floppyDriveB {
                    FileField(
                        title: "Floppy disk B:", path: $machine.config.fdb, placeholder: "Empty",
                        kinds: FileKind.floppyImage, message: "Choose a floppy disk image.")
                }
            } footer: {
                Text("Raw images from 160 KB to 2.88 MB. A saved state keeps the drive, not the disk in it.")
            }
            Section {
                Picker("Boot from", selection: $machine.config.bootOrder) {
                    Text("BIOS default").tag(BootOrder.firmware)
                    Text("Hard disk first").tag(BootOrder.hardDisk)
                    Text("CD-ROM first").tag(BootOrder.cdrom)
                    Text("Floppy first").tag(BootOrder.floppy)
                }
                Toggle("Offer the boot menu", isOn: $machine.config.bootMenu)
            } footer: {
                Text("The boot menu waits three seconds for Esc before the machine boots.")
            }
        }
    }

    private var advanced: some View {
        Section {
            LabeledContent("Extra arguments") {
                TextField("Extra arguments", text: $machine.config.extraArgs, prompt: Text("--serial com1.log"))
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

    private var boardBinding: Binding<Board> {
        Binding(
            get: { machine.config.gpu == .radeon ? .bx : machine.config.board },
            set: { machine.config.board = $0 })
    }

    private var batteryKind: Binding<Int> {
        Binding(
            get: {
                switch machine.config.battery {
                case .host: 0
                case .none: 1
                case .fixed: 2
                }
            },
            set: { kind in
                switch kind {
                case 0: machine.config.battery = .host
                case 1: machine.config.battery = .none
                default: machine.config.battery = .fixed(percent: 80, ac: false)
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
        FileField(title: title, path: $path, message: "Choose a raw disk image.", detail: fileSize(path))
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
