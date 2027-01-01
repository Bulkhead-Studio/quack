// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 Guy Dahan

import Foundation

extension Data.WritingOptions {
    static var privateSoundFile: Self {
        #if os(iOS)
        [.atomic, .completeFileProtection]
        #else
        .atomic
        #endif
    }
}

/// Only this app can access previews. Nothing here uses the shared container,
/// the photo library, a device backup, or a household sync bundle.
public actor SoundDraftVault {
    private let root: URL

    public init(directory: URL = URL.applicationSupportDirectory.appending(path: "SoundRequests", directoryHint: .isDirectory)) {
        root = directory
    }

    public func load() throws -> [SoundDraft] {
        guard FileManager.default.fileExists(atPath: root.path) else { return [] }
        let files = try FileManager.default.contentsOfDirectory(at: root, includingPropertiesForKeys: nil)
        return try files.filter { $0.pathExtension == "json" }.map {
            let draft = try JSONDecoder().decode(SoundDraft.self, from: Data(contentsOf: $0))
            guard $0.lastPathComponent == draft.id + ".json", UUID(uuidString: draft.id) != nil
            else { throw CocoaError(.fileReadCorruptFile) }
            return draft
        }
    }

    public func save(_ draft: SoundDraft) throws {
        guard UUID(uuidString: draft.id) != nil else { throw CocoaError(.fileWriteInvalidFileName) }
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true,
                                                attributes: [.posixPermissions: 0o700])
        var resources = URLResourceValues()
        resources.isExcludedFromBackup = true
        var folder = root
        try folder.setResourceValues(resources)
        let file = root.appendingPathComponent(draft.id + ".json")
        try JSONEncoder().encode(draft).write(to: file, options: .privateSoundFile)
    }

    public func remove(id: String) throws {
        guard UUID(uuidString: id) != nil else { throw CocoaError(.fileWriteInvalidFileName) }
        let path = root.appendingPathComponent(id + ".json")
        if FileManager.default.fileExists(atPath: path.path) { try FileManager.default.removeItem(at: path) }
    }
}
