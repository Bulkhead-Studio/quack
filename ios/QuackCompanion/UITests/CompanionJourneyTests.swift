// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

#if targetEnvironment(simulator)
import UIKit
import XCTest

/// Drive the same demo routes used for design captures, with no paired display.
@MainActor
final class CompanionJourneyTests: XCTestCase {
    private let app = XCUIApplication()

    private func open(_ screen: String) {
        continueAfterFailure = false
        app.launchArguments = ["--demo-mode", "--demo-screen", screen, "--demo-palette", "citrus"]
        app.launch()
    }

    private func checkControl(_ control: XCUIElement, file: StaticString = #filePath, line: UInt = #line) {
        XCTAssertTrue(control.waitForExistence(timeout: 5), file: file, line: line)
        if !control.isHittable { app.swipeUp() }
        XCTAssertTrue(control.isHittable, file: file, line: line)
        let frame = control.frame
        XCTAssertGreaterThanOrEqual(min(frame.height, frame.width).rounded(), 44, file: file, line: line)
    }

    private func row(_ title: String) -> XCUIElement {
        app.buttons.matching(NSPredicate(format: "label BEGINSWITH %@", title + ",")).firstMatch
    }

    func testSoundsSeparatesRecordingSearchFromPaidEffects() {
        open("sounds")
        let dragon = app.buttons["sound.request.dragon"]
        checkControl(dragon)
        dragon.tap()
        let cost = app.buttons["Review generation cost"]
        XCTAssertTrue(cost.waitForExistence(timeout: 5))
        XCTAssertFalse(cost.isEnabled)
        XCTAssertFalse(app.buttons["Approve and search"].exists)
        let effect = XCTAttachment(screenshot: app.screenshot())
        effect.name = "Private effect approval"
        effect.lifetime = .keepAlways
        add(effect)
        app.buttons["Close"].firstMatch.tap()
        let helicopter = app.buttons["sound.request.helicopter"]
        checkControl(helicopter)
        helicopter.tap()
        XCTAssertTrue(app.buttons["Approve and search"].waitForExistence(timeout: 5))
        XCTAssertFalse(app.buttons["Approve and search"].isEnabled)
        XCTAssertFalse(app.buttons["Review generation cost"].exists)
        let field = XCTAttachment(screenshot: app.screenshot())
        field.name = "Real recordings approval"
        field.lifetime = .keepAlways
        add(field)
    }

    func testHebrewSoundRequests() {
        continueAfterFailure = false
        app.launchArguments = ["--demo-mode", "--demo-screen", "sounds", "--demo-palette", "citrus",
                               "-AppleLanguages", "(he)", "-AppleLocale", "he_IL"]
        app.launch()
        let dragon = app.buttons["sound.request.dragon"]
        checkControl(dragon)
        XCTAssertTrue(dragon.label.contains("דרקון"))
        let inbox = XCTAttachment(screenshot: app.screenshot())
        inbox.name = "Hebrew sound requests"
        inbox.lifetime = .keepAlways
        add(inbox)
        dragon.tap()
        XCTAssertTrue(app.buttons["בדיקת עלות היצירה"].waitForExistence(timeout: 5))
        XCTAssertFalse(app.buttons["בדיקת עלות היצירה"].isEnabled)
        let effect = XCTAttachment(screenshot: app.screenshot())
        effect.name = "Hebrew effect approval"
        effect.lifetime = .keepAlways
        add(effect)
    }

    func testRoomClockPreviewCanBeDiscarded() {
        open("flock")
        checkControl(app.buttons["Add a display"])
        let kitchen = row("Kitchen")
        checkControl(kitchen)
        kitchen.tap()
        XCTAssertTrue(app.navigationBars["Kitchen"].waitForExistence(timeout: 5))
        let look = row("Look & Photos")
        checkControl(look)
        look.tap()

        let analog = app.buttons["Analog"]
        checkControl(analog)
        XCTAssertTrue(app.buttons["Flip"].isSelected)
        analog.tap()
        checkControl(app.buttons["Apply to Kitchen"])
        if UIDevice.current.userInterfaceIdiom == .pad {
            // Move from one column to two and back with an unsaved room edit.
            let device = XCUIDevice.shared
            defer { device.orientation = .portrait }
            device.orientation = .landscapeLeft
            XCTAssertGreaterThan(app.frame.width, app.frame.height)
            XCTAssertTrue(analog.isSelected)
            checkControl(app.buttons["Cancel changes"])
        }
        XCTAssertTrue(analog.isSelected)
        checkControl(app.buttons["Cancel changes"])
        app.buttons["Cancel changes"].tap()
        XCTAssertTrue(app.buttons["Flip"].isSelected)
        XCTAssertFalse(app.buttons["Apply to Kitchen"].exists)

        let defaults = app.buttons["Edit My Home defaults"]
        checkControl(defaults)
        defaults.tap()
        XCTAssertTrue(app.navigationBars["Home Defaults"].waitForExistence(timeout: 5))
    }

    func testPairingShowsTheCodeBeforeOptionalDetails() {
        open("pairing")
        XCTAssertTrue(app.staticTexts["Check both screens"].waitForExistence(timeout: 5))
        let details = app.buttons["Your name on this display"]
        checkControl(details)
        XCTAssertFalse(app.textFields["Your name"].exists)
        details.tap()
        let name = app.textFields["Your name"]
        XCTAssertTrue(name.waitForExistence(timeout: 5))
        XCTAssertEqual(name.value as? String, UIDevice.current.userInterfaceIdiom == .pad ? "My iPad" : "My iPhone")
        let cancel = app.buttons["Cancel pairing"]
        checkControl(cancel)
        cancel.tap()
        XCTAssertTrue(app.buttons["Add a display"].waitForExistence(timeout: 5))
    }

    func testTalkCancelsTheVisibleTimerOnce() {
        func capture(_ name: String) {
            let shot = XCTAttachment(screenshot: app.screenshot())
            shot.name = name
            shot.lifetime = .keepAlways
            add(shot)
        }
        open("voice")
        let cancel = app.buttons["Cancel"]
        checkControl(cancel)
        capture("Talk timer running")
        cancel.tap()
        XCTAssertTrue(app.staticTexts["Pasta timer canceled."].waitForExistence(timeout: 4))
        XCTAssertFalse(cancel.exists)
        XCTAssertTrue(app.buttons["talk.primaryAction"].isHittable)
        capture("Talk timer canceled")
    }

    func testTalkKeepsTypingAndVoiceControlsAvailable() {
        open("voice")
        let field = app.textFields["Ask Quack"]
        let action = app.buttons["talk.primaryAction"]
        checkControl(field)
        checkControl(app.buttons["Start Live Vision"])
        checkControl(action)
        XCTAssertEqual(action.label, "Stop voice session")
        checkControl(app.buttons["Interrupt"])

        // The software keyboard also has a Send key. Exercise the one in Talk.
        field.tap()
        let question = "How long is left?"
        field.typeText(question)
        checkControl(action)
        XCTAssertEqual(action.label, "Send")
        XCTAssertTrue(app.buttons["Interrupt"].isHittable)
        action.tap()
        XCTAssertNotEqual(field.value as? String, question)
        XCTAssertEqual(action.label, "Stop voice session")
    }
}
#endif
