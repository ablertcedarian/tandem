import XCTest

@testable import TandemPushPlugin

final class TandemPushPluginTests: XCTestCase {
  func testTapReadsOnlyDocumentedPhases() {
    XCTAssertEqual(tapOf(["phase": "waiting_for_approval", "opaque": "abc"])?.opaque, "abc")
    XCTAssertEqual(tapOf(["tandem": ["phase": "failed", "opaque": "x"]])?.phase, "failed")
    XCTAssertNil(tapOf(["phase": "secret_title", "opaque": "x"]))
    XCTAssertNil(tapOf(["phase": "completed"]))
    XCTAssertNil(tapOf(["phase": "completed", "opaque": String(repeating: "a", count: 129)]))
  }
}
