import XCTest

@testable import Aria

final class SignInDestinationTests: XCTestCase {
    private let callback = "http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback"

    private func link(_ query: String, origin: String = "https://auth.openai.com", path: String = "/oauth/authorize")
        -> String
    {
        "\(origin)\(path)?\(query)"
    }

    func testACodexLinkWithOneStateAndARegisteredCallbackOpens() {
        for port in ["1455", "1457"] {
            let text = link(
                "response_type=code&client_id=app&redirect_uri=http%3A%2F%2F127.0.0.1%3A\(port)%2Fauth%2Fcallback"
                    + "&state=abc123")
            XCTAssertEqual(SignInDestination.validateLink(text, for: .codex)?.absoluteString, text, port)
        }
    }

    func testAnyOtherCodexLinkIsRefused() {
        let good = "redirect_uri=\(callback)&state=abc"
        let refused = [
            link(good, origin: "http://auth.openai.com"),
            link(good, origin: "https://auth.openai.com.evil.example"),
            link(good, origin: "https://evil.example"),
            link(good, origin: "https://auth.openai.com:443"),
            link(good, origin: "https://user@auth.openai.com"),
            link(good, origin: "https://user:pass@auth.openai.com"),
            link(good, path: "/oauth/authorize/"),
            link(good, path: "/codex/device"),
            link(good) + "#fragment",
            link("redirect_uri=\(callback)"),
            link("redirect_uri=\(callback)&state="),
            link("redirect_uri=\(callback)&state=a&state=b"),
            link("redirect_uri=\(callback)&st%61te=a&state=b"),
            link("state=abc"),
            link("redirect_uri=\(callback)&redirect_uri=\(callback)&state=abc"),
            link("redirect_uri=http%3A%2F%2F127.0.0.1%3A1456%2Fauth%2Fcallback&state=abc"),
            link("redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback&state=abc"),
            link("redirect_uri=https%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback&state=abc"),
            link("redirect_uri=http%253A%252F%252F127.0.0.1%253A1455%252Fauth%252Fcallback&state=abc"),
            link("redirect_uri=\(callback)%3Fx%3D1&state=abc"),
            link("redirect_uri=\(callback)&state=a%ZZ"),
            link("redirect_uri=\(callback)&state=a b"),
            link("redirect_uri=\(callback)&state=a\u{7}"),
            link("redirect_uri=\(callback)&state=a%0A"),
            link(good + "&cl%0Dient_id=app"),
            link(good + "&client_id=app%00"),
            link("redirect_uri=\(callback)&state=é"),
            "https:\\\\auth.openai.com/oauth/authorize?redirect_uri=\(callback)&state=abc",
            "",
        ]
        for text in refused {
            XCTAssertNil(SignInDestination.validateLink(text, for: .codex), text)
        }
    }

    func testADeviceCodeShowsOnlyWithTheExactCodexPage() {
        let code = SignInDestination.validateDeviceCode(
            page: "https://auth.openai.com/codex/device", userCode: "AB12-CD34", for: .codex)
        XCTAssertEqual(code?.page.absoluteString, "https://auth.openai.com/codex/device")
        XCTAssertEqual(code?.userCode, "AB12-CD34")
        for page in [
            "https://auth.openai.com/codex/device/", "https://auth.openai.com/codex/device?code=AB12",
            "https://auth.openai.com/codex/device#x", "http://auth.openai.com/codex/device",
            "https://AUTH.openai.com/codex/device", "https://auth.openai.com:443/codex/device",
            "https://evil.example/codex/device", "",
        ] {
            XCTAssertNil(SignInDestination.validateDeviceCode(page: page, userCode: "AB12", for: .codex), page)
        }
    }

    func testAUserCodeIsShortUppercaseLettersAndDigitsInHyphenatedGroups() {
        let page = "https://auth.openai.com/codex/device"
        for good in ["A", "7", "ABCD-1234", "A-B-C", String(repeating: "Z", count: 32)] {
            XCTAssertNotNil(SignInDestination.validateDeviceCode(page: page, userCode: good, for: .codex), good)
        }
        for bad in [
            "", String(repeating: "Z", count: 33), "abcd", "AB--CD", "-AB", "AB-", "AB CD", "AB_CD", "ÄB", "AB\n",
        ] {
            XCTAssertNil(SignInDestination.validateDeviceCode(page: page, userCode: bad, for: .codex), bad)
        }
    }
}
