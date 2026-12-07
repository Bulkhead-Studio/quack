// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Darwin
import Foundation
import Network
import Observation

/// Automatic Bonjour (`_home-assistant._tcp`) LAN discovery for Home Assistant servers.
/// Extracts `internal_url` / `base_url` / `location_name` / `version` TXT records directly
/// from Home Assistant's built-in zeroconf service, falling back to endpoint IP resolution.
@MainActor
@Observable
public final class HomeAssistantDiscovery {
    public private(set) var servers: [DiscoveredHomeAssistantServer] = []
    public private(set) var isScanning: Bool = false

    private let browserQueue = DispatchQueue(label: "org.projectquack.companion.ha-bonjour")
    private var browser: NWBrowser?
    private var browserGeneration: UInt64 = 0
    private var activeServiceIds: Set<String> = []
    private var serversById: [String: DiscoveredHomeAssistantServer] = [:]
    private var activeConnections: [String: NWConnection] = [:]
    private var connectionGenerations: [String: UInt64] = [:]
    private var nextConnectionGeneration: UInt64 = 0

    public init() {}

    public func injectDemoServers(_ demo: [DiscoveredHomeAssistantServer]) {
        stop()
        serversById = Dictionary(uniqueKeysWithValues: demo.map { ($0.id, $0) })
        activeServiceIds = Set(demo.map(\.id))
        publishSorted()
        isScanning = true
    }

    public func start() {
        guard browser == nil else { return }

        let parameters = NWParameters.tcp
        parameters.includePeerToPeer = false
        let descriptor = NWBrowser.Descriptor.bonjourWithTXTRecord(
            type: "_home-assistant._tcp",
            domain: nil
        )
        let newBrowser = NWBrowser(for: descriptor, using: parameters)
        browserGeneration &+= 1
        let myGen = browserGeneration

        newBrowser.stateUpdateHandler = { [weak self] state in
            Task { @MainActor [weak self] in
                guard let self, self.browserGeneration == myGen else { return }
                switch state {
                case .ready:
                    self.isScanning = true
                case .failed, .cancelled:
                    self.isScanning = false
                default:
                    break
                }
            }
        }

        newBrowser.browseResultsChangedHandler = { [weak self] results, _ in
            let snapshots = results.compactMap { result -> HABrowseSnapshot? in
                guard case let .service(name, _, _, _) = result.endpoint else { return nil }
                var txt: [String: String] = [:]
                if case let .bonjour(record) = result.metadata {
                    txt = record.dictionary
                }
                return HABrowseSnapshot(id: name, serviceName: name, endpoint: result.endpoint, txt: txt)
            }
            Task { @MainActor [weak self] in
                guard let self, self.browserGeneration == myGen else { return }
                self.apply(snapshots)
            }
        }

        browser = newBrowser
        isScanning = true
        newBrowser.start(queue: browserQueue)
    }

    public func stop() {
        browserGeneration &+= 1
        browser?.cancel()
        browser = nil
        for conn in activeConnections.values {
            conn.cancel()
        }
        activeConnections.removeAll()
        connectionGenerations.removeAll()
        activeServiceIds.removeAll()
        serversById.removeAll()
        servers = []
        isScanning = false
    }

    private func apply(_ snapshots: [HABrowseSnapshot]) {
        let currentIds = Set(snapshots.map(\.id))
        activeServiceIds = currentIds
        for stale in serversById.keys where !currentIds.contains(stale) {
            serversById.removeValue(forKey: stale)
        }
        for stale in activeConnections.keys where !currentIds.contains(stale) {
            activeConnections.removeValue(forKey: stale)?.cancel()
            connectionGenerations.removeValue(forKey: stale)
        }

        for snap in snapshots {
            let displayName = Self.displayName(from: snap.txt, fallback: snap.serviceName)
            let version = snap.txt["version"]?.trimmingCharacters(in: .whitespacesAndNewlines)

            if let candidate = Self.preferredURL(from: snap.txt),
               let normalized = try? OAuthValidator.normalizeHomeAssistantBaseURL(candidate) {
                activeConnections.removeValue(forKey: snap.id)?.cancel()
                connectionGenerations.removeValue(forKey: snap.id)
                serversById[snap.id] = DiscoveredHomeAssistantServer(
                    id: snap.id,
                    name: displayName,
                    url: normalized.absoluteString,
                    version: version?.isEmpty == false ? version : nil,
                    isInternal: normalized.scheme?.lowercased() == "http"
                )
            } else {
                // Always re-resolve when a browse update lacks a usable TXT URL so host/port
                // updates or removed TXT records under the same Bonjour service name never pin
                // a stale address.
                serversById.removeValue(forKey: snap.id)
                activeConnections.removeValue(forKey: snap.id)?.cancel()
                connectionGenerations.removeValue(forKey: snap.id)
                resolveFallbackEndpoint(snap: snap, displayName: displayName, version: version)
            }
        }
        publishSorted()
    }

    private func resolveFallbackEndpoint(snap: HABrowseSnapshot, displayName: String, version: String?) {
        let myGen = browserGeneration
        nextConnectionGeneration &+= 1
        let myConnGen = nextConnectionGeneration
        let conn = NWConnection(to: snap.endpoint, using: .tcp)
        activeConnections[snap.id] = conn
        connectionGenerations[snap.id] = myConnGen
        conn.stateUpdateHandler = { [weak self] state in
            switch state {
            case .ready:
                let resolved = Self.extractHostPort(from: conn.currentPath?.remoteEndpoint)
                conn.cancel()
                Task { @MainActor [weak self] in
                    guard let self,
                          self.browserGeneration == myGen,
                          self.connectionGenerations[snap.id] == myConnGen,
                          self.activeServiceIds.contains(snap.id) else { return }
                    self.activeConnections.removeValue(forKey: snap.id)
                    self.connectionGenerations.removeValue(forKey: snap.id)
                    if let (host, port) = resolved {
                        let bracketed = host.contains(":") ? "[\(host)]" : host
                        let raw = "http://\(bracketed):\(port)"
                        if let normalized = try? OAuthValidator.normalizeHomeAssistantBaseURL(raw) {
                            self.serversById[snap.id] = DiscoveredHomeAssistantServer(
                                id: snap.id,
                                name: displayName,
                                url: normalized.absoluteString,
                                version: version?.isEmpty == false ? version : nil,
                                isInternal: true
                            )
                            self.publishSorted()
                        }
                    }
                }
            case .failed, .cancelled:
                Task { @MainActor [weak self] in
                    guard let self,
                          self.browserGeneration == myGen,
                          self.connectionGenerations[snap.id] == myConnGen else { return }
                    self.activeConnections.removeValue(forKey: snap.id)
                    self.connectionGenerations.removeValue(forKey: snap.id)
                }
            default:
                break
            }
        }
        conn.start(queue: browserQueue)
    }

    private func publishSorted() {
        servers = serversById.values.sorted {
            $0.name.localizedCaseInsensitiveCompare($1.name) == .orderedAscending
        }
    }

    nonisolated public static func displayName(from txt: [String: String], fallback: String) -> String {
        if let loc = txt["location_name"]?.trimmingCharacters(in: .whitespacesAndNewlines), !loc.isEmpty {
            return loc
        }
        let cleaned = fallback.trimmingCharacters(in: .whitespacesAndNewlines)
        return cleaned.isEmpty ? "Home Assistant" : cleaned
    }

    nonisolated public static func preferredURL(from txt: [String: String]) -> String? {
        for key in ["internal_url", "base_url", "external_url"] {
            if let value = txt[key]?.trimmingCharacters(in: .whitespacesAndNewlines), !value.isEmpty {
                return value
            }
        }
        return nil
    }

    nonisolated private static func extractHostPort(from endpoint: NWEndpoint?) -> (String, UInt16)? {
        guard case let .hostPort(host, port) = endpoint else { return nil }
        let portNum = port.rawValue
        guard portNum > 0 else { return nil }
        switch host {
        case .ipv4(let v4):
            let addr = v4.rawValue
            guard addr.count == 4 else { return nil }
            let ip = addr.withUnsafeBytes { ptr -> String in
                var buf = [CChar](repeating: 0, count: Int(INET_ADDRSTRLEN))
                var inAddr = in_addr()
                memcpy(&inAddr, ptr.baseAddress!, 4)
                inet_ntop(AF_INET, &inAddr, &buf, socklen_t(INET_ADDRSTRLEN))
                return String(decoding: buf.prefix { $0 != 0 }.map { UInt8(bitPattern: $0) }, as: UTF8.self)
            }
            return (ip, portNum)
        case .ipv6(let v6):
            let addr = v6.rawValue
            guard addr.count == 16 else { return nil }
            let ip = addr.withUnsafeBytes { ptr -> String in
                var buf = [CChar](repeating: 0, count: Int(INET6_ADDRSTRLEN))
                var in6 = in6_addr()
                memcpy(&in6, ptr.baseAddress!, 16)
                inet_ntop(AF_INET6, &in6, &buf, socklen_t(INET6_ADDRSTRLEN))
                return String(decoding: buf.prefix { $0 != 0 }.map { UInt8(bitPattern: $0) }, as: UTF8.self)
            }
            return (ip, portNum)
        case .name(let name, _):
            return (name, portNum)
        @unknown default:
            return nil
        }
    }
}

private struct HABrowseSnapshot: Sendable {
    let id: String
    let serviceName: String
    let endpoint: NWEndpoint
    let txt: [String: String]
}
