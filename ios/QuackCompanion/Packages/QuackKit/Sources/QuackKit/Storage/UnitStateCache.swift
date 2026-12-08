// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation

/// Lightweight atomic stale-while-revalidate disk cache in `Library/Caches`
/// so cold launches paint Kitchen / Living Room controls in <50 ms before HTTP responds.
public actor UnitStateDiskCache {
    public static let shared = UnitStateDiskCache()

    private let directory: URL
    private let encoder = JSONEncoder()
    private let decoder = JSONDecoder()

    public init(directory: URL? = nil) {
        if let directory {
            self.directory = directory
        } else {
            let caches = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first
                ?? FileManager.default.temporaryDirectory
            self.directory = caches.appendingPathComponent("org.projectquack.companion.state-cache", isDirectory: true)
        }
    }

    public func loadAllStates() -> [String: CompanionStateResponse] {
        let url = directory.appendingPathComponent("states.json")
        guard let data = try? Data(contentsOf: url),
              let decoded = try? decoder.decode([String: CompanionStateResponse].self, from: data) else {
            return [:]
        }
        return decoded
    }

    public func saveStates(_ states: [String: CompanionStateResponse]) {
        try? FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        guard let data = try? encoder.encode(states) else { return }
        let url = directory.appendingPathComponent("states.json")
        try? data.write(to: url, options: [.atomic])
    }

    public func loadThumbnail(for unitId: String) -> Data? {
        let url = thumbnailURL(for: unitId)
        return try? Data(contentsOf: url)
    }

    public func saveThumbnail(_ jpegData: Data, for unitId: String) {
        try? FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        let url = thumbnailURL(for: unitId)
        try? jpegData.write(to: url, options: [.atomic])
    }

    public func clear(for unitId: String) {
        try? FileManager.default.removeItem(at: thumbnailURL(for: unitId))
    }

    private func thumbnailURL(for unitId: String) -> URL {
        let safe = unitId.unicodeScalars.map { CharacterSet.alphanumerics.contains($0) ? Character($0) : "_" }
        return directory.appendingPathComponent("thumb-\(String(safe)).jpg")
    }
}
