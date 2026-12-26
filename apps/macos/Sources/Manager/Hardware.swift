import Foundation
import ManagerCore
import Observation

// What the chosen pcslop can emulate, and the firmware this Mac has for it.
@MainActor
@Observable
final class Hardware {
    static let shared = Hardware()

    private(set) var catalog = HardwareCatalog.empty
    private(set) var error: String?

    private init() { refresh() }

    // Firmware may have come or gone since the last time.
    func refresh() {
        guard let binary = BinaryLocator.pcslop(override: UserDefaults.standard.string(forKey: Defaults.binary) ?? "") else { return }
        do {
            catalog = try HardwareCatalog.ask(binary)
            error = nil
        } catch {
            self.error = "\(binary.path) does not say what hardware it has. It may be older than this app."
        }
    }

    var mac: MachineConfig.Host {
        MachineConfig.Host(
            hasRadeonROM: catalog.hasRadeonBIOS, radeonROM: appRadeonROM(), smcKey: appSMCKey(), catalog: catalog)
    }
}
