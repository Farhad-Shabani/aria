import SwiftUI

struct AssistantModelSection: View {
    let assistant: Assistant
    @Binding var modelID: String
    let modelServer: String
    @StateObject private var models = AssistantModels()
    @State private var isChoosingCustomModel = false
    @State private var customModelID = ""
    @FocusState private var isCustomModelFocused: Bool

    private enum Selection: Hashable {
        case noModel
        case model(String)
        case custom
    }

    var body: some View {
        Section {
            LabeledContent("Model") {
                HStack {
                    refreshButton
                    if isChoosingCustomModel {
                        customModelField
                    } else {
                        modelPicker
                    }
                }
            }
            // The status row above says why an assistant that doesn't
            // answer can't list its models.
            if assistant.status.answers {
                NoticeText(notice: models.failure)
            }
        }
        .task(id: assistant.status.answers) {
            guard assistant.status.answers else { return }
            await models.load(assistant.id)
        }
        .onChange(of: modelServer) {
            guard assistant.modelServer != nil, assistant.status.answers else { return }
            Task { await models.load(assistant.id) }
        }
    }

    @ViewBuilder private var refreshButton: some View {
        if models.isLoading {
            ProgressView()
                .controlSize(.small)
        } else {
            Button("Refresh Models", systemImage: "arrow.clockwise") {
                Task { await models.load(assistant.id) }
            }
            .labelStyle(.iconOnly)
            .buttonStyle(.borderless)
            .foregroundStyle(.secondary)
            .help("Refresh Models")
        }
    }

    private var modelPicker: some View {
        Picker("Model", selection: Binding(get: { selection }, set: { select($0) })) {
            if let noModel = Self.noModelChoice(needsModel: assistant.needsModel, modelID: modelID) {
                Text(noModel).tag(Selection.noModel)
            }
            if !modelID.isEmpty && !models.choices.contains(where: { $0.id == modelID }) {
                Text(modelID).tag(Selection.model(modelID))
            }
            ForEach(models.choices, id: \.id) { choice in
                Text(choice.name).tag(Selection.model(choice.id))
            }
            Text("Other…").tag(Selection.custom)
        }
        .labelsHidden()
    }

    private var customModelField: some View {
        TextField("Model ID", text: $customModelID, prompt: Text("Model ID"))
            .labelsHidden()
            .multilineTextAlignment(.trailing)
            .focused($isCustomModelFocused)
            .onAppear { isCustomModelFocused = true }
            .onSubmit { useCustomModel() }
            .onChange(of: isCustomModelFocused) { _, focused in
                if !focused { useCustomModel() }
            }
    }

    static func noModelChoice(needsModel: Bool, modelID: String) -> String? {
        if !needsModel { return ModelLabels.assistantDefault }
        return modelID.isEmpty ? "Choose a model" : nil
    }

    private var selection: Selection {
        if isChoosingCustomModel { return .custom }
        if modelID.isEmpty { return .noModel }
        return .model(modelID)
    }

    private func select(_ selection: Selection) {
        switch selection {
        case .noModel: saveModel("")
        case .model(let modelID): saveModel(modelID)
        case .custom:
            customModelID = modelID
            isChoosingCustomModel = true
        }
    }

    private func useCustomModel() {
        guard isChoosingCustomModel else { return }
        let entered = customModelID.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !entered.isEmpty, AssistantEdits.isValidModelID(entered) else {
            isChoosingCustomModel = false
            return
        }
        saveModel(entered)
    }

    private func saveModel(_ modelID: String) {
        self.modelID = modelID
        isChoosingCustomModel = false
    }
}
