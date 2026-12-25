import XCTest

@testable import Aria

@MainActor
final class SettingsHealthTests: XCTestCase {
    private struct Refused: Error {}

    private func health(
        status: Aria_Daemon_V1_SettingsStatus = .init(),
        reload: @escaping () async -> Void = {},
        file: SettingsFile.Effects? = nil
    ) -> SettingsHealth {
        SettingsHealth(
            effects: .init(
                status: { status },
                reloadSettings: reload,
                settingsFile: file ?? Self.file(exists: true) { _ in }
            ))
    }

    private static func file(
        exists: Bool, created: @escaping () -> Void = {}, opened: @escaping (URL) throws -> Void
    ) -> SettingsFile.Effects {
        .init(
            path: { URL(fileURLWithPath: "/home/.aria/settings.toml") },
            exists: { _ in exists },
            create: { created() },
            openInTextEditor: { try opened($0) }
        )
    }

    private func invalidStatus(line: UInt32) -> Aria_Daemon_V1_SettingsStatus {
        var status = Aria_Daemon_V1_SettingsStatus()
        status.fault.message = "unknown field `secret`"
        status.fault.position.line = line
        status.fault.position.column = 1
        return status
    }

    // MARK: Opening the file

    func testAMissingFileIsCreatedThroughTheCLIBeforeItOpens() async {
        var steps: [String] = []
        let failure = await SettingsFile.open(
            Self.file(exists: false, created: { steps.append("create") }) { _ in steps.append("open") })

        XCTAssertNil(failure)
        XCTAssertEqual(steps, ["create", "open"])
    }

    func testAFileThatExistsIsNeverCreated() async {
        var steps: [String] = []
        _ = await SettingsFile.open(
            Self.file(exists: true, created: { steps.append("create") }) { _ in steps.append("open") })

        XCTAssertEqual(steps, ["open"])
    }

    func testAFailedOpenSaysWhatToDoWithoutTheSystemsText() async {
        let failure = await SettingsFile.open(Self.file(exists: true) { _ in throw Refused() })

        XCTAssertEqual(failure, "Aria couldn’t open your settings file. Try again.")
    }

    // MARK: What the person sees

    func testARestartKeyAsksForARestartAndARevertNamesItsSetting() {
        var status = Aria_Daemon_V1_SettingsStatus()
        status.restartRequired = ["phone.port"]
        status.reverted = ["memory.enabled"]

        let items = SettingsAttention.all(status: status, isReadOnly: false)

        XCTAssertEqual(items, [.restartNeeded, .reverted])
        XCTAssertEqual(items[1].message, "A save in another app undid a change you made in Aria.")
    }

    func testAReadOnlyFileSaysItCantSave() {
        let items = SettingsAttention.all(status: nil, isReadOnly: true)

        XCTAssertEqual(
            items[0].message,
            "Aria can’t save settings because your settings file is read-only. Change it where it’s managed.")
    }

    func testAReadOnlyRefusalIsTheOnlyErrorThatReadsAsReadOnly() async {
        let transport = FakeSettingsTransport()
        var loaded = Aria_Daemon_V1_SettingsSnapshot()
        loaded.revision = 1
        transport.snapshots = [loaded, loaded]
        transport.updateError = DaemonFailure.refused(.permissionDenied)
        let settings = DaemonSettings(transport: transport)
        await settings.sync()
        XCTAssertFalse(settings.isReadOnlyFailure)

        await settings.set { $0.muteSound = true }

        XCTAssertTrue(settings.isReadOnlyFailure)
    }

    func testTheCheckReportReadsItsLineAndAValidFileIsNil() {
        let invalid = Data(
            #"{"valid":false,"error":{"message":"x","line":4,"column":2}}"#.utf8)
        let placeless = Data(#"{"valid":false,"error":{"message":"x","line":null,"column":null}}"#.utf8)
        let valid = Data(#"{"valid":true,"error":null}"#.utf8)

        XCTAssertEqual(try InvalidSettings(checkOutput: invalid), InvalidSettings(line: 4))
        XCTAssertEqual(try InvalidSettings(checkOutput: placeless), InvalidSettings(line: nil))
        XCTAssertNil(try InvalidSettings(checkOutput: valid))
        XCTAssertThrowsError(try InvalidSettings(checkOutput: Data("nonsense".utf8)))
    }

    // MARK: Following the daemon

    func testAStreamThatReopensReadsTheStatusAndTheValuesAgain() async {
        var reloads = 0
        let health = health(status: invalidStatus(line: 7), reload: { reloads += 1 })
        await health.receive(nil)

        await health.streamOpened()

        XCTAssertEqual(health.status?.fault.position.line, 7)
        XCTAssertEqual(reloads, 1)
    }

    func testAnUnsavedChangeIsAProblemToShow() {
        let items = SettingsAttention.all(
            status: nil, isReadOnly: false, hasUnsavedChange: true)

        XCTAssertEqual(items, [.unsaved])
        XCTAssertTrue(items[0].isProblem)
    }

    func testALostStreamClearsTheStatusAndReadsNothing() async {
        var reloads = 0
        let health = health(reload: { reloads += 1 })
        await health.receive(invalidStatus(line: 1))

        await health.receive(nil)

        XCTAssertNil(health.status)
        XCTAssertEqual(reloads, 1)
    }

    func testSettingsShowsOnlyWhenTheFileDoesNotOpen() async {
        for (fails, shown) in [(false, 0), (true, 1)] {
            var shows = 0
            let health = health(file: Self.file(exists: true) { _ in if fails { throw Refused() } })
            await health.openSettingsFile { shows += 1 }
            XCTAssertEqual(shows, shown)
        }
    }
}
