import Foundation

/// A machine's disks, NVRAM and settings, kept while it was off.
public struct MachineSnapshot: Sendable, Hashable, Identifiable {
    public var folder: URL
    public var name: String
    public var date: Date

    public var id: URL { folder }
    public var thumbnail: URL { folder.appendingPathComponent(MachineStore.thumbnailFile) }
}

private struct SnapshotFile: Codable {
    var name: String
    var date: Date
    var machine: Machine
    // The files in the snapshot's folder, by drive bay.
    var disks: [String: String]
}

extension MachineStore {
    static let snapshotFile = "snapshot.json"
    static let nvramFolder = "nvram"

    public func snapshots(of id: Machine.ID) -> [MachineSnapshot] {
        let dirs = (try? FileManager.default.contentsOfDirectory(at: snapshotsFolder(of: id), includingPropertiesForKeys: nil)) ?? []
        return dirs.compactMap { dir in
            guard let kept = try? readSnapshot(in: dir) else { return nil }
            return MachineSnapshot(folder: dir, name: kept.name, date: kept.date)
        }
        .sorted { $0.date > $1.date }
    }

    /// Call it only while the machine is off.
    @discardableResult
    public func takeSnapshot(of machine: Machine, named name: String, date: Date = .now) throws -> MachineSnapshot {
        let fm = FileManager.default
        let dir = unusedFolder(in: snapshotsFolder(of: machine.id), date: date)
        try fm.createDirectory(at: dir, withIntermediateDirectories: true)
        do {
            var disks: [String: String] = [:]
            for (bay, image) in machine.hardDisks {
                let file = [bay, image.pathExtension].filter { !$0.isEmpty }.joined(separator: ".")
                try DiskImage.clone(image, to: dir.appendingPathComponent(file))
                disks[bay] = file
            }
            if hasNVRAM(machine.id) {
                try fm.copyItem(at: nvram(of: machine.id), to: dir.appendingPathComponent(Self.nvramFolder))
            }
            try? fm.copyItem(at: thumbnail(of: machine.id), to: dir.appendingPathComponent(Self.thumbnailFile))
            // Written last, so a folder without it is an unfinished snapshot.
            let kept = SnapshotFile(name: name, date: date, machine: relative(machine, to: folder(of: machine.id)), disks: disks)
            try Self.encoder.encode(kept).write(to: dir.appendingPathComponent(Self.snapshotFile), options: .atomic)
        } catch {
            try? fm.removeItem(at: dir)
            throw error
        }
        return MachineSnapshot(folder: dir, name: name, date: date)
    }

    /// Puts the disks, NVRAM and settings back and returns the machine with them. It keeps its name and notes.
    /// Call it only while the machine is off.
    public func restore(_ snapshot: MachineSnapshot, to current: Machine) throws -> Machine {
        let fm = FileManager.default
        let dir = folder(of: current.id)
        let kept = try readSnapshot(in: snapshot.folder)
        var machine = absolute(kept.machine, in: dir)
        machine.id = current.id
        machine.name = current.name
        machine.notes = current.notes
        machine.created = current.created

        // Everything is copied before anything is replaced, so running out of space changes nothing.
        var staged: [(from: URL, to: URL)] = []
        defer { for file in staged { try? fm.removeItem(at: file.from) } }
        func stage(_ file: URL, for target: URL) throws {
            let copy = target.deletingLastPathComponent().appendingPathComponent(".restoring-\(UUID().uuidString)")
            staged.append((copy, target))
            try DiskImage.clone(file, to: copy)
        }
        let images = machine.hardDisks
        for (bay, file) in kept.disks {
            guard let image = images[bay] else { continue }
            try stage(snapshot.folder.appendingPathComponent(file), for: image.resolvingSymlinksInPath())
        }
        let savedNVRAM = snapshot.folder.appendingPathComponent(Self.nvramFolder)
        let newNVRAM = dir.appendingPathComponent(".restoring-nvram-\(UUID().uuidString)", isDirectory: true)
        let hasSavedNVRAM = fm.fileExists(atPath: savedNVRAM.path)
        defer { try? fm.removeItem(at: newNVRAM) }
        if hasSavedNVRAM { try fm.copyItem(at: savedNVRAM, to: newNVRAM) }

        for (from, to) in staged where rename(from.path, to.path) != 0 {
            throw CocoaError(.fileWriteUnknown, userInfo: [NSFilePathErrorKey: to.path])
        }
        try save(machine)
        try clearNVRAM(of: machine.id)
        if hasSavedNVRAM { try fm.moveItem(at: newNVRAM, to: nvram(of: machine.id)) }
        return machine
    }

    public func deleteSnapshot(_ snapshot: MachineSnapshot) throws {
        try FileManager.default.removeItem(at: snapshot.folder)
    }

    /// A new machine with its own copies of the hard disks and NVRAM. Call it only while the machine is off.
    public func duplicate(_ machine: Machine, named name: String) throws -> Machine {
        let fm = FileManager.default
        var copy = machine
        copy.id = UUID()
        copy.name = name
        copy.created = .now
        // Two cards with one address cannot talk to each other.
        for (slot, card) in copy.config.hardware.slots where card.mac?.nonBlank != nil || card.network?.kind == .hub {
            let bytes = (0..<3).map { _ in String(format: "%02x", UInt8.random(in: 0...255)) }
            copy.config.hardware.slots[slot]?.mac = (["52:54:00"] + bytes).joined(separator: ":")
        }
        let (old, new) = (folder(of: machine.id), folder(of: copy.id))
        try fm.createDirectory(at: new, withIntermediateDirectories: true)
        do {
            let hardDisks = Set(machine.hardDisks.values.map(\.path))
            var made: [String: String] = [:]
            for path in machine.config.hardware.drives.values.compactMap(\.image?.nonBlank) where made[path] == nil {
                guard hardDisks.contains(path) || path.hasPrefix(old.path + "/") else { continue }
                let target = unusedFile(named: URL(fileURLWithPath: path).lastPathComponent, in: new)
                try DiskImage.clone(URL(fileURLWithPath: path), to: target)
                made[path] = target.path
            }
            copy.mapPaths { path in
                made[path] ?? (path.hasPrefix(old.path + "/") ? new.path + path.dropFirst(old.path.count) : path)
            }
            if hasNVRAM(machine.id) { try fm.copyItem(at: nvram(of: machine.id), to: nvram(of: copy.id)) }
            try? fm.copyItem(at: thumbnail(of: machine.id), to: thumbnail(of: copy.id))
            try save(copy)
        } catch {
            try? fm.removeItem(at: new)
            throw error
        }
        return copy
    }

    private func snapshotsFolder(of id: Machine.ID) -> URL {
        folder(of: id).appendingPathComponent("snapshots", isDirectory: true)
    }

    private func readSnapshot(in dir: URL) throws -> SnapshotFile {
        try Self.decoder.decode(SnapshotFile.self, from: Data(contentsOf: dir.appendingPathComponent(Self.snapshotFile)))
    }

    private func unusedFile(named name: String, in dir: URL) -> URL {
        let base = URL(fileURLWithPath: name)
        var url = dir.appendingPathComponent(name)
        var n = 2
        while FileManager.default.fileExists(atPath: url.path) {
            let file = "\(base.deletingPathExtension().lastPathComponent)-\(n)"
            url = dir.appendingPathComponent(base.pathExtension.isEmpty ? file : "\(file).\(base.pathExtension)")
            n += 1
        }
        return url
    }
}

extension Machine {
    var hardDisks: [String: URL] {
        config.hardware.drives.compactMapValues { drive in
            drive.type == .disk ? drive.image?.nonBlank.map { URL(fileURLWithPath: $0) } : nil
        }
    }
}
