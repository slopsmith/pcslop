import Foundation

public enum DiskImage {
    // APFS keeps the file sparse, so a new image takes no space until the guest writes to it.
    public static func createBlank(at url: URL, mebibytes: UInt64) throws {
        guard mebibytes > 0 else { throw CocoaError(.fileWriteInvalidFileName) }
        guard FileManager.default.createFile(atPath: url.path, contents: nil) else {
            throw CocoaError(.fileWriteNoPermission)
        }
        let handle = try FileHandle(forWritingTo: url)
        defer { try? handle.close() }
        try handle.truncate(atOffset: mebibytes << 20)
    }

    /// Copies an image. On the same APFS volume the copy is instant and shares its space until one of the two changes.
    static func clone(_ image: URL, to copy: URL) throws {
        let source = image.resolvingSymlinksInPath()
        // Without a common volume it copies the data, and leaves the holes out if the file system can.
        if copyfile(source.path, copy.path, nil, copyfile_flags_t(COPYFILE_CLONE | COPYFILE_DATA_SPARSE)) == 0 { return }
        throw CocoaError(errno == ENOENT ? .fileReadNoSuchFile : errno == ENOSPC ? .fileWriteOutOfSpace : .fileWriteUnknown,
            userInfo: [NSFilePathErrorKey: image.path, NSUnderlyingErrorKey: POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)])
    }
}
