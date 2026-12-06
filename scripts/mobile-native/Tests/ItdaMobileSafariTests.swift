import XCTest
import UIKit

/// MobileSafari against the fictional gateway (fixture.mjs) on the physical test phone
/// (scripts/mobile-native/device-run.sh). The Simulator stays build-only: its pasteboard may
/// sync with the Mac.
///
/// The test runner itself never opens a network connection (iOS would ask for Local Network
/// access). Tests act and check only what the phone shows; Safari opens the fixture's
/// token-protected control links; and device-run.sh checks what the fictional receiver got
/// after each test with check-receiver.mjs.
@MainActor
final class ItdaMobileSafariTests: XCTestCase {
    override func setUpWithError() throws {
        continueAfterFailure = false
        #if targetEnvironment(simulator)
        throw XCTSkip("Simulator runtime stays blocked: its pasteboard may sync with the Mac. Use the physical test phone (device-run.sh).")
        #else
        // A sleeping phone without a passcode: wake it and leave the lock screen.
        XCUIDevice.shared.press(.home)
        let springboard = XCUIApplication(bundleIdentifier: "com.apple.springboard")
        if springboard.otherElements["CoverSheetView"].exists { springboard.swipeUp() }
        XCUIDevice.shared.press(.home)
        #endif
    }

    private struct Fixture {
        let base: URL
        let controlToken: String
    }

    private func fixture() throws -> Fixture {
        let env = ProcessInfo.processInfo.environment
        guard let raw = env["ITDA_QA_FIXTURE_URL"], let url = URL(string: raw),
              url.scheme == "http", let host = url.host, host == "127.0.0.1" || Self.isPrivateLanIPv4(host), url.port != nil,
              url.user == nil, url.password == nil, url.query == nil, url.fragment == nil,
              url.path.isEmpty || url.path == "/",
              let token = env["ITDA_QA_CONTROL_TOKEN"], token.count == 48,
              token.allSatisfy({ $0.isHexDigit }) else {
            throw XCTSkip("The fictional fixture URL (loopback or private LAN) and its control token are required. Never use personal Itda or a real gateway.")
        }
        return Fixture(base: url, controlToken: token)
    }

    private static func isPrivateLanIPv4(_ host: String) -> Bool {
        // Exactly four plain decimal parts (fixture.mjs isPrivateLanIPv4), not a hostname.
        let raw = host.split(separator: ".", omittingEmptySubsequences: false)
        guard raw.count == 4, raw.allSatisfy({ !$0.isEmpty && $0.count <= 3 && $0.allSatisfy({ ("0"..."9").contains($0) }) && ($0 == "0" || $0.first != "0") }) else { return false }
        let parts = raw.compactMap { Int($0) }
        guard parts.count == 4, parts.allSatisfy({ (0...255).contains($0) }) else { return false }
        return parts[0] == 10 || (parts[0] == 172 && (16...31).contains(parts[1])) || (parts[0] == 192 && parts[1] == 168)
    }

    private func viewerURL() throws -> URL {
        URL(string: try fixture().base.absoluteString + "?lang=ko")!
    }

    private func browser() throws -> XCUIApplication {
        let safari = XCUIApplication(bundleIdentifier: "com.apple.mobilesafari")
        safari.open(try viewerURL())
        XCTAssertTrue(safari.webViews.firstMatch.waitForExistence(timeout: 15))
        return safari
    }

    private func evidence(_ name: String, safari: XCUIApplication) {
        let screenshot = XCTAttachment(screenshot: XCUIScreen.main.screenshot())
        screenshot.name = name + "-screen"; screenshot.lifetime = .keepAlways; add(screenshot)
        let tree = XCTAttachment(string: safari.debugDescription)
        tree.name = name + "-native-accessibility"; tree.lifetime = .keepAlways; add(tree)
    }

    private func keyboard(_ safari: XCUIApplication) throws -> XCUIElement {
        let keyboard = safari.keyboards.firstMatch
        guard keyboard.waitForExistence(timeout: 5), !keyboard.frame.isEmpty else {
            evidence("BLOCKED-software-keyboard-absent", safari: safari)
            throw NSError(domain: "ItdaMobileQA", code: 2, userInfo: [NSLocalizedDescriptionKey: "Visible software keyboard is required. Do not substitute typeText, hardware events, or host keyboard preferences."])
        }
        return keyboard
    }

    private func tapKey(_ label: String, keyboard: XCUIElement) throws {
        // Exact native AX key must be observed, unique, and hittable. No coordinate
        // guessing and no typeText fallback if the keyboard differs. The phone's language
        // names a few keys: try the English and Korean names.
        let names = ["delete": ["delete", "Delete", "삭제"], "space": ["space", "Space", "스페이스", "간격"]][label] ?? [label]
        let matches = keyboard.keys.matching(NSPredicate(format: "label IN %@ OR identifier IN %@", names, names))
        guard matches.count == 1, matches.firstMatch.isHittable else {
            throw NSError(domain: "ItdaMobileQA", code: 3, userInfo: [NSLocalizedDescriptionKey: "Native keyboard key '\(label)' is missing or ambiguous; inspect the captured AX tree."])
        }
        matches.firstMatch.tap()
    }

    static let globe = ["Next keyboard", "next keyboard", "다음 키보드", "지구본", "Globe"]

    /// Cycle the phone's keyboards (globe key) until one has `key`; false if none does.
    private func switchKeyboard(_ keys: XCUIElement, toOneWith key: String) -> Bool {
        for _ in 0..<6 {
            if keys.keys[key].exists { return true }
            // The globe key sits below the keys on Face ID phones, outside the keyboard element.
            let globe = NSPredicate(format: "label IN %@ OR identifier IN %@", Self.globe, Self.globe)
            let next = XCUIApplication(bundleIdentifier: "com.apple.mobilesafari").descendants(matching: .any).matching(globe).firstMatch
            guard next.exists else { return false }
            next.tap()
            Thread.sleep(forTimeInterval: 0.5)
        }
        return keys.keys[key].exists
    }

    private func visibleText(_ text: String, safari: XCUIApplication, timeout: TimeInterval = 5) -> Bool {
        safari.webViews.staticTexts.matching(NSPredicate(format: "label CONTAINS %@", text)).firstMatch.waitForExistence(timeout: timeout)
    }

    private var hostButton: (XCUIApplication) -> XCUIElement { { $0.webViews.buttons["QA 화면 열기"] } }

    /// Enter a PIN with the phone's own number pad and submit it.
    private func enterPIN(_ value: String, safari: XCUIApplication) throws {
        let pin = safari.webViews.secureTextFields["PIN"]
        XCTAssertTrue(pin.waitForExistence(timeout: 10)); pin.tap()
        let keys = try keyboard(safari)
        for _ in 0..<6 { try tapKey("delete", keyboard: keys) }
        for digit in value { try tapKey(String(digit), keyboard: keys) }
        evidence("PIN-typed-" + value, safari: safari)
        let submit = safari.webViews.buttons["들어가기"]
        XCTAssertTrue(submit.isHittable, "Submit must remain reachable above the keyboard")
        submit.tap()
    }

    func testPINErrorRecoveryAndExpiredSession() throws {
        let safari = try browser()
        evidence("first-visit", safari: safari)
        try enterPIN("111111", safari: safari)
        XCTAssertTrue(visibleText("PIN이 맞지 않습니다", safari: safari))
        XCTAssertTrue(visibleText("공유", safari: safari), "Wrong PIN must say where to find the PIN")
        evidence("wrong-PIN-recovery", safari: safari)
        try enterPIN("123456", safari: safari)
        XCTAssertTrue(hostButton(safari).waitForExistence(timeout: 10))
        evidence("signed-in", safari: safari)
        // End the fictional session through Safari, then come back to the viewer.
        let f = try fixture()
        safari.open(URL(string: f.base.absoluteString + "__qa/expire?t=" + f.controlToken)!)
        XCTAssertTrue(visibleText("ok", safari: safari, timeout: 10))
        safari.open(try viewerURL())
        XCTAssertTrue(safari.webViews.secureTextFields["PIN"].waitForExistence(timeout: 10), "An expired session must ask for the PIN again")
        evidence("expired-session", safari: safari)
        try enterPIN("123456", safari: safari)
        XCTAssertTrue(hostButton(safari).waitForExistence(timeout: 10))
    }

    func testPINLockoutWaitAndRecovery() throws {
        let safari = try browser()
        // Five failures arm the fixture lock; the next attempt gets 429 (src/gateway.rs).
        for attempt in 0..<6 {
            try enterPIN("111111", safari: safari)
            XCTAssertTrue(visibleText(attempt < 5 ? "PIN" : "초 뒤", safari: safari))
        }
        let submit = safari.webViews.buttons["들어가기"]
        XCTAssertFalse(submit.isEnabled, "Submit stays disabled while the lock counts down")
        evidence("PIN-locked", safari: safari)
        let ready = XCTNSPredicateExpectation(predicate: NSPredicate(format: "enabled == true"), object: submit)
        XCTAssertEqual(XCTWaiter().wait(for: [ready], timeout: 130), .completed, "Submit never came back after the countdown")
        evidence("PIN-unlocked", safari: safari)
        try enterPIN("123456", safari: safari)
        XCTAssertTrue(hostButton(safari).waitForExistence(timeout: 10))
    }

    /// Locate the fixture's magenta frame in a native screenshot before touching it, rather
    /// than assuming where the canvas sits behind Safari's chrome.
    private struct TouchTarget { let screen: CGPoint }
    static let fraction = (x: 0.61, y: 0.43)  // check-receiver.mjs expects the same point

    private func fixtureTarget(_ safari: XCUIApplication) throws -> TouchTarget {
        let image = XCUIScreen.main.screenshot().image
        guard let cg = image.cgImage else { throw NSError(domain: "ItdaMobileQA", code: 5) }
        let w = cg.width, h = cg.height, row = w * 4
        var bytes = [UInt8](repeating: 0, count: row * h)
        let drawn = bytes.withUnsafeMutableBytes { buffer -> Bool in
            guard let context = CGContext(data: buffer.baseAddress, width: w, height: h, bitsPerComponent: 8, bytesPerRow: row,
                                          space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue) else { return false }
            context.draw(cg, in: CGRect(x: 0, y: 0, width: w, height: h))
            return true
        }
        guard drawn else { throw NSError(domain: "ItdaMobileQA", code: 5) }
        var minX = w, minY = h, maxX = -1, maxY = -1, count = 0
        for y in 0..<h { for x in 0..<w {
            let at = y * row + x * 4
            // The fixture's magenta (201, 37, 181) after the screenshot's color conversion.
            let r = Int(bytes[at]), g = Int(bytes[at + 1]), b = Int(bytes[at + 2])
            if r > 140 && b > 140 && g < 90 && abs(r - b) < 60 {
                minX = min(minX, x); maxX = max(maxX, x); minY = min(minY, y); maxY = max(maxY, y); count += 1
            }
        } }
        guard maxX - minX > 80, maxY - minY > 80,
              Double(count) > Double((maxX - minX + 1) * (maxY - minY + 1)) * 0.9 else {
            throw NSError(domain: "ItdaMobileQA", code: 6, userInfo: [NSLocalizedDescriptionKey: "The fictional framebuffer is not visibly identifiable; no touch sent"])
        }
        let scale = Double(w) / image.size.width
        return TouchTarget(screen: CGPoint(x: (Double(minX) + Double(maxX - minX) * Self.fraction.x) / scale,
                                           y: (Double(minY) + Double(maxY - minY) * Self.fraction.y) / scale))
    }

    private func waitForFixtureTarget(_ safari: XCUIApplication) throws -> TouchTarget {
        for _ in 0..<40 {
            if let target = try? fixtureTarget(safari) { return target }
            Thread.sleep(forTimeInterval: 0.25)
        }
        evidence("BLOCKED-framebuffer-not-identifiable", safari: safari)
        return try fixtureTarget(safari)
    }

    private func tap(_ target: TouchTarget, safari: XCUIApplication) {
        safari.coordinate(withNormalizedOffset: .zero).withOffset(CGVector(dx: target.screen.x, dy: target.screen.y)).tap()
    }

    /// Sign in and open the fictional screen.
    private func connect(_ safari: XCUIApplication) throws {
        try enterPIN("123456", safari: safari)
        XCTAssertTrue(hostButton(safari).waitForExistence(timeout: 10)); hostButton(safari).tap()
        XCTAssertTrue(safari.webViews.buttons["키보드"].waitForExistence(timeout: 15))
    }

    func testNativeTouchAndSoftwareKey() throws {
        let safari = try browser()
        try connect(safari)
        let target = try waitForFixtureTarget(safari)
        evidence("connected-fictional-frame", safari: safari)
        tap(target, safari: safari)
        safari.webViews.buttons["키보드"].tap()
        let keys = try keyboard(safari)
        guard switchKeyboard(keys, toOneWith: "a") else {
            evidence("BLOCKED-no-latin-keyboard", safari: safari)
            throw XCTSkip("BLOCKED: no keyboard with a Latin 'a' key on the test phone.")
        }
        evidence("remote-software-keyboard", safari: safari)
        try tapKey("a", keyboard: keys)
        Thread.sleep(forTimeInterval: 1)
    }

    /// The Korean 2-set keyboard composes 한글 from six jamo. check-receiver.mjs replays the
    /// Backspaces iOS sends while composing and expects the remote to end with exactly "한글 ".
    func testKoreanKeyboard() throws {
        let safari = try browser()
        try connect(safari)
        safari.webViews.buttons["키보드"].tap()
        let keys = try keyboard(safari)
        let korean = switchKeyboard(keys, toOneWith: "ㅎ")
        evidence("korean-keyboard", safari: safari)
        guard korean else { throw XCTSkip("BLOCKED: no Korean keyboard on the test phone (Settings → Keyboards).") }
        for jamo in ["ㅎ", "ㅏ", "ㄴ", "ㄱ", "ㅡ", "ㄹ"] { try tapKey(jamo, keyboard: keys) }
        try tapKey("space", keyboard: keys)
        Thread.sleep(forTimeInterval: 1.5)
        evidence("korean-typed", safari: safari)
    }

    /// Leave Safari for the home screen, come back, and use the remote screen again.
    func testReturningFromBackground() throws {
        let safari = try browser()
        try connect(safari)
        XCUIDevice.shared.press(.home)
        Thread.sleep(forTimeInterval: 30)
        safari.activate()
        XCTAssertTrue(safari.webViews.buttons["키보드"].waitForExistence(timeout: 20), "The viewer toolbar did not come back")
        let target = try waitForFixtureTarget(safari)
        evidence("returned-from-background", safari: safari)
        tap(target, safari: safari)
        Thread.sleep(forTimeInterval: 1)
    }

    func testSecurityContextObservationOnly() throws {
        let safari = XCUIApplication(bundleIdentifier: "com.apple.mobilesafari")
        safari.open(try fixture().base.appendingPathComponent("qa-context.html"))
        XCTAssertTrue(visibleText("isSecureContext", safari: safari))
        evidence("LAN-HTTP-capabilities-only", safari: safari)
    }
}
