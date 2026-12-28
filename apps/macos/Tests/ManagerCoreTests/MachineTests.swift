import Foundation
import Testing

@testable import ManagerCore

struct MachineTests {
    @Test func everySettingSurvivesAJSONRoundTrip() throws {
        var config = MachineConfig()
        config.hardware.board = BoardConfig(
            model: BoardID.bx, ide: "ich7", hpet: true, smc: true, battery: .fixed(percent: 55, ac: true),
            boot: BootConfig(order: ["floppy-a"], menu: true))
        config.hardware.cpu = CPUConfig(model: "core2", count: 1)
        config.hardware.memory = [768]
        var hub = NetworkConfig(kind: .hub)
        hub.localAddress = "10.0.0.2"
        var user = NetworkConfig()
        user.forward = ["tcp::2222-:22"]
        config.hardware.slots = [
            "agp": SlotCard(card: CardID.radeon), "pci1": SlotCard(card: CardID.rtl8139, network: user),
            "pci2": SlotCard(card: CardID.rtl8139), "pci4": SlotCard(card: CardID.ne2k, mac: "52:54:00:00:00:02", network: hub),
        ]
        config.hardware.drives = ["primary-master": Drive(type: .disk, image: "/a.img"), "floppy-b": Drive(type: .floppy)]
        config.hardware.serial = [
            "com1": SerialPort(kind: .stderr), "com2": SerialPort(kind: .tcp, target: "localhost:5300"),
            "com3": SerialPort(kind: .file, target: "com3.log"),
        ]
        config.hardware.usb = [.keyboard, .printer(id: "from-a-newer-pcslop", folder: "/Prints")]
        config.hardware.clock = ClockConfig(date: Date(timeIntervalSince1970: 998_658_300))
        config.host.renderer = .cpu
        config.host.captureMouse = .auto
        config.host.audio = .silent
        config.host.jit = false
        config.host.jitCache = 512
        config.host.args = ["--vnc", "5900"]
        let machine = Machine(
            name: "XP", os: .windowsXP, notes: "SP3", config: config, created: Date(timeIntervalSince1970: 1_700_000_000))
        let data = try MachineStore.encoder.encode(machine)
        #expect(try MachineStore.decoder.decode(Machine.self, from: data) == machine)
    }

    @Test func badHubsMacsSerialTargetsAndMissingOSKAreProblems() {
        var config = MachineConfig()
        var network = NetworkConfig(kind: .hub)
        network.group = "10.0.0.1:1234"
        config.hardware.slots["pci1"] = SlotCard(card: CardID.rtl8139, mac: "01:00:00:00:00:00", network: network)
        config.hardware.serial["com1"] = SerialPort(kind: .tcp, target: "5300")
        config.hardware.board.smc = true
        #expect(config.problems(on: .init(smcKey: "short", fileExists: { _ in true })).count == 4)
        config.hardware.slots["pci1"] = SlotCard(card: CardID.rtl8139, network: NetworkConfig(kind: .hub))
        config.hardware.serial["com1"] = SerialPort(kind: .tcp, target: "127.0.0.1:5300")
        let key = String(repeating: "k", count: MachineConfig.smcKeyLength)
        #expect(config.problems(on: .init(smcKey: key, fileExists: { _ in true })).isEmpty)
    }

    @Test func theRadeonNeedsAVideoBIOSFromTheFolderOrAFile() {
        var config = MachineConfig()
        config.hardware.slots = ["agp": SlotCard(card: CardID.radeon)]
        var catalog = HardwareCatalog.empty
        catalog.cards = HardwareCatalogTests.catalog.cards
        #expect(config.problems(on: .init(catalog: catalog, fileExists: { _ in true })).count == 1)
        #expect(config.problems(on: .init(radeonROM: "", catalog: catalog, fileExists: { _ in true })).count == 1)
        #expect(config.problems(on: .init(radeonROM: "/gone.rom", catalog: catalog, fileExists: { _ in false })).count == 1)
        #expect(config.problems(on: .init(radeonROM: "/r.rom", catalog: catalog, fileExists: { _ in true })).isEmpty)
        config.hardware.slots = ["pcie1": SlotCard(card: CardID.x1600)]
        #expect(config.displayDraws3D && config.problems(on: .init(catalog: catalog, fileExists: { _ in true })).isEmpty)
        #expect(MachineConfig().problems(on: .init(radeonROM: "/gone.rom", fileExists: { _ in false })).isEmpty)
    }

    @Test func missingDriveFilesAreProblems() {
        var config = MachineConfig()
        config.setImage("primary-master", .disk, "/gone.img")
        config.setImage("secondary-master", .cdrom, "/here.iso")
        #expect(config.problems(on: .init(fileExists: { $0 == "/here.iso" })).count == 1)
    }

    @Test func usbDevicesAreWrittenAsPcslopReadsThem() throws {
        let json = #"["keyboard",{"folder":"/Prints","printer":"hp-color-laserjet-4550"}]"#
        let devices = try JSONDecoder().decode([USBDevice].self, from: Data(json.utf8))
        #expect(devices == [.keyboard, .printer(id: "hp-color-laserjet-4550", folder: "/Prints")])
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys, .withoutEscapingSlashes]
        #expect(String(decoding: try encoder.encode(devices), as: UTF8.self) == json)
    }

    @Test func aPrinterNeedsAFolderWhichItMakesItself() {
        var config = MachineConfig()
        config.printer = ("hp-color-laserjet-4550", "")
        #expect(config.problems(on: .init(fileExists: { _ in false })).count == 1)
        config.printer?.folder = "/new"
        #expect(config.problems(on: .init(fileExists: { _ in false })).isEmpty)
    }

    @Test func theKeyboardAndThePrinterComeAndGoAlone() {
        var config = MachineConfig()
        config.usbKeyboard = true
        config.printer = ("hp-color-laserjet-4550", "/Prints")
        config.usbKeyboard = false
        #expect(config.hardware.usb == [.printer(id: "hp-color-laserjet-4550", folder: "/Prints")])
        config.printer = nil
        #expect(config.hardware.usb == nil)
    }

    @Test func aDiskGoesWithItsImageButADriveStays() {
        var config = MachineConfig()
        config.setImage("primary-master", .disk, "/d.img")
        config.setImage("primary-master", .disk, nil)
        config.setImage("secondary-master", .cdrom, nil)
        #expect(config.hardware.drives == ["secondary-master": Drive(type: .cdrom)])
    }
}

struct HardwareCatalogTests {
    static let catalog = try! JSONDecoder().decode(
        HardwareCatalog.self,
        from: Data(
            """
            {"boards": [
              {"id": "virtual-i440bx", "name": "virtual 440BX", "cpus": ["pentium4", "core2"], "sockets": 8, "memory": {"slots": 1},
               "slots": [{"id": "agp", "name": "AGP", "cards": ["radeon-9700-pro"]}, {"id": "video", "name": "Video", "cards": ["stdvga"]},
                         {"id": "sound", "name": "Sound", "cards": ["ac97-ich", "hda-ich7"]},
                         {"id": "pci1", "name": "PCI 1", "cards": ["rtl8139", "ne2k-pci", "voodoo2", "sblive"]}, {"id": "pci8", "name": "PCI 8", "cards": ["rtl8139", "ne2k-pci", "voodoo2", "sblive"]}],
               "serial": ["com1", "com2", "com3", "com4"], "drives": ["floppy-a", "floppy-b", "primary-master", "primary-slave", "secondary-master"], "options": ["ide", "hpet", "smc", "battery", "boot", "usbKeyboard"], "freeUSBPorts": 1, "ownBIOS": false, "ownSound": false, "ownSMC": false, "console": false, "hasBIOS": true},
              {"id": "asus-p4b", "name": "ASUS P4B", "cpus": ["pentium4-400"], "sockets": 1, "memory": {"slots": 3, "modules": [64, 128, 256, 512]},
               "slots": [{"id": "agp", "name": "AGP", "cards": ["stdvga", "radeon-9700-pro", "geforce3"]}, {"id": "pci1", "name": "PCI 1", "cards": ["rtl8139", "ne2k-pci", "voodoo2", "sblive"]}],
               "serial": ["com1", "com2"], "drives": ["floppy-a", "floppy-b", "primary-master", "primary-slave", "secondary-master"], "options": ["usbKeyboard"], "freeUSBPorts": 3, "ownBIOS": true, "ownSound": true, "ownSMC": false, "console": false, "hasBIOS": false},
              {"id": "sony-pcv-rx360ds", "name": "Sony VAIO", "cpus": ["pentium3-133"], "sockets": 1, "memory": {"slots": 2, "modules": [64, 128, 256]},
               "slots": [{"id": "agp", "name": "AGP", "cards": ["stdvga"]}, {"id": "lan", "name": "Built-in LAN", "cards": ["rtl8139"]},
                         {"id": "pci1", "name": "PCI 1", "cards": ["rtl8139", "ne2k-pci", "voodoo2", "sblive"]}],
               "serial": ["com1", "com2"], "drives": ["floppy-a", "floppy-b", "primary-master", "primary-slave", "secondary-master"], "options": ["usbKeyboard"], "freeUSBPorts": 3, "ownBIOS": true, "ownSound": true, "ownSMC": false, "console": false, "hasBIOS": true},
              {"id": "apple-imac41", "name": "Apple iMac4,1", "cpus": ["core-duo"], "sockets": 1, "memory": {"slots": 2, "modules": [256, 512, 1024]},
               "slots": [{"id": "graphics", "name": "Built-in graphics", "cards": ["radeon-x1600"]}, {"id": "lan", "name": "Built-in Ethernet", "cards": ["yukon2"]}],
               "serial": [], "drives": ["primary-master", "primary-slave", "secondary-master"], "options": [], "freeUSBPorts": 5, "ownBIOS": true, "ownSound": true, "ownSMC": true, "console": false, "hasBIOS": true}],
             "cpus": [], "cards": [{"id": "stdvga", "name": "Standard VGA"}, {"id": "sblive", "name": "Sound Blaster Live! Value"}, {"id": "voodoo2", "name": "3dfx Voodoo 2"}, {"id": "radeon-9700-pro", "name": "ATI Radeon 9700 Pro", "hasBIOS": false},
                       {"id": "radeon-x1600", "name": "ATI Radeon X1600", "hasBIOS": true}, {"id": "geforce3", "name": "NVIDIA GeForce 3", "hasBIOS": false}], "drives": [],
             "printers": [{"id": "hp-color-laserjet-4550", "name": "HP Color LaserJet 4550"}]}
            """.utf8))

    @Test func movingToARealBoardKeepsWhatFits() throws {
        let p4b = try #require(Self.catalog.board("asus-p4b"))
        var config = MachineConfig()
        config.hardware.board.hpet = true
        config.hardware.memory = [768]
        config.hardware.slots["pci8"] = SlotCard(card: CardID.ne2k)
        config.hardware.serial = ["com2": SerialPort(kind: .stderr), "com4": SerialPort(kind: .stderr)]
        config.move(to: p4b)
        #expect(config.hardware.board == BoardConfig(model: "asus-p4b"))
        #expect(config.hardware.cpu?.model == "pentium4-400")
        #expect(config.hardware.memory == [512, 256])
        #expect(config.hardware.slots.keys.sorted() == ["agp", "pci1"])
        #expect(config.displayCard == CardID.stdvga)
        #expect(config.hardware.serial.keys.sorted() == ["com2"])
        #expect(config.problems(on: .init(catalog: Self.catalog)).count == 1, "the board has no BIOS here")
    }

    @Test func movingBackToAVirtualBoardGivesASoundCardAndOneModule() throws {
        let (p4b, bx) = (try #require(Self.catalog.board("asus-p4b")), try #require(Self.catalog.board("virtual-i440bx")))
        var config = MachineConfig()
        config.move(to: p4b)
        config.setDisplay(CardID.radeon, on: p4b)
        config.hardware.memory = [512, 512]
        config.move(to: bx)
        #expect(config.hardware.memory == [1024])
        #expect(config.displayDraws3D && config.hardware.slots["video"] == nil)
        #expect(config.hardware.slots["sound"]?.card == "ac97-ich")
        #expect(config.hardware.board.battery == .host)
    }

    @Test func aVoodoo2TakesTheLastFreeSlotAndIsNoNetworkCard() throws {
        let bx = try #require(Self.catalog.board("virtual-i440bx"))
        var config = MachineConfig()
        config.hardware.slots = ["pci1": SlotCard(card: CardID.rtl8139)]
        config.plug(CardID.voodoo2, on: bx)
        #expect(config.slot(of: CardID.voodoo2) == "pci8" && config.networkSlots == ["pci1"])
        config.unplug(CardID.voodoo2)
        #expect(config.hardware.slots.keys.sorted() == ["pci1"])
    }

    @Test func aVoodoo2DoesNotReplaceANetworkCard() throws {
        let p4b = try #require(Self.catalog.board("asus-p4b"))
        var config = MachineConfig()
        config.hardware.slots = ["pci1": SlotCard(card: CardID.ne2k)]
        config.plug(CardID.voodoo2, on: p4b)
        #expect(config.slot(of: CardID.voodoo2) == nil && config.networkSlots == ["pci1"])
    }

    @Test(arguments: [
        ("asus-p4b", ["pci8": CardID.voodoo2], ["pci1": CardID.voodoo2]),
        ("asus-p4b", ["pci1": CardID.voodoo2, "pci8": CardID.ne2k], ["pci1": CardID.voodoo2]),
        ("asus-p4b", ["pci1": CardID.ne2k, "pci8": CardID.voodoo2], ["pci1": CardID.ne2k]),
        ("sony-pcv-rx360ds", ["pci1": CardID.rtl8139, "pci8": CardID.voodoo2], ["lan": CardID.rtl8139, "pci1": CardID.voodoo2]),
        ("apple-imac41", ["pci8": CardID.voodoo2], [:]),
    ])
    func aVoodoo2MovesToTheNextBoardWhereASlotIsLeft(board: String, before: [String: String], after: [String: String]) throws {
        var config = MachineConfig()
        config.hardware.slots = before.mapValues { SlotCard(card: $0) }
        config.move(to: try #require(Self.catalog.board(board)))
        #expect(config.hardware.slots.mapValues(\.card).filter { HardwareCatalog.isNetworkSlot($0.key) } == after)
    }

    @Test func aSoundBlasterTakesTheLastFreeSlotAndIsNoNetworkCard() throws {
        let bx = try #require(Self.catalog.board("virtual-i440bx"))
        var config = MachineConfig()
        config.hardware.slots["pci1"] = SlotCard(card: CardID.rtl8139)
        let before = config.hardware.slots
        config.plug(CardID.sblive, on: bx)
        #expect(config.slot(of: CardID.sblive) == "pci8" && config.networkSlots == ["pci1"])
        #expect(config.hardware.slots["sound"] == before["sound"], "the card is beside the board's sound")
        config.unplug(CardID.sblive)
        #expect(config.hardware.slots == before)
    }

    @Test func aSoundBlasterDoesNotReplaceANetworkCard() throws {
        let p4b = try #require(Self.catalog.board("asus-p4b"))
        var config = MachineConfig()
        config.hardware.slots = ["pci1": SlotCard(card: CardID.ne2k)]
        config.plug(CardID.sblive, on: p4b)
        #expect(config.slot(of: CardID.sblive) == nil && config.networkSlots == ["pci1"])
    }

    @Test(arguments: [
        ("asus-p4b", ["pci8": CardID.sblive], ["pci1": CardID.sblive]),
        ("asus-p4b", ["pci1": CardID.ne2k, "pci8": CardID.sblive], ["pci1": CardID.ne2k]),
        ("sony-pcv-rx360ds", ["pci1": CardID.rtl8139, "pci8": CardID.sblive], ["lan": CardID.rtl8139, "pci1": CardID.sblive]),
        ("apple-imac41", ["pci8": CardID.sblive], [:]),
    ])
    func aSoundBlasterMovesToTheNextBoardWhereASlotIsLeft(board: String, before: [String: String], after: [String: String]) throws {
        var config = MachineConfig()
        config.hardware.slots = before.mapValues { SlotCard(card: $0) }
        config.move(to: try #require(Self.catalog.board(board)))
        #expect(config.hardware.slots.mapValues(\.card).filter { HardwareCatalog.isNetworkSlot($0.key) } == after)
    }

    @Test func aVirtualBoardAddsNoSoundCardToASoundBlaster() throws {
        var config = MachineConfig()
        config.hardware.board.model = "asus-p4b"
        config.hardware.slots = ["pci1": SlotCard(card: CardID.sblive)]
        config.move(to: try #require(Self.catalog.board("virtual-i440bx")))
        #expect(config.hardware.slots["sound"] == nil && config.slot(of: CardID.sblive) == "pci1")
    }

    @Test func networkCardsMoveToASlotThatTheNextBoardHas() throws {
        let vaio = try #require(Self.catalog.board("sony-pcv-rx360ds"))
        var config = MachineConfig()
        config.hardware.slots = ["pci1": SlotCard(card: CardID.ne2k), "pci8": SlotCard(card: CardID.rtl8139)]
        config.move(to: vaio)
        #expect(config.networkSlots == ["lan", "pci1"])
        #expect(config.hardware.slots["lan"]?.card == CardID.rtl8139 && config.hardware.slots["pci1"]?.card == CardID.ne2k)
        config.hardware.slots["pci1"] = nil
        config.move(to: try #require(Self.catalog.board("asus-p4b")))
        #expect(config.networkSlots == ["pci1"] && config.hardware.slots["pci1"]?.card == CardID.rtl8139)
    }

    @Test func aPCIExpressGraphicsCardIsNoNetworkCard() throws {
        var board = try #require(Self.catalog.board("asus-p4b"))
        board.slots[0] = .init(id: "pcie1", name: "PCI Express x16", cards: [CardID.stdvga, CardID.x1600])
        var config = MachineConfig()
        config.hardware.slots = ["pcie1": SlotCard(card: CardID.x1600)]
        #expect(config.networkSlots.isEmpty && board.networkSlots.map(\.id) == ["pci1"])
        config.move(to: try #require(Self.catalog.board("asus-p4b")))
        #expect(config.hardware.slots.mapValues(\.card) == ["agp": CardID.stdvga])
    }

    @Test func anIMacBringsItsOwnGraphicsAndTheNextBoardGetsAPlainCard() throws {
        var config = MachineConfig()
        config.hardware.drives["floppy-a"] = Drive(type: .floppy)
        config.hardware.usb = [.keyboard]
        config.move(to: try #require(Self.catalog.board("apple-imac41")))
        #expect(config.hardware.drives["floppy-a"] == nil && config.hardware.usb == nil, "an iMac takes neither")
        #expect(config.hardware.slots == ["graphics": SlotCard(card: CardID.x1600), "lan": SlotCard(card: CardID.yukon2, network: NetworkConfig())])
        config.move(to: try #require(Self.catalog.board("asus-p4b")))
        #expect(config.displayCard == CardID.stdvga)
    }

    @Test(arguments: [
        ("asus-p4b", ["USB keyboard", "HP Color LaserJet 4550"]),
        ("apple-imac41", ["HP Color LaserJet 4550"]),
        ("virtual-i440bx", ["USB keyboard"]),
    ])
    func usbDevicesMoveToABoardWithPortsForThem(board: String, after: [String]) throws {
        var config = MachineConfig()
        config.hardware.usb = [.keyboard, .printer(id: "hp-color-laserjet-4550", folder: "/Prints")]
        config.move(to: try #require(Self.catalog.board(board)))
        #expect(config.hardware.usb?.map(Self.catalog.name) == after)
    }

    @Test func boardsOfferOnlyTheDisplayCardsThatFit() throws {
        #expect(try #require(Self.catalog.board("asus-p4b")).displayCards == [CardID.stdvga, CardID.radeon, CardID.geforce3])
        #expect(try #require(Self.catalog.board("apple-imac41")).displayCards == [CardID.x1600])
    }

    @Test func oddMemorySizesRoundDownToModules() {
        #expect(HardwareCatalogTests.modules(4096) == [512, 512, 512])
        #expect(HardwareCatalogTests.modules(100) == [64])
        #expect(HardwareCatalogTests.modules(16) == [64])
    }

    private static func modules(_ mib: Int) -> [Int] {
        MachineConfig.modules([64, 128, 256, 512], slots: 3, near: mib)
    }
}

struct ShellWordsTests {
    @Test(arguments: [
        ("", [String]()),
        ("  a  b ", ["a", "b"]),
        (#"'a b' "c d""#, ["a b", "c d"]),
        (#"a\ b"#, ["a b"]),
        (#""a\"b""#, [#"a"b"#]),
        ("''", [""]),
        (#"x'y'"z""#, ["xyz"]),
    ])
    func splits(text: String, words: [String]) throws {
        #expect(try ShellWords.split(text).get() == words)
    }

    @Test(arguments: ["'open", #""open"#, #"end\"#])
    func rejectsUnfinishedText(text: String) {
        #expect(throws: ShellWordsError.self) { try ShellWords.split(text).get() }
    }

    @Test(arguments: [["a", "b c", "", "it's", #"q"\"#], []])
    func joinedWordsSplitBackIntoThemselves(words: [String]) throws {
        #expect(try ShellWords.split(ShellWords.join(words)).get() == words)
    }
}
