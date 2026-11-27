// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

import Darwin
import Foundation
import Network

@MainActor
final class BonjourDiscovery: ObservableObject {
    @Published private(set) var discoveredUnits: [DiscoveredUnit] = []
    @Published private(set) var isScanning: Bool = false
    @Published private(set) var lastError: String?

    private let browserQueue = DispatchQueue(label: "org.projectquack.companion.bonjour")
    private var browser: NWBrowser?
    private var rawResultsById: [String: RawDiscoveryItem] = [:]
    private var resolvedUnitsById: [String: DiscoveredUnit] = [:]
    private var activeResolutions: [String: EndpointResolver] = [:]

    private struct RawDiscoveryItem {
        let id: String
        let serviceName: String
        let endpoint: NWEndpoint
        let txtValues: [String: String]
    }

    func start() {
        guard browser == nil else { return }

        let parameters = NWParameters.tcp
        parameters.includePeerToPeer = false

        // Passing domain: nil browses the default local Bonjour domain cleanly.
        let descriptor = NWBrowser.Descriptor.bonjourWithTXTRecord(
            type: "_quack._tcp",
            domain: nil
        )
        let newBrowser = NWBrowser(for: descriptor, using: parameters)

        newBrowser.stateUpdateHandler = { [weak self] state in
            Task { @MainActor [weak self] in
                self?.handleBrowserState(state)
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
                self?.applyBrowseSnapshots(snapshots)
            }
        }

        browser = newBrowser
        isScanning = true
        lastError = nil
        newBrowser.start(queue: browserQueue)
    }

    func stop() {
        browser?.cancel()
        browser = nil
        for resolver in activeResolutions.values {
            resolver.cancel()
        }
        activeResolutions.removeAll()
        rawResultsById.removeAll()
        isScanning = false
    }

    func refresh() {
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
                txtHost: updatedTxtHost
            )
            return
        }

        guard activeResolutions[item.id] == nil else { return }

        let resolver = EndpointResolver(endpoint: item.endpoint, queue: browserQueue)
        activeResolutions[item.id] = resolver
        resolver.resolve { [weak self] outcome in
            Task { @MainActor [weak self] in
                guard let self else { return }
                self.activeResolutions.removeValue(forKey: item.id)
                guard let latestItem = self.rawResultsById[item.id] else { return }

                switch outcome {
                case .success(let resolved):
                    let unit = DiscoveredUnit(
                        id: latestItem.id,
                        serviceName: latestItem.serviceName,
                        friendlyName: Self.friendlyName(from: latestItem.txtValues, fallback: latestItem.serviceName),
                        host: resolved.host,
                        port: resolved.port,
                        basePath: latestItem.txtValues["path"] ?? "/",
                        protocolVersion: latestItem.txtValues["v"] ?? "1",
                        txtHost: latestItem.txtValues["host"]
                    )
                    self.resolvedUnitsById[latestItem.id] = unit
                    self.publishSortedUnits()
                case .failure:
                    if let txtHost = latestItem.txtValues["host"], !txtHost.isEmpty {
                        let port = UInt16(latestItem.txtValues["port"] ?? "") ?? 8080
                        let unit = DiscoveredUnit(
                            id: latestItem.id,
                            serviceName: latestItem.serviceName,
                            friendlyName: Self.friendlyName(from: latestItem.txtValues, fallback: latestItem.serviceName),
                            host: txtHost,
                            port: port,
                            basePath: latestItem.txtValues["path"] ?? "/",
                            protocolVersion: latestItem.txtValues["v"] ?? "1",
                            txtHost: txtHost
                        )
                        self.resolvedUnitsById[latestItem.id] = unit
                        self.publishSortedUnits()
                    }
                }
            }
        }
    }

    private func publishSortedUnits() {
        discoveredUnits = resolvedUnitsById.values.sorted {
            $0.friendlyName.localizedCaseInsensitiveCompare($1.friendlyName) == .orderedAscending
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
            case .failed:
                self.finish(with: .failure(EndpointResolutionError.failed))
            case .cancelled:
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
                return String(cString: buffer)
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
