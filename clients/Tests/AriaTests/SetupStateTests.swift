import XCTest

@testable import Aria

@MainActor
final class SetupStateTests: XCTestCase {
    private struct Refused: Error {}

    @MainActor
    private final class Harness {
        var inspection = SetupStateTests.freshMac()
        var applied: Aria_Setup_V1_ApplyRequest?
        var onEvent: (@Sendable (Aria_Setup_V1_SetupEvent) -> Void)?
        var applyError: Error?
        var applyContinuation: CheckedContinuation<Aria_Setup_V1_Summary, Error>?
        var ariaKey = AriaKeyState.needsAccessibility
        var ariaKeyChecks = 0
        var openedFor = [AriaKeyState]()
        var speakers = [EnrolledSpeaker]()
        var enrolledNames = [String]()
        var enrollError: Error?
        var holdsEnrollment = false
        var enrollsDespiteCancel = false
        var enrollment: CheckedContinuation<Void, Never>?
        var launchAtLogin = 0
        var installedCommandLineTool = 0
        var commandLineToolProblem: String?
        var summary = SetupStateTests.summary(grant: .armed)
        var hasPairedPhone: Bool? = false
        var holdsPhoneCheck = false
        var hasCountedPhones = false
        var openedAria = 0

        var effects: SetupState.Effects {
            .init(
                inspect: { self.inspection },
                apply: { request, onEvent in
                    self.applied = request
                    self.onEvent = onEvent
                    if let error = self.applyError { throw error }
                    return try await withCheckedThrowingContinuation { self.applyContinuation = $0 }
                },
                ariaKeyState: {
                    self.ariaKeyChecks += 1
                    return self.ariaKey
                },
                openPrivacySettings: { self.openedFor.append($0) },
                speakers: { self.speakers },
                enroll: { name in
                    self.enrolledNames.append(name)
                    if self.holdsEnrollment {
                        await withTaskCancellationHandler {
                            await withCheckedContinuation { self.enrollment = $0 }
                        } onCancel: {
                            Task { @MainActor in self.enrollment?.resume() }
                        }
                        if !self.enrollsDespiteCancel { try Task.checkCancellation() }
                    }
                    if let error = self.enrollError { throw error }
                },
                launchAtLogin: {
                    self.launchAtLogin += 1
                    return nil
                },
                installCommandLineTool: {
                    self.installedCommandLineTool += 1
                    return self.commandLineToolProblem
                },
                hasPairedPhone: {
                    if self.holdsPhoneCheck { try? await Task.sleep(for: .seconds(3600)) }
                    self.hasCountedPhones = true
                    return self.hasPairedPhone
                },
                openAria: { self.openedAria += 1 },
                waitForGrant: { await Task.yield() }
            )
        }
    }

    private static func engine(
        _ key: String, default isDefault: Bool = false, unsupported: String? = nil,
        model: Aria_Setup_V1_ModelSource = .downloads
    ) -> Aria_Setup_V1_Choice {
        var engine = Aria_Setup_V1_Choice()
        engine.id = key
        engine.label = key.capitalized
        engine.default = isDefault
        engine.modelSource = model
        if let unsupported {
            engine.availability = .unsupported
            engine.availabilityDetail = unsupported
        } else {
            engine.availability = .ready
        }
        return engine
    }

    private static func model(
        _ name: String, engine: String = "", present: Bool = false, default isDefault: Bool = true
    )
        -> Aria_Setup_V1_Model
    {
        var model = Aria_Setup_V1_Model()
        model.id = name
        model.title = name.capitalized
        model.sizeBytes = 10
        model.engineID = engine
        model.files = present ? .complete : .absent
        model.downloadByDefault = isDefault
        return model
    }

    /// Nothing configured, nothing on disk, no service.
    static func freshMac() -> Aria_Setup_V1_Inspection {
        var inspection = Aria_Setup_V1_Inspection()
        inspection.macos = true
        inspection.sttChoices = [
            engine("parakeet", default: true), engine("parakeet-mlx", unsupported: "needs MLX"),
        ]
        inspection.ttsChoices = [engine("system", default: true), engine("kokoro")]
        inspection.defaults.sttEngineID = "parakeet"
        inspection.defaults.ttsEngineID = "system"
        inspection.models = [
            model("parakeet", engine: "parakeet"),
            model("kokoro", engine: "kokoro"),
            model("speaker", default: false),
            model("segmentation"),
        ]
        inspection.service.job = .absent
        var missing = Aria_Setup_V1_Missing()
        missing.kind = .settings
        inspection.missing = [missing]
        return inspection
    }

    static func summary(grant: Aria_Setup_V1_Grant, voiceModel: Bool = true) -> Aria_Setup_V1_Summary {
        var summary = Aria_Setup_V1_Summary()
        summary.grant = grant
        summary.voiceModelPresent = voiceModel
        return summary
    }

    private func waitUntil(_ condition: () -> Bool, file: StaticString = #filePath, line: UInt = #line) async {
        for _ in 0..<1_000 {
            if condition() { return }
            await Task.yield()
        }
        XCTFail("State did not settle", file: file, line: line)
    }

    private func welcome(_ harness: Harness) async -> SetupState {
        let state = SetupState(effects: harness.effects, runner: SetupRunner())
        state.start()
        await waitUntil { state.step == .intro || state.step == .welcome }
        if state.step == .intro { state.next() }
        return state
    }

    private func walkToTryOut(_ harness: Harness) async -> SetupState {
        let state = await walkToVoice(harness)
        state.next()
        XCTAssertEqual(state.step, .tryOut)
        return state
    }

    private func walkToApplying(_ harness: Harness) async -> SetupState {
        let state = await welcome(harness)
        state.next()
        XCTAssertEqual(state.step, .choices)
        state.next()
        await waitUntil { harness.applyContinuation != nil }
        XCTAssertEqual(state.step, .applying)
        return state
    }

    private func walkToVoice(_ harness: Harness) async -> SetupState {
        let state = await walkToApplying(harness)
        harness.applyContinuation?.resume(returning: harness.summary)
        await waitUntil { state.step == .voice }
        return state
    }

    /// Access is still off when the install ends, so the walk stops on Allow Access.
    private func walkToGrant(_ harness: Harness) async -> SetupState {
        harness.summary = Self.summary(grant: .waiting)
        let state = await walkToApplying(harness)
        harness.applyContinuation?.resume(returning: harness.summary)
        await waitUntil { state.step == .grant }
        return state
    }

    func testModelTitleFallsBackToItsKey() async {
        let state = await welcome(Harness())
        XCTAssertEqual(state.title(ofModel: "speaker"), "Speaker")
        XCTAssertEqual(state.title(ofModel: "unknown"), "unknown")
    }

    func testExpressAppliesTheDefaultsWithoutTheChoicePages() async {
        let harness = Harness()
        let state = await welcome(harness)
        XCTAssertEqual(state.expressTotal, "Total download: 20 bytes")

        state.express()
        await waitUntil { harness.applyContinuation != nil }
        XCTAssertEqual(state.step, .applying)
        XCTAssertEqual(harness.applied?.selections, harness.inspection.defaults)
        XCTAssertEqual(harness.applied?.downloads, ["parakeet", "segmentation"])

        state.cancel()
        harness.applyContinuation?.resume(throwing: SetupClientError.cancelled)
        await waitUntil { state.step == .welcome }
        XCTAssertNil(state.news, "a canceled install landed nothing")
    }

    func testPagesSlideForwardExceptOnBack() async {
        let harness = Harness()
        let state = await welcome(harness)
        XCTAssertTrue(state.isMovingForward)
        state.next()
        XCTAssertTrue(state.isMovingForward)
        state.back()
        XCTAssertFalse(state.isMovingForward)
        state.next()
        XCTAssertTrue(state.isMovingForward)
    }

    func testChangingEnginesStartsTheDownloadPicksOver() async {
        let harness = Harness()
        let state = await welcome(harness)
        state.next()
        state.downloads = []

        state.selections.ttsEngineID = "kokoro"

        XCTAssertEqual(state.downloads, ["parakeet", "kokoro", "segmentation"])
    }

    func testFreshSetupPicksThePreferredDownloadUntilAnotherModelIsChosen() async {
        let harness = Harness()
        let persian = SpeechModelsTests.persianModels()
        harness.inspection.sttLanguage = "auto"
        harness.inspection.sttChoices = persian.sttChoices
        harness.inspection.models.append(Self.model("whisper-candle", engine: "whisper-candle"))
        harness.inspection.models.append(Self.model("tinyasr", engine: "tinyasr"))
        let state = await welcome(harness)
        state.next()

        state.language = "fa"
        XCTAssertEqual(state.selections.sttEngineID, "tinyasr")
        XCTAssertTrue(state.downloads.contains("tinyasr"))
        XCTAssertFalse(state.downloads.contains("whisper-candle"))
        XCTAssertNil(harness.applied)

        state.selections.sttEngineID = "whisper-candle"
        XCTAssertNil(state.speechModelNote)
        XCTAssertTrue(state.downloads.contains("whisper-candle"))
        XCTAssertFalse(state.downloads.contains("tinyasr"))
    }

    func testALanguageTheModelLacksBringsAModelThatHasIt() async {
        let harness = Harness()
        harness.inspection.sttLanguage = "en-us"
        harness.inspection.sttChoices = [("moonshine", ["en"]), ("parakeet", ["de", "en"])].map { id, codes in
            var engine = Self.engine(id)
            engine.settable = true
            engine.languages.codes = codes
            return engine
        }
        harness.inspection.defaults.sttEngineID = "moonshine"
        let state = await welcome(harness)
        state.next()
        XCTAssertFalse(state.downloads.contains("parakeet"))

        state.language = "de"
        XCTAssertEqual(state.selections.sttEngineID, "parakeet")
        XCTAssertEqual(state.speechModelNote, "Switched to Parakeet for German.")
        XCTAssertEqual(state.speechEngines.map(\.id), ["parakeet"])
        XCTAssertTrue(state.downloads.contains("parakeet"))

        state.downloads = []
        XCTAssertTrue(state.languageChoices.contains("en-us"), "the saved one can come back")
        state.language = "en-us"
        XCTAssertEqual(state.selections.sttEngineID, "parakeet", "the model stays")
        XCTAssertNil(state.speechModelNote)
        XCTAssertFalse(state.selections.hasSttLanguage, "the saved language isn't sent again")
        XCTAssertEqual(state.downloads, [], "a language alone keeps the download picks")

        state.selections.sttEngineID = "moonshine"
        state.language = "de"
        state.next()
        await waitUntil { harness.applyContinuation != nil }
        XCTAssertEqual(harness.applied?.selections.sttLanguage, "de")
        XCTAssertEqual(harness.applied?.selections.sttEngineID, "parakeet")
        harness.applyContinuation?.resume(throwing: SetupClientError.cancelled)
    }

    func testCustomizeWalksBackToTheWelcomePage() async {
        let harness = Harness()
        let state = await welcome(harness)

        state.next()
        XCTAssertEqual(state.step, .choices)
        state.back()
        XCTAssertEqual(state.step, .welcome)
    }

    func testStagesAndOrderFollowTheSteps() {
        let walk: [SetupState.Step] = [
            .inspecting, .intro, .welcome, .choices, .applying, .grant, .voice, .tryOut, .phone, .openAria, .done,
            .failed("x"),
        ]
        XCTAssertEqual(
            walk.map(\.order), [-2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 7, 8],
            "Open Aria and done share a page")
        XCTAssertEqual(
            walk.map(\.stage),
            [nil, nil, .welcome, .engines, .install, .grant, .voice, .tryOut, .phone, .openAria, nil, nil]
        )
        XCTAssertNil(SetupState.Step.failed("x").caption)
        XCTAssertEqual(SetupState.Step.welcome.title, "Welcome to Aria")
    }

    func testSummariesReadAsSentences() async {
        let harness = Harness()
        let state = await welcome(harness)
        state.next()

        XCTAssertEqual(state.downloadTotal, "Total download: 20 bytes")
        state.downloads = []
        XCTAssertEqual(state.downloadTotal, "Nothing selected.")
        state.downloads = ["speaker"]
        XCTAssertEqual(state.downloadTotal, "Total download: 10 bytes")

        XCTAssertEqual(state.installRows.map(\.progress), [.pending, .pending, .pending])
        state.next()
        await waitUntil { harness.applyContinuation != nil }
        var started = Aria_Setup_V1_SetupEvent()
        started.started = .settings
        harness.onEvent?(started)
        await waitUntil { state.applying == .settings }
        started.started = .wakeword
        harness.onEvent?(started)
        XCTAssertEqual(state.installRows.map(\.progress), [.running, .pending, .pending])
        started.started = .models
        harness.onEvent?(started)
        await waitUntil { state.applying == .models }
        XCTAssertEqual(state.installRows.map(\.progress), [.done, .running, .pending])
        XCTAssertEqual(
            state.installRows.map(\.title), ["Settings", "Models", "Background service"])
    }

    func testFreshMacWalksEveryStepToDone() async {
        let harness = Harness()
        harness.commandLineToolProblem = "The aria command was not installed."
        let state = await walkToApplying(harness)

        XCTAssertEqual(state.selections.sttEngineID, "parakeet")
        XCTAssertEqual(state.selections.ttsEngineID, "system")
        XCTAssertFalse(state.selections.wake)
        XCTAssertEqual(harness.applied?.downloads, ["parakeet", "segmentation"], "the speaker model is off by default")
        XCTAssertEqual(harness.launchAtLogin, 0, "login waits for the install to finish")
        XCTAssertEqual(harness.installedCommandLineTool, 0)

        harness.applyContinuation?.resume(returning: harness.summary)
        await waitUntil { state.step == .voice }
        XCTAssertEqual(harness.launchAtLogin, 1, "the install ends while the person still watches it")
        XCTAssertEqual(harness.installedCommandLineTool, 1)

        state.voiceName = " Ada "
        state.recordVoice()
        await waitUntil { state.step == .tryOut }
        XCTAssertEqual(harness.enrolledNames, ["Ada"])
        XCTAssertEqual(state.enrolled, "Voice saved for Ada.")

        state.dictationEvent(Self.delivered(words: 2))
        state.next()
        XCTAssertEqual(state.step, .phone, "a Mac that can't list phones offers to pair one")
        state.next()
        XCTAssertEqual(state.step, .openAria)
        XCTAssertEqual(
            state.installNotice, "The aria command was not installed.", "the last page says what did not land")

        state.shortcutOpenedAria()
        XCTAssertEqual(state.step, .done)
        XCTAssertEqual(harness.launchAtLogin, 1, "ending setup starts nothing more")
    }

    func testApplyEventsDriveTheStepAndTheProgress() async {
        let harness = Harness()
        let state = await walkToApplying(harness)
        var started = Aria_Setup_V1_SetupEvent()
        started.started = .models
        var download = Aria_Setup_V1_SetupEvent()
        download.download.modelID = "parakeet"
        download.download.receivedBytes = 5
        download.download.totalBytes = 10

        harness.onEvent?(started)
        harness.onEvent?(download)
        await waitUntil { state.downloadProgress["parakeet"] != nil }

        XCTAssertEqual(state.applying, .models)
        XCTAssertEqual(state.downloadProgress["parakeet"]?.receivedBytes, 5)
        XCTAssertEqual(
            state.runningDownload, ModelTransfer(received: 5, total: 20),
            "the bar counts the model not started yet at its listed size")
        XCTAssertEqual(state.installFraction, (1 + 0.25) / 3, accuracy: 1e-9, "settings done, a quarter downloaded")

        var service = Aria_Setup_V1_SetupEvent()
        service.started = .service
        harness.onEvent?(service)
        await waitUntil { state.applying == .service }
        XCTAssertNil(state.runningDownload, "the download ends when the models step does")
        XCTAssertEqual(state.installFraction, 2.0 / 3, accuracy: 1e-9)
    }

    func testCancelDuringApplyReturnsToTheChoices() async {
        let harness = Harness()
        let state = await walkToApplying(harness)

        state.cancel()
        harness.applyContinuation?.resume(throwing: SetupClientError.cancelled)
        await waitUntil { state.step == .choices }
    }

    func testApplyFailureIsShownAndRetryReinspects() async {
        let harness = Harness()
        harness.applyError = SetupClientError.failed("curl exited with 22")
        let state = await welcome(harness)
        state.next()
        state.next()
        await waitUntil { state.step == .failed(SetupState.applyFailure) }

        state.retry()
        await waitUntil { state.step == .intro }
    }

    func testGrantWaitsUntilTheHotkeyArms() async {
        let harness = Harness()
        let state = await walkToGrant(harness)
        XCTAssertFalse(state.isHotkeyReady)

        harness.ariaKey = .armed
        await waitUntil { state.step == .voice }
        XCTAssertTrue(state.isHotkeyReady, "the last page teaches the Aria key once it arms")
    }

    func testTheGrantPageFollowsThePermissionTheAriaKeyLacks() async {
        let harness = Harness()
        harness.summary = Self.summary(grant: .waiting)
        harness.ariaKey = .needsInputMonitoring
        let state = await walkToApplying(harness)

        harness.applyContinuation?.resume(returning: harness.summary)
        await waitUntil { state.ariaKeyState == .needsInputMonitoring }
        state.openPrivacySettings()

        XCTAssertEqual(state.step, .grant)
        XCTAssertEqual(harness.openedFor, [.needsInputMonitoring])
    }

    func testVoiceIsSkippedWhenSomeoneIsEnrolledOrTheModelWasSkipped() async {
        let harness = Harness()
        harness.speakers = [EnrolledSpeaker(name: "Ada", role: .owner)]
        let state = await walkToApplying(harness)
        harness.applyContinuation?.resume(returning: harness.summary)
        await waitUntil { state.step == .tryOut }

        XCTAssertFalse(SetupState.offersVoice(Self.summary(grant: .armed, voiceModel: false), speakers: []))
        XCTAssertTrue(SetupState.offersVoice(Self.summary(grant: .armed), speakers: []))
    }

    /// The answers come from the daemon's own `--yes` rule, verbatim: an
    /// engine this Mac cannot run blocks the page, one setup does not
    /// know passes through.
    func testConfiguredMacStartsFromItsAnswersAndHasNothingToDownload() async {
        var inspection = Self.freshMac()
        inspection.defaults.sttEngineID = "parakeet-mlx"
        inspection.defaults.ttsEngineID = "futuristic"
        inspection.models = inspection.models.map { model in
            var model = model
            model.files = .complete
            return model
        }
        inspection.missing = []
        let harness = Harness()
        harness.inspection = inspection
        let state = SetupState(effects: harness.effects, runner: SetupRunner())
        state.start()
        await waitUntil { state.step == .welcome }
        XCTAssertNil(state.expressTotal, "a Mac with everything in place has nothing to download")
        state.express()
        XCTAssertEqual(state.step, .welcome, "an engine this Mac cannot run blocks Express too")
        state.next()

        XCTAssertEqual(state.selections, inspection.defaults)
        XCTAssertTrue(SetupState.plan(inspection, state.selections).isEmpty)
        XCTAssertEqual(state.downloadTotal, "No downloads needed.")
        XCTAssertEqual(state.blockedBy, "Parakeet-Mlx: needs MLX")
        state.next()
        XCTAssertEqual(state.step, .choices, "an engine this Mac cannot run does not pass")
        XCTAssertFalse(SetupState.shouldOffer(inspection, offeredBefore: false))
    }

    func testPlanFollowsTheChosenEngines() {
        let inspection = Self.freshMac()
        var selections = inspection.defaults
        selections.ttsEngineID = "kokoro"

        XCTAssertEqual(
            SetupState.plan(inspection, selections).map(\.id),
            ["parakeet", "kokoro", "speaker", "segmentation"]
        )
    }

    func testPlanLeavesTheLocalEngineAloneWhileTheServerRecognizes() {
        var inspection = Self.freshMac()
        inspection.sttRunsOn = .server

        XCTAssertFalse(SetupState.plan(inspection, inspection.defaults).map(\.id).contains("parakeet"))
    }

    func testPlanSkipsAModelConfiguredElsewhere() {
        var inspection = Self.freshMac()
        inspection.models[0].files = .external

        XCTAssertFalse(SetupState.plan(inspection, inspection.defaults).map(\.id).contains("parakeet"))
    }

    func testInstalledModelUpgradeIsOptional() {
        var inspection = Self.freshMac()
        inspection.models[0].files = .complete
        inspection.models[0].upgradeAvailable = true
        inspection.models[0].downloadByDefault = false

        XCTAssertTrue(SetupState.plan(inspection, inspection.defaults).map(\.id).contains("parakeet"))
        XCTAssertFalse(SetupState.expressPlan(inspection, inspection.defaults).map(\.id).contains("parakeet"))
    }

    func testExpressPreviewMatchesTheDownloadRequest() async {
        var inspection = Self.freshMac()
        inspection.models[3].files = .complete
        let harness = Harness()
        harness.inspection = inspection
        let state = await welcome(harness)
        let preview = SetupState.expressPlan(state.inspection, state.selections)

        XCTAssertEqual(preview.map(\.id), ["parakeet"], "the installed and the optional are left out")
        XCTAssertEqual(SetupState.total(preview), "Total download: 10 bytes")
        state.express()
        await waitUntil { harness.applyContinuation != nil }
        XCTAssertEqual(harness.applied?.downloads, preview.map(\.id))
    }

    func testTotalNeverClaimsAnExactSizeForAResumedDownload() {
        var resumed = Self.model("parakeet", engine: "parakeet")
        resumed.files = .partial

        XCTAssertEqual(SetupState.total([]), "No downloads needed.")
        XCTAssertEqual(SetupState.total([Self.model("speaker")]), "Total download: 10 bytes")
        XCTAssertEqual(SetupState.total([resumed, Self.model("speaker")]), "Total download: up to 20 bytes")
    }

    func testEngineDownloadTellsWhatPickingItFetches() {
        var inspection = Self.freshMac()
        inspection.models[1].files = .partial
        var nemotron = Self.model("nemotron", engine: "nemotron")
        nemotron.files = .external
        inspection.models += [Self.model("moonshine", engine: "moonshine", present: true), nemotron]
        let download = { (key: String) in EngineDownload(of: Self.engine(key), in: inspection) }
        let source = { (model: Aria_Setup_V1_ModelSource) in
            EngineDownload(of: Self.engine("other", model: model), in: inspection)
        }

        XCTAssertEqual(download("parakeet"), .size("10 bytes"))
        XCTAssertEqual(download("parakeet").note, "Download size: 10 bytes")
        XCTAssertNil(source(.builtIn).note, "the picker already shows a status")
        XCTAssertEqual(source(.builtIn), .status("Built in"))
        XCTAssertEqual(download("moonshine"), .status("Downloaded"))
        XCTAssertEqual(download("nemotron"), .status("Custom model"))
        XCTAssertEqual(download("kokoro").brief, "up to 10 bytes")
        XCTAssertEqual(source(.fetchedOnFirstUse), .status("Fetched on first use"))
        XCTAssertEqual(source(.unspecified), .status("Size unknown"), "never shown as nothing to download")
    }

    func testSelfFetchingEngineIsNotedOutsideTheTotal() async {
        var inspection = Self.freshMac()
        inspection.sttChoices[1].availability = .missing
        inspection.sttChoices[1].modelSource = .fetchedOnFirstUse
        inspection.defaults.sttEngineID = "parakeet-mlx"
        let harness = Harness()
        harness.inspection = inspection
        let state = await welcome(harness)

        XCTAssertEqual(state.selfFetchingNotes, ["Parakeet-Mlx downloads its model on first use."])
        XCTAssertEqual(SetupState.expressPlan(state.inspection, state.selections).map(\.id), ["segmentation"])
    }

    func testWizardIsOfferedOnce() {
        var missing = Aria_Setup_V1_Missing()
        missing.kind = .grant
        var inspection = Aria_Setup_V1_Inspection()
        XCTAssertFalse(SetupState.shouldOffer(inspection, offeredBefore: false))
        inspection.missing = [missing]
        XCTAssertTrue(SetupState.shouldOffer(inspection, offeredBefore: false))
        XCTAssertFalse(SetupState.shouldOffer(inspection, offeredBefore: true))
    }

    func testARemappedKeyAloneDoesNotOpenTheWizard() {
        var inspection = Aria_Setup_V1_Inspection()
        var remapped = Aria_Setup_V1_Missing()
        remapped.kind = .keyRemapped
        inspection.missing = [remapped]
        XCTAssertFalse(SetupState.shouldOffer(inspection, offeredBefore: false))
    }

    func testAMissingSttModelReopensTheWizard() throws {
        var inspection = SetupStateTests.freshMac()
        let model = try XCTUnwrap(
            inspection.models.first { $0.engineID == inspection.defaults.sttEngineID })
        var missing = Aria_Setup_V1_Missing()
        missing.kind = .model
        missing.modelID = model.id
        inspection.missing = [missing]

        XCTAssertTrue(SetupState.shouldOffer(inspection, offeredBefore: true))

        missing.modelID = "another-engine"
        inspection.missing = [missing]
        XCTAssertFalse(SetupState.shouldOffer(inspection, offeredBefore: true))
    }

    func testAFailedEnrollmentShowsTheSpeakerFailure() async {
        let harness = Harness()
        harness.enrollError = SpeakerFailure(errorDescription: "That name is already in use.")
        let state = await walkToVoice(harness)

        state.voiceName = "Ada"
        state.recordVoice()
        await waitUntil { !state.isBusy }

        XCTAssertEqual(state.notice, "That name is already in use.")
        XCTAssertEqual(state.step, .voice)
    }

    private static func delivered(
        words: UInt32, outcome: Aria_Daemon_V1_DeliveryOutcome = .inserted
    ) -> Aria_Daemon_V1_DictationEvent {
        var event = Aria_Daemon_V1_DictationEvent()
        event.stage = .delivered
        event.outcome = outcome
        event.wordCount = words
        return event
    }

    func testOnlyADictationThatTypedWordsCountsAsATry() async {
        let harness = Harness()
        let state = await walkToVoice(harness)
        state.dictationEvent(Self.delivered(words: 2))
        XCTAssertNil(state.typedWordCount, "a dictation before Try Dictation is no try")
        state.next()

        state.dictationEvent(Self.delivered(words: 0))
        state.dictationEvent(Self.delivered(words: 2, outcome: .copied))
        XCTAssertNil(state.typedWordCount, "a dictation that typed nothing is no try")

        state.dictationEvent(Self.delivered(words: 13))
        XCTAssertEqual(state.typedWordCount, 13)
        let first = state.news
        state.dictationEvent(Self.delivered(words: 13))
        XCTAssertNotEqual(state.news, first, "each dictation that lands is news, even one the same length")
        XCTAssertEqual(state.step, .tryOut, "the words stay in view until the person moves on")
        state.next()
        XCTAssertEqual(state.step, .phone)
    }

    func testOnlyOpeningAriaDuringItsStepFinishesSetup() async {
        let harness = Harness()
        let state = await walkToVoice(harness)
        state.shortcutOpenedAria()
        XCTAssertEqual(state.step, .voice, "opening Aria before its step is no try")
        state.next()
        state.shortcutOpenedAria()
        XCTAssertEqual(state.step, .tryOut)

        state.next()
        state.next()
        XCTAssertEqual(state.step, .openAria, "skipping Try Dictation and pairing still teaches Open Aria")
        state.shortcutOpenedAria()
        XCTAssertEqual(state.step, .done)
        XCTAssertEqual(harness.openedAria, 0, "the shortcut already opened it")
    }

    func testFinishingOpenAriaOpensIt() async {
        let harness = Harness()
        let state = await walkToTryOut(harness)
        state.next()
        state.next()
        XCTAssertEqual(state.step, .openAria)

        state.next()

        XCTAssertEqual(harness.openedAria, 1)
        XCTAssertEqual(state.step, .done)
    }

    func testAccessGrantedAfterSkipReachesTryDictation() async {
        let harness = Harness()
        let state = await walkToGrant(harness)
        state.next()
        await waitUntil { state.step == .voice }
        state.next()
        XCTAssertFalse(state.isHotkeyReady)

        harness.ariaKey = .armed
        await waitUntil { state.isHotkeyReady }
        XCTAssertEqual(state.step, .tryOut)
    }

    func testClosingTheLastPageEndsSetup() async {
        let harness = Harness()
        let state = await walkToTryOut(harness)
        state.next()
        state.next()
        XCTAssertEqual(state.step, .openAria)

        state.stop()
        XCTAssertEqual(state.step, .done)
        state.start()
        XCTAssertEqual(state.step, .inspecting, "reopening starts a new walk")
    }

    func testASecondWalkStartsWithoutTheFirstOnesResults() async {
        let harness = Harness()
        let state = await walkToVoice(harness)
        state.voiceName = "Ada"
        state.recordVoice()
        await waitUntil { state.step == .tryOut }
        state.typed = "hello there"
        state.dictationEvent(Self.delivered(words: 2))
        state.next()
        state.next()
        state.next()
        XCTAssertEqual(state.step, .done)

        state.start()
        XCTAssertFalse(state.canRevisit(.voice), "a new walk has nothing to go back to")

        XCTAssertEqual(state.typed, "")
        XCTAssertNil(state.typedWordCount)
        XCTAssertNil(state.enrolled)
        XCTAssertEqual(state.voiceName, "")
    }

    func testAMacAlreadySetUpSkipsTheIntro() async {
        let harness = Harness()
        harness.inspection.missing = []
        let state = SetupState(effects: harness.effects, runner: SetupRunner())
        state.start()
        await waitUntil { state.step != .inspecting }

        XCTAssertEqual(state.step, .welcome)
    }

    func testTheIntroWaitsForInspectionThenLeadsToWelcome() async {
        let harness = Harness()
        let state = SetupState(effects: harness.effects, runner: SetupRunner())
        state.start()
        XCTAssertEqual(state.step, .inspecting)
        await waitUntil { state.step == .intro }

        state.next()

        XCTAssertEqual(state.step, .welcome)
        XCTAssertTrue(state.isMovingForward)
    }

    func testAPairedPhoneSkipsThePhoneStep() async {
        let harness = Harness()
        harness.hasPairedPhone = true
        let state = await walkToTryOut(harness)
        await waitUntil { harness.hasCountedPhones }

        state.next()

        XCTAssertEqual(state.step, .openAria)
    }

    func testAnUnknownPhoneCountStillOffersThePhoneStep() async {
        let harness = Harness()
        harness.hasPairedPhone = nil
        let state = await walkToTryOut(harness)
        await waitUntil { harness.hasCountedPhones }

        state.next()

        XCTAssertEqual(state.step, .phone)
    }

    func testGoingBackLeavesTheNewsOfTheStepLeftBehind() async {
        let harness = Harness()
        let state = await walkToTryOut(harness)
        state.dictationEvent(Self.delivered(words: 3))
        state.next()

        state.back()

        XCTAssertEqual(state.step, .tryOut)
        XCTAssertNil(state.news, "a step returned to doesn't hear its old news again")
        XCTAssertEqual(state.typedWordCount, 3, "it still shows what landed")
    }

    func testTheInstallDoesNotWaitToCountPhones() async {
        let harness = Harness()
        harness.holdsPhoneCheck = true
        harness.hasPairedPhone = true
        let state = await walkToTryOut(harness)

        state.next()

        XCTAssertEqual(state.step, .phone, "until the check answers, the step is offered")
    }

    func testBackStopsAtTheFirstStepAfterTheInstall() async {
        let harness = Harness()
        let state = await walkToGrant(harness)
        XCTAssertFalse(state.canGoBack, "the install can't be undone")
        state.next()
        await waitUntil { state.step == .voice }
        state.next()
        XCTAssertEqual(state.step, .tryOut)

        state.back()
        XCTAssertEqual(state.step, .voice)
        XCTAssertFalse(state.isMovingForward)
        state.back()
        XCTAssertEqual(state.step, .grant)
        XCTAssertFalse(state.canGoBack)
        state.back()
        XCTAssertEqual(state.step, .grant)
    }

    func testAccessRevisitedAfterItLandedStaysOnItsPage() async {
        let harness = Harness()
        let state = await walkToGrant(harness)
        harness.ariaKey = .armed
        await waitUntil { state.step == .voice }

        state.back()
        for _ in 0..<50 { await Task.yield() }

        XCTAssertEqual(state.step, .grant, "access already on doesn't move the page on")
        state.next()
        await waitUntil { state.step == .voice }
    }

    func testTheDashesReturnOnlyToStepsWalkedSinceTheInstall() async {
        let harness = Harness()
        let state = await walkToTryOut(harness)
        state.next()
        XCTAssertEqual(state.step, .phone)
        XCTAssertFalse(state.canRevisit(.install))
        XCTAssertFalse(state.canRevisit(.welcome))
        XCTAssertFalse(state.canRevisit(.grant), "access was on, so the walk never showed it")
        XCTAssertFalse(state.canRevisit(.phone), "the current step is no place to go back to")

        state.revisit(.voice)

        XCTAssertEqual(state.step, .voice)
        XCTAssertFalse(state.canRevisit(.tryOut), "going back drops the steps after it")
        state.next()
        state.next()
        XCTAssertEqual(state.step, .phone, "the walk goes forward again from there")
    }

    func testWhatLandsDuringTheWalkIsNews() async {
        let harness = Harness()
        let state = await walkToGrant(harness)
        XCTAssertEqual(state.news?.kind, .installed)

        harness.ariaKey = .armed
        await waitUntil { state.step == .voice }
        XCTAssertEqual(state.news?.kind, .accessAllowed)

        state.next()
        state.dictationEvent(Self.delivered(words: 3))
        XCTAssertEqual(state.news?.kind, .wordsTyped)
    }

    func testAPhonePairedDuringTheStepStaysPairedWhenReturnedTo() async {
        let harness = Harness()
        let state = await walkToTryOut(harness)
        state.phonePaired()
        XCTAssertFalse(state.isPhonePaired, "a phone paired before the step isn't its news")
        state.next()
        XCTAssertEqual(state.step, .phone)

        state.phonePaired()
        XCTAssertTrue(state.isPhonePaired)
        XCTAssertEqual(state.news?.kind, .phonePaired)

        state.next()
        state.back()
        XCTAssertEqual(state.step, .phone)
        XCTAssertTrue(state.isPhonePaired)
    }

    func testARecordingHoldsThePageUntilItEnds() async {
        let harness = Harness()
        harness.holdsEnrollment = true
        let state = await walkToGrant(harness)
        state.next()
        await waitUntil { state.step == .voice }
        XCTAssertTrue(state.canGoBack)

        state.voiceName = "Ada"
        state.recordVoice()
        await waitUntil { harness.enrollment != nil }
        XCTAssertFalse(state.canGoBack)
        XCTAssertFalse(state.canRevisit(.grant))
        state.back()
        XCTAssertEqual(state.step, .voice)

        harness.enrollment?.resume()
        await waitUntil { state.step == .tryOut }
    }

    func testClosingTheWindowOrCancelEndsTheRecording() async {
        let harness = Harness()
        harness.holdsEnrollment = true
        let state = await walkToVoice(harness)
        state.voiceName = "Ada"

        for end in [state.stop, state.cancelRecording] {
            harness.enrollment = nil
            state.recordVoice()
            await waitUntil { harness.enrollment != nil }
            end()
            await waitUntil { !state.isBusy }
            XCTAssertEqual(state.step, .voice)
            XCTAssertNil(state.voiceSampling)
            XCTAssertNil(state.notice)
            XCTAssertNil(state.enrolled)
        }
    }

    func testAVoiceSavedAsTheWindowClosesLeavesNoCheckRunning() async {
        let harness = Harness()
        harness.holdsEnrollment = true
        harness.enrollsDespiteCancel = true
        let state = await walkToGrant(harness)
        state.next()
        await waitUntil { state.step == .voice }
        state.voiceName = "Ada"
        state.recordVoice()
        await waitUntil { harness.enrollment != nil }

        state.stop()
        await waitUntil { state.step == .tryOut }
        let checks = harness.ariaKeyChecks
        for _ in 0..<50 { await Task.yield() }
        XCTAssertEqual(harness.ariaKeyChecks, checks, "no window shows the answer")

        harness.ariaKey = .armed
        state.start()
        await waitUntil { state.isHotkeyReady }
    }
}
