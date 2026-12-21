import XCTest

@testable import Aria

final class GlassLensTests: XCTestCase {
    private let lens = GlassLens(height: 30)

    func testAWiderPillNeedsNoMoreVertices() {
        XCTAssertEqual(lens.mesh(width: 80).vertices.count, lens.mesh(width: 400).vertices.count)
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
}
