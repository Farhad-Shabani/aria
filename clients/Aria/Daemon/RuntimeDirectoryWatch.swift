import Foundation

enum RuntimeDirectoryWatch {
    /// Yields as it starts, since `directory` may have changed before the
    /// watch began, then whenever an entry in it is added or removed, as when
    /// the daemon binds its socket. While `directory` doesn't exist, it
    /// watches the nearest folder above it that does, and finishes after that
    /// folder's first change, so a new watch can look again. It also finishes
    /// once the folder it watches is deleted or moved, and at once, without
    /// yielding, when no folder above it opens.
    static func changes(of directory: URL) -> AsyncStream<Void> {
        AsyncStream(bufferingPolicy: .bufferingNewest(1)) { continuation in
            var watched = directory.standardizedFileURL
            var descriptor = open(watched.path, O_EVTONLY)
            while descriptor < 0, watched.path != "/" {
                watched.deleteLastPathComponent()
                descriptor = open(watched.path, O_EVTONLY)
            }
            guard descriptor >= 0 else {
                continuation.finish()
                return
            }
            let isAbove = watched != directory.standardizedFileURL
            let source = DispatchSource.makeFileSystemObjectSource(
                fileDescriptor: descriptor, eventMask: [.write, .delete, .rename],
                queue: .global(qos: .userInitiated))
            source.setEventHandler {
                let gone = !source.data.isDisjoint(with: [.delete, .rename])
                if !gone { continuation.yield() }
                if gone || isAbove { continuation.finish() }
            }
            source.setCancelHandler { close(descriptor) }
            continuation.onTermination = { _ in source.cancel() }
            source.resume()
            continuation.yield()
        }
    }
}
