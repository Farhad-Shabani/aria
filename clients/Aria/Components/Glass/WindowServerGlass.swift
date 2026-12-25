import AppKit

/// Core Animation's private layers and filters, which read and bend what's
/// behind a window inside the window server. That needs no Screen Recording
/// permission.
///
/// None of this is public API, and a missing class, filter, or setter fails
/// without an error. `isAvailable` therefore checks each one by name.
@MainActor
enum WindowServerGlass {
    enum Filter {
        /// The blur fades at the edges unless `fillsEdges` is true.
        case blur(radius: CGFloat, fillsEdges: Bool = false)
        case saturate(CGFloat)
        /// Scales red, green and blue, then adds `lift` to each.
        case light(Float, lift: Float = 0)
        /// Replaces each point with a gray: its brightness, 0 to 1, through
        /// a Bézier with these four values.
        case brightnessCurve([Double])

        fileprivate var type: String {
            switch self {
            case .blur: "gaussianBlur"
            case .saturate: "colorSaturate"
            case .light: "colorMatrix"
            case .brightnessCurve: "luminanceCurveMap"
            }
        }

        fileprivate static let types = [blur(radius: 0), saturate(0), light(0), brightnessCurve([])].map(\.type)
    }

    static var isAvailable: Bool { pieces != nil }

    /// A layer that shows what is behind its window. Layers of one `group`
    /// share one capture, so none sees another. Without the private pieces
    /// it is a plain layer, which shows nothing.
    static func makeBackdrop(group: String, scale: CGFloat = 1) -> CALayer {
        guard let pieces else { return CALayer() }
        let layer = pieces.backdrop.init()
        layer.setValue(true, forKey: "windowServerAware")
        layer.setValue(group, forKey: "groupName")
        layer.setValue(scale, forKey: "scale")
        return layer
    }

    /// Takes the group's capture where this layer sits and draws nothing, so
    /// the group's later layers don't see what is drawn in between.
    static func makeCapture(group: String, scale: CGFloat) -> CALayer {
        let layer = makeBackdrop(group: group, scale: scale)
        if pieces != nil { layer.setValue(true, forKey: "captureOnly") }
        return layer
    }

    static func setFilters(_ filters: [Filter], on backdrop: CALayer) {
        backdrop.filters = filters.compactMap(make)
    }

    static func setMesh(_ mesh: GlassLens.Mesh, on backdrop: CALayer) {
        guard let pieces else { return }
        let vertices = mesh.vertices.map {
            MeshVertex(fromX: $0.from.x, fromY: $0.from.y, toX: $0.to.x, toY: $0.to.y, toZ: 0)
        }
        var faces: [MeshFace] = []
        faces.reserveCapacity((mesh.columns - 1) * (mesh.rows - 1))
        for row in 0..<(mesh.rows - 1) {
            for column in 0..<(mesh.columns - 1) {
                let a = UInt32(row * mesh.columns + column)
                let below = a + UInt32(mesh.columns)
                faces.append(MeshFace(a: a, b: a + 1, c: below + 1, d: below))
            }
        }
        typealias Make =
            @convention(c) (
                AnyClass, Selector, UInt, UnsafeRawPointer, UInt, UnsafeRawPointer, NSString
            ) -> Unmanaged<AnyObject>?
        guard let method = class_getClassMethod(pieces.mesh, makeMesh) else { return }
        let make = unsafeBitCast(method_getImplementation(method), to: Make.self)
        let transform = vertices.withUnsafeBytes { vertexBytes in
            faces.withUnsafeBytes { faceBytes -> AnyObject? in
                guard let vertexBase = vertexBytes.baseAddress, let faceBase = faceBytes.baseAddress else {
                    return nil
                }
                return make(
                    pieces.mesh, makeMesh, UInt(vertices.count), vertexBase, UInt(faces.count), faceBase, "none"
                )?.takeUnretainedValue()
            }
        }
        backdrop.setValue(transform, forKey: "meshTransform")
    }

    /// The backdrop holds `delegate` weakly.
    static func trackBrightness(of backdrop: CALayer, delegate: BackdropBrightness) {
        backdrop.setValue(true, forKey: "tracksLuma")
        backdrop.delegate = delegate
    }

    private struct Pieces {
        let backdrop: CALayer.Type
        let filter: AnyObject
        let mesh: AnyClass
    }

    /// Laid out as Core Animation expects: a vertex is a point to read from
    /// and a point in space to draw at. A face is four vertex indices and four
    /// edge weights.
    private struct MeshVertex {
        var fromX, fromY, toX, toY, toZ: Double
    }

    private struct MeshFace {
        var a, b, c, d: UInt32
        var wa: Float = 0
        var wb: Float = 0
        var wc: Float = 0
        var wd: Float = 0
    }

    private static let filterWithType = NSSelectorFromString("filterWithType:")
    private static let makeMesh = NSSelectorFromString(
        "meshTransformWithVertexCount:vertices:faceCount:faces:depthNormalization:")

    private static let pieces: Pieces? = {
        // Private behavior can change with any release, and macOS 27 is the
        // only one this was checked on.
        guard ProcessInfo.processInfo.operatingSystemVersion.majorVersion >= 27,
            let backdrop = NSClassFromString("CABackdropLayer") as? CALayer.Type,
            let filter = NSClassFromString("CAFilter"),
            let mesh = NSClassFromString("CAMeshTransform"),
            class_getClassMethod(filter, filterWithType) != nil,
            class_getClassMethod(mesh, makeMesh) != nil,
            let listTypes = class_getClassMethod(filter, NSSelectorFromString("filterTypes")),
            let known = (filter as AnyObject).perform(method_getName(listTypes))?.takeUnretainedValue() as? [String],
            Set(Filter.types).isSubset(of: known)
        else { return nil }
        let probe = backdrop.init()
        let setters = [
            "setWindowServerAware:", "setGroupName:", "setScale:", "setCaptureOnly:", "setTracksLuma:",
            "setMeshTransform:",
        ]
        guard setters.allSatisfy({ probe.responds(to: NSSelectorFromString($0)) }) else { return nil }
        return Pieces(backdrop: backdrop, filter: filter as AnyObject, mesh: mesh)
    }()

    private static func make(_ filter: Filter) -> NSObject? {
        guard
            let made = pieces?.filter.perform(filterWithType, with: filter.type)?.takeUnretainedValue()
                as? NSObject
        else { return nil }
        switch filter {
        case .blur(let radius, let fillsEdges):
            made.setValue(radius, forKey: "inputRadius")
            made.setValue(fillsEdges, forKey: "inputNormalizeEdges")
        case .saturate(let amount):
            made.setValue(amount, forKey: "inputAmount")
        case .light(let scale, let lift):
            // Rows for red, green, blue and alpha, each as weights for
            // r, g, b, a and a constant.
            var matrix: [Float] = [
                scale, 0, 0, 0, lift,
                0, scale, 0, 0, lift,
                0, 0, scale, 0, lift,
                0, 0, 0, 1, 0,
            ]
            made.setValue(
                NSValue(bytes: &matrix, objCType: "{CAColorMatrix=ffffffffffffffffffff}"),
                forKey: "inputColorMatrix")
        case .brightnessCurve(let values):
            made.setValue(1, forKey: "inputAmount")
            made.setValue(values, forKey: "inputValues")
        }
        return made
    }
}

final class BackdropBrightness: NSObject, CALayerDelegate {
    private let onChange: @MainActor @Sendable (Double) -> Void

    init(onChange: @escaping @MainActor @Sendable (Double) -> Void) {
        self.onChange = onChange
    }

    @objc(backdropLayer:didChangeLuma:)
    nonisolated func backdropLayer(_ layer: CALayer, didChangeLuma luma: CGFloat) {
        let onChange = onChange
        let brightness = Double(luma)
        // QuartzCore hands each reading to the main queue. Nothing promises
        // that, so a reading from anywhere else hops there.
        if Thread.isMainThread {
            MainActor.assumeIsolated { onChange(brightness) }
        } else {
            Task { @MainActor in onChange(brightness) }
        }
    }
}
