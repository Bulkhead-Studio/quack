// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI
import Vision
import XCTest
@testable import QuackCompanion

/// Render the paired voice sheet at both supported hub sizes and read its visible labels.
/// The fixture contains a paired display so automatic routing copy would actually appear.
@MainActor
final class VoicePresentationTests: XCTestCase {
    func testDismissedVoiceActionCannotUndoANewRequest() async {
        let voice = QuackVoiceController(isDemoMode: true)
        let old = VoiceToolBadge(
            id: "old", tool: "timer.set", isCompleted: true, timerLabel: "Tea",
            undoPrompt: VoiceToolBadge.defaultUndoPrompt(for: "timer.set", timerLabel: "Tea")
        )
        XCTAssertTrue(voice.toolBadges.isEmpty)
        let before = voice.outputCaption
        await voice.undoToolBadge(old)
        XCTAssertEqual(voice.outputCaption, before, "A stale badge falsely reported a cancelled timer")
        XCTAssertTrue(voice.toolBadges.isEmpty)
    }

    func testVoiceColorRolesMatchRoomDisplay() {
        for id in QuackPaletteID.allCases {
            let colors = QuackTokens.palette(id)
            XCTAssertEqual(colors.voiceColor(for: .listening), colors.coolAccent.color)
            XCTAssertEqual(colors.voiceColor(for: .thinking), colors.warmAccent.color)
            XCTAssertEqual(colors.voiceColor(for: .speaking), colors.speechAccent.color)
        }
    }

    func testPairedVoiceSheetShowsTalkInBothOrientations() async throws {
        let window = try XCTUnwrap(UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
            .flatMap(\.windows).first { $0.isKeyWindow })
        let parent = try XCTUnwrap(window.rootViewController)
        for size in [CGSize(width: 390, height: 844), CGSize(width: 800, height: 1280), CGSize(width: 1280, height: 800)] {
            let view = QuackVoiceView(voice: QuackVoiceController(isDemoMode: true),
                                      onSyncHome: {}, onOpenLicenses: {})
                .environment(\.quackPalette, QuackTokens.citrus)
                .environment(\.quackStill, true)
            let host = UIHostingController(rootView: view)
            parent.addChild(host)
            parent.view.addSubview(host.view)
            host.view.frame = CGRect(origin: .zero, size: size)
            host.didMove(toParent: parent)
            defer {
                host.willMove(toParent: nil)
                host.view.removeFromSuperview()
                host.removeFromParent()
            }
            host.view.setNeedsLayout()
            host.view.layoutIfNeeded()
            await Task.yield()
            let format = UIGraphicsImageRendererFormat()
            format.scale = 1
            let image = UIGraphicsImageRenderer(size: size, format: format).image { _ in
                XCTAssertTrue(host.view.drawHierarchy(in: host.view.bounds, afterScreenUpdates: true))
            }
            let attachment = XCTAttachment(image: image)
            attachment.name = "Paired voice \(Int(size.width))x\(Int(size.height))"
            attachment.lifetime = .keepAlways
            add(attachment)

            let recognize = VNRecognizeTextRequest()
            recognize.recognitionLanguages = ["en-US"]
            let pixels = try XCTUnwrap(image.cgImage)
            try VNImageRequestHandler(cgImage: pixels).perform([recognize])
            let labels = (recognize.results ?? []).compactMap { $0.topCandidates(1).first?.string.lowercased() }
            XCTAssertTrue(labels.contains { $0.contains("start talking") }, "\(size): \(labels)")
            XCTAssertFalse(labels.contains { $0.contains("kitchen") || $0.contains("nearby display") }, "\(size): \(labels)")
        }
    }
}
