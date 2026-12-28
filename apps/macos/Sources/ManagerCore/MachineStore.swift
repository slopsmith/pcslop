import Foundation

public struct SavedState: Sendable, Hashable, Identifiable {
    public var folder: URL
    public var date: Date

    public var id: URL { folder }
    public var name: String { folder.lastPathComponent }
    public var thumbnail: URL { folder.appendingPathComponent(MachineStore.thumbnailFile) }
}

public struct MachineStore: Sendable {
    public let root: URL
    static let machineFile = "machine.json"
    public static let thumbnailFile = "thumbnail.png"
    static let stateFile = "state.bin"

    public init(root: URL) {
        self.root = root
    }

    public static var standard: MachineStore {
        MachineStore(root: Paths.supportFolder.appendingPathComponent("machines", isDirectory: true))
    }

    public func folder(of id: Machine.ID) -> URL {
        root.appendingPathComponent(id.uuidString, isDirectory: true)
    }

    // Deleting the machine deletes its folder, and the disks made for it with it.
    public func createDisk(for id: Machine.ID, mebibytes: UInt64) throws -> URL {
        let dir = folder(of: id)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        var url = dir.appendingPathComponent("disk.img")
        var n = 2
        while FileManager.default.fileExists(atPath: url.path) {
            url = dir.appendingPathComponent("disk-\(n).img")
            n += 1
        }
        try DiskImage.createBlank(at: url, mebibytes: mebibytes)
        return url
    }

    public func thumbnail(of id: Machine.ID) -> URL {
        folder(of: id).appendingPathComponent(Self.thumbnailFile)
    }

    public func statesFolder(of id: Machine.ID) -> URL {
        folder(of: id).appendingPathComponent("states", isDirectory: true)
    }

    public func file(of id: Machine.ID) -> URL {
        folder(of: id).appendingPathComponent(Self.machineFile)
    }

    public func loadAll() -> [Machine] {
        load().machines
    }

    // Converts machine files of older versions on the way, keeping each original next to the new file.
    public func load() -> (machines: [Machine], problems: [String]) {
        let fm = FileManager.default
        // Listing URLs would resolve symbolic links, and paths in the machines would no longer match `folder(of:)`.
        let dirs = ((try? fm.contentsOfDirectory(atPath: root.path)) ?? []).map { root.appendingPathComponent($0, isDirectory: true) }
        var machines: [Machine] = []
        var problems: [String] = []
        for dir in dirs {
            let file = dir.appendingPathComponent(Self.machineFile)
            guard let data = try? Data(contentsOf: file) else { continue }
            do {
                machines.append(try read(data, in: dir))
            } catch let error as MachineFileError {
                problems.append("\(file.path) \(error.message)")
            } catch {
                problems.append("\(file.path) cannot be read: \(error)")
            }
        }
        return (machines.sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }, problems)
    }

    private func read(_ data: Data, in dir: URL) throws -> Machine {
        struct Version: Decodable { var version: Int? }
        switch try Self.decoder.decode(Version.self, from: data).version {
        case Machine.fileVersion:
            return absolute(try Self.decoder.decode(Machine.self, from: data), in: dir)
        case nil:
            let machine = try Self.decoder.decode(MachineV1.self, from: data).machine
            try backUp(data, in: dir)
            try write(machine, in: dir)
            return machine
        case let version?:
            throw MachineFileError(message: "has version \(version), from a newer pcslop.")
        }
    }

    private func backUp(_ data: Data, in dir: URL) throws {
        var url = dir.appendingPathComponent("machine.v1.json")
        var n = 2
        while let kept = try? Data(contentsOf: url) {
            if kept == data { return }
            url = dir.appendingPathComponent("machine.v1-\(n).json")
            n += 1
        }
        try data.write(to: url, options: .withoutOverwriting)
    }

    // Another board cannot use what the last one kept in its CMOS and flash chip.
    public func save(_ machine: Machine) throws {
        let dir = folder(of: machine.id)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let last = (try? Data(contentsOf: file(of: machine.id))).flatMap { try? read($0, in: dir) }
        try write(machine, in: dir)
        if let last, last.config.hardware.board.model != machine.config.hardware.board.model {
            try clearNVRAM(of: machine.id)
        }
    }

    // pcslop keeps the files here, see docs/machine-format.md.
    func nvram(of id: Machine.ID) -> URL {
        folder(of: id).appendingPathComponent(Self.nvramFolder, isDirectory: true)
    }

    public func hasNVRAM(_ id: Machine.ID) -> Bool {
        FileManager.default.fileExists(atPath: nvram(of: id).path)
    }

    public func clearNVRAM(of id: Machine.ID) throws {
        guard hasNVRAM(id) else { return }
        try FileManager.default.removeItem(at: nvram(of: id))
    }

    private func write(_ machine: Machine, in dir: URL) throws {
        try Self.encoder.encode(relative(machine, to: dir)).write(to: dir.appendingPathComponent(Self.machineFile), options: .atomic)
    }

    func relative(_ machine: Machine, to dir: URL) -> Machine {
        var machine = machine
        let inside = dir.path + "/"
        machine.mapPaths { $0.hasPrefix(inside) ? String($0.dropFirst(inside.count)) : $0 }
        return machine
    }

    func absolute(_ machine: Machine, in dir: URL) -> Machine {
        var machine = machine
        machine.mapPaths { $0.hasPrefix("/") ? $0 : dir.appendingPathComponent($0).path }
        return machine
    }

    public func delete(_ id: Machine.ID) throws {
        let dir = folder(of: id)
        guard FileManager.default.fileExists(atPath: dir.path) else { return }
        try FileManager.default.removeItem(at: dir)
    }

    // pcslop writes state.bin last, so a folder without it is an unfinished or failed save.
    public func states(of id: Machine.ID) -> [SavedState] {
        let fm = FileManager.default
        let keys: [URLResourceKey] = [.contentModificationDateKey]
        guard let dirs = try? fm.contentsOfDirectory(at: statesFolder(of: id), includingPropertiesForKeys: keys) else {
            return []
        }
        return dirs.compactMap { dir in
            let file = dir.appendingPathComponent(Self.stateFile)
            guard let attrs = try? fm.attributesOfItem(atPath: file.path) else { return nil }
            return SavedState(folder: dir, date: attrs[.modificationDate] as? Date ?? .distantPast)
        }
        .sorted { $0.date > $1.date }
    }

    public func deleteState(_ state: SavedState) throws {
        try FileManager.default.removeItem(at: state.folder)
    }

    public func newStateFolder(of id: Machine.ID, date: Date = .now) -> URL {
        unusedFolder(in: statesFolder(of: id), date: date)
    }

    func unusedFolder(in parent: URL, date: Date) -> URL {
        let base = Self.stateName.string(from: date)
        var name = base
        var n = 2
        while FileManager.default.fileExists(atPath: parent.appendingPathComponent(name).path) {
            name = "\(base) \(n)"
            n += 1
        }
        return parent.appendingPathComponent(name, isDirectory: true)
    }

    private static let stateName: DateFormatter = {
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.dateFormat = "yyyy-MM-dd HH.mm.ss"
        return f
    }()

    static var encoder: JSONEncoder {
        let e = JSONEncoder()
        e.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
        e.dateEncodingStrategy = .iso8601
        return e
    }

    static var decoder: JSONDecoder {
        let d = JSONDecoder()
        d.dateDecodingStrategy = .iso8601
        return d
    }
}

struct MachineFileError: Error {
    var message: String
}

extension Machine {
    mutating func mapPaths(_ change: (String) -> String) {
        for bay in config.hardware.drives.keys {
            if let image = config.hardware.drives[bay]?.image { config.hardware.drives[bay]?.image = change(image) }
        }
        if let printer = config.printer, !printer.folder.isEmpty { config.printer?.folder = change(printer.folder) }
    }
}

public enum Paths {
    // pcslop always looks here.
    public static var romFolder: URL { supportFolder.appendingPathComponent("roms", isDirectory: true) }

    public static var supportFolder: URL {
        FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Library/Application Support/pcslop", isDirectory: true)
    }
}
