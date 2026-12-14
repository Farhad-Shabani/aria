import AppKit
import SwiftUI
import XCTest

@testable import Aria

@MainActor
final class AssistantSignInTests: XCTestCase {
    private static let codexLink =
        "https://auth.openai.com/oauth/authorize?redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback&state=s"
    private static let devicePage = "https://auth.openai.com/codex/device"

    @MainActor private final class ScriptedDaemon {
        var rows: [Aria_Daemon_V1_AssistantId: Assistant.Status] = [.claudeCode: .signedOut, .codex: .signedOut]
        var lists = 0
        var checks: [Aria_Daemon_V1_AssistantId] = []
        var waitingChecks: [Aria_Daemon_V1_AssistantId] = []
        var checkFailure: DaemonFailure?
        var progress: SignInProgress?
        var outcome: Result<Assistant.Status, DaemonFailure> = .success(.ready)
        /// Holds the sign-in open for 30 seconds or until it is cancelled.
        var holds = false
        var wasCancelled = false
        var progressSent: XCTestExpectation?
        var opened: [URL] = []

        var apps: [Aria_Daemon_V1_AssistantId: Assistant.CommandLineApp] = [.claudeCode: .claudeCode, .codex: .codex]

        func row(_ id: Aria_Daemon_V1_AssistantId) -> Assistant {
            Assistant(
                id: id, name: id == .codex ? "Codex" : "Claude Code", status: rows[id] ?? .ready,
                kind: apps[id].map(Assistant.Kind.commandLineApp))
        }

        func catalog() -> AssistantCatalog {
            AssistantCatalog(
                list: {
                    self.lists += 1
                    return [self.row(.claudeCode), self.row(.codex)]
                },
                check: { id, waitForSignIn in
                    self.checks.append(id)
                    if waitForSignIn { self.waitingChecks.append(id) }
                    if let failure = self.checkFailure { throw failure }
                    return self.row(id)
                },
                signIn: { id, _, progress in
                    if let sent = self.progress { try progress(sent) }
                    self.progressSent?.fulfill()
                    if self.holds {
                        do {
                            try await Task.sleep(for: .seconds(30))
                        } catch {
                            self.wasCancelled = true
                            throw error
                        }
                    }
                    self.rows[id] = try self.outcome.get()
                    return self.row(id)
                },
                open: { self.opened.append($0) })
        }
    }

    private func loaded(_ daemon: ScriptedDaemon) async -> AssistantCatalog {
        let catalog = daemon.catalog()
        await catalog.load()
        return catalog
    }

    /// Starts a held sign-in and returns once any scripted progress reached the catalog.
    private func startHeld(
        _ catalog: AssistantCatalog, _ daemon: ScriptedDaemon, _ id: Aria_Daemon_V1_AssistantId,
        method: SignInMethod
    ) async -> Task<Void, Never> {
        daemon.holds = true
        let sent = expectation(description: "progress sent")
        daemon.progressSent = sent
        let task = Task { await catalog.signIn(selected: id, method: method) }
        await fulfillment(of: [sent], timeout: 1)
        return task
    }

    func testAPickerChangeChecksOnlyTheChosenAssistantEvenWhenReady() async {
        let daemon = ScriptedDaemon()
        let catalog = await loaded(daemon)
        daemon.rows = [.claudeCode: .ready, .codex: .ready]
        await catalog.check(selected: .codex)
        await catalog.check(selected: .codex)
        XCTAssertEqual(daemon.lists, 1)
        XCTAssertEqual(daemon.checks, [.codex, .codex])
        XCTAssertTrue(daemon.waitingChecks.isEmpty)
        XCTAssertEqual(catalog.choices.map(\.status), [.signedOut, .ready])
    }

    func testAnOldDaemonsCheckKeepsOnlyTheChosenRowFromTheListAndLeavesSignInToTerminal() async {
        let daemon = ScriptedDaemon()
        var lists = 0
        let catalog = AssistantCatalog(
            list: {
                lists += 1
                return [daemon.row(.claudeCode), daemon.row(.codex)]
            },
            check: { _, _ in throw DaemonFailure.unimplemented })
        await catalog.load()
        XCTAssertFalse(catalog.signsInManually(.codex))
        daemon.rows = [.claudeCode: .ready, .codex: .signedOut]
        await catalog.check(selected: .codex)
        XCTAssertEqual(lists, 2)
        XCTAssertNil(catalog.failure)
        XCTAssertEqual(catalog.choices.map(\.status), [.signedOut, .signedOut], "only the chosen row is replaced")
        XCTAssertTrue(catalog.signsInManually(.claudeCode))
        XCTAssertTrue(catalog.signsInManually(.codex))
        await catalog.load()
        XCTAssertFalse(catalog.signsInManually(.codex), "a reloaded list may come from a newer daemon")
    }

    func testANewerDaemonAnsweringACheckBringsSignInBack() async {
        let daemon = ScriptedDaemon()
        daemon.checkFailure = .unimplemented
        let catalog = await loaded(daemon)
        await catalog.check(selected: .codex)
        XCTAssertTrue(catalog.signsInManually(.codex))
        daemon.checkFailure = nil
        await catalog.checkAgain(selected: .codex)
        XCTAssertFalse(catalog.signsInManually(.codex))
    }

    func testASupersededFallbackCannotHideSignInAfterANewerDaemonAnswers() async {
        let daemon = ScriptedDaemon()
        let started = expectation(description: "old daemon listing assistants")
        var finishFallback: CheckedContinuation<[Assistant], Never>?
        let catalog = AssistantCatalog(
            list: {
                guard daemon.checkFailure != nil else { return [daemon.row(.codex)] }
                return await withCheckedContinuation {
                    finishFallback = $0
                    started.fulfill()
                }
            },
            check: { id, _ in
                if let failure = daemon.checkFailure { throw failure }
                return daemon.row(id)
            })
        await catalog.load()
        daemon.checkFailure = .unimplemented
        let old = Task { await catalog.check(selected: .codex) }
        await fulfillment(of: [started], timeout: 1)
        daemon.checkFailure = nil
        await catalog.check(selected: .codex)
        finishFallback?.resume(returning: [Assistant(id: .codex, name: "Codex", status: .ready)])
        await old.value
        XCTAssertEqual(catalog.choices.first?.status, .signedOut)
        XCTAssertFalse(catalog.signsInManually(.codex))
    }

    func testABusyCheckOffersRetryAndActivationRechecksEvenACachedReadyRow() async {
        let daemon = ScriptedDaemon()
        daemon.rows[.codex] = .ready
        daemon.checkFailure = .refused(.busy)
        let catalog = await loaded(daemon)
        daemon.rows[.codex] = .signedOut
        await catalog.check(selected: .codex)
        XCTAssertEqual(catalog.choices.last?.status, .ready)
        XCTAssertEqual(catalog.retryMessage(for: .codex), "Another sign-in is running. Finish it, then try again.")
        daemon.checkFailure = nil
        await catalog.checkAgain(selected: .codex)
        XCTAssertNil(catalog.retryMessage(for: .codex))
        XCTAssertEqual(catalog.choices.last?.status, .signedOut)
        XCTAssertTrue(daemon.waitingChecks.isEmpty)
    }

    func testABusyCheckAfterTheUsersCancelSaysTheSignInIsStillStopping() async {
        let daemon = ScriptedDaemon()
        var waits: [Bool] = []
        let catalog = AssistantCatalog(
            list: { [daemon.row(.claudeCode), daemon.row(.codex)] },
            check: { id, waitForSignIn in
                waits.append(waitForSignIn)
                if waits.count < 3 { throw DaemonFailure.refused(.busy) }
                return daemon.row(id)
            },
            signIn: { _, _, _ in
                daemon.progressSent?.fulfill()
                try await Task.sleep(for: .seconds(30))
                return daemon.row(.codex)
            })
        await catalog.load()
        let started = expectation(description: "sign-in started")
        daemon.progressSent = started
        let signIn = Task { await catalog.signIn(selected: .codex, method: .browser) }
        await fulfillment(of: [started], timeout: 1)
        await catalog.stopSignIn()
        await signIn.value
        XCTAssertEqual(catalog.retryMessage(for: .codex), "Aria is still stopping the last sign-in. Try again.")
        XCTAssertFalse(catalog.offersDeviceCode)

        await catalog.refresh(selected: .codex)
        XCTAssertEqual(catalog.retryMessage(for: .codex), "Another sign-in is running. Finish it, then try again.")
        await catalog.refresh(selected: .codex)
        XCTAssertNil(catalog.retryMessage(for: .codex))
        XCTAssertTrue(catalog.offersDeviceCode)
        XCTAssertEqual(waits, [true, false, false])
    }

    func testACheckOvertakenBySwitchingCannotReplaceItsRow() async {
        let daemon = ScriptedDaemon()
        let started = expectation(description: "Codex check started")
        var finishCodex: CheckedContinuation<Assistant, Never>?
        let catalog = AssistantCatalog(
            list: { [daemon.row(.claudeCode), daemon.row(.codex)] },
            check: { id, _ in
                guard id == .codex else { return Assistant(id: id, name: "Claude Code", status: .ready) }
                return await withCheckedContinuation {
                    finishCodex = $0
                    started.fulfill()
                }
            })
        await catalog.load()
        let codex = Task { await catalog.check(selected: .codex) }
        await fulfillment(of: [started], timeout: 1)
        XCTAssertEqual(catalog.checking, .codex)
        await catalog.check(selected: .claudeCode)
        finishCodex?.resume(returning: Assistant(id: .codex, name: "Codex", status: .ready))
        await codex.value
        XCTAssertEqual(catalog.choices.map(\.status), [.ready, .signedOut])
        XCTAssertFalse(catalog.isLoading)
    }

    func testAnUnsavedPickerChangeCancelsSignInBeforeALateLinkArrives() async {
        let transport = FakeSettingsTransport()
        var initial = Aria_Daemon_V1_SettingsSnapshot()
        initial.settings.assistantID = .codex
        transport.snapshots = [initial]
        let settings = DaemonSettings(transport: transport)
        await settings.sync()

        let daemon = ScriptedDaemon()
        let started = expectation(description: "waiting for the Codex link")
        let cancelled = expectation(description: "the hidden sign-in is cancelled")
        var sendLink: CheckedContinuation<Void, Never>?
        let catalog = AssistantCatalog(
            list: { [daemon.row(.claudeCode), daemon.row(.codex)] },
            check: { id, _ in
                daemon.checks.append(id)
                return daemon.row(id)
            },
            signIn: { id, _, progress in
                await withTaskCancellationHandler {
                    await withCheckedContinuation {
                        sendLink = $0
                        started.fulfill()
                    }
                } onCancel: {
                    cancelled.fulfill()
                }
                try progress(.link(Self.codexLink))
                return Assistant(id: id, name: "Codex", status: .unchecked)
            },
            open: { daemon.opened.append($0) })
        await catalog.load()
        let host = NSHostingView(rootView: AssistantSettings(settings: settings, catalog: catalog).formStyle(.grouped))
        let window = NSWindow(
            contentRect: NSRect(x: -10000, y: -10000, width: 500, height: 500),
            styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.close() }
        window.contentView = host
        window.orderBack(nil)
        host.layoutSubtreeIfNeeded()

        let signIn = Task { await catalog.signIn(selected: .codex, method: .browser) }
        await fulfillment(of: [started], timeout: 1)

        let saving = expectation(description: "Claude selection not yet saved")
        var finishSave: CheckedContinuation<Void, Never>?
        transport.duringUpdate = {
            await withCheckedContinuation {
                finishSave = $0
                saving.fulfill()
            }
        }
        transport.updateError = FakeSettingsTransport.Unreachable()
        let save = Task { await settings.set { $0.assistantID = .claudeCode } }
        await fulfillment(of: [saving, cancelled], timeout: 2)
        XCTAssertEqual(settings.snapshot?.assistantID, .claudeCode)
        XCTAssertEqual(settings.confirmed?.assistantID, .codex)
        XCTAssertNil(catalog.attempt)
        sendLink?.resume()
        await signIn.value
        XCTAssertTrue(daemon.opened.isEmpty)
        XCTAssertEqual(catalog.choices.last?.status, .signedOut)
        finishSave?.resume()
        await save.value
        XCTAssertTrue(settings.hasUnsavedChange)
        XCTAssertTrue(daemon.checks.isEmpty)
    }

    func testALateConfirmationDoesNotCancelTheVisibleAssistantsSignIn() async {
        let transport = FakeSettingsTransport()
        var initial = Aria_Daemon_V1_SettingsSnapshot()
        initial.settings.assistantID = .codex
        transport.snapshots = [initial]
        var firstSave = Aria_Daemon_V1_UpdateSettingsResponse()
        firstSave.snapshot.settings.assistantID = .claudeCode
        transport.updates = [firstSave]
        let settings = DaemonSettings(transport: transport)
        await settings.sync()

        let daemon = ScriptedDaemon()
        let catalog = await loaded(daemon)
        var signIn: Task<Void, Never>?
        transport.duringUpdate = {
            await settings.set { $0.assistantID = .codex }
            signIn = await self.startHeld(catalog, daemon, .codex, method: .browser)
        }
        await settings.set { $0.assistantID = .claudeCode }
        XCTAssertEqual(settings.confirmed?.assistantID, .claudeCode)
        XCTAssertEqual(settings.snapshot?.assistantID, .codex)
        await catalog.checkConfirmedSelection(in: settings)
        XCTAssertEqual(catalog.attempt?.assistantID, .codex)
        XCTAssertTrue(daemon.checks.isEmpty)
        catalog.cancelSignIn()
        await signIn?.value
    }

    func testSwitchingAssistantsCancelsTheSignInAndDropsItsResult() async {
        let daemon = ScriptedDaemon()
        daemon.progress = .link(Self.codexLink)
        let catalog = await loaded(daemon)
        let signIn = await startHeld(catalog, daemon, .codex, method: .browser)
        XCTAssertEqual(catalog.attempt?.stage, .browser(page: URL(string: Self.codexLink)))
        await catalog.check(selected: .claudeCode)
        XCTAssertNil(catalog.attempt)
        await signIn.value
        XCTAssertTrue(daemon.wasCancelled)
        XCTAssertEqual(daemon.checks, [.claudeCode])
        XCTAssertTrue(daemon.waitingChecks.isEmpty)
        XCTAssertEqual(catalog.choices.last?.status, .signedOut)
        XCTAssertNil(catalog.notice)
    }

    func testRefreshingTheSigningInAssistantWaitsForTheSignInsOwnCheck() async {
        let daemon = ScriptedDaemon()
        let catalog = await loaded(daemon)
        let signIn = await startHeld(catalog, daemon, .codex, method: .browser)
        await catalog.checkAgain(selected: .codex)
        XCTAssertTrue(daemon.checks.isEmpty)
        XCTAssertNotNil(catalog.attempt)
        catalog.cancelSignIn()
        await signIn.value
    }

    func testEachSignInClickOpensTheCodexLinkOnceAndClaudesNever() async {
        let daemon = ScriptedDaemon()
        daemon.progress = .link(Self.codexLink)
        let catalog = await loaded(daemon)
        await catalog.signIn(selected: .codex, method: .browser)
        XCTAssertEqual(daemon.opened, [URL(string: Self.codexLink)])
        XCTAssertNil(catalog.attempt)
        XCTAssertEqual(catalog.choices.last?.status, .ready)

        daemon.rows[.codex] = .signedOut
        await catalog.check(selected: .codex)
        await catalog.signIn(selected: .codex, method: .browser)
        XCTAssertEqual(daemon.opened.count, 2)

        let claude = await startHeld(catalog, daemon, .claudeCode, method: .browser)
        XCTAssertEqual(catalog.attempt?.stage, .browser(page: nil))
        catalog.reopenSignInPage()
        XCTAssertEqual(daemon.opened.count, 2)
        catalog.cancelSignIn()
        await claude.value
    }

    func testAnInvalidLinkIsNeverOpenedAndEndsTheAttempt() async {
        let daemon = ScriptedDaemon()
        daemon.progress = .link("https://evil.example/oauth/authorize?state=s")
        let catalog = await loaded(daemon)
        await catalog.signIn(selected: .codex, method: .browser)
        XCTAssertTrue(daemon.opened.isEmpty)
        XCTAssertNil(catalog.attempt)
        XCTAssertNotNil(catalog.notice)
        XCTAssertEqual(daemon.checks, [.codex])
        XCTAssertEqual(daemon.waitingChecks, [.codex])
    }

    func testAnAssistantOtherThanCodexThatHandsOverAPageIsRefused() async {
        XCTAssertNotNil(SignInDestination.validateLink(Self.codexLink, for: .codex))
        XCTAssertNil(SignInDestination.validateLink(Self.codexLink, for: .claudeCode))
        XCTAssertNil(
            SignInDestination.validateDeviceCode(page: Self.devicePage, userCode: "ABCD-1234", for: .claudeCode))

        let daemon = ScriptedDaemon()
        daemon.apps[.claudeCode] = .codex
        daemon.progress = .link(Self.codexLink)
        let catalog = await loaded(daemon)
        await catalog.signIn(selected: .claudeCode, method: .browser)
        XCTAssertTrue(daemon.opened.isEmpty)
        XCTAssertNil(catalog.attempt)
        XCTAssertEqual(catalog.notice?.text, "Aria couldn’t sign in to Claude Code. Try again.")
    }

    func testCancelClearsTheDeviceCodeAndChecksAgain() async {
        let daemon = ScriptedDaemon()
        daemon.progress = .deviceCode(verificationURL: Self.devicePage, userCode: "ABCD-1234")
        let catalog = await loaded(daemon)
        let signIn = await startHeld(catalog, daemon, .codex, method: .deviceCode)
        guard case .deviceCode(let code?) = catalog.attempt?.stage else { return XCTFail("no code shown") }
        XCTAssertEqual(code.userCode, "ABCD-1234")
        XCTAssertTrue(daemon.opened.isEmpty, "the device page waits for the user")
        await catalog.stopSignIn()
        XCTAssertNil(catalog.attempt)
        await signIn.value
        XCTAssertTrue(daemon.wasCancelled)
        XCTAssertEqual(daemon.checks, [.codex])
        XCTAssertEqual(daemon.waitingChecks, [.codex])
        XCTAssertNil(catalog.notice)
    }

    func testAFailedDeviceSignInClearsItsCode() async {
        let daemon = ScriptedDaemon()
        daemon.progress = .deviceCode(verificationURL: Self.devicePage, userCode: "ABCD-1234")
        daemon.outcome = .failure(.refused(.assistantFailed))
        let catalog = await loaded(daemon)
        await catalog.signIn(selected: .codex, method: .deviceCode)
        XCTAssertNil(catalog.attempt)
        XCTAssertNotNil(catalog.notice)
        XCTAssertEqual(daemon.checks, [.codex])
    }

    func testUseDeviceCodeFollowsOnlyAnUnfinishedBrowserSignInThatLeftCodexSignedOut() async {
        let daemon = ScriptedDaemon()
        let catalog = await loaded(daemon)
        XCTAssertFalse(catalog.offersDeviceCode)

        daemon.outcome = .success(.signedOut)
        await catalog.signIn(selected: .claudeCode, method: .browser)
        XCTAssertFalse(catalog.offersDeviceCode, "Claude Code has no device sign-in")
        await catalog.signIn(selected: .codex, method: .browser)
        XCTAssertTrue(catalog.offersDeviceCode, "the sign-in ended without signing Codex in")
        daemon.outcome = .success(.ready)
        await catalog.signIn(selected: .codex, method: .browser)
        XCTAssertFalse(catalog.offersDeviceCode, "Codex signed in")
        daemon.rows[.codex] = .signedOut
        await catalog.check(selected: .codex)

        daemon.outcome = .failure(.refused(.assistantFailed))
        daemon.rows[.codex] = .ready
        await catalog.signIn(selected: .codex, method: .browser)
        XCTAssertFalse(catalog.offersDeviceCode, "the fresh check found Codex ready")

        daemon.rows[.codex] = .signedOut
        await catalog.check(selected: .codex)
        await catalog.signIn(selected: .codex, method: .browser)
        XCTAssertTrue(catalog.offersDeviceCode)

        await catalog.signIn(selected: .claudeCode, method: .browser)
        XCTAssertFalse(catalog.offersDeviceCode, "Claude Code has no device sign-in")

        let canceled = await startHeld(catalog, daemon, .codex, method: .browser)
        await catalog.stopSignIn()
        await canceled.value
        XCTAssertTrue(catalog.offersDeviceCode)
    }

    func testABusyDaemonStartsNoSecondSignInAndChecksNothing() async {
        let daemon = ScriptedDaemon()
        daemon.outcome = .failure(.refused(.busy))
        let catalog = await loaded(daemon)
        await catalog.signIn(selected: .codex, method: .browser)
        XCTAssertEqual(catalog.notice?.text, "Another sign-in is running. Finish it, then try again.")
        XCTAssertTrue(daemon.checks.isEmpty)
        XCTAssertNil(catalog.attempt)
    }

    func testADaemonWithoutSignInLeavesItToTerminal() async {
        let daemon = ScriptedDaemon()
        daemon.outcome = .failure(.unimplemented)
        let catalog = await loaded(daemon)
        await catalog.signIn(selected: .codex, method: .browser)
        XCTAssertTrue(catalog.signsInManually(.claudeCode))
        XCTAssertTrue(catalog.signsInManually(.codex))
        XCTAssertTrue(daemon.checks.isEmpty)
        XCTAssertNil(catalog.attempt)
    }

    func testALaterCheckOrLoadClearsAnOldSignInNotice() async {
        let daemon = ScriptedDaemon()
        daemon.outcome = .failure(.refused(.cancelled))
        let catalog = await loaded(daemon)
        await catalog.signIn(selected: .codex, method: .browser)
        XCTAssertEqual(catalog.notice?.text, "Signing in to Codex stopped. Try again.", "its own check keeps it")

        daemon.rows[.codex] = .ready
        await catalog.checkAgain(selected: .codex)
        XCTAssertNil(catalog.notice)

        daemon.rows[.codex] = .signedOut
        await catalog.check(selected: .codex)
        await catalog.signIn(selected: .codex, method: .browser)
        XCTAssertNotNil(catalog.notice)
        await catalog.load()
        XCTAssertNil(catalog.notice)
    }

    func testActivationKeepsDevicePermissionAdviceUntilAnExplicitRetry() async {
        let daemon = ScriptedDaemon()
        daemon.outcome = .failure(.refused(.assistantFailed))
        let catalog = await loaded(daemon)
        await catalog.signIn(selected: .codex, method: .deviceCode)
        let advice = catalog.notice
        XCTAssertTrue(advice?.text.contains("ChatGPT security settings") == true)
        await catalog.checkAgain(selected: .codex)
        XCTAssertEqual(catalog.notice, advice)
        XCTAssertEqual(daemon.checks, [.codex, .codex])
        await catalog.refresh(selected: .codex)
        XCTAssertNil(catalog.notice)
    }

    func testAnUnsupportedDeviceCodeSaysWhenItsFixAppliesAndKeepsBrowserSignIn() async {
        let daemon = ScriptedDaemon()
        daemon.outcome = .failure(.refused(.unsupported))
        let catalog = await loaded(daemon)
        await catalog.signIn(selected: .codex, method: .deviceCode)
        XCTAssertFalse(catalog.signsInManually(.codex))
        XCTAssertEqual(daemon.checks, [.codex])
        XCTAssertEqual(
            catalog.notice?.text,
            "Aria couldn’t sign in to Codex with a code. Try again. If your account refuses device codes, "
                + "turn on device code sign-in in your ChatGPT security settings, or ask your workspace administrator."
        )
        XCTAssertNil(catalog.attempt)

        await catalog.signIn(selected: .claudeCode, method: .deviceCode)
        XCTAssertEqual(
            catalog.notice?.text, "Aria couldn’t sign in to Claude Code with a code. Try again.", "it has no fix")
    }

    func testAnUnsupportedBrowserSignInLeavesThatAssistantToTerminalUntilTheUserTriesAgain() async {
        let daemon = ScriptedDaemon()
        daemon.outcome = .failure(.refused(.unsupported))
        let catalog = await loaded(daemon)
        await catalog.signIn(selected: .codex, method: .browser)
        XCTAssertTrue(catalog.signsInManually(.codex))
        XCTAssertFalse(catalog.signsInManually(.claudeCode))
        XCTAssertTrue(daemon.checks.isEmpty)
        XCTAssertNil(catalog.notice)
        await catalog.checkAgain(selected: .codex)
        XCTAssertTrue(catalog.signsInManually(.codex), "activation alone doesn't bring it back")
        await catalog.refresh(selected: .codex)
        XCTAssertFalse(catalog.signsInManually(.codex))
    }

    func testTryAgainOnAnAssistantThatIsntInstalledReloadsEveryRow() async {
        let daemon = ScriptedDaemon()
        daemon.rows = [.claudeCode: .notInstalled, .codex: .notInstalled]
        let catalog = await loaded(daemon)
        XCTAssertNil(catalog.suggestion(selected: .claudeCode))
        daemon.rows[.codex] = .signedOut
        await catalog.refresh(selected: .claudeCode)
        XCTAssertEqual(catalog.choices.last?.menuTitle, "Codex")
        XCTAssertEqual(catalog.suggestion(selected: .claudeCode)?.id, .codex)
        XCTAssertTrue(daemon.checks.isEmpty)
    }

    func testCancelChecksAgainOnlyAfterTheSignInCallClosed() async {
        let daemon = ScriptedDaemon()
        var events: [String] = []
        let started = expectation(description: "sign-in started")
        let catalog = AssistantCatalog(
            list: { [daemon.row(.claudeCode), daemon.row(.codex)] },
            check: { id, waitForSignIn in
                XCTAssertTrue(waitForSignIn)
                events.append("check")
                return daemon.row(id)
            },
            signIn: { _, _, _ in
                started.fulfill()
                defer { events.append("sign-in closed") }
                // Closing the call takes a moment after the hang-up.
                try? await Task.sleep(for: .seconds(30))
                await Task.yield()
                throw CancellationError()
            })
        await catalog.load()
        let signIn = Task { await catalog.signIn(selected: .codex, method: .browser) }
        await fulfillment(of: [started], timeout: 1)
        await catalog.stopSignIn()
        await signIn.value
        XCTAssertEqual(events, ["sign-in closed", "check"])
        XCTAssertNil(catalog.attempt)
    }

    func testASignInEndedByLeavingIsCheckedWhenThePaneReturns() async {
        let daemon = ScriptedDaemon()
        let catalog = await loaded(daemon)
        await catalog.recheckInterrupted(selected: .codex)
        XCTAssertTrue(daemon.checks.isEmpty, "nothing was interrupted")

        let signIn = await startHeld(catalog, daemon, .codex, method: .browser)
        catalog.cancelSignIn()
        daemon.rows[.codex] = .ready
        await catalog.recheckInterrupted(selected: .claudeCode)
        await catalog.recheckInterrupted(selected: .codex)
        await signIn.value
        await catalog.recheckInterrupted(selected: .codex)
        XCTAssertEqual(daemon.checks, [.codex])
        XCTAssertEqual(daemon.waitingChecks, [.codex])
        XCTAssertEqual(catalog.choices.last?.status, .ready)
    }
}
