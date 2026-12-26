import Foundation

public enum MemorySize {
    // The PCI hole starts at 3.5 GiB; 3 GiB leaves room for the Radeon's aperture.
    public static let range = 32...3072

    public static let steps = [32, 48, 64, 96, 128, 192, 256, 384, 512, 768, 1024, 1536, 2048, 3072]

    public static func nearestStep(to mib: Int) -> Int {
        steps.indices.min { abs(steps[$0] - mib) < abs(steps[$1] - mib) } ?? 0
    }

    public static func clamped(_ mib: Int) -> Int {
        min(max(mib, range.lowerBound), range.upperBound)
    }
}
