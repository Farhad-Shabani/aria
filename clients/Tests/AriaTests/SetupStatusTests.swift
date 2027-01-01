import XCTest

@testable import Aria

@MainActor
final class SetupStatusTests: XCTestCase {
    private static func missing(_ kind: Aria_Setup_V1_Missing.Kind, model: String = "") -> Aria_Setup_V1_Missing {
        var missing = Aria_Setup_V1_Missing()
        missing.kind = kind
        missing.modelID = model
        return missing
    }

    func testOnlyTheGrantAndTheRecognitionModelAreItemsOnAMacThatRecognizes() {
        var inspection = SetupStateTests.freshMac()
        inspection.missing = [
            Self.missing(.settings),
            Self.missing(.wakeword),
            Self.missing(.model, model: "kokoro"),
            Self.missing(.service),
            Self.missing(.model, model: "parakeet"),
            Self.missing(.grant),
        ]

        XCTAssertEqual(
            SetupItem.items(in: inspection, ariaKey: .needsAccessibility),
            [.speechModel(id: "parakeet"), .ariaKey(.needsAccessibility)])
    }

    func testASettingsGapIsAnItemOnlyForAServerNobodyPaired() {
        var inspection = SetupStateTests.freshMac()
        inspection.sttRunsOn = .server
        inspection.missing = [Self.missing(.settings)]

        XCTAssertEqual(SetupItem.items(in: inspection, ariaKey: .needsAccessibility), [.server])
        inspection.server = Aria_Setup_V1_PairedServer()
        XCTAssertEqual(SetupItem.items(in: inspection, ariaKey: .needsAccessibility), [])
    }

    func testAnInspectionStartedBeforeAChangeDoesNotLandOverIt() async {
        var onServer = SetupStateTests.freshMac()
        onServer.sttRunsOn = .server
        let gate = Gate()
        let status = SetupStatus { [onThisMac = SetupStateTests.freshMac()] in
            await gate.wait()
            return onThisMac
        }
        let stale = Task { await status.refresh() }
        await gate.reached()

        status.show(onServer)
        gate.open()
        await stale.value

        XCTAssertEqual(status.sttRunsOn, .server)
    }

    func testARefreshWaitsForANewerOneThatTookItsPlace() async {
        let first = Gate()
        let second = Gate()
        var runs = 0
        let status = SetupStatus {
            runs += 1
            let isFirst = runs == 1
            await (isFirst ? first : second).wait()
            return .with { $0.sttLanguage = isFirst ? "en" : "de" }
        }
        var language: String?
        let older = Task {
            await status.refresh()
            language = status.speechModels.language
        }
        await first.reached()
        let newer = Task { await status.refresh() }
        await second.reached()

        first.open()
        for _ in 0..<50 { await Task.yield() }
        XCTAssertNil(language, "its own answer was thrown away")
        second.open()
        await older.value
        await newer.value
        XCTAssertEqual(language, "de")
    }

    func testTheSpeakerModelIsDownloadableOnlyWhenSetupWouldFetchIt() {
        func inspection(_ change: (inout Aria_Setup_V1_Model) -> Void) -> Aria_Setup_V1_Inspection {
            var inspection = SetupStateTests.freshMac()
            inspection.models = inspection.models.map { model in
                var model = model
                if model.id == SetupStatus.speakerModelID { change(&model) }
                return model
            }
            return inspection
        }
        let state = { (files: Aria_Setup_V1_ModelFiles) in
            SpeakerModelState(
                inspection {
                    $0.files = files
                    $0.sizeBytes = 26_530_309
                })
        }

        XCTAssertEqual(state(.absent), .absent(size: "26.5 MB"))
        XCTAssertEqual(state(.partial), .absent(size: "up to 26.5 MB"), "only the transfer knows what's left")
        XCTAssertEqual(state(.complete), .onDisk)
        XCTAssertEqual(state(.external), .external, "a download can't replace a configured path")
        XCTAssertEqual(SetupStatus().speakerModel, .unknown)
    }
}
