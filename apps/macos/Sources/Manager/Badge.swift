import AppKit
import ManagerCore
import SwiftUI

extension OSKind {
    // Systems without a logo file, drawn with a symbol instead. A logo with the same name wins.
    private static let symbols = [("DOS", "apple.terminal"), ("Mac OS X", "apple.logo"), ("Other", "pc")]

    // Every logo in the Logos folder, then the symbol-only systems, with Other last.
    @MainActor static var all: [OSKind] {
        let logos = Logos.names
        return (logos + symbols.map(\.0).filter { !logos.contains($0) }).map(OSKind.init)
    }

    var symbol: String {
        Self.symbols.first { $0.0 == name }?.1 ?? "pc"
    }

    @MainActor var logo: NSImage? { Logos.image(name) }

    @MainActor var tint: Color {
        if let color = Logos.tint(name) { return color }
        return name == "Other" ? .indigo : .gray
    }
}

@MainActor
enum Logos {
    private static var cache: [String: NSImage] = [:]
    private static var tints: [String: Color] = [:]

    // SwiftPM puts resources in a bundle next to the executable; bundle-app copies it into Resources.
    private static let folder: URL? = {
        let name = "pcslop-manager_Manager.bundle"
        let places = [
            Bundle.main.resourceURL, Bundle.main.bundleURL, Bundle.main.executableURL?.deletingLastPathComponent(),
        ]
        return places.compactMap { $0?.appendingPathComponent(name) }
            .flatMap { [Bundle(url: $0)?.resourceURL, $0].compactMap { $0?.appendingPathComponent("Logos") } }
            .first { FileManager.default.fileExists(atPath: $0.path) }
    }()

    static let names: [String] = {
        guard let folder, let files = try? FileManager.default.contentsOfDirectory(atPath: folder.path) else {
            return []
        }
        return files.filter { $0.hasSuffix(".png") }.map { String($0.dropLast(4)) }
            .sorted { $0.localizedStandardCompare($1) == .orderedAscending }
    }()

    static func image(_ name: String) -> NSImage? {
        if let hit = cache[name] { return hit }
        guard let url = folder?.appendingPathComponent("\(name).png"), let image = NSImage(contentsOf: url) else {
            return nil
        }
        cache[name] = image
        return image
    }

    // The average colour of the logo's opaque pixels, for the screen behind it.
    static func tint(_ name: String) -> Color? {
        if let hit = tints[name] { return hit }
        guard let cg = image(name)?.cgImage(forProposedRect: nil, context: nil, hints: nil) else { return nil }
        let side = 16
        var pixels = [UInt8](repeating: 0, count: side * side * 4)
        guard
            let context = CGContext(
                data: &pixels, width: side, height: side, bitsPerComponent: 8, bytesPerRow: side * 4,
                space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)
        else { return nil }
        context.draw(cg, in: CGRect(x: 0, y: 0, width: side, height: side))
        var sum = (r: 0.0, g: 0.0, b: 0.0, a: 0.0)
        for i in stride(from: 0, to: pixels.count, by: 4) {
            sum.r += Double(pixels[i])
            sum.g += Double(pixels[i + 1])
            sum.b += Double(pixels[i + 2])
            sum.a += Double(pixels[i + 3])
        }
        guard sum.a > 0 else { return nil }
        let color = Color(red: sum.r / sum.a, green: sum.g / sum.a, blue: sum.b / sum.a)
        tints[name] = color
        return color
    }
}

struct StateBadge: View {
    let running: Bool
    let paused: Bool

    var body: some View {
        if running {
            Label(paused ? "Paused" : "Running", systemImage: paused ? "pause.fill" : "play.fill")
                .font(.caption.weight(.semibold))
                .padding(.horizontal, 8)
                .padding(.vertical, 3)
                .glassEffect(.regular.tint((paused ? Color.yellow : Color.green).opacity(0.5)), in: .capsule)
        }
    }
}

// A 4:3 screen: the machine's last screenshot, or its OS symbol.
struct MachineScreen: View {
    let os: OSKind
    let image: URL
    var width: CGFloat
    @Environment(Library.self) private var library

    var body: some View {
        let _ = library.thumbnailVersion
        let picture = ThumbnailCache.image(image)
        Group {
            if let picture {
                Image(nsImage: picture)
                    .resizable()
                    .interpolation(.high)
            } else {
                ZStack {
                    Rectangle().fill(os.tint.gradient.opacity(0.25))
                    Image(systemName: os.symbol)
                        .font(.system(size: width * 0.22, weight: .light))
                        .foregroundStyle(.secondary)
                }
            }
        }
        .frame(width: width, height: width / screenAspect(picture))
        .clipShape(.rect(cornerRadius: max(6, width * 0.05), style: .continuous))
        .accessibilityHidden(true)
    }
}

@MainActor
enum ThumbnailCache {
    private static var cache: [URL: (date: Date, image: NSImage)] = [:]

    static func image(_ url: URL) -> NSImage? {
        guard let attrs = try? FileManager.default.attributesOfItem(atPath: url.path),
            let date = attrs[.modificationDate] as? Date
        else {
            cache[url] = nil
            return nil
        }
        if let hit = cache[url], hit.date == date { return hit.image }
        guard let image = NSImage(contentsOf: url), image.isValid else { return cache[url]?.image }
        cache[url] = (date, image)
        return image
    }
}

struct OSIcon: View {
    let os: OSKind
    var size: CGFloat = 36

    var body: some View {
        Group {
            if let logo = os.logo {
                Image(nsImage: logo)
                    .resizable()
                    .interpolation(.high)
                    .aspectRatio(contentMode: .fit)
                    .padding(size * 0.04)
                    .shadow(color: .black.opacity(0.2), radius: size * 0.04, y: size * 0.02)
            } else {
                Image(systemName: os.symbol)
                    .font(.system(size: size * 0.48, weight: .medium))
                    .foregroundStyle(.white)
                    .frame(width: size, height: size)
                    .background(os.tint.gradient, in: .rect(cornerRadius: size * 0.26, style: .continuous))
            }
        }
        .frame(width: size, height: size)
        .accessibilityLabel(os.label)
    }
}

enum IDEController {
    static func name(_ id: String?) -> String {
        id == "ich7" ? "Intel ICH7" : "Intel PIIX3"
    }
}

extension String {
    var firstUppercased: String { prefix(1).uppercased() + dropFirst() }
}

extension MachineConfig {
    @MainActor var summary: String {
        let board = Hardware.shared.catalog.board(hardware.board.model)?.name.firstUppercased ?? hardware.board.model
        let voodoo = slot(of: CardID.voodoo2) == nil ? nil : "Voodoo 2"
        return [board, displayName, voodoo, Self.memory(ramMiB)].compactMap { $0 }.joined(separator: " · ")
    }

    @MainActor private var displayName: String {
        Hardware.shared.catalog.cardName(displayCard).replacingOccurrences(of: "ATI ", with: "")
    }

    @MainActor var shortSummary: String {
        [displayDraws3D ? displayName : "VGA", Self.memory(ramMiB)].joined(separator: " · ")
    }

    var memorySummary: String {
        let total = Self.memory(ramMiB)
        return hardware.memory.count < 2 ? total : "\(total) (\(hardware.memory.map(String.init).joined(separator: " + ")) MB)"
    }

    var networkSummary: String {
        guard !networkSlots.isEmpty else { return "Off" }
        return networkSlots.compactMap { hardware.slots[$0] }.map { card in
            let model = [CardID.rtl8139: "RTL8139", CardID.ne2k: "NE2000", CardID.yukon2: "Yukon 88E8053", CardID.nvnet: "nForce"][card.card] ?? card.card
            guard let network = card.network else { return "\(model), not connected" }
            switch network.kind {
            case .user:
                return ([model, "user mode"] + (network.forward.isEmpty ? [] : [network.forward.joined(separator: ", ")])).joined(separator: ", ")
            case .hub:
                return "\(model), hub \(network.group)"
            }
        }.joined(separator: "; ")
    }

    var serialSummary: String? {
        let ports = hardware.serial.sorted { $0.key < $1.key }.compactMap { id, port -> String? in
            switch port.kind {
            case .none: nil
            case .stderr: "\(id.uppercased()) to the output"
            case .file: "\(id.uppercased()) to \(fileName(port.target) ?? "nowhere")"
            case .tcp: "\(id.uppercased()) to \(port.target)"
            }
        }
        return ports.isEmpty ? nil : ports.joined(separator: "; ")
    }

    func soundSummary(_ board: HardwareCatalog.Board?, _ catalog: HardwareCatalog) -> String {
        let first = hardware.slots["sound"].map { catalog.cardName($0.card) } ?? (board?.ownSound == true ? "On the board" : nil)
        let live = slot(of: CardID.sblive).map { _ in catalog.cardName(CardID.sblive) }
        let cards = [first, live].compactMap { $0 }
        let name = cards.isEmpty ? "PC speaker only" : cards.joined(separator: " and ")
        return host.audio == .silent ? "\(name), silent" : name
    }

    var macHardwareSummary: String? {
        let parts = [
            hardware.board.hpet == true ? "HPET" : nil, hardware.board.smc == true ? "Apple SMC" : nil,
            usbKeyboard ? "USB keyboard" : nil,
        ].compactMap { $0 }
        return parts.isEmpty ? nil : parts.joined(separator: ", ")
    }

    func printerSummary(_ catalog: HardwareCatalog) -> String? {
        printer.map { "\(catalog.printerName($0.id)) to \(fileName($0.folder) ?? "nowhere")" }
    }

    static func memory(_ mib: Int) -> String {
        mib >= 1024 && mib % 512 == 0
            ? "\((Double(mib) / 1024).formatted()) GB" : "\(mib) MB"
    }
}

func fileName(_ path: String?) -> String? {
    guard let path, !path.isEmpty else { return nil }
    return URL(fileURLWithPath: path).lastPathComponent
}

func fileSize(_ path: String?) -> String? {
    guard let path, !path.isEmpty,
        let size = (try? FileManager.default.attributesOfItem(atPath: path))?[.size] as? NSNumber
    else { return nil }
    return ByteCountFormatter.string(fromByteCount: size.int64Value, countStyle: .file)
}

// The guest's own screen shape once there is a screenshot, 4:3 until then.
func screenAspect(_ picture: NSImage?) -> CGFloat {
    guard let size = picture?.size, size.width > 0, size.height > 0 else { return 4 / 3 }
    return size.width / size.height
}
