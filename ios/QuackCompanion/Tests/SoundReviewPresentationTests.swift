// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 Guy Dahan

@testable import QuackKit
import SwiftUI
import XCTest
@testable import QuackCompanion

@MainActor
final class SoundReviewPresentationTests: XCTestCase {
    func testPrivateReviewInBothLanguagesAndOrientations() async throws {
        let coordinator = FlockCoordinator.makeDemo(palette: .citrus)
        let home = coordinator.activeHome.id
        let room = try XCTUnwrap(coordinator.soundRooms(in: home).first)
        let request = SoundRequest(id: "demo", name: "helicopter", more: true, packID: "helicopter",
                                   hebrew: "מסוק", category: "vehicles")
        let group = try XCTUnwrap(SoundRequestGroup.merge([room.id: [request]]).first)
        var draft = SoundDraft(homeID: home, group: group)
        draft.reserved = [room.id]
        XCTAssertTrue(draft.beginSourcing())
        for (index, title) in [("Hover","ריחוף"), ("Takeoff","המראה"), ("Flyby","טיסה מעל הראש")].enumerated() {
            let picture = UIGraphicsImageRenderer(size: CGSize(width: 320, height: 200)).image { ctx in
                UIColor.systemTeal.withAlphaComponent(0.45 + Double(index) * 0.2).setFill()
                ctx.fill(CGRect(x: 0, y: 0, width: 320, height: 200))
                UIImage(systemName: "waveform")?.withTintColor(.white, renderingMode: .alwaysOriginal)
                    .draw(in: CGRect(x: 100, y: 55, width: 120, height: 90))
            }
            let pair = SoundPair(english: title.0, hebrew: title.1, audio: Data([UInt8(index)]),
                                 image: try XCTUnwrap(picture.pngData()))
            draft.choices.append(SoundChoice(pair: pair))
        }
        XCTAssertFalse(draft.canApprove)
        let window = try XCTUnwrap(UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
            .flatMap(\.windows).first { $0.isKeyWindow })
        let parent = try XCTUnwrap(window.rootViewController)
        for (width, height, lang) in [(390,844,"en"), (1280,800,"en"), (800,1280,"he"), (390,844,"he")] {
            var shown = draft
            if width == 390 && lang == "he" {
                for i in 0..<2 {
                    shown.choices[i].auditioned = true
                    shown.choices[i].selected = true
                }
                XCTAssertTrue(shown.approve(rooms: [room.id]))
                shown.record(room: room.id, status: .needsAttention, issue: .duplicate)
                XCTAssertTrue(shown.reviewRejected())
                XCTAssertEqual(shown.deliveryIssues[room.id], .duplicate)
            }
            let view = SoundRequestEditor(coordinator: coordinator, draft: shown)
                .environment(\.locale, Locale(identifier: lang))
                .environment(\.layoutDirection, lang == "he" ? .rightToLeft : .leftToRight)
                .environment(\.quackPalette, QuackTokens.citrus)
                .environment(\.quackStill, true)
            let host = UIHostingController(rootView: view)
            parent.addChild(host)
            parent.view.addSubview(host.view)
            let size = CGSize(width: width, height: height)
            // Keep the leading navigation item inside the simulator window.
            // iOS composites its glass separately from the SwiftUI content.
            let x = lang == "he" ? min(0, window.bounds.width - size.width) : 0
            host.view.frame = CGRect(origin: CGPoint(x: x, y: 0), size: size)
            host.didMove(toParent: parent)
            defer {
                host.willMove(toParent: nil)
                host.view.removeFromSuperview()
                host.removeFromParent()
            }
            host.view.setNeedsLayout()
            host.view.layoutIfNeeded()
            try await Task.sleep(for: .milliseconds(250))
            let format = UIGraphicsImageRendererFormat()
            format.scale = 1
            let image = UIGraphicsImageRenderer(size: size, format: format).image { _ in
                XCTAssertTrue(host.view.drawHierarchy(in: host.view.bounds, afterScreenUpdates: true))
            }
            let attachment = XCTAttachment(image: image)
            attachment.name = "Sound draft \(lang) \(width)"
            attachment.lifetime = .keepAlways
            add(attachment)
        }
    }
}
