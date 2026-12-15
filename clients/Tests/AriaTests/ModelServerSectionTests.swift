import XCTest

@testable import Aria

@MainActor
final class ModelServerSectionTests: XCTestCase {
    private let ollama = FoundModelServer(
        endpoint: "http://127.0.0.1:11434/v1/chat/completions", port: 11434, modelCount: 3)
    private let lmStudio = FoundModelServer(
        endpoint: "http://127.0.0.1:1234/v1/chat/completions", port: 1234, modelCount: 0)

    func testAPortRoundTripsThroughTheEndpointAndKeepsItsHost() {
        let ipv4 = ProviderEndpoint.endpoint(port: 8080, keepingHostOf: "")
        XCTAssertEqual(ipv4, "http://127.0.0.1:8080/v1/chat/completions")
        XCTAssertEqual(ProviderEndpoint.port(of: ipv4), 8080)
        let ipv6 = ProviderEndpoint.endpoint(port: 1234, keepingHostOf: "http://[::1]:8080/v1/chat/completions")
        XCTAssertEqual(ipv6, "http://[::1]:1234/v1/chat/completions")
        XCTAssertEqual(ProviderEndpoint.port(of: ipv6), 1234)
    }

    func testOnlyAPortFromOneTo65535IsAPort() {
        for text in ["", "0", "65536", "-1", "80a", "１２３", " 80", "123456"] {
            XCTAssertNil(ProviderEndpoint.port(text), text)
        }
        XCTAssertEqual(ProviderEndpoint.port("11434"), 11434)
        for endpoint in [
            "http://localhost:11434/v1/chat/completions", "https://127.0.0.1:11434/v1/chat/completions",
            "http://127.0.0.1:11434/v1/models", "http://127.0.0.1:/v1/chat/completions",
        ] {
            XCTAssertNil(ProviderEndpoint.port(of: endpoint), endpoint)
        }
    }

    func testASearchSetsTheFirstServerOnlyWhileTheDaemonHasNone() {
        var daemon = Aria_Daemon_V1_Settings()
        XCTAssertEqual(ModelServerSearch.useFirst(of: [ollama, lmStudio])(daemon).providerEndpoint, ollama.endpoint)
        XCTAssertFalse(ModelServerSearch.useFirst(of: [])(daemon).hasProviderEndpoint)
        daemon.providerEndpoint = lmStudio.endpoint
        XCTAssertFalse(ModelServerSearch.useFirst(of: [ollama])(daemon).hasProviderEndpoint)
    }

    func testTheDetailLineSaysWhatTheLastSearchFound() {
        let detail = { (endpoint: String, state: ModelServerSearch.State) in
            ModelServerSection.detail(endpoint: endpoint, search: state)
        }
        let elsewhere = "http://127.0.0.1:8080/v1/chat/completions"
        XCTAssertEqual(detail(ollama.endpoint, .finished([ollama])), "Found on your Mac · 3 models")
        XCTAssertEqual(detail(ollama.endpoint, .finished([ollama, lmStudio])), "Found 2 model servers")
        XCTAssertEqual(detail(elsewhere, .finished([])), "No model server answered on the usual ports")
        XCTAssertEqual(detail(elsewhere, .finished([ollama])), "Found a model server on port 11434")
        XCTAssertNil(detail(ollama.endpoint, .idle))
        XCTAssertEqual(detail(ollama.endpoint, .failed), "Aria couldn’t look for model servers. Try again.")
    }

    func testAServerOnAnotherPortIsOfferedOnceAPortIsSet() {
        let elsewhere = "http://127.0.0.1:8080/v1/chat/completions"
        XCTAssertTrue(ModelServerSection.offersOtherServers([ollama], endpoint: elsewhere))
        XCTAssertFalse(ModelServerSection.offersOtherServers([ollama], endpoint: ollama.endpoint))
        // With none set, the search sets a lone server itself.
        XCTAssertFalse(ModelServerSection.offersOtherServers([ollama], endpoint: ""))
        XCTAssertTrue(ModelServerSection.offersOtherServers([ollama, lmStudio], endpoint: ""))
    }

    func testOnlyTheLatestSearchPublishes() async {
        var answers: [CheckedContinuation<[FoundModelServer], Error>] = []
        let search = ModelServerSearch { try await withCheckedThrowingContinuation { answers.append($0) } }
        let first = Task { await search.search() }
        await Task.yield()
        let second = Task { await search.search() }
        await Task.yield()
        answers[1].resume(returning: [lmStudio])
        answers[0].resume(returning: [ollama])

        let firstFound = await first.value
        let secondFound = await second.value
        XCTAssertNil(firstFound)
        XCTAssertEqual(secondFound, [lmStudio])
        XCTAssertEqual(search.state, .finished([lmStudio]))
    }

    func testAServerIsLabeledByPortAndModelCount() {
        XCTAssertEqual(ModelServerSection.label(ollama), "Port 11434 · 3 models")
        XCTAssertEqual(ModelServerSection.label(lmStudio), "Port 1234 · No models yet")
        XCTAssertEqual(ModelServerSection.label(endpoint: "http://[::1]:8080/v1/chat/completions"), "Port 8080")
    }

    func testAModelServerThatIsMissingOffersItsSetupGuide() {
        let guide = URL(string: "https://docs.ariavoice.dev/user-guide/chat.html#use-a-local-model")
        let kind = Assistant.Kind.modelServer(.init(setupURL: guide))
        for status in [Assistant.Status.notConfigured, .unreachable, .modelMissing] {
            XCTAssertEqual(
                Assistant(id: .localModel, name: "Local Provider", status: status, kind: kind).setupPage, guide)
        }
        XCTAssertNil(Assistant(id: .localModel, name: "Local Provider", status: .ready, kind: kind).setupPage)
        let unset = Assistant(
            id: .localModel, name: "Local Provider", status: .notConfigured,
            fix: "run `aria settings set provider.endpoint http://127.0.0.1:PORT/v1/chat/completions`", kind: kind)
        XCTAssertEqual(unset.hint(offersSignIn: false), "Choose a model server below, or enter its port.")
    }
}
