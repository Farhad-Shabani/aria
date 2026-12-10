import Foundation

enum ModelSize {
    static func text(_ bytes: UInt64) -> String {
        ByteCountFormatter.string(fromByteCount: Int64(bytes), countStyle: .file)
    }

    /// Says "up to" when a download resumes: only the transfer knows how
    /// much is left.
    static func download(of models: [Aria_Setup_V1_Model]) -> String {
        let size = text(models.reduce(0) { $0 + $1.sizeBytes })
        return models.contains { $0.files == .partial } ? "up to \(size)" : size
    }
}
