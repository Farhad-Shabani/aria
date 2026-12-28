import AppKit
import Carbon.HIToolbox
import Combine

/// The menu over the open page's footer: which list it shows, and the row the keys rest on.
@MainActor
final class CallMenu: ObservableObject {
    enum List {
        case actions, prompts
    }

    /// `nil` while it is closed.
    @Published private(set) var list: List? {
        didSet { if list != oldValue { didListChange = true } }
    }
    /// `nil` once the row the keys rested on is gone or can't run, so that Return runs nothing in its place.
    @Published private(set) var selected: CallAction.ID?
    /// Whether the pointer moved since the last key. The menu can open under a pointer at rest.
    var followsPointer = false
    /// The list changed since the last click began, or since the first one of a double-click.
    private var didListChange = false
    private let presenter: CallPresenter
    private let links: CallPanel.Links
    private var changes: Set<AnyCancellable> = []

    init(presenter: CallPresenter, links: CallPanel.Links) {
        self.presenter = presenter
        self.links = links
        // Each source fires before its change lands, so this waits a turn to read it.
        Publishers.Merge3(
            presenter.objectWillChange, presenter.status.objectWillChange, presenter.page.objectWillChange
        )
        .receive(on: DispatchQueue.main)
        .sink { [weak self] in self?.follow() }
        .store(in: &changes)
        // Return then belongs to the name field.
        presenter.page.reader.$naming.sink { [weak self] in if $0 != nil { self?.close() } }.store(in: &changes)
    }

    var isOpen: Bool { list != nil }

    var actions: [CallAction] {
        switch list {
        case .actions: pageActions
        case .prompts:
            [.init(kind: .builtInNote, title: PromptSource.builtInNoteTitle)]
                + links.prompts().map { .init(kind: .prompt(id: $0.id), title: $0.name) }
        case nil: []
        }
    }

    private var pageActions: [CallAction] {
        CallAction.all(for: presenter)
    }

    func toggle() {
        guard !isOpen else { return close() }
        guard presenter.isExpanded, !pageActions.isEmpty else { return }
        presenter.dropPageQuestion()
        presenter.page.reader.cancelNaming()
        show(.actions)
    }

    func close() {
        guard isOpen else { return }
        list = nil
        selected = nil
    }

    /// Goes back one list, and closes the first one.
    func back() {
        guard list == .prompts else { return close() }
        show(.actions, selecting: .runPrompt)
    }

    private func show(_ list: List, selecting id: CallAction.ID? = nil) {
        self.list = list
        selected = id ?? actions.first(where: \.isEnabled)?.id
    }

    /// The rows are read anew at each use, so a change only has to settle what no longer fits them.
    func follow() {
        guard let list else { return }
        guard presenter.isExpanded, presenter.pageQuestion == nil, presenter.page.reader.naming == nil,
            !pageActions.isEmpty
        else { return close() }
        if list == .prompts, !pageActions.contains(where: { $0.kind == .runPrompt && $0.isEnabled }) {
            self.list = .actions
            selected = nil
        }
        if let selected, !actions.contains(where: { $0.id == selected && $0.isEnabled }) { self.selected = nil }
        objectWillChange.send()
    }

    func hover(_ id: CallAction.ID) {
        guard followsPointer, selected != id, actions.contains(where: { $0.id == id && $0.isEnabled }) else { return }
        selected = id
    }

    private func move(by step: Int) {
        let actions = actions
        let index = actions.firstIndex { $0.id == selected }
        let next =
            step > 0
            ? actions[(index.map { $0 + 1 } ?? 0)...].first(where: \.isEnabled)
            : actions[..<(index ?? actions.count)].last(where: \.isEnabled)
        if let next { selected = next.id }
    }

    func choose(_ id: CallAction.ID) {
        guard actions.contains(where: { $0.id == id && $0.isEnabled }) else { return }
        guard id != .runPrompt else { return show(.prompts) }
        close()
        run(id)
    }

    /// Takes the rest of a double-click whose first click changed the list, because it would land on
    /// what came up in its place.
    func takes(click event: NSEvent) -> Bool {
        if event.type == .leftMouseDown, event.clickCount <= 1 { didListChange = false }
        return event.clickCount > 1 && didListChange
    }

    /// Returns `false` for a key the menu has no use for. The menu then closes and leaves it to the
    /// page.
    func takes(key event: NSEvent) -> Bool {
        switch Int(event.keyCode) {
        case kVK_UpArrow: move(by: -1)
        case kVK_DownArrow: move(by: 1)
        case kVK_LeftArrow: if list == .prompts { back() }
        case kVK_RightArrow: if selected == .runPrompt { choose(.runPrompt) }
        case _ where PanelKey.previous.matches(event): move(by: -1)
        case _ where PanelKey.next.matches(event): move(by: 1)
        case _ where PanelKey.submits(event): if let selected { choose(selected) }
        case _ where PanelKey.escape.matches(event): back()
        case _ where PanelKey.actions.matches(event): close()
        default:
            close()
            return false
        }
        return true
    }

    private func run(_ kind: CallAction.Kind) {
        let status = presenter.status
        let session = presenter.page.session
        switch kind {
        case .pause, .goOn: Task { await status.togglePause() }
        case .includeMicrophone: Task { await status.setMicrophone(included: true) }
        case .leaveOutMicrophone: Task { await status.setMicrophone(included: false) }
        case .deleteYourWords: presenter.ask(.deleteYourWords)
        case .saveTranscript: presenter.saveTranscript()
        case .discardTranscript: presenter.ask(.discard)
        case .refuseNote: presenter.cancelNote()
        case .runPrompt: break
        case .builtInNote: session?.run(.init(name: PromptSource.builtInNoteTitle, source: .builtInNote))
        case .prompt(let id):
            guard let prompt = links.prompts().first(where: { $0.id == id }) else { return }
            session?.run(.init(name: prompt.name, source: .stored(id: id)))
        case .openInSearchBar:
            guard let entry = session?.entry?.id else { return }
            presenter.collapse()
            links.openInSearchBar(entry)
        case .showInFinder:
            guard let file = status.isRunning ? status.transcriptFile : session?.transcriptFile else { return }
            presenter.uncoverWindows()
            NSWorkspace.shared.activateFileViewerSelecting([file])
        case .resize: presenter.resize()
        }
    }
}
