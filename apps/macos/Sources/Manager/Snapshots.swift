import AppKit
import ManagerCore
import SwiftUI

struct Snapshots: View {
    let machine: Machine
    @Environment(Library.self) private var library
    @Environment(Sessions.self) private var sessions
    @State private var naming = false
    @State private var name = ""
    @State private var restoring: MachineSnapshot?

    var body: some View {
        let snapshots = library.snapshots[machine.id] ?? []
        let idle = sessions.isIdle(machine.id)
        DetailSection("Snapshots") {
            HStack {
                if let work = sessions.reserved[machine.id] {
                    ProgressView().controlSize(.small)
                    Text(work).foregroundStyle(.secondary)
                } else {
                    Text("Keep the disks and settings of a machine that is off, to go back to them later.")
                        .foregroundStyle(.secondary)
                }
                Spacer()
                Button("Take Snapshot…", systemImage: "camera") {
                    name = ""
                    naming = true
                }
                .disabled(!idle)
                .help(idle ? "Keep the machine as it is now" : "Shut the machine off first")
            }
            ForEach(snapshots) { snapshot in
                HStack(spacing: 10) {
                    MachineScreen(os: machine.os, image: snapshot.thumbnail, width: 64)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(snapshot.name)
                            .font(.callout.weight(.medium))
                            .lineLimit(1)
                        Text(snapshot.date, format: .dateTime.year().month().day().hour().minute())
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button("Restore…", systemImage: "clock.arrow.circlepath") { restoring = snapshot }
                        .disabled(!idle)
                        .help("Put the machine back as it was")
                    Button("Delete…", systemImage: "trash") { confirmDelete(snapshot) }
                        .disabled(sessions.reserved[machine.id] != nil)
                        .help("Delete this snapshot")
                }
                .labelStyle(.iconOnly)
                .buttonStyle(.borderless)
                .contextMenu {
                    Button("Show in Finder", systemImage: "folder") {
                        NSWorkspace.shared.activateFileViewerSelecting([snapshot.folder])
                    }
                }
            }
        }
        .alert("Take a snapshot of \(machine.name)", isPresented: $naming) {
            TextField("Name", text: $name)
            Button("Take Snapshot") { Task { await take(named: name) } }
                .keyboardShortcut(.defaultAction)
            Button("Cancel", role: .cancel) {}
        }
        .alert(
            "Restore \(restoring?.name ?? "")?",
            isPresented: Binding(get: { restoring != nil }, set: { if !$0 { restoring = nil } }),
            presenting: restoring
        ) { snapshot in
            Button("Take Snapshot and Restore") {
                Task {
                    guard await take(named: "Before restoring \(snapshot.name)") else { return }
                    await library.restore(snapshot, to: machine, sessions: sessions)
                }
            }
            Button("Restore", role: .destructive) {
                Task { await library.restore(snapshot, to: machine, sessions: sessions) }
            }
            Button("Cancel", role: .cancel) {}
        } message: { _ in
            Text("This replaces the machine's hard disks, BIOS settings and hardware settings. Changes made since are lost unless you take a snapshot first.")
        }
    }

    @discardableResult
    private func take(named name: String) async -> Bool {
        let name = name.trimmingCharacters(in: .whitespaces)
        let count = library.snapshots[machine.id]?.count ?? 0
        return await library.takeSnapshot(of: machine, named: name.isEmpty ? "Snapshot \(count + 1)" : name, sessions: sessions)
    }

    private func confirmDelete(_ snapshot: MachineSnapshot) {
        let alert = NSAlert()
        alert.messageText = "Delete \(snapshot.name)?"
        alert.informativeText = "The machine itself stays as it is."
        alert.alertStyle = .warning
        alert.addButton(withTitle: "Delete")
        alert.addButton(withTitle: "Cancel")
        alert.buttons.first?.hasDestructiveAction = true
        if alert.runModal() == .alertFirstButtonReturn { library.delete(snapshot, of: machine.id) }
    }
}
