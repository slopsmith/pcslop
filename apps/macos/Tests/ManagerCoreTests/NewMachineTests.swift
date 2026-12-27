import Foundation
import Testing

@testable import ManagerCore

struct NewMachineTests {
    private func files(_ names: String...) -> [URL] {
        names.map { URL(fileURLWithPath: "/files/\($0)") }
    }

    @Test func imagesGoIntoTheirDrivesAndNameTheMachine() throws {
        let machine = try #require(Machine.new(from: files("notes.txt", "setup.ISO", "WinXP disk.img")))
        #expect(machine.name == "WinXP disk")
        #expect(machine.os == .windowsXP)
        #expect(machine.config.hardware.board.model == BoardID.fx)
        #expect(machine.config.image("primary-master") == "/files/WinXP disk.img")
        #expect(machine.config.image("secondary-master") == "/files/setup.ISO")
    }

    @Test func aCDAloneLeavesTheMachineWithoutADisk() throws {
        let machine = try #require(Machine.new(from: files("ubuntu-8.04-desktop-i386.iso")))
        #expect(machine.os == .ubuntu)
        #expect(machine.config.hardware.board.model == BoardID.bx, "a new installation can take the Radeon")
        #expect(machine.config.hardware.drives["primary-master"] == nil)
    }

    @Test func otherFilesMakeNoMachine() {
        #expect(Machine.new(from: files("notes.txt")) == nil)
    }

    @Test func anExperimentIsNotWindowsXP() throws {
        #expect(try #require(Machine.new(from: files("experiment.img"))).os == .other)
    }

    @Test func aNewMachineHasNoProblems() {
        #expect(Machine.new().config.problems(on: .init()).isEmpty)
    }
}
