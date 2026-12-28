import AppKit
import ManagerCore
import SwiftUI

struct MachineDetail: View {
    let machine: Machine
    @Environment(Library.self) private var library
    @Environment(Sessions.self) private var sessions
    @Environment(EditorRequest.self) private var editor
    @State private var showsOutput = false

    private var session: MachineSession? { sessions.session(for: machine.id) }
    private var running: Bool { session?.isRunning ?? false }
    private var store: MachineStore { library.store }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 22) {
                ScreenPreview(machine: machine, running: running, paused: session?.isPaused ?? false, start: start)
                if let session, running {
                    RunningControls(machine: machine, session: session)
                }
                problems
                details
                Snapshots(machine: machine)
                SavedStates(machine: machine)
                if !machine.notes.isEmpty {
                    DetailSection("Notes") {
                        Text(machine.notes).textSelection(.enabled)
                    }
                }
                if let session {
                    output(session)
                }
            }
            .padding(24)
            .frame(maxWidth: 760)
            .frame(maxWidth: .infinity)
        }
        .toolbar { toolbar }
        .onAppear { library.refreshStates(of: machine.id) }
        .animation(.spring(duration: 0.35), value: running)
    }

    @ToolbarContentBuilder private var toolbar: some ToolbarContent {
        if let session, running {
            ToolbarItemGroup(placement: .primaryAction) {
                let idle = session.busy == nil
                Button(session.isPaused ? "Resume" : "Pause", systemImage: session.isPaused ? "play" : "pause") {
                    Task { await session.setPaused(!session.isPaused) }
                }
                .disabled(!idle)
                .help(session.isPaused ? "Resume the machine" : "Pause the machine")
                Button("Power Button", systemImage: "power") { Task { await session.perform("power") } }
                    .disabled(!idle)
                    .help("Press the power button")
                Button("Ctrl+Alt+Delete", systemImage: "command") {
                    Task { await session.perform("key ctrl+alt+delete") }
                }
                .disabled(!idle)
                .help("Send Ctrl+Alt+Delete")
            }
            ToolbarSpacer(.fixed, placement: .primaryAction)
            ToolbarItemGroup(placement: .primaryAction) {
                let idle = session.busy == nil
                Button("Save State", systemImage: "square.and.arrow.down") {
                    Task {
                        if await session.saveState(into: store.newStateFolder(of: machine.id)) {
                            library.refreshStates(of: machine.id)
                            library.thumbnailsChanged()
                        }
                    }
                }
                .disabled(!idle)
                .help("Save the machine's state")
                Menu("More", systemImage: "ellipsis") {
                    Group {
                        Button("Change CD…", systemImage: "opticaldisc") {
                            if let iso = FilePicker.open(kinds: FileKind.cdImage) {
                                Task { await session.changeCD(iso.path) }
                            }
                        }
                        Button("Eject CD", systemImage: "eject") { Task { await session.changeCD(nil) } }
                            .disabled(session.cdrom == nil)
                        if machine.config.hasFloppyA(on: Hardware.shared.catalog.board(machine.config.hardware.board.model)) {
                            Button("Change Floppy…", systemImage: "square.and.arrow.down.on.square") {
                                if let image = FilePicker.open(kinds: FileKind.floppyImage) {
                                    Task { await session.changeFloppy(image.path) }
                                }
                            }
                            Button("Eject Floppy", systemImage: "eject") { Task { await session.changeFloppy(nil) } }
                                .disabled(session.floppy == nil)
                        }
                        Button("Release Mouse", systemImage: "cursorarrow") {
                            Task { await session.perform("capture off") }
                        }
                    }
                    .disabled(!idle)
                    Divider()
                    Button("Force Quit", systemImage: "xmark.octagon", role: .destructive) { session.forceQuit() }
                }
                .help("More actions")
            }
        } else {
            ToolbarItemGroup(placement: .primaryAction) {
                Button("Delete", systemImage: "trash") { confirmDelete(machine, library: library) }
                    .disabled(!sessions.isIdle(machine.id))
                    .help("Delete this machine")
                Button("Duplicate", systemImage: "plus.square.on.square") { Task { await library.duplicate(machine, sessions: sessions) } }
                    .disabled(!sessions.isIdle(machine.id))
                    .help("Make a copy of this machine with its own disks")
                Button("Show in Finder", systemImage: "folder") {
                    NSWorkspace.shared.activateFileViewerSelecting([store.folder(of: machine.id)])
                }
                .help("Show the machine's folder in Finder")
            }
        }
        ToolbarSpacer(.fixed, placement: .primaryAction)
        ToolbarItemGroup(placement: .primaryAction) {
            if running {
                Button("Stop", systemImage: "stop.fill") {
                    session?.stop(thumbnail: store.thumbnail(of: machine.id))
                }
                .disabled(session?.busy == "Stopping")
                .help("Take a screenshot and shut the machine off")
            } else {
                Button("Start", systemImage: "play.fill", action: start)
                    .help("Start the machine")
            }
            Button("Settings", systemImage: "slider.horizontal.3") { editor.edit(machine) }
                .help(running ? "Edit the machine; changes apply on the next start" : "Edit the machine")
        }
    }

    @ViewBuilder private var problems: some View {
        let problems = machine.config.problems(on: Hardware.shared.mac)
        if !problems.isEmpty {
            DetailSection("Needs Attention") {
                ForEach(problems, id: \.self) { problem in
                    Label(problem, systemImage: "exclamationmark.triangle.fill")
                        .foregroundStyle(.orange)
                }
                Button("Open Settings…") { editor.edit(machine) }
            }
        }
    }

    private var details: some View {
        let c = machine.config
        let h = c.hardware
        let catalog = Hardware.shared.catalog
        let board = catalog.board(h.board.model)
        return DetailSection("Hardware") {
            VStack(spacing: 0) {
                InfoRow("cpu", "Board", board?.name.firstUppercased ?? h.board.model)
                InfoRow("cpu", "Processor", (c.cpuCount > 1 ? "\(c.cpuCount) × " : "") + catalog.cpuName(h.cpu?.model ?? board?.cpus.first ?? ""))
                if board?.options.contains("ide") ?? true {
                    InfoRow("internaldrive", "IDE controller", IDEController.name(h.board.ide))
                }
                InfoRow("memorychip", "Memory", c.memorySummary)
                InfoRow(
                    "display", "Display",
                    catalog.cardName(c.displayCard) + (c.displayDraws3D ? ", \(c.host.renderer == .cpu ? "CPU" : "Metal") 3D" : ""))
                InfoRow("internaldrive", "Primary disk", diskText(c.image("primary-master")))
                if let second = c.image("primary-slave") { InfoRow("internaldrive", "Secondary disk", diskText(second)) }
                if h.drives["secondary-master"] != nil {
                    InfoRow("opticaldisc", "CD-ROM", fileName(session?.cdrom ?? c.image("secondary-master")) ?? "Empty")
                }
                if c.hasFloppyA(on: board) {
                    InfoRow("square.and.arrow.down.on.square", "Floppy", fileName(session?.floppy ?? c.image("floppy-a")) ?? "Empty")
                }
                if h.drives["floppy-b"] != nil {
                    InfoRow("square.and.arrow.down.on.square", "Floppy B:", fileName(c.image("floppy-b")) ?? "Empty")
                }
                InfoRow("network", "Network", c.networkSummary)
                if let serial = c.serialSummary {
                    InfoRow("cable.connector", "Serial", serial)
                }
                if let printer = c.printerSummary(catalog) {
                    InfoRow("printer", "Printer", printer)
                }
                if let mac = c.macHardwareSummary {
                    InfoRow("apple.logo", "Mac hardware", mac)
                }
                InfoRow("speaker.wave.2", "Sound", c.soundSummary(board, catalog), last: true)
            }
        }
    }

    private func diskText(_ path: String?) -> String {
        guard let name = fileName(path) else { return "None" }
        return fileSize(path).map { "\(name), \($0)" } ?? "\(name) (missing)"
    }

    private func output(_ session: MachineSession) -> some View {
        DisclosureGroup(isExpanded: $showsOutput) {
            LogPane(session: session)
                .frame(height: 240)
                .clipShape(.rect(cornerRadius: 12, style: .continuous))
                .padding(.top, 8)
        } label: {
            Text("Output").font(.headline)
        }
        .padding(.leading, 4)
    }

    private func start() {
        sessions.start(machine, settings: launchSettings(), store: store)
    }
}

struct ScreenPreview: View {
    let machine: Machine
    let running: Bool
    let paused: Bool
    let start: () -> Void
    @Environment(Library.self) private var library
    @State private var hovering = false

    var body: some View {
        let _ = library.thumbnailVersion
        let picture = ThumbnailCache.image(library.store.thumbnail(of: machine.id))
        ZStack {
            if let picture {
                Image(nsImage: picture)
                    .resizable()
                    .interpolation(.high)
            } else {
                Rectangle().fill(machine.os.tint.gradient.opacity(0.22))
                OSIcon(os: machine.os, size: 44)
                    .padding(16)
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            }
            if !running {
                Button(action: start) {
                    Image(systemName: "play.fill")
                        .font(.system(size: 30, weight: .semibold))
                        .offset(x: 2)
                        .frame(width: 76, height: 76)
                        .contentShape(.circle)
                }
                .buttonStyle(.plain)
                .glassEffect(.regular.interactive(), in: .circle)
                .scaleEffect(hovering ? 1.08 : 1)
                .help("Start \(machine.name)")
                .accessibilityLabel("Start")
            }
        }
        .aspectRatio(screenAspect(picture), contentMode: .fit)
        .frame(maxWidth: 560, maxHeight: 420)
        .clipShape(.rect(cornerRadius: 16, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: 16, style: .continuous)
                .strokeBorder(.separator.opacity(0.6), lineWidth: 0.5)
        }
        .overlay(alignment: .topTrailing) {
            StateBadge(running: running, paused: paused).padding(12)
        }
        .shadow(color: .black.opacity(0.2), radius: 18, y: 8)
        .frame(maxWidth: .infinity)
        .onHover { hovering = $0 }
        .animation(.spring(duration: 0.25), value: hovering)
    }
}

struct InfoRow: View {
    let symbol: String
    let label: String
    let value: String
    var last = false

    init(_ symbol: String, _ label: String, _ value: String, last: Bool = false) {
        self.symbol = symbol
        self.label = label
        self.value = value
        self.last = last
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 10) {
                Image(systemName: symbol)
                    .foregroundStyle(.secondary)
                    .frame(width: 22)
                Text(label)
                    .fontWeight(.medium)
                Spacer(minLength: 16)
                Text(value)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .textSelection(.enabled)
            }
            .padding(.vertical, 8)
            if !last { Divider().padding(.leading, 32) }
        }
    }
}
