// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan
// SPDX-FileCopyrightText: 2026 Andrea Mattera

import Darwin
import Foundation
import Network
import Observation

/// Zero-config Bonjour (`_quack._tcp`) flock detector using Apple's `Network.framework`.
/// Automatically resolves IPv4/IPv6 LAN addresses and probes public `GET /api/info`
/// so newly powered-on Quack displays appear immediately with name and firmware version.
@MainActor
@Observable
public final class BonjourFlockDiscovery {
    public private(set) var discoveredUnits: [DiscoveredUnit] = []
    public private(set) var isScanning: Bool = false
    public private(set) var lastError: String?

    private let apiClient: any QuackAPIClientProtocol
    private let browserQueue = DispatchQueue(label: "org.projectquack.companion.bonjour")
    private var browser: NWBrowser?
    private var rawResultsById: [String: RawDiscoveryItem] = [:]
    private var resolvedUnitsById: [String: DiscoveredUnit] = [:]
    private var activeResolutions: [String: EndpointResolver] = [:]
    private var resolutionGenerations: [String: UInt64] = [:]
    private var nextResolutionGeneration: UInt64 = 0
    private var activeProbes: [String: Task<Void, Never>] = [:]
    private var probeGenerations: [String: UInt64] = [:]
    private var nextProbeGeneration: UInt64 = 0
    private var browserGeneration: UInt64 = 0

    private struct RawDiscoveryItem {
        let id: String
        let serviceName: String
        let endpoint: NWEndpoint
        let txtValues: [String: String]
    }

    public init(apiClient: any QuackAPIClientProtocol = QuackAPIClient.shared) {
        self.apiClient = apiClient
    }

    public func injectDemoUnits(_ units: [DiscoveredUnit]) {
        stop()
        resolvedUnitsById = Dictionary(uniqueKeysWithValues: units.map { ($0.id, $0) })
        publishSortedUnits()
        isScanning = true
    }

    public func start() {
        guard browser == nil else { return }

        let parameters = NWParameters.tcp
        parameters.includePeerToPeer = false

        // Passing domain: nil browses the default local Bonjour domain cleanly.
        let descriptor = NWBrowser.Descriptor.bonjourWithTXTRecord(
            type: "_quack._tcp",
            domain: nil
        )
        let newBrowser = NWBrowser(for: descriptor, using: parameters)
        browserGeneration &+= 1
        let myBrowserGen = browserGeneration

        newBrowser.stateUpdateHandler = { [weak self] state in
            Task { @MainActor [weak self] in
                guard let self, self.browserGeneration == myBrowserGen else { return }
                self.handleBrowserState(state)
            }
        }

        newBrowser.browseResultsChangedHandler = { [weak self] results, _ in
            let snapshots = results.compactMap { result -> RawDiscoverySnapshot? in
                guard case let .service(name, _, _, _) = result.endpoint else {
                    return nil
                }
                var txt: [String: String] = [:]
                if case let .bonjour(record) = result.metadata {
                    txt = record.dictionary
                }
                return RawDiscoverySnapshot(
                    id: name,
                    serviceName: name,
                    endpoint: result.endpoint,
                    txtValues: txt
                )
            }
            Task { @MainActor [weak self] in
                guard let self, self.browserGeneration == myBrowserGen else { return }
                self.applyBrowseSnapshots(snapshots)
            }
        }

        browser = newBrowser
        isScanning = true
        lastError = nil
        newBrowser.start(queue: browserQueue)
    }

    public func stop() {
        browserGeneration &+= 1
        browser?.cancel()
        browser = nil
        for resolver in activeResolutions.values {
            resolver.cancel()
        }
        activeResolutions.removeAll()
        resolutionGenerations.removeAll()
        for probe in activeProbes.values {
            probe.cancel()
        }
        activeProbes.removeAll()
        probeGenerations.removeAll()
        rawResultsById.removeAll()
        isScanning = false
    }

    public func refresh() {
        stop()
        resolvedUnitsById.removeAll()
        discoveredUnits = []
        start()
    }

    private func handleBrowserState(_ state: NWBrowser.State) {
        switch state {
        case .ready:
            isScanning = true
            lastError = nil
        case .failed(let error):
            isScanning = false
            lastError = error.localizedDescription
        case .waiting(let error):
            lastError = error.localizedDescription
        case .cancelled:
            isScanning = false
        default:
            break
        }
    }

    private func applyBrowseSnapshots(_ snapshots: [RawDiscoverySnapshot]) {
        let currentIds = Set(snapshots.map(\.id))

        for staleId in rawResultsById.keys where !currentIds.contains(staleId) {
            rawResultsById.removeValue(forKey: staleId)
            resolvedUnitsById.removeValue(forKey: staleId)
            activeResolutions.removeValue(forKey: staleId)?.cancel()
            resolutionGenerations.removeValue(forKey: staleId)
            activeProbes.removeValue(forKey: staleId)?.cancel()
            probeGenerations.removeValue(forKey: staleId)
        }

        for snapshot in snapshots {
            let item = RawDiscoveryItem(
                id: snapshot.id,
                serviceName: snapshot.serviceName,
                endpoint: snapshot.endpoint,
                txtValues: snapshot.txtValues
            )
            rawResultsById[snapshot.id] = item
            resolveEndpointIfNeeded(item)
        }

        publishSortedUnits()
    }

    private func resolveEndpointIfNeeded(_ item: RawDiscoveryItem) {
        if let existing = resolvedUnitsById[item.id] {
            let updatedName = Self.friendlyName(from: item.txtValues, fallback: item.serviceName)
            let updatedPath = item.txtValues["path"] ?? existing.basePath
            let updatedVersion = item.txtValues["v"] ?? existing.protocolVersion
            let updatedTxtHost = item.txtValues["host"] ?? existing.txtHost
            resolvedUnitsById[item.id] = DiscoveredUnit(
                id: existing.id,
                serviceName: existing.serviceName,
                friendlyName: updatedName,
                host: existing.host,
                port: existing.port,
                basePath: updatedPath,
                protocolVersion: updatedVersion,
                txtHost: updatedTxtHost,
                probedInfo: existing.probedInfo
            )
            if existing.probedInfo == nil {
                probeInfoIfNeeded(for: resolvedUnitsById[item.id]!)
            }
            return
        }

        guard activeResolutions[item.id] == nil else { return }

        let resolver = EndpointResolver(endpoint: item.endpoint, queue: browserQueue)
        nextResolutionGeneration &+= 1
        let myResGen = nextResolutionGeneration
        let myBrowserGen = browserGeneration
        activeResolutions[item.id] = resolver
        resolutionGenerations[item.id] = myResGen
        resolver.resolve { [weak self] outcome in
            Task { @MainActor [weak self] in
                guard let self,
                      self.browserGeneration == myBrowserGen,
                      self.resolutionGenerations[item.id] == myResGen else {
                    return
                }
                self.activeResolutions.removeValue(forKey: item.id)
                self.resolutionGenerations.removeValue(forKey: item.id)
                guard let latestItem = self.rawResultsById[item.id] else { return }

                let resolvedUnit: DiscoveredUnit?
                switch outcome {
                case .success(let resolved):
                    resolvedUnit = DiscoveredUnit(
                        id: latestItem.id,
                        serviceName: latestItem.serviceName,
                        friendlyName: Self.friendlyName(from: latestItem.txtValues, fallback: latestItem.serviceName),
                        host: resolved.host,
                        port: resolved.port,
                        basePath: latestItem.txtValues["path"] ?? "/",
                        protocolVersion: latestItem.txtValues["v"] ?? "1",
                        txtHost: latestItem.txtValues["host"]
                    )
                case .failure:
                    if let txtHost = latestItem.txtValues["host"], !txtHost.isEmpty {
                        let port = UInt16(latestItem.txtValues["port"] ?? "") ?? 8080
                        resolvedUnit = DiscoveredUnit(
                            id: latestItem.id,
                            serviceName: latestItem.serviceName,
                            friendlyName: Self.friendlyName(from: latestItem.txtValues, fallback: latestItem.serviceName),
                            host: txtHost,
                            port: port,
                            basePath: latestItem.txtValues["path"] ?? "/",
                            protocolVersion: latestItem.txtValues["v"] ?? "1",
                            txtHost: txtHost
                        )
                    } else {
                        resolvedUnit = nil
                    }
                }

                if let resolvedUnit {
                    self.resolvedUnitsById[latestItem.id] = resolvedUnit
                    self.publishSortedUnits()
                    self.probeInfoIfNeeded(for: resolvedUnit)
                }
            }
        }
    }

    private func probeInfoIfNeeded(for unit: DiscoveredUnit) {
        guard activeProbes[unit.id] == nil, let baseURL = unit.baseURL else { return }
        let client = apiClient
        let unitKey = unit.id
        nextProbeGeneration &+= 1
        let myGen = nextProbeGeneration
        probeGenerations[unitKey] = myGen

        activeProbes[unitKey] = Task { [weak self] in
            defer {
                Task { @MainActor [weak self] in
                    guard let self, self.probeGenerations[unitKey] == myGen else { return }
                    self.activeProbes.removeValue(forKey: unitKey)
                }
            }
            guard !Task.isCancelled,
                  let info = try? await client.fetchInfo(baseURL: baseURL, bearerToken: nil),
                  !Task.isCancelled else {
                return
            }
            await MainActor.run { [weak self] in
                guard let self,
                      self.probeGenerations[unitKey] == myGen,
                      var current = self.resolvedUnitsById[unitKey],
                      current.baseURL == baseURL else {
                    return
                }
                current.probedInfo = info
                self.resolvedUnitsById[unitKey] = current
                self.publishSortedUnits()
            }
        }
    }

    private func publishSortedUnits() {
        discoveredUnits = resolvedUnitsById.values.sorted {
            $0.displayName.localizedCaseInsensitiveCompare($1.displayName) == .orderedAscending
        }
    }

    private static func friendlyName(from txt: [String: String], fallback: String) -> String {
        if let name = txt["name"]?.trimmingCharacters(in: .whitespacesAndNewlines), !name.isEmpty {
            return name
        }
        return fallback
    }
}

private struct RawDiscoverySnapshot: @unchecked Sendable {
    let id: String
    let serviceName: String
    let endpoint: NWEndpoint
    let txtValues: [String: String]
}

private struct ResolvedAddress: Sendable {
    let host: String
    let port: UInt16
}

private enum EndpointResolutionError: Error {
    case failed
    case timedOut
    case missingEndpoint
}

private final class EndpointResolver: @unchecked Sendable {
    private let connection: NWConnection
    private let queue: DispatchQueue
    private let lock = NSLock()
    private var finished = false
    private var timeoutWorkItem: DispatchWorkItem?
    private var completion: (@Sendable (Result<ResolvedAddress, Error>) -> Void)?

    init(endpoint: NWEndpoint, queue: DispatchQueue) {
        let parameters = NWParameters.tcp
        if let ipOptions = parameters.defaultProtocolStack.internetProtocol as? NWProtocolIP.Options {
            ipOptions.version = .v4
        }
        self.connection = NWConnection(to: endpoint, using: parameters)
        self.queue = queue
    }

    func resolve(completion: @escaping @Sendable (Result<ResolvedAddress, Error>) -> Void) {
        lock.lock()
        self.completion = completion
        lock.unlock()

        let workItem = DispatchWorkItem { [weak self] in
            self?.finish(with: .failure(EndpointResolutionError.timedOut))
        }
        timeoutWorkItem = workItem
        queue.asyncAfter(deadline: .now() + 4.0, execute: workItem)

        connection.stateUpdateHandler = { [weak self] state in
            guard let self else { return }
            switch state {
            case .ready:
                if case let .hostPort(host, port) = self.connection.currentPath?.remoteEndpoint,
                   let hostString = Self.formatHost(host) {
                    self.finish(with: .success(ResolvedAddress(host: hostString, port: port.rawValue)))
                } else {
                    self.finish(with: .failure(EndpointResolutionError.missingEndpoint))
                }
            case .failed, .cancelled:
                self.finish(with: .failure(EndpointResolutionError.failed))
            default:
                break
            }
        }

        connection.start(queue: queue)
    }

    func cancel() {
        finish(with: .failure(EndpointResolutionError.failed))
    }

    private func finish(with result: Result<ResolvedAddress, Error>) {
        lock.lock()
        guard !finished else {
            lock.unlock()
            return
        }
        finished = true
        let callback = completion
        completion = nil
        let workItem = timeoutWorkItem
        timeoutWorkItem = nil
        lock.unlock()

        workItem?.cancel()
        connection.stateUpdateHandler = nil
        connection.cancel()
        callback?(result)
    }

    private static func formatHost(_ host: NWEndpoint.Host) -> String? {
        switch host {
        case .ipv4(let address):
            return address.rawValue.map { String($0) }.joined(separator: ".")
        case .ipv6(let address):
            let bytes = [UInt8](address.rawValue)
            guard bytes.count == 16 else { return nil }
            var buffer = [CChar](repeating: 0, count: Int(INET6_ADDRSTRLEN))
            let formatted = bytes.withUnsafeBytes { rawBuffer -> String? in
                guard let baseAddress = rawBuffer.baseAddress else { return nil }
                guard inet_ntop(AF_INET6, baseAddress, &buffer, socklen_t(INET6_ADDRSTRLEN)) != nil else {
                    return nil
                }
                let utf8Bytes = buffer.prefix { $0 != 0 }.map { UInt8(bitPattern: $0) }
                return String(decoding: utf8Bytes, as: UTF8.self)
            }
            guard let formatted else { return nil }
            if let interface = address.interface, formatted.hasPrefix("fe80:") {
                return "\(formatted)%\(interface.name)"
            }
            return formatted
        case .name(let hostname, _):
            return hostname
        @unknown default:
            return nil
        }
    }
}
