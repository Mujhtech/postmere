import Foundation
import Observation
import Sparkle

/// Sparkle's standard updater: checks the appcast once a day, shows its own
/// update window, and installs through its sandbox installer service.
@MainActor @Observable
final class AppUpdater {
    static let shared = AppUpdater()

    @ObservationIgnored private let controller: SPUStandardUpdaterController
    @ObservationIgnored private let delegate = Delegate()
    @ObservationIgnored private var observations: [NSKeyValueObservation] = []
    @ObservationIgnored private var installNow: (() -> Void)?
    private(set) var canCheckForUpdates = false
    private(set) var lastCheck: Date?
    /// The version of an update Sparkle has already downloaded in the
    /// background. It installs on quit, or right away with `restartToUpdate()`.
    private(set) var readyUpdateVersion: String?

    private init() {
        controller = SPUStandardUpdaterController(startingUpdater: true, updaterDelegate: delegate, userDriverDelegate: nil)
        delegate.onReady = { [weak self] version, install in
            self?.readyUpdateVersion = version
            self?.installNow = install
        }
        let updater = controller.updater
        canCheckForUpdates = updater.canCheckForUpdates
        lastCheck = updater.lastUpdateCheckDate
        observations = [
            updater.observe(\.canCheckForUpdates, options: [.new]) { [weak self] updater, _ in
                let value = updater.canCheckForUpdates
                Task { @MainActor in self?.canCheckForUpdates = value }
            },
            updater.observe(\.lastUpdateCheckDate, options: [.new]) { [weak self] updater, _ in
                let value = updater.lastUpdateCheckDate
                Task { @MainActor in self?.lastCheck = value }
            },
        ]
    }

    var checksAutomatically: Bool {
        get { controller.updater.automaticallyChecksForUpdates }
        set { controller.updater.automaticallyChecksForUpdates = newValue }
    }

    var downloadsAutomatically: Bool {
        get { controller.updater.automaticallyDownloadsUpdates }
        set { controller.updater.automaticallyDownloadsUpdates = newValue }
    }

    func checkForUpdates() {
        controller.checkForUpdates(nil)
    }

    /// Installs the downloaded update and relaunches the app.
    func restartToUpdate() {
        guard let installNow else { return }
        self.installNow = nil
        installNow()
    }

    private final class Delegate: NSObject, SPUUpdaterDelegate {
        var onReady: ((String, @escaping () -> Void) -> Void)?

        // Sparkle calls this on the main thread once a background download is
        // ready. Returning true keeps it from prompting; it still installs on
        // quit, and the sidebar offers to restart now.
        nonisolated func updater(_ updater: SPUUpdater, willInstallUpdateOnQuit item: SUAppcastItem,
                                 immediateInstallationBlock immediateInstallHandler: @escaping () -> Void) -> Bool {
            let version = item.displayVersionString
            nonisolated(unsafe) let install = immediateInstallHandler
            MainActor.assumeIsolated { onReady?(version, install) }
            return true
        }
    }
}
