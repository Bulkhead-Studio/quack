// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation

/// Parsed and validated YouTube share target extracted from an iOS Share Sheet URL or plain-text payload.
public struct YouTubeShareTarget: Equatable, Hashable, Sendable {
    public let videoID: String
    public let originalURL: URL
    public let canonicalURL: URL
    public let positionSecs: UInt64?
    public let shareTitle: String?

    public init(
        videoID: String,
        originalURL: URL,
        canonicalURL: URL,
        positionSecs: UInt64? = nil,
        shareTitle: String? = nil
    ) {
        self.videoID = videoID
        self.originalURL = originalURL
        self.canonicalURL = canonicalURL
        self.positionSecs = positionSecs
        self.shareTitle = shareTitle
    }

    /// Human-readable start offset badge (`1:30`, `1:02:03`) when a positive timestamp is present.
    public var formattedTimestamp: String? {
        guard let positionSecs, positionSecs > 0 else { return nil }
        let hours = positionSecs / 3600
        let minutes = (positionSecs % 3600) / 60
        let seconds = positionSecs % 60
        if hours > 0 {
            return String(format: "%llu:%02llu:%02llu", hours, minutes, seconds)
        }
        return String(format: "%llu:%02llu", minutes, seconds)
    }
}

/// Pure, deterministic parser extracting YouTube video IDs and optional start timestamps
/// from `public.url` and `public.plain-text` share items.
public enum YouTubeShareURLParser {
    private static let standardHosts: Set<String> = [
        "youtube.com",
        "www.youtube.com",
        "m.youtube.com",
        "music.youtube.com",
        "youtube-nocookie.com",
        "www.youtube-nocookie.com"
    ]

    private static let shortHosts: Set<String> = [
        "youtu.be",
        "www.youtu.be"
    ]

    private static let supportedPathKinds: Set<String> = [
        "shorts",
        "live",
        "embed",
        "v"
    ]

    private static let maxInputLength = 16_384

    /// Validates an exact 11-character YouTube video identifier (`[A-Za-z0-9_-]{11}`).
    public static func isValidVideoID(_ raw: String) -> Bool {
        guard raw.utf8.count == 11 else { return false }
        for byte in raw.utf8 {
            let isUpper = byte >= 65 && byte <= 90
            let isLower = byte >= 97 && byte <= 122
            let isDigit = byte >= 48 && byte <= 57
            let isSymbol = byte == 45 || byte == 95 // '-' or '_'
            if !(isUpper || isLower || isDigit || isSymbol) {
                return false
            }
        }
        return true
    }

    /// Parses a YouTube `URL` directly.
    public static func parse(url: URL, titleHint: String? = nil) -> YouTubeShareTarget? {
        parse(urlString: url.absoluteString, titleHint: titleHint)
    }

    /// Parses a single URL string (rejecting non-HTTP(S) schemes, lookalike hosts, credentials, and control characters).
    public static func parse(urlString: String, titleHint: String? = nil) -> YouTubeShareTarget? {
        let trimmed = urlString.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              trimmed.utf8.count <= maxInputLength,
              !containsDisallowedControlOrWhitespace(trimmed) else {
            return nil
        }

        guard let components = URLComponents(string: trimmed),
              let scheme = components.scheme?.lowercased(),
              scheme == "https" || scheme == "http",
              components.user == nil,
              components.password == nil,
              let rawHost = components.host,
              !rawHost.isEmpty else {
            return nil
        }

        let normalizedHost = normalizeHost(rawHost)
        let pathSegments = components.path
            .split(separator: "/", omittingEmptySubsequences: true)
            .map(String.init)

        let extractedID: String?
        if shortHosts.contains(normalizedHost) {
            if pathSegments.count == 1 {
                extractedID = pathSegments[0]
            } else {
                extractedID = nil
            }
        } else if standardHosts.contains(normalizedHost) {
            if pathSegments.count == 1 && pathSegments[0].lowercased() == "watch" {
                extractedID = components.queryItems?.first(where: { $0.name == "v" })?.value
            } else if pathSegments.count == 2 && supportedPathKinds.contains(pathSegments[0].lowercased()) {
                extractedID = pathSegments[1]
            } else {
                extractedID = nil
            }
        } else {
            return nil
        }

        guard let videoID = extractedID,
              isValidVideoID(videoID),
              let originalURL = components.url,
              let canonicalURL = URL(string: "https://www.youtube.com/watch?v=\(videoID)") else {
            return nil
        }

        let positionSecs = extractPositionSecs(from: components)
        let cleanTitle = sanitizeTitle(titleHint)

        return YouTubeShareTarget(
            videoID: videoID,
            originalURL: originalURL,
            canonicalURL: canonicalURL,
            positionSecs: positionSecs,
            shareTitle: cleanTitle
        )
    }

    /// Extracts the first valid YouTube URL from arbitrary shared plain text
    /// (for example `"Song Title https://youtu.be/dQw4w9WgXcQ?t=42"`).
    public static func parse(text: String) -> YouTubeShareTarget? {
        let bounded = text.count > maxInputLength ? String(text.prefix(maxInputLength)) : text
        let trimmed = bounded.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }

        // Fast path: the entire text is a single URL.
        if let direct = parse(urlString: trimmed) {
            return direct
        }

        // Scan for embedded http:// or https:// URLs directly on `bounded` with
        // `.caseInsensitive` so Unicode case-folding byte-length changes (e.g. `ẞ` -> `ß`,
        // `İ` -> `i\u{0307}`) can never misalign String.Index offsets or loop infinitely.
        var searchStart = bounded.startIndex
        while searchStart < bounded.endIndex {
            let httpsRange = bounded.range(
                of: "https://",
                options: [.caseInsensitive],
                range: searchStart..<bounded.endIndex
            )
            let httpRange = bounded.range(
                of: "http://",
                options: [.caseInsensitive],
                range: searchStart..<bounded.endIndex
            )
            let nextRange: Range<String.Index>?
            switch (httpsRange, httpRange) {
            case let (a?, b?):
                nextRange = a.lowerBound <= b.lowerBound ? a : b
            case let (a?, nil):
                nextRange = a
            case let (nil, b?):
                nextRange = b
            case (nil, nil):
                nextRange = nil
            }

            guard let matchRange = nextRange else { break }

            // Ensure scheme isn't glued inside another word/scheme like `javascript:https://...`.
            if matchRange.lowerBound > bounded.startIndex {
                let prevIndex = bounded.index(before: matchRange.lowerBound)
                let prevChar = bounded[prevIndex]
                if !isTokenBoundary(prevChar) {
                    searchStart = matchRange.upperBound
                    continue
                }
            }

            let rawEnd = bounded[matchRange.lowerBound...].firstIndex(where: isURLTerminator) ?? bounded.endIndex
            let candidateRange = matchRange.lowerBound..<rawEnd
            let candidate = trimTrailingPunctuation(String(bounded[candidateRange]))

            if !candidate.isEmpty {
                let titleHint = extractTitleHint(from: bounded, removing: candidateRange)
                if let parsed = parse(urlString: candidate, titleHint: titleHint) {
                    return parsed
                }
            }

            searchStart = max(rawEnd, matchRange.upperBound)
        }

        // Fallback: bare schemeless YouTube host token (e.g. `youtu.be/dQw4w9WgXcQ`) when no other scheme is present.
        if !trimmed.contains("://") && !trimmed.contains(where: { $0.isWhitespace }) {
            let lowered = trimmed.lowercased()
            let matchesBareHost = (standardHosts.union(shortHosts)).contains { host in
                lowered.hasPrefix(host + "/")
            }
            if matchesBareHost {
                return parse(urlString: "https://\(trimTrailingPunctuation(trimmed))")
            }
        }

        return nil
    }

    /// Parses YouTube start-time values (`90`, `90s`, `1m30s`, `1h2m3s`, `2h`, `5m`).
    public static func parseTimestamp(_ raw: String) -> UInt64? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !trimmed.isEmpty,
              trimmed.utf8.allSatisfy({ $0 < 128 }) else {
            return nil
        }

        // Plain integer seconds: "90"
        if trimmed.utf8.allSatisfy({ $0 >= 48 && $0 <= 57 }) {
            return UInt64(trimmed)
        }

        // Ordered HMS components: optional `<digits>h`, `<digits>m`, `<digits>s` (with at least one).
        var index = trimmed.startIndex
        var total: UInt64 = 0
        var lastUnitOrder = -1
        var matchedAny = false

        while index < trimmed.endIndex {
            let digitsStart = index
            while index < trimmed.endIndex,
                  let ascii = trimmed[index].asciiValue,
                  ascii >= 48 && ascii <= 57 {
                index = trimmed.index(after: index)
            }
            guard index > digitsStart, index < trimmed.endIndex else {
                return nil
            }
            guard let amount = UInt64(trimmed[digitsStart..<index]) else {
                return nil
            }

            let unit = trimmed[index]
            index = trimmed.index(after: index)

            let multiplier: UInt64
            let unitOrder: Int
            switch unit {
            case "h":
                multiplier = 3600
                unitOrder = 0
            case "m":
                multiplier = 60
                unitOrder = 1
            case "s":
                multiplier = 1
                unitOrder = 2
            default:
                return nil
            }

            guard unitOrder > lastUnitOrder else {
                return nil
            }
            lastUnitOrder = unitOrder
            matchedAny = true

            let (part, mulOverflow) = amount.multipliedReportingOverflow(by: multiplier)
            guard !mulOverflow else { return nil }
            let (nextTotal, addOverflow) = total.addingReportingOverflow(part)
            guard !addOverflow else { return nil }
            total = nextTotal
        }

        return matchedAny ? total : nil
    }

    // MARK: - Internal Helpers

    private static func normalizeHost(_ host: String) -> String {
        var lower = host.lowercased()
        if lower.hasSuffix(".") {
            lower.removeLast()
        }
        return lower
    }

    private static func containsDisallowedControlOrWhitespace(_ value: String) -> Bool {
        for scalar in value.unicodeScalars {
            let v = scalar.value
            if v <= 0x20 || v == 0x7F {
                return true
            }
        }
        return false
    }

    private static func isTokenBoundary(_ ch: Character) -> Bool {
        ch.isWhitespace || "([{\"'<\n\r\t".contains(ch)
    }

    private static func isURLTerminator(_ ch: Character) -> Bool {
        if ch.isWhitespace { return true }
        for scalar in ch.unicodeScalars where scalar.value <= 0x1F || scalar.value == 0x7F {
            return true
        }
        return "<>\"'`".contains(ch)
    }

    private static func trimTrailingPunctuation(_ raw: String) -> String {
        var result = raw
        while let last = result.last, ".,;:!?)]}>\"'".contains(last) {
            result.removeLast()
        }
        return result
    }

    private static func extractPositionSecs(from components: URLComponents) -> UInt64? {
        if let items = components.queryItems {
            for key in ["t", "start"] {
                if let raw = items.first(where: { $0.name.lowercased() == key })?.value,
                   let parsed = parseTimestamp(raw) {
                    return parsed
                }
            }
        }
        if let fragment = components.fragment, !fragment.isEmpty {
            let parts = fragment.split(separator: "&")
            for part in parts {
                let kv = part.split(separator: "=", maxSplits: 1)
                if kv.count == 2 {
                    let key = kv[0].lowercased()
                    if key == "t" || key == "start",
                       let parsed = parseTimestamp(String(kv[1])) {
                        return parsed
                    }
                }
            }
        }
        return nil
    }

    private static func extractTitleHint(from fullText: String, removing urlRange: Range<String.Index>) -> String? {
        let prefix = String(fullText[..<urlRange.lowerBound])
        let suffix = String(fullText[urlRange.upperBound...])
        let combined = prefix.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            ? suffix
            : prefix
        return sanitizeTitle(combined)
    }

    private static func sanitizeTitle(_ raw: String?) -> String? {
        guard let raw else { return nil }
        let scalars = raw.unicodeScalars.map { scalar -> UnicodeScalar in
            if scalar.value < 0x20 || scalar.value == 0x7F {
                return UnicodeScalar(0x20)
            }
            return scalar
        }
        let cleaned = String(String.UnicodeScalarView(scalars))
            .split(whereSeparator: { $0.isWhitespace })
            .joined(separator: " ")
            .trimmingCharacters(in: CharacterSet(charactersIn: " -–—|:\"'"))
        guard !cleaned.isEmpty else { return nil }
        if cleaned.count <= 140 {
            return cleaned
        }
        return String(cleaned.prefix(140)).trimmingCharacters(in: .whitespacesAndNewlines)
    }
}
