// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation

/// Gates the phone’s audio session on exclusive turn ownership. A cancelled start can
/// return from a LAN request after a new turn has begun. Only release the original ID.
@MainActor
public final class VoiceTurnAdmission {
    private enum State: Equatable {
        case idle
        case requesting(UUID)
        case active(UInt64)
    }

    private var state: State = .idle
    public var isBusy: Bool { state != .idle }
    public func owns(_ turnID: UInt64) -> Bool { state == .active(turnID) }
    public init() {}

    @discardableResult
    public func start(
        authorize: () async throws -> Void,
        claim: (UUID) async throws -> UInt64?,
        open: (UInt64) throws -> Void,
        release: (UInt64) -> Void
    ) async throws -> Bool {
        guard !isBusy else { return false }
        let requestID = UUID()
        state = .requesting(requestID)
        defer {
            if state == .requesting(requestID) { state = .idle }
        }

        let turnID: UInt64
        do {
            try await authorize()
            guard state == .requesting(requestID), let id = try await claim(requestID) else { return false }
            turnID = id
        } catch {
            guard state == .requesting(requestID) else { return false }
            throw error
        }
        guard state == .requesting(requestID) else {
            release(turnID)
            return false
        }

        state = .active(turnID)
        do {
            try open(turnID)
            return true
        } catch {
            state = .idle
            release(turnID)
            throw error
        }
    }

    /// Zero identifies a pending claim in the engine. Idle has nothing to cancel.
    @discardableResult
    public func cancel() -> UInt64? {
        defer { state = .idle }
        switch state {
        case .idle: return nil
        case .requesting: return 0
        case .active(let id): return id
        }
    }
}
