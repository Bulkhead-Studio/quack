// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan
// SPDX-FileCopyrightText: 2026 Andrea Mattera

import QuackKit
import SwiftUI
import UIKit

final class QuackAppDelegate: NSObject, UIApplicationDelegate {
    func application(
        _ application: UIApplication,
        didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]? = nil
    ) -> Bool {
        PhotoKitSyncBridge.registerBackgroundSync()
        EventKitSyncBridge.registerBackgroundSync()
        return true
    }
}

/// Deterministic launch options for automated iOS Simulator visual QA (`tools/ios-companion.sh sim-screenshots`).
struct DemoLaunchConfig {
    let enabled: Bool
    let screen: String
    let palette: QuackPaletteID?

    static func parse(arguments: [String] = ProcessInfo.processInfo.arguments) -> DemoLaunchConfig {
        let enabled = arguments.contains("--demo-mode")
        var screen = "flock"
        var palette: QuackPaletteID?
        if let idx = arguments.firstIndex(of: "--demo-screen"), idx + 1 < arguments.count {
            screen = arguments[idx + 1].lowercased()
        }
        if let idx = arguments.firstIndex(of: "--demo-palette"), idx + 1 < arguments.count {
            palette = QuackPaletteID(rawValue: arguments[idx + 1].lowercased())
        }
        return DemoLaunchConfig(enabled: enabled, screen: screen, palette: palette)
    }
}

@main
struct QuackCompanionApp: App {
    @UIApplicationDelegateAdaptor(QuackAppDelegate.self) private var appDelegate
    @Environment(\.scenePhase) private var scenePhase
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    @State private var coordinator: FlockCoordinator
    @State private var workspaceTabOverride: DisplayWorkspaceTab?
    private let demoConfig: DemoLaunchConfig

    init() {
        let config = DemoLaunchConfig.parse()
        self.demoConfig = config
        if config.enabled {
            let demo = FlockCoordinator.makeDemo(palette: config.palette)
            if ["display", "photos", "accounts", "history"].contains(config.screen) {
                demo.unitStore.activeUnitId = DemoFlockData.kitchenUnitId
            }
            _coordinator = State(initialValue: demo)
        } else {
            _coordinator = State(initialValue: FlockCoordinator())
        }
    }

    var body: some Scene {
        WindowGroup {
            RootAppView(
                coordinator: coordinator,
                demoConfig: demoConfig,
                workspaceTabOverride: workspaceTabOverride,
                onToggleDemoMode: toggleDemoMode
            )
            .environment(\.quackPalette, activePalette)
            .environment(\.quackStill, activePalette.id == .night || reduceMotion)
            .preferredColorScheme(activePalette.id.isLight ? .light : .dark)
            .tint(activePalette.id.isLight ? activePalette.panelAccent.color : activePalette.butter.color)
            .onOpenURL { url in
                handleIncomingURL(url)
            }
        }
        .onChange(of: scenePhase) { _, newPhase in
            guard !coordinator.isDemoMode else { return }
            switch newPhase {
            case .active:
                let unitIds = coordinator.unitStore.savedUnits.map(\.id)
                if !unitIds.isEmpty {
                    Task.detached(priority: .utility) {
                        KeychainTokenStore.shared.migrateLegacyTokens(for: unitIds)
                    }
                }
                coordinator.startConnectivity()
                Task { await coordinator.refreshFlock() }
            case .background:
                coordinator.stopConnectivity()
                if coordinator.unitStore.savedUnits.contains(where: { !$0.linkedAlbums.isEmpty }) {
                    PhotoKitSyncBridge.scheduleBackgroundSync()
                }
                if coordinator.unitStore.savedUnits.contains(where: { $0.calendarSyncEnabled && !$0.syncedCalendarIds.isEmpty }),
                   EventKitSyncBridge.hasFullAccess() {
                    EventKitSyncBridge.scheduleBackgroundSync()
                }
            default:
                break
            }
        }
    }

    private var activePalette: QuackPaletteTokens {
        if let active = coordinator.unitStore.activeUnit {
            return QuackTokens.palette(coordinator.effectivePalette(for: active))
        }
        return QuackTokens.citrus
    }

    private func toggleDemoMode(_ enable: Bool) {
        if enable {
            coordinator.stopConnectivity()
            workspaceTabOverride = nil
            coordinator = FlockCoordinator.makeDemo()
        } else {
            workspaceTabOverride = nil
            let live = FlockCoordinator()
            live.startConnectivity()
            coordinator = live
        }
    }

    private func handleIncomingURL(_ url: URL) {
        guard url.scheme?.lowercased() == "quack" else { return }
        switch url.host?.lowercased() {
        case "switch-unit":
            coordinator.unitStore.clearActiveUnit()
        case "pair":
            Task { await coordinator.handlePairingDeepLink(url) }
        case "demo":
            let screen = url.path.trimmingCharacters(in: CharacterSet(charactersIn: "/")).lowercased()
            let comps = URLComponents(url: url, resolvingAgainstBaseURL: false)
            let paletteParam = comps?.queryItems?.first(where: { $0.name == "palette" })?.value?.lowercased()
            let palette = paletteParam.flatMap(QuackPaletteID.init(rawValue:))
            coordinator.stopConnectivity()
            let demo = FlockCoordinator.makeDemo(palette: palette)
            switch screen {
            case "display":
                demo.unitStore.activeUnitId = DemoFlockData.kitchenUnitId
                workspaceTabOverride = .display
            case "photos":
                demo.unitStore.activeUnitId = DemoFlockData.kitchenUnitId
                workspaceTabOverride = .photos
            case "accounts":
                demo.unitStore.activeUnitId = DemoFlockData.kitchenUnitId
                workspaceTabOverride = .accounts
            case "history":
                demo.unitStore.activeUnitId = DemoFlockData.kitchenUnitId
                workspaceTabOverride = .history
            default:
                demo.unitStore.activeUnitId = nil
                workspaceTabOverride = nil
            }
            coordinator = demo
        case "live":
            toggleDemoMode(false)
        default:
            break
        }
    }
}

private struct RootAppView: View {
    @Bindable var coordinator: FlockCoordinator
    let demoConfig: DemoLaunchConfig
    let workspaceTabOverride: DisplayWorkspaceTab?
    let onToggleDemoMode: (Bool) -> Void

    var body: some View {
        Group {
            if let activeUnit = coordinator.unitStore.activeUnit {
                DisplayWorkspaceView(
                    coordinator: coordinator,
                    unit: activeUnit,
                    initialTab: workspaceTabOverride ?? initialWorkspaceTab
                )
                .id("\(activeUnit.id)-\(workspaceTabOverride?.rawValue ?? "default")")
            } else {
                FlockHomeView(
                    coordinator: coordinator,
                    autoPresentDemoPairing: demoConfig.enabled && demoConfig.screen == "pairing",
                    onToggleDemoMode: onToggleDemoMode
                )
            }
        }
    }

    private var initialWorkspaceTab: DisplayWorkspaceTab {
        switch demoConfig.screen {
        case "photos": .photos
        case "accounts": .accounts
        case "history": .history
        default: .display
        }
    }
}
