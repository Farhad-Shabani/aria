import AppKit
import XCTest

@testable import Aria

final class GlassLensTests: XCTestCase {
    private let lens = GlassLens.capsule(height: 30)

    func testAWiderPillNeedsNoMoreVertices() {
        XCTAssertEqual(lens.mesh(width: 80).vertices.count, lens.mesh(width: 400).vertices.count)
    }

    @MainActor func testChangingOnlyThePillHeightUpdatesItsMesh() throws {
        try XCTSkipUnless(WindowServerGlass.isAvailable)
        let view = GlassUnderView { _ in }
        view.setFrameSize(NSSize(width: 120, height: 30))
        view.layoutSubtreeIfNeeded()
        let layers = try XCTUnwrap(view.layer?.sublayers).flatMap { $0.sublayers ?? [] }
        let rim = try XCTUnwrap(
            layers.first {
                $0.responds(to: NSSelectorFromString("meshTransform")) && $0.value(forKey: "meshTransform") != nil
            })
        let original = try XCTUnwrap(rim.value(forKey: "meshTransform") as? NSObject)

        view.setFrameSize(NSSize(width: 120, height: 40))
        view.layoutSubtreeIfNeeded()
        let resized = try XCTUnwrap(rim.value(forKey: "meshTransform") as? NSObject)
        XCTAssertNotEqual(original, resized)
    }

    func testTheRimReadsFromFurtherIn() {
        let mesh = lens.mesh(width: 120)
        let middle = mesh.columns / 2
        let top = mesh.vertices[middle].from.y
        let bottom = mesh.vertices[(mesh.rows - 1) * mesh.columns + middle].from.y

        XCTAssertEqual(top * lens.height, lens.bend, accuracy: 0.001)
        XCTAssertEqual((1 - bottom) * lens.height, lens.bend, accuracy: 0.001)
    }

    func testTheMiddlePastTheBezelIsNotBent() {
        let mesh = lens.mesh(width: 120)
        let row = mesh.rows / 2
        for column in 0..<mesh.columns {
            let vertex = mesh.vertices[row * mesh.columns + column]
            let x = vertex.to.x * 120
            guard x > lens.bezel, x < 120 - lens.bezel else { continue }
            XCTAssertEqual(vertex.from, vertex.to)
        }
    }

    func testTheFeatherKeepsTheRimClear() {
        let feather = lens.feather(scale: 2)
        let middle = feather.width / 2
        XCTAssertEqual(feather.alpha[middle], 0)
        XCTAssertEqual(feather.alpha[feather.height / 2 * feather.width + middle], 255)
    }

    func testAPaneBendsTheSameWayAtEveryEdgeAndNotInside() {
        let pane = GlassLens.pane(height: 200, radius: 20)
        let size = CGSize(width: 300, height: 200)
        let mesh = pane.mesh(width: size.width)
        // Each cell costs the window server time on every key typed.
        XCTAssertLessThan((mesh.columns - 1) * (mesh.rows - 1), 200)
        for vertex in mesh.vertices {
            let to = CGPoint(x: vertex.to.x * size.width, y: vertex.to.y * size.height)
            let from = CGPoint(x: vertex.from.x * size.width, y: vertex.from.y * size.height)
            let depth = pane.depth(of: to, in: size).depth
            let moved = hypot(from.x - to.x, from.y - to.y)
            if depth >= pane.bezel - 0.001 {
                XCTAssertEqual(moved, 0, accuracy: 0.001)
            } else if abs(depth) < 0.001 {
                XCTAssertEqual(moved, pane.bend, accuracy: 0.01)
                XCTAssertGreaterThan(pane.depth(of: from, in: size).depth, depth, "the rim reads from inside")
            }
        }
    }

    func testAPaneStretchesBothWaysAndACapsuleOnlyWider() {
        XCTAssertLessThan(GlassLens.pane(height: 200, radius: 20).stretch.height, 1)
        XCTAssertEqual(lens.stretch.height, 1)
    }
}
