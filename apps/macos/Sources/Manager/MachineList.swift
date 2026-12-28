import AppKit
import ManagerCore
import SwiftUI

struct MachineList: View {
    @Binding var selection: Machine.ID?
    @Environment(Library.self) private var library
    @Environment(Sessions.self) private var sessions
    @Environment(EditorRequest.self) private var editor
    @State private var folderName = ""

    var body: some View {
        SidebarOutline(
            selection: $selection, library: library, sessions: sessions, editor: editor,
            onOpen: { id in
                guard let machine = library.machine(id), !sessions.isRunning(id) else { return }
                sessions.start(machine, settings: launchSettings(), store: library.store)
            },
            onNewFolder: {
                library.updateLayout { editor.renamingFolder = $0.addFolder(named: "New Folder", containing: []) }
            }
        )
        .overlay {
            if library.layout.items.isEmpty {
                VStack(spacing: 6) {
                    Text("No Machines").font(.headline)
                    Text("Make one with the + button.")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
                .multilineTextAlignment(.center)
                .padding()
            }
        }
        .alert("Rename Folder", isPresented: renaming) {
            TextField("Name", text: $folderName)
            Button("Rename") {
                let name = folderName.trimmingCharacters(in: .whitespaces)
                if let id = editor.renamingFolder, !name.isEmpty {
                    library.updateLayout { $0.renameFolder(id, to: name) }
                }
            }
            .keyboardShortcut(.defaultAction)
            Button("Cancel", role: .cancel) {}
        }
        .onChange(of: editor.renamingFolder) { _, id in
            folderName = id.flatMap { library.layout.folder($0)?.name } ?? ""
        }
    }

    private var renaming: Binding<Bool> {
        Binding(get: { editor.renamingFolder != nil }, set: { if !$0 { editor.renamingFolder = nil } })
    }
}

struct FolderRow: View {
    let folder: SidebarFolder

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: "folder")
                .font(.system(size: 17))
                .foregroundStyle(.tint)
                .frame(width: 22)
            Text(folder.name)
                .lineLimit(1)
            Spacer(minLength: 4)
            Text(folder.machines.count, format: .number)
                .font(.callout)
                .foregroundStyle(.secondary)
                .monospacedDigit()
        }
        .frame(minHeight: 27)
        .accessibilityElement(children: .combine)
    }
}

struct MachineRow: View {
    let machine: Machine
    @Environment(Library.self) private var library
    @Environment(Sessions.self) private var sessions

    private var session: MachineSession? { sessions.session(for: machine.id) }
    private var running: Bool { session?.isRunning ?? false }

    var body: some View {
        HStack(spacing: 12) {
            OSIcon(os: machine.os, size: 38)
                .overlay(alignment: .bottomTrailing) {
                    if running {
                        Circle()
                            .fill(session?.isPaused == true ? Color.yellow : Color.green)
                            .frame(width: 11, height: 11)
                            .overlay { Circle().strokeBorder(.background, lineWidth: 2) }
                            .offset(x: 3, y: 3)
                            .transition(.scale.combined(with: .opacity))
                    }
                }
            VStack(alignment: .leading, spacing: 2) {
                Text(machine.name)
                    .font(.body.weight(.semibold))
                    .lineLimit(1)
                Text(running ? (session?.isPaused == true ? "Paused" : "Running") : machine.config.shortSummary)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.tail)
            }
            Spacer(minLength: 4)
            Button(running ? "Stop" : "Start", systemImage: running ? "stop.fill" : "play.fill", action: toggle)
                .labelStyle(.iconOnly)
                .buttonStyle(.glass)
                .buttonBorderShape(.circle)
                .controlSize(.large)
                .help(running ? "Shut \(machine.name) off" : "Start \(machine.name)")
                .contentTransition(.symbolEffect(.replace))
        }
        .padding(.vertical, 6)
        .animation(.spring(duration: 0.3), value: running)
        .accessibilityElement(children: .combine)
        .accessibilityAction(named: running ? "Stop" : "Start", toggle)
    }

    private func toggle() {
        if running {
            session?.stop(thumbnail: library.store.thumbnail(of: machine.id))
        } else {
            sessions.start(machine, settings: launchSettings(), store: library.store)
        }
    }
}

struct MachineMenu: View {
    let machine: Machine
    @Environment(Library.self) private var library
    @Environment(Sessions.self) private var sessions
    @Environment(EditorRequest.self) private var editor

    var body: some View {
        if sessions.isRunning(machine.id) {
            Button("Stop", systemImage: "stop.fill") {
                sessions.session(for: machine.id)?.stop(thumbnail: library.store.thumbnail(of: machine.id))
            }
        } else {
            Button("Start", systemImage: "play.fill") {
                sessions.start(machine, settings: launchSettings(), store: library.store)
            }
        }
        Divider()
        Button("Edit…", systemImage: "slider.horizontal.3") { editor.edit(machine) }
        Button("Duplicate", systemImage: "plus.square.on.square") { Task { await library.duplicate(machine, sessions: sessions) } }
            .disabled(!sessions.isIdle(machine.id))
        moveMenu
        Button("Show in Finder", systemImage: "folder") {
            NSWorkspace.shared.activateFileViewerSelecting([library.store.folder(of: machine.id)])
        }
        Divider()
        Button("Delete…", systemImage: "trash", role: .destructive) { confirmDelete(machine, library: library) }
            .disabled(!sessions.isIdle(machine.id))
    }

    private var moveMenu: some View {
        let place = library.layout.place(of: machine.id)
        return Menu("Move To", systemImage: "folder") {
            ForEach(library.layout.folders) { folder in
                Button(folder.name) {
                    library.updateLayout { $0.insert([machine.id], into: .folder(folder.id), at: .max) }
                }
                .disabled(place == .folder(folder.id))
            }
            if case .folder(let id) = place {
                Button("Out of the Folder") {
                    library.updateLayout { layout in
                        let after = (layout.items.firstIndex { $0.id == id } ?? layout.items.count - 1) + 1
                        layout.insert([machine.id], into: .top, at: after)
                    }
                }
            }
            Divider()
            Button("New Folder…") {
                library.updateLayout { editor.renamingFolder = $0.addFolder(named: "New Folder", containing: [machine.id]) }
            }
        }
    }
}

@MainActor
func confirmDelete(_ machine: Machine, library: Library) {
    let alert = NSAlert()
    alert.messageText = "Delete \(machine.name)?"
    alert.informativeText =
        "This deletes its settings, screenshot, save states, snapshots and any disk made for it in its folder. Disk and CD images chosen from elsewhere stay where they are."
    alert.alertStyle = .warning
    alert.addButton(withTitle: "Delete")
    alert.addButton(withTitle: "Cancel")
    alert.buttons.first?.hasDestructiveAction = true
    if alert.runModal() == .alertFirstButtonReturn { library.delete(machine.id) }
}
