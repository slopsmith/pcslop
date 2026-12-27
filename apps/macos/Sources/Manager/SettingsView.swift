import AppKit
import ManagerCore
import SwiftUI

struct SettingsView: View {
    @AppStorage(Defaults.radeonROM) private var radeonROM = ""
    @AppStorage(Defaults.smcKey) private var smcKey = ""
    @AppStorage(Defaults.binary) private var binary = ""
    @AppStorage(Defaults.bios) private var bios = ""
    @AppStorage(Defaults.vgaBIOS) private var vgaBIOS = ""
    @AppStorage(Defaults.checkForUpdates) private var checkForUpdates = true

    var body: some View {
        Form {
            Section {
                LabeledContent("ROM folder") {
                    HStack {
                        Button("Show in Finder") { showROMFolder() }
                        Button("Look Again") { Hardware.shared.refresh() }
                    }
                }
                ForEach(Hardware.shared.catalog.boards.filter(\.ownBIOS)) { board in
                    FirmwareRow(name: "\(board.name) BIOS", found: board.hasBIOS)
                }
                ForEach(Hardware.shared.catalog.cards.filter { $0.hasBIOS != nil }) { card in
                    FirmwareRow(name: "\(card.name) video BIOS", found: Hardware.shared.mac.hasVideoBIOS(for: card.id))
                }
                if !radeonROM.isEmpty {
                    FileField(
                        title: "Video BIOS from a file", path: $radeonROM.optional, placeholder: "None",
                        message: "Choose a ROM image of a Radeon 9700 Pro's video BIOS.", detail: fileSize(radeonROM))
                }
                Link("Get the ROMs", destination: URL(string: "https://github.com/slopsmith/pcslop-roms")!)
            } header: {
                Text("Firmware")
            } footer: {
                Text(
                    "Real boards and the Radeons run their makers' own firmware. pcslop finds it in the ROM folder by its contents, so names and subfolders don't matter."
                )
            }
            Section {
                LabeledContent("OSK") {
                    SecureField("OSK", text: $smcKey, prompt: Text("64 characters"))
                        .labelsHidden()
                        .font(.body.monospaced())
                }
                if !smcKey.isEmpty, smcKey.count != MachineConfig.smcKeyLength {
                    Label(
                        "The OSK has \(MachineConfig.smcKeyLength) characters, not \(smcKey.count).",
                        systemImage: "exclamationmark.triangle.fill"
                    )
                    .foregroundStyle(.orange)
                }
            } header: {
                Text("Apple SMC")
            } footer: {
                Text(
                    "Machines with an Apple SMC hand Mac OS X this key, which Dont Steal Mac OS X needs to run Apple's protected programs. pcslop can't include it; it comes from a real Mac's SMC."
                )
            }
            Section {
                ComponentField(
                    title: "Emulator", override: $binary, builtIn: BinaryLocator.pcslop(),
                    message: "Choose a pcslop binary signed with the Hypervisor entitlement.")
                ComponentField(
                    title: "BIOS", override: $bios, builtIn: BinaryLocator.bios(),
                    message: "Choose a SeaBIOS bios.bin.")
                ComponentField(
                    title: "VGA BIOS", override: $vgaBIOS, builtIn: BinaryLocator.vgaBIOS(),
                    message: "Choose a SeaVGABIOS vgabios.bin.")
            } header: {
                Text("Components")
            } footer: {
                Text("pcslop comes with its emulator and SeaBIOS. Choose other files only to try a build of your own.")
            }
            Section {
                Toggle("Check for updates when pcslop starts", isOn: $checkForUpdates)
            } footer: {
                Text("Compares this build with the newest nightly on GitHub. Local builds never check.")
            }
        }
        .formStyle(.grouped)
        .frame(width: 560)
        .fixedSize(horizontal: false, vertical: true)
        .onAppear { Hardware.shared.refresh() }
        .onChange(of: binary) { Hardware.shared.refresh() }
    }
}

private struct FirmwareRow: View {
    let name: String
    let found: Bool

    var body: some View {
        LabeledContent(name) {
            Label(found ? "Found" : "Missing", systemImage: found ? "checkmark.circle.fill" : "xmark.circle")
                .foregroundStyle(found ? .green : .secondary)
        }
    }
}

@MainActor
private func showROMFolder() {
    try? FileManager.default.createDirectory(at: Paths.romFolder, withIntermediateDirectories: true)
    NSWorkspace.shared.open(Paths.romFolder)
}

private struct ComponentField: View {
    let title: String
    @Binding var override: String
    let builtIn: URL?
    let message: String

    var body: some View {
        LabeledContent(title) {
            HStack {
                Text(shown)
                    .foregroundStyle(override.isEmpty ? .secondary : .primary)
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .help(override.isEmpty ? builtIn?.path ?? "" : override)
                Spacer(minLength: 0)
                if !override.isEmpty {
                    Button("Use Built-In") { override = "" }
                }
                Button("Choose…") {
                    if let url = FilePicker.open(kinds: [], message: message) { override = url.path }
                }
            }
        }
    }

    private var shown: String {
        if !override.isEmpty { return URL(fileURLWithPath: override).lastPathComponent }
        guard let builtIn else { return "Missing" }
        return builtIn.path.contains(".app/Contents/") ? "Built in" : "\(builtIn.lastPathComponent), from a development build"
    }
}
