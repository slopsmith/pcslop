import Foundation
import Testing

@testable import ManagerCore

struct MemorySizeTests {
    @Test func stepsGrowAndStayInsideTheRange() {
        #expect(MemorySize.steps == MemorySize.steps.sorted())
        #expect(MemorySize.steps.first == MemorySize.range.lowerBound)
        #expect(MemorySize.steps.last == MemorySize.range.upperBound)
    }

    @Test func aStepSizePicksItsOwnStep() {
        for (i, mib) in MemorySize.steps.enumerated() {
            #expect(MemorySize.nearestStep(to: mib) == i)
        }
    }

    @Test func anOddSizePicksTheClosestStep() {
        let i = MemorySize.nearestStep(to: 500)
        #expect(MemorySize.steps[i] == 512)
    }

    @Test func sizesOutsideTheRangePickTheEnds() {
        #expect(MemorySize.nearestStep(to: 0) == 0)
        #expect(MemorySize.nearestStep(to: 1 << 20) == MemorySize.steps.count - 1)
    }

    @Test func clampingKeepsTypedSizesInsideTheRange() {
        #expect(MemorySize.clamped(1) == MemorySize.range.lowerBound)
        #expect(MemorySize.clamped(700) == 700)
        #expect(MemorySize.clamped(99_999) == MemorySize.range.upperBound)
    }
}
