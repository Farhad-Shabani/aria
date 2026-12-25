import SwiftUI
import XCTest

@testable import Aria

@MainActor
final class ModelCatalogTests: XCTestCase {
    private let first = "http://127.0.0.1:9876/v1/chat/completions"
    private let second = "http://[::1]:9876/v1/chat/completions"

    private func source(_ endpoint: String?, _ ids: String...) -> Aria_Daemon_V1_ModelCatalogSource {
        .with { source in
            if let endpoint { source.endpoint = endpoint }
            source.models = ids.map { id in
                .with {
                    $0.id = id
                    $0.name = id
                }
            }
        }
    }

    private func group(
        _ id: Aria_Daemon_V1_AssistantId, _ name: String, _ sources: [Aria_Daemon_V1_ModelCatalogSource],
        isFallbackAssistant: Bool = false, status: Aria_Daemon_V1_AssistantStatus = .ready
    ) throws -> ModelCatalog.Group {
        try ModelCatalog.Group(
            .with {
                $0.assistant.id = id
                $0.assistant.name = name
                $0.assistant.status = status
                $0.assistant.needsModel = id == .localModel
                $0.isFallbackAssistant = isFallbackAssistant
                $0.sources = sources
            })
    }

    private func saved(_ id: Aria_Daemon_V1_AssistantId, _ model: String) -> Aria_Daemon_V1_Settings {
        .with {
            $0.assistantID = id
            $0.assistantModels = [
                .with {
                    $0.assistantID = id
                    $0.modelID = model
                }
            ]
            $0.providerEndpoint = first
        }
    }

    func testServerIdentityAndAliasFollowTheCurrentSettings() throws {
        var server = source(first, "qwen:latest", "qwen:latest")
        server.savedAlias.savedID = "qwen"
        server.savedAlias.listedID = "qwen:latest"
        var catalog = ModelCatalog(selection: .init(saved(.localModel, "qwen")))
        catalog.receive(try group(.localModel, "Local Provider", [server, source(second, "qwen:latest")]))
        let choices = catalog.choices(matching: "9876 QWEN local")
        XCTAssertEqual(choices.map(\.endpoint), [first, second])
        XCTAssertEqual(choices.map(\.isChosen), [true, false])
        XCTAssertNotEqual(choices.first?.source, choices.last?.source)
        XCTAssertEqual(catalog.choices(matching: "[::1]").map(\.endpoint), [second])
        var changed = saved(.localModel, "qwen")
        changed.providerEndpoint = second
        catalog.update(.init(changed))
        let unlisted = try XCTUnwrap(catalog.choices(matching: "[::1]").first(where: \.isChosen))
        XCTAssertEqual(unlisted.id, .local(endpoint: second, model: "qwen"))
        XCTAssertTrue(unlisted.source.contains("Not listed"))
        catalog.update(.init(saved(.localModel, "missing")))
        XCTAssertEqual(catalog.choices(matching: "missing").filter(\.isChosen).map(\.endpoint), [first])
        XCTAssertEqual(catalog.choices(matching: "qwen").map(\.endpoint), [first, second])
    }

    func testChangingTheSavedModelUsesTheNewAliasWithoutReprobing() throws {
        var server = source(first, "qwen:latest", "llama:latest")
        server.otherAliases = ["qwen": "qwen:latest", "llama": "llama:latest"]
        var catalog = ModelCatalog(selection: .init(saved(.localModel, "llama:latest")))
        catalog.receive(try group(.localModel, "Local Provider", [server]))
        catalog.update(.init(saved(.localModel, "qwen")))
        XCTAssertEqual(catalog.choices(matching: "qwen").map(\.isChosen), [true])
        XCTAssertEqual(catalog.choices(matching: "").filter(\.isChosen).map(\.name), ["qwen:latest"])
    }

    func testReturningToLocalKeepsTheSavedSpelling() async throws {
        var initial = saved(.localModel, "qwen")
        initial.assistantID = .codex
        let transport = FakeSettingsTransport()
        transport.snapshots = [.with { $0.settings = initial }]
        transport.updates = [.with { $0.snapshot.settings = saved(.localModel, "qwen") }]
        let settings = DaemonSettings(transport: transport)
        await settings.sync()
        var server = source(first, "qwen:latest")
        server.savedAlias.savedID = "qwen"
        server.savedAlias.listedID = "qwen:latest"
        var catalog = ModelCatalog(selection: .init(initial))
        catalog.receive(try group(.localModel, "Local Provider", [server]))
        let choice = try XCTUnwrap(catalog.choices(matching: "qwen").first)
        XCTAssertFalse(choice.isChosen)
        let accepted = await settings.setDefaultModel(choice)
        XCTAssertTrue(accepted)
        XCTAssertEqual(transport.sentUpdates.first?.patch.assistantModels.first?.modelID, "qwen")
    }

    func testDefaultIsNotAModelNamedDefaultAndDiscoveryFailuresKeepCustomIDs() throws {
        var catalog = ModelCatalog(selection: .init(.init()))
        catalog.receive(try group(.codex, "Codex", [source(nil, "default")], isFallbackAssistant: true))
        let choices = catalog.choices(matching: "default")
        XCTAssertEqual(choices.map(\.id), [.commandLine(.codex, model: nil), .commandLine(.codex, model: "default")])
        XCTAssertEqual(choices.map(\.isChosen), [true, false])
        var failed = source(nil)
        failed.failure = .assistantTimeout
        catalog.update(.init(saved(.claudeCode, "org/model:tag")))
        catalog.receive(try group(.claudeCode, "Claude Code", [failed]))
        XCTAssertEqual(catalog.choices(matching: "Claude").map(\.name), ["Assistant Default", "org/model:tag"])
        XCTAssertEqual(catalog.choices(matching: "").filter(\.isChosen).map(\.name), ["org/model:tag"])
        XCTAssertEqual(
            catalog.notices, [.init(assistantID: .claudeCode, source: "Claude Code", status: "Couldn’t load models")])
    }

    func testUnreadyAssistantsAndFailedServersDoNotHideOtherChoices() throws {
        var catalog = ModelCatalog(selection: .init(saved(.localModel, "qwen")))
        catalog.receive(try group(.codex, "Codex", [], status: .signedOut))
        var failed = source(first)
        failed.failure = .assistantUnavailable
        catalog.receive(try group(.localModel, "Local", [failed, source(second, "qwen")], status: .unreachable))
        let choices = catalog.choices(matching: "")
        XCTAssertEqual(choices.map(\.id), [.local(endpoint: second, model: "qwen")])
        XCTAssertFalse(choices.contains(where: \.isChosen))
        XCTAssertEqual(
            catalog.notices,
            [
                .init(assistantID: .codex, source: "Codex", status: "Signed out"),
                .init(assistantID: .localModel, source: "Local · 127.0.0.1:9876", status: "Couldn’t load models"),
            ])
    }

    func testCatalogPreservesLiteralLoopbackAddressesAndCustomPorts() throws {
        for host in ["127.0.0.2", "[0:0:0:0:0:0:0:1]", "[::1%2]"] {
            let endpoint = "http://\(host):1234/v1/chat/completions"
            var catalog = ModelCatalog(selection: nil)
            catalog.receive(try group(.localModel, "Local", [source(endpoint, "qwen")]))
            XCTAssertEqual(catalog.choices(matching: host).map(\.endpoint), [endpoint])
            XCTAssertEqual(
                ProviderEndpoint.endpoint(port: 5678, keepingHostOf: endpoint),
                "http://\(host):5678/v1/chat/completions")
        }
        XCTAssertThrowsError(try group(.localModel, "Local", [source("http://[::2]:1234/v1/chat/completions", "a")]))
    }

    func testDuplicateNamesIdentifyTheModelEvenWhenFilteringByID() throws {
        var palette = PaletteModel()
        palette.listModels(selection: nil)
        let visit = try XCTUnwrap(palette.catalogVisit)
        var models = source(nil, "default", "fast-v1", "fast-v2")
        models.models[0].name = "Default"
        models.models[1].name = "Fast"
        models.models[2].name = "Fast"
        palette.receive(try group(.codex, "Codex", [models]), from: visit)
        XCTAssertEqual(
            palette.items.map(\.spokenTitle),
            ["Assistant Default, Codex", "Default, Codex", "Fast (fast-v1), Codex", "Fast (fast-v2), Codex"])
        palette.query = "fast-v2"
        XCTAssertEqual(palette.selected?.spokenTitle, "Fast (fast-v2), Codex")
    }

    func testInvalidGroupReportsPartialFailureWithoutHidingLaterModels() async throws {
        var valid = Aria_Daemon_V1_ListModelCatalogResponse()
        valid.assistant.id = .codex
        valid.assistant.name = "Codex"
        valid.assistant.status = .ready
        valid.sources = [source(nil, "family\u{200D}v2")]
        valid.sources[0].models[0].name = "Family\u{200D}Model"
        var invalid = valid
        invalid.assistant.id = .claudeCode
        invalid.sources[0].models[0].name = "bad\u{7F}name"
        let messages = AsyncStream<Aria_Daemon_V1_ListModelCatalogResponse> { stream in
            stream.yield(invalid)
            stream.yield(valid)
            stream.finish()
        }
        var catalog = ModelCatalog(selection: nil)
        do {
            try await ChatClient.readModelCatalog(messages) { catalog.receive($0) }
            XCTFail("The malformed group must surface as a partial failure")
        } catch {
            XCTAssertEqual(error as? DaemonFailure, .invalidResponse)
        }
        XCTAssertEqual(catalog.choices(matching: "v2").map(\.name), ["Family\u{200D}Model"])
    }

    func testInvalidSourcesCannotBecomeSettingsTargets() {
        XCTAssertThrowsError(try group(.localModel, "Local", [source(nil, "qwen")]))
        XCTAssertThrowsError(try group(.localModel, "Local", [source("http://example.com", "qwen")]))
        XCTAssertThrowsError(try group(.codex, "Codex", [source(first, "other")]))
        XCTAssertThrowsError(try group(.codex, "Codex", [source(nil, "")]))
        var invalid = source(first, "exact", "exact:latest")
        invalid.otherAliases = ["exact": "exact:latest"]
        XCTAssertThrowsError(try group(.localModel, "Local", [invalid]))
    }

    func testPickerDoesNotAssumeFallbackBeforeFirstSettingsAnswer() throws {
        let app = AppDelegate()
        let controller = app.palette
        controller.track(DaemonSettings(transport: FakeSettingsTransport()))
        controller.model.reset(prompts: [], isSystemTranscriptionRunning: false)
        controller.model.query = "model"
        controller.chooseSelected()
        let visit = try XCTUnwrap(controller.model.catalogVisit)
        controller.model.receive(
            try group(.claudeCode, "Claude", [source(nil)], isFallbackAssistant: true), from: visit)
        XCTAssertEqual(controller.model.selected?.command?.isChosen, false)
        controller.model.updateModels(.init(.init()))
        XCTAssertEqual(controller.model.selected?.command?.isChosen, true)
    }

    func testSetupNoticeStaysHighlightedAcrossDiscoveryAndTranscriptionChanges() throws {
        var palette = PaletteModel()
        palette.listModels(selection: nil)
        let visit = try XCTUnwrap(palette.catalogVisit)
        palette.receive(try group(.codex, "Codex", [source(nil, "fast")]), from: visit)
        palette.receive(try group(.claudeCode, "Claude", [], status: .signedOut), from: visit)
        palette.moveSelection(by: 2)
        let notice = try XCTUnwrap(palette.selected)
        XCTAssertEqual(notice.command?.action, .openSettings(.row(.assistant)))
        palette.receive(try group(.localModel, "Local", [source(first, "qwen")]), from: visit)
        XCTAssertEqual(palette.selected, notice)
        palette.replace(isSystemTranscriptionRunning: true)
        XCTAssertEqual(palette.selected, notice)
        palette.moveSelection(by: -1)
        palette.replace(isSystemTranscriptionRunning: false)
        XCTAssertEqual(palette.selected?.command?.title, "qwen")
    }

    func testModelPillsKeepTheSearchAsAssistantsArrive() throws {
        let controller = PaletteController.stub()
        let next = Self.key("\t", .control, code: 48)
        let previous = Self.key("\u{19}", [.control, .shift], code: 48)
        controller.model.listModels(selection: .init(saved(.claudeCode, "fast")))
        let visit = try XCTUnwrap(controller.model.catalogVisit)
        XCTAssertEqual(controller.model.sectionList?.title(of: controller.model.section), "All Models")
        controller.model.receive(try group(.codex, "Codex", [source(nil, "fast")]), from: visit)
        controller.model.query = "fast"
        XCTAssertTrue(controller.press(next))
        XCTAssertEqual(controller.model.section?.title, "Codex")
        let codex = try XCTUnwrap(controller.model.selected)
        controller.model.receive(try group(.claudeCode, "Claude Code", [source(nil, "fast")]), from: visit)
        controller.model.receive(try group(.antigravity, "Antigravity", [], status: .signedOut), from: visit)
        XCTAssertEqual(controller.model.items, [codex])
        XCTAssertTrue(controller.press(previous))
        XCTAssertEqual(controller.model.section?.title, "Claude Code")
        XCTAssertEqual(controller.model.query, "fast")
        XCTAssertEqual(controller.model.items.map(\.spokenTitle), ["fast, chosen"])
        XCTAssertTrue(controller.press(previous))
        XCTAssertNil(controller.model.section)
        XCTAssertEqual(controller.model.items.map(\.spokenTitle), ["fast, Codex", "fast, Claude Code, chosen"])
        XCTAssertTrue(controller.press(previous))
        XCTAssertTrue(controller.model.items.isEmpty)
        controller.escape()
        XCTAssertEqual(controller.model.items.map(\.spokenTitle), ["Antigravity, Signed out"])
        XCTAssertTrue(controller.press(next))
        XCTAssertNil(controller.model.section)
        XCTAssertEqual(controller.model.selected?.spokenTitle, "fast, Claude Code, chosen")
        XCTAssertTrue(controller.press(previous))
        XCTAssertTrue(controller.press(next))
        XCTAssertNil(controller.model.section)
    }

    func testReopeningAfterAnUnfilteredModelChoiceReturnsToTheFirstRow() throws {
        var palette = PaletteModel()
        palette.reset(prompts: [], isSystemTranscriptionRunning: false)
        let first = try XCTUnwrap(palette.selected)
        palette.listModels(selection: nil)
        let visit = try XCTUnwrap(palette.catalogVisit)
        palette.receive(try group(.codex, "Codex", [source(nil, "fast")]), from: visit)
        palette.moveSelection(by: 1)
        XCTAssertEqual(palette.selected?.command?.title, "fast")
        palette.reset(prompts: [], isSystemTranscriptionRunning: false)
        XCTAssertEqual(palette.selected, first)
    }

    func testReturningFromAskReplacesPartialAssistantResults() throws {
        var palette = PaletteModel()
        palette.listModels(selection: nil)
        let firstVisit = try XCTUnwrap(palette.catalogVisit)
        palette.receive(try group(.codex, "Codex", [source(nil, "old")]), from: firstVisit)
        palette.openChat()
        XCTAssertFalse(palette.escape())
        let nextVisit = try XCTUnwrap(palette.catalogVisit)
        XCTAssertNotEqual(firstVisit, nextVisit)
        palette.receive(try group(.codex, "Codex", [source(nil, "new")]), from: nextVisit)
        XCTAssertEqual(palette.commands.map(\.title), ["Assistant Default", "new"])
    }

    func testModelSearchKeepsTheHighlightWhenTheChosenAssistantArrivesLateAndDiscardsOldVisits() throws {
        var palette = PaletteModel()
        palette.reset(prompts: [], isSystemTranscriptionRunning: false)
        palette.assistantName = "Local Model"
        palette.query = "model"
        XCTAssertEqual(palette.selected?.command?.action, .listModels)
        let selection = ModelCatalog.Selection(saved(.claudeCode, "sonnet"))
        palette.listModels(selection: selection)
        let visit = try XCTUnwrap(palette.catalogVisit)
        var codex = source(nil, "org/gpt:latest")
        codex.models[0].name = "Fast"
        let fast = try group(.codex, "Codex", [codex])
        palette.receive(fast, from: visit)
        palette.moveSelection(by: 1)
        let selected = try XCTUnwrap(palette.selected)
        XCTAssertEqual(selected.spokenTitle, "Fast, Codex")
        palette.receive(try group(.claudeCode, "Claude Code", [source(nil, "sonnet")]), from: visit)
        XCTAssertEqual(palette.selected?.id, selected.id)
        XCTAssertEqual(palette.commands.filter(\.isChosen).map(\.title), ["sonnet"])
        for query in ["codex gpt", "org/gpt:latest codex", "FAST codex", "/gpt:latest"] {
            palette.query = query
            XCTAssertEqual(palette.items, [selected])
            XCTAssertNil(palette.unlistedWord)
            XCTAssertEqual(palette.catalogVisit, visit)
        }
        XCTAssertFalse(palette.escape())
        XCTAssertEqual(palette.selected?.command?.title, "sonnet")
        XCTAssertFalse(palette.escape())
        XCTAssertEqual(palette.query, "model")
        XCTAssertEqual(palette.selected?.command?.action, .listModels)
        palette.listModels(selection: selection)
        palette.receive(fast, from: visit)
        palette.finishModels(from: visit, failure: "stale")
        XCTAssertTrue(palette.items.isEmpty && palette.isLoadingModels)
        XCTAssertNil(palette.modelDiscoveryFailure)
        palette.finishModels(from: try XCTUnwrap(palette.catalogVisit), failure: "Offline")
        XCTAssertTrue(palette.areModelsUnavailable)
    }

    func testPickerNamesItsSourcesAndAsksBeforeChangingCleanupServer() async throws {
        let app = AppDelegate()
        let controller = app.palette
        let transport = FakeSettingsTransport()
        transport.snapshots = [.with { $0.settings = saved(.localModel, "qwen") }]
        let settings = DaemonSettings(transport: transport)
        await settings.sync()
        controller.track(settings)
        controller.model.reset(prompts: [], isSystemTranscriptionRunning: false)
        controller.model.query = "/model"
        controller.chooseSelected()
        XCTAssertEqual(controller.model.query, "")
        let visit = try XCTUnwrap(controller.model.catalogVisit)
        controller.model.receive(try group(.claudeCode, "Claude Code", [source(nil, "Sonnet", "Opus")]), from: visit)
        controller.model.receive(try group(.codex, "Codex", [source(nil, "GPT-5.5")]), from: visit)
        controller.model.receive(
            try group(.localModel, "Local Provider", [source(first, "qwen"), source(second, "qwen")]), from: visit)
        controller.model.receive(try group(.antigravity, "Antigravity", [], status: .unchecked), from: visit)
        controller.model.finishModels(from: visit)
        let sections = try XCTUnwrap(controller.model.sectionList?.sections)
        let icons = try sections.map { section in
            let icon = try XCTUnwrap(section.icon, section.title)
            return try XCTUnwrap(ImageRenderer(content: icon).nsImage?.tiffRepresentation, section.title)
        }
        XCTAssertEqual(Set(icons).count, 4, "Each assistant must be recognizable without a label.")
        var spoken: [String] = []
        let host = NSHostingView(
            rootView: PaletteCommandsPage(
                controller: controller, systemTranscription: app.systemTranscriptionStatus, history: app.history,
                unsaved: app.unsavedTranscripts, chats: app.chats, microphones: controller.microphones,
                announce: { spoken.append($0) }))
        let window = NSWindow(
            contentRect: NSRect(origin: NSPoint(x: -10000, y: -10000), size: PalettePanel.size),
            styleMask: .borderless, backing: .buffered, defer: false)
        window.appearance = NSAppearance(named: .darkAqua)
        window.isReleasedWhenClosed = false
        defer { window.close() }
        window.contentView = host
        window.orderBack(nil)
        host.layoutSubtreeIfNeeded()
        controller.model.moveSelection(by: 5)
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(spoken.last, "qwen, Local Provider · 127.0.0.1:9876, chosen")
        controller.model.moveSelection(by: 1)
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(spoken.last, "qwen, Local Provider · [::1]:9876")
        controller.model.moveSelection(by: 1)
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(spoken.last, "Antigravity, Status unknown")
        XCTAssertEqual(controller.model.selected?.command?.action, .openSettings(.row(.assistant)))
        for _ in 0..<2 {
            spoken.removeAll()
            controller.model.modelSaveFailure = .init()
            host.layoutSubtreeIfNeeded()
            XCTAssertEqual(spoken, ["Couldn’t confirm the model. Check Assistant settings."])
        }
        controller.model.query = "no-matches"
        host.layoutSubtreeIfNeeded()
        XCTAssertTrue(controller.model.items.isEmpty)
        XCTAssertNil(controller.model.modelSaveFailure)
        XCTAssertFalse(controller.model.areModelsUnavailable)
        controller.model.finishModels(from: visit, failure: "Discovery failed")
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(spoken.last, "Discovery failed")
        XCTAssertFalse(controller.model.areModelsUnavailable)
        controller.model.query = ""
        XCTAssertTrue(controller.model.cycleSection(by: 1))
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(spoken.last, "Claude Code, Assistant Default")
        XCTAssertTrue(controller.model.cycleSection(by: 2))
        XCTAssertEqual(controller.model.section?.pillTitle, "Antigravity")
        XCTAssertTrue(controller.model.cycleSection(by: 1))
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(controller.model.section?.pillTitle, "Local")
        XCTAssertEqual(controller.model.sectionList?.title(of: controller.model.section), "Local Provider")
        XCTAssertEqual(
            controller.model.items.map(\.spokenTitle),
            ["qwen, Local Provider · 127.0.0.1:9876, chosen", "qwen, Local Provider · [::1]:9876"])
        controller.model.moveSelection(by: 1)
        controller.chooseSelected()
        XCTAssertEqual(controller.changingServer?.endpoint, second)
        XCTAssertTrue(transport.sentUpdates.isEmpty)
    }

    func testLocalChoiceSavesOneExactEndpointAndModelInOneEdit() async throws {
        let transport = FakeSettingsTransport()
        let initial = saved(.codex, "keep")
        transport.snapshots = [.with { $0.settings = initial }]
        var catalog = ModelCatalog(selection: .init(initial))
        catalog.receive(try group(.localModel, "Local", [source(first, "org/m:v1"), source(second, "org/m:v1")]))
        let settings = DaemonSettings(transport: transport)
        await settings.sync()
        let choice = try XCTUnwrap(catalog.choices(matching: "[::1]").first)
        transport.updates = [
            .with { response in
                response.snapshot.settings = initial
                response.snapshot.settings.assistantID = .localModel
                response.snapshot.settings.providerEndpoint = second
                response.snapshot.settings.assistantModels.append(
                    .with {
                        $0.assistantID = .localModel
                        $0.modelID = "org/m:v1"
                    })
            }
        ]
        let accepted = await settings.setDefaultModel(choice, changeServer: true)
        XCTAssertTrue(accepted)
        XCTAssertEqual(transport.sentUpdates.count, 1)
        let patch = try XCTUnwrap(transport.sentUpdates.first?.patch)
        XCTAssertEqual(patch.assistantID, .localModel)
        XCTAssertEqual(patch.providerEndpoint, second)
        XCTAssertEqual(patch.assistantModels.map(\.assistantID), [.localModel])
        XCTAssertEqual(patch.assistantModels.map(\.modelID), ["org/m:v1"])
    }

    func testLocalSelectionCannotSwitchServersOnARevisionConflict() async throws {
        let initial = saved(.localModel, "old")
        var moved = initial
        moved.providerEndpoint = second
        let transport = FakeSettingsTransport()
        transport.snapshots = [.with { $0.settings = initial }]
        transport.updates = [.with { $0.conflict.current.settings = moved }]
        let settings = DaemonSettings(transport: transport)
        await settings.sync()
        var catalog = ModelCatalog(selection: .init(initial))
        catalog.receive(try group(.localModel, "Local", [source(first, "new")]))
        let choice = try XCTUnwrap(catalog.choices(matching: "new").first)
        let accepted = await settings.setDefaultModel(choice)
        XCTAssertFalse(accepted)
        XCTAssertEqual(transport.sentUpdates.count, 1)
        XCTAssertEqual(settings.snapshot, moved)
        XCTAssertFalse(settings.hasUnsavedChange)
    }

    func testFailedPickerSaveCannotBeReplayedOnSync() async throws {
        let initial = saved(.codex, "old")
        let transport = FakeSettingsTransport()
        transport.snapshots = [.with { $0.settings = initial }, .with { $0.settings = initial }]
        transport.updateError = FakeSettingsTransport.Unreachable()
        let settings = DaemonSettings(transport: transport)
        await settings.sync()
        var catalog = ModelCatalog(selection: .init(initial))
        catalog.receive(try group(.codex, "Codex", [source(nil, "new")]))
        let choice = try XCTUnwrap(catalog.choices(matching: "new").first)
        let accepted = await settings.setDefaultModel(choice)
        XCTAssertFalse(accepted)
        XCTAssertEqual(settings.snapshot, initial)
        transport.updateError = nil
        await settings.sync()
        XCTAssertEqual(transport.sentUpdates.count, 1)
        XCTAssertFalse(settings.hasUnsavedChange)
    }

    func testQueuedModelWaitsForItsOwnConfirmationDespiteAnUnrelatedRefusal() async throws {
        let transport = FakeSettingsTransport()
        let initial = saved(.codex, "old")
        transport.snapshots = [.with { $0.settings = initial }]
        transport.updateError = DaemonFailure.refused(.invalidRequest)
        transport.updates = [.with { $0.snapshot.settings = saved(.codex, "new") }]
        let settings = DaemonSettings(transport: transport)
        await settings.sync()
        var catalog = ModelCatalog(selection: .init(initial))
        catalog.receive(try group(.codex, "Codex", [source(nil, "new")]))
        let choice = try XCTUnwrap(catalog.choices(matching: "new").first)
        var pending: Task<Bool, Never>?
        transport.duringUpdate = {
            transport.duringUpdate = { transport.updateError = nil }
            pending = Task { await settings.setDefaultModel(choice) }
            for await snapshot in settings.$snapshot.values {
                if snapshot?.assistantModels.first?.modelID == "new" { break }
            }
        }
        await settings.set { $0.muteSound = true }
        let accepted = await pending?.value
        XCTAssertEqual(accepted, true)
        XCTAssertEqual(settings.lastError as? DaemonFailure, .refused(.invalidRequest))
        XCTAssertEqual(transport.sentUpdates.last?.patch.assistantModels.first?.modelID, "new")
    }

    func testRefusedResetLeavesTheLastConfirmedChoiceAndServer() async throws {
        let transport = FakeSettingsTransport()
        let initial = saved(.codex, "gpt")
        transport.snapshots = [.with { $0.settings = initial }]
        transport.updateError = DaemonFailure.refused(.invalidRequest)
        let settings = DaemonSettings(transport: transport)
        await settings.sync()
        var catalog = ModelCatalog(selection: .init(initial))
        catalog.receive(try group(.codex, "Codex", [source(nil, "gpt")]))
        let choice = try XCTUnwrap(catalog.choices(matching: "Default").first)
        let accepted = await settings.setDefaultModel(choice)
        XCTAssertFalse(accepted)
        XCTAssertEqual(settings.snapshot, initial)
        let patch = try XCTUnwrap(transport.sentUpdates.first?.patch)
        XCTAssertFalse(patch.hasProviderEndpoint)
        XCTAssertEqual(patch.assistantModels.map(\.modelID), [""])
    }
}
