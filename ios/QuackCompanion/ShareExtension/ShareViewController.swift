// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import QuackKit
import SwiftUI
import UIKit
import UniformTypeIdentifiers

/// Native iOS Share Extension entry point ("Play on Quack") accepting shared YouTube URLs
/// and plain-text YouTube links from YouTube, Safari, and any iOS app.
@MainActor
final class ShareViewController: UIViewController {
    private var didMountHost = false

    override func viewDidLoad() {
        super.viewDidLoad()
        mountSwiftUIHostIfNeeded()
    }

    private func mountSwiftUIHostIfNeeded() {
        guard !didMountHost else { return }
        didMountHost = true

        let store = SharedDisplayStore()
        let rootView = ShareSheetView(
            store: store,
            extractTarget: { [weak self] in
                guard let self else { return nil }
                return await Self.extractYouTubeTarget(from: self.extensionContext)
            },
            onComplete: { [weak self] in
                self?.extensionContext?.completeRequest(returningItems: nil)
            },
            onCancel: { [weak self] in
                let error = NSError(
                    domain: NSCocoaErrorDomain,
                    code: NSUserCancelledError,
                    userInfo: nil
                )
                self?.extensionContext?.cancelRequest(withError: error)
            }
        )

        let host = UIHostingController(rootView: rootView)
        addChild(host)
        host.view.translatesAutoresizingMaskIntoConstraints = false
        host.view.backgroundColor = .clear
        view.addSubview(host.view)

        NSLayoutConstraint.activate([
            host.view.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            host.view.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            host.view.topAnchor.constraint(equalTo: view.topAnchor),
            host.view.bottomAnchor.constraint(equalTo: view.bottomAnchor)
        ])
        host.didMove(toParent: self)
    }

    // MARK: - NSExtensionItem Extraction

    private enum LoadedAttachment: Sendable {
        case url(URL)
        case text(String)
    }

    private static func extractYouTubeTarget(from context: NSExtensionContext?) async -> YouTubeShareTarget? {
        guard let items = context?.inputItems as? [NSExtensionItem], !items.isEmpty else {
            return nil
        }

        let urlTypeID = UTType.url.identifier
        let textTypeID = UTType.plainText.identifier

        var fallbackTitle: String?

        for item in items {
            if let title = item.attributedTitle?.string.trimmingCharacters(in: .whitespacesAndNewlines),
               !title.isEmpty {
                fallbackTitle = title
            }

            let providers = item.attachments ?? []

            // Pass 1: inspect explicit public.url attachments first.
            for provider in providers where provider.hasItemConformingToTypeIdentifier(urlTypeID) {
                if let loaded = await loadAttachment(provider: provider, typeIdentifier: urlTypeID) {
                    switch loaded {
                    case .url(let url):
                        if let parsed = YouTubeShareURLParser.parse(url: url, titleHint: fallbackTitle) {
                            return parsed
                        }
                    case .text(let text):
                        if let parsed = YouTubeShareURLParser.parse(text: text) {
                            return parsed
                        }
                    }
                }
            }

            // Pass 2: inspect public.plain-text attachments (YouTube app often shares "Title https://youtu.be/...").
            for provider in providers where provider.hasItemConformingToTypeIdentifier(textTypeID) {
                if let loaded = await loadAttachment(provider: provider, typeIdentifier: textTypeID) {
                    switch loaded {
                    case .url(let url):
                        if let parsed = YouTubeShareURLParser.parse(url: url, titleHint: fallbackTitle) {
                            return parsed
                        }
                    case .text(let text):
                        if let parsed = YouTubeShareURLParser.parse(text: text) {
                            return parsed
                        }
                    }
                }
            }

            // Pass 3: check item attributedContentText directly.
            if let contentText = item.attributedContentText?.string,
               let parsed = YouTubeShareURLParser.parse(text: contentText) {
                return parsed
            }
        }

        return nil
    }

    private static func loadAttachment(
        provider: NSItemProvider,
        typeIdentifier: String
    ) async -> LoadedAttachment? {
        await withCheckedContinuation { continuation in
            provider.loadItem(forTypeIdentifier: typeIdentifier, options: nil) { item, _ in
                if let url = item as? URL {
                    continuation.resume(returning: .url(url))
                } else if let nsurl = item as? NSURL, let url = nsurl as URL? {
                    continuation.resume(returning: .url(url))
                } else if let text = item as? String {
                    continuation.resume(returning: .text(text))
                } else if let nsString = item as? NSString {
                    continuation.resume(returning: .text(nsString as String))
                } else if let data = item as? Data {
                    if typeIdentifier == UTType.url.identifier,
                       let url = URL(dataRepresentation: data, relativeTo: nil) {
                        continuation.resume(returning: .url(url))
                    } else if let text = String(data: data, encoding: .utf8) {
                        continuation.resume(returning: .text(text))
                    } else {
                        continuation.resume(returning: nil)
                    }
                } else {
                    continuation.resume(returning: nil)
                }
            }
        }
    }
}
