import XCTest

@testable import Aria

@MainActor
final class AssistantCatalogTests: XCTestCase {
    private func assistant(
        _ id: Aria_Daemon_V1_AssistantId, name: String, status: Assistant.Status = .ready
    ) -> Assistant {
        Assistant(id: id, name: name, status: status)
    }

    func testCatalogUsesDaemonOrderAndNamesAndRecoversAfterFailure() async {
        struct Failure: Error {}
        let choices = [assistant(.codex, name: "Server Codex"), assistant(.claudeCode, name: "Server Claude")]
        @MainActor final class ResponseState {
            var shouldFail = true
        }
        let state = ResponseState()
        let catalog = AssistantCatalog {
            if state.shouldFail { throw Failure() }
            return choices
        }
        await catalog.load()
        XCTAssertNotNil(catalog.failure)
        XCTAssertFalse(catalog.isLoading)
        state.shouldFail = false
        await catalog.load()
        XCTAssertEqual(catalog.choices, choices)
        XCTAssertNil(catalog.failure)
        XCTAssertFalse(catalog.isLoading)
    }

    func testCheckAgainLoadsOnceThenChecksOnlyTheChosenAssistantEvenWhenReady() async {
        struct Failure: Error {}
        @MainActor final class ResponseState {
            var shouldFail = true
            var local = Assistant.Status.modelUnset
            var lists = 0
            var checks: [Aria_Daemon_V1_AssistantId] = []
        }
        let state = ResponseState()
        let row = { (id: Aria_Daemon_V1_AssistantId) in
            id == .localModel
                ? self.assistant(.localModel, name: "Local Provider", status: state.local)
                : self.assistant(.claudeCode, name: "Claude Code", status: .notInstalled)
        }
        let catalog = AssistantCatalog(
            list: {
                state.lists += 1
                if state.shouldFail { throw Failure() }
                return [row(.localModel), row(.claudeCode)]
            },
            check: { id, waitForSignIn in
                XCTAssertFalse(waitForSignIn)
                state.checks.append(id)
                return row(id)
            })
        await catalog.checkAgain(selected: .localModel)
        XCTAssertNotNil(catalog.failure)
        state.shouldFail = false
        await catalog.checkAgain(selected: .localModel)
        XCTAssertNil(catalog.failure)
        state.local = .ready
        await catalog.checkAgain(selected: .localModel)
        XCTAssertEqual(catalog.choices.first?.status, .ready)
        state.local = .unreachable
        await catalog.checkAgain(selected: .localModel)
        XCTAssertEqual(catalog.choices.first?.status, .unreachable, "a ready row is checked again")
        XCTAssertEqual(state.lists, 2, "a loaded list is not loaded again for an installed assistant")
        XCTAssertEqual(state.checks, [.localModel, .localModel])
        await catalog.checkAgain(selected: .claudeCode)
        XCTAssertEqual(state.lists, 3, "another assistant may have been installed instead")
        XCTAssertEqual(state.checks, [.localModel, .localModel])
    }

    func testTheLatestModelChangeDuringInitialLoadingRechecksOnlyTheChosenAssistant() async {
        let started = expectation(description: "checking the original model")
        var finishList: CheckedContinuation<Void, Never>?
        let transport = FakeSettingsTransport()
        var initial = Aria_Daemon_V1_SettingsSnapshot()
        initial.settings.assistantID = .localModel
        var patch = Aria_Daemon_V1_SettingsPatch()
        AssistantEdits.setModelID("installed", for: .localModel, in: &patch)
        patch.apply(to: &initial.settings)
        var switched = initial
        switched.settings.assistantID = .codex
        var missing = initial
        AssistantEdits.setModelID("missing", for: .localModel, in: &patch)
        patch.apply(to: &missing.settings)
        transport.snapshots = [initial, switched, missing]
        let settings = DaemonSettings(transport: transport)
        await settings.sync()
        var checks: [Aria_Daemon_V1_AssistantId] = []
        let local = {
            let model = settings.confirmed.flatMap { AssistantEdits.modelID(in: $0) }
            return self.assistant(.localModel, name: "Local", status: model == "installed" ? .ready : .modelMissing)
        }
        let catalog = AssistantCatalog(
            list: {
                let original = local()
                await withCheckedContinuation {
                    finishList = $0
                    started.fulfill()
                }
                return [self.assistant(.codex, name: "Codex"), original]
            },
            check: { id, waitForSignIn in
                XCTAssertFalse(waitForSignIn)
                checks.append(id)
                return local()
            })
        let load = Task { await catalog.load() }
        await fulfillment(of: [started], timeout: 1)
        await settings.sync()
        await catalog.checkConfirmedSelection(in: settings)
        await settings.sync()
        await catalog.checkConfirmedSelection(in: settings)
        finishList?.resume()
        await load.value
        XCTAssertEqual(checks, [.localModel])
        XCTAssertEqual(catalog.choices.last?.status, .modelMissing)
        XCTAssertFalse(catalog.isLoading)
    }

    func testOlderResponseCannotReplaceTheLatestCatalog() async {
        let started = expectation(description: "first catalog started")
        var finishFirst: CheckedContinuation<[Assistant], Never>?
        let latest = [assistant(.codex, name: "Latest")]
        var calls = 0
        let catalog = AssistantCatalog {
            calls += 1
            if calls == 1 {
                return await withCheckedContinuation {
                    finishFirst = $0
                    started.fulfill()
                }
            }
            return latest
        }
        let first = Task { await catalog.load() }
        await fulfillment(of: [started], timeout: 1)
        await catalog.load()
        finishFirst?.resume(returning: [assistant(.claudeCode, name: "Older")])
        await first.value
        XCTAssertEqual(catalog.choices, latest)
        XCTAssertNil(catalog.failure)
        XCTAssertFalse(catalog.isLoading)
    }

    func testCancelledLoadDoesNotPublishChoicesOrFailure() async {
        let catalog = AssistantCatalog { [self.assistant(.codex, name: "Codex")] }
        await Task {
            withUnsafeCurrentTask { $0?.cancel() }
            await catalog.load()
        }.value
        XCTAssertTrue(catalog.choices.isEmpty)
        XCTAssertNil(catalog.failure)
        XCTAssertFalse(catalog.isLoading)
    }

    func testAUsableAssistantIsSuggestedOnlyWhenNoneIsChosenOrTheChosenOneIsNotInstalled() async {
        var choices = [
            assistant(.claudeCode, name: "Claude Code", status: .notInstalled),
            assistant(.codex, name: "Codex", status: .signedOut),
            assistant(.localModel, name: "Local Provider", status: .ready),
        ]
        let catalog = AssistantCatalog { choices }
        await catalog.load()
        XCTAssertEqual(catalog.suggestion(selected: .claudeCode)?.id, .localModel, "ready beats signed out")
        XCTAssertEqual(catalog.suggestion(selected: nil)?.id, .localModel)
        XCTAssertEqual(catalog.suggestion(selected: .unspecified)?.id, .localModel)
        XCTAssertNil(catalog.suggestion(selected: .codex), "the chosen one is installed")

        choices[2] = assistant(.localModel, name: "Local Provider", status: .unreachable)
        await catalog.load()
        XCTAssertEqual(catalog.suggestion(selected: .claudeCode)?.id, .codex)

        choices[1] = assistant(.codex, name: "Codex", status: .notInstalled)
        await catalog.load()
        XCTAssertNil(catalog.suggestion(selected: .claudeCode), "no other is usable")
        XCTAssertNil(catalog.suggestion(selected: nil))
    }
}
