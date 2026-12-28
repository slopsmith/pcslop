import Testing

@testable import ManagerCore

struct BoardChooserTests {
    private let catalog = HardwareCatalogTests.catalog
    private var full: MachineConfig {
        var config = MachineConfig()
        config.hardware.memory = [2048]
        config.hardware.slots["pci8"] = SlotCard(card: CardID.ne2k)
        config.hardware.serial["com3"] = SerialPort(kind: .stderr)
        config.hardware.drives["floppy-a"] = Drive(type: .floppy)
        config.hardware.board.model = BoardID.bx
        return config
    }

    private func move(_ config: inout MachineConfig, _ boards: inout BoardChooser, to id: String) throws {
        boards.move(&config, to: try #require(catalog.board(id)), in: catalog)
    }

    @Test func goingBackBringsBackWhatDidNotFit() throws {
        let start = full
        var (config, boards) = (start, BoardChooser(start))
        for id in ["asus-p4b", "apple-imac41", "sony-pcv-rx360ds", BoardID.bx] { try move(&config, &boards, to: id) }
        #expect(config == start)
        #expect(boards.change == nil)
    }

    @Test func aBoardInBetweenTakesNothingAway() throws {
        var (config, boards) = (full, BoardChooser(full))
        try move(&config, &boards, to: "apple-imac41")
        try move(&config, &boards, to: "sony-pcv-rx360ds")
        #expect(config.hardware.slots["pci1"]?.card == CardID.rtl8139 && config.networkSlots.count == 2)
    }

    @Test func theCableOfACardThatDoesNotFitGoesToTheBoardsOwnChipAndBack() throws {
        var config = MachineConfig()
        config.hardware.board.model = BoardID.bx
        config.hardware.slots["pci1"]?.mac = "52:54:00:00:00:07"
        let cable = config.hardware.slots["pci1"]?.network
        var boards = BoardChooser(config)
        try move(&config, &boards, to: "apple-imac41")
        #expect(config.hardware.slots["lan"] == SlotCard(card: CardID.yukon2, mac: "52:54:00:00:00:07", network: cable))
        #expect(boards.change?.dropped.contains(CardID.rtl8139) == false)
        config.hardware.memory = [512]
        try move(&config, &boards, to: "asus-p4b")
        #expect(config.hardware.slots["pci1"] == SlotCard(card: CardID.rtl8139, mac: "52:54:00:00:00:07", network: cable))
    }

    @Test func aDiskChosenOnAnotherBoardComesAlong() throws {
        var (config, boards) = (full, BoardChooser(full))
        try move(&config, &boards, to: "apple-imac41")
        config.setImage("primary-master", .disk, "/d.img")
        try move(&config, &boards, to: BoardID.bx)
        #expect(config.image("primary-master") == "/d.img")
        #expect(config.hardware.drives["floppy-a"] != nil && config.hardware.memory == [2048])
    }

    @Test func theChangeNamesWhatIsLeftOut() throws {
        var (config, boards) = (full, BoardChooser(full))
        try move(&config, &boards, to: "asus-p4b")
        let change = try #require(boards.change)
        #expect(change.dropped == ["ne2k-pci", "ac97-ich", "COM3"])
        #expect(change.cpu && change.memory)
    }

    @Test func aVoodoo2WithoutASlotIsNamedAndComesBack() throws {
        var start = full
        start.hardware.slots["pci1"] = SlotCard(card: CardID.voodoo2)
        var (config, boards) = (start, BoardChooser(start))
        try move(&config, &boards, to: "apple-imac41")
        #expect(boards.change?.dropped.contains("3dfx Voodoo 2") == true)
        try move(&config, &boards, to: BoardID.bx)
        #expect(config == start)
    }

    @Test func aSoundBlasterWithoutASlotIsNamedAndComesBack() throws {
        var start = full
        start.hardware.slots["pci1"] = SlotCard(card: CardID.sblive)
        var (config, boards) = (start, BoardChooser(start))
        try move(&config, &boards, to: "apple-imac41")
        #expect(boards.change?.dropped.contains("Sound Blaster Live! Value") == true)
        try move(&config, &boards, to: BoardID.bx)
        #expect(config == start)
    }

    @Test func aPrinterWithoutAPortIsNamedAndComesBack() throws {
        var start = MachineConfig()
        start.move(to: try #require(catalog.board("asus-p4b")))
        start.hardware.usb = [.keyboard, .printer(id: "hp-color-laserjet-4550", folder: "/Prints")]
        var (config, boards) = (start, BoardChooser(start))
        try move(&config, &boards, to: BoardID.bx)
        #expect(boards.change?.dropped.contains("HP Color LaserJet 4550") == true)
        try move(&config, &boards, to: "asus-p4b")
        #expect(config == start)
        try move(&config, &boards, to: "apple-imac41")
        #expect(boards.change?.dropped.contains("USB keyboard") == true)
        config.printer?.folder = "/Other"
        try move(&config, &boards, to: "asus-p4b")
        #expect(config.hardware.usb == [.keyboard, .printer(id: "hp-color-laserjet-4550", folder: "/Other")])
    }

    @Test func realBoardsHaveAFloppyDriveWithoutASetting() {
        let config = MachineConfig()
        #expect(config.hasFloppyA(on: catalog.board("asus-p4b")))
        #expect(!config.hasFloppyA(on: catalog.board(BoardID.bx)) && !config.hasFloppyA(on: catalog.board("apple-imac41")))
    }
}
