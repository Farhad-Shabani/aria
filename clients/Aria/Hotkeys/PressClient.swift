enum PressClient {
    static func transcribe(
        projectDirectory: String?,
        onRecording: @escaping @MainActor (UInt64) -> Void
    ) async throws -> DictationClient.Transcript? {
        let outcome = try await DictationClient.start(
            stop: .manual, projectDirectory: projectDirectory, timeout: DictationClient.pressTimeout,
            escapeCancels: true, onRecording: onRecording
        )
        switch outcome {
        case .heard(let transcript): return transcript
        case .stopAccepted: return nil
        }
    }

}
