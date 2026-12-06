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
            RootAppView(coordinator: coordinator, demoConfig: demoConfig)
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
                coordinator.discovery.start()
                Task { await coordinator.refreshFlock() }
            case .background:
                coordinator.discovery.stop()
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
        if let override = demoConfig.palette, demoConfig.enabled {
            return QuackTokens.palette(override)
        }
        if let active = coordinator.unitStore.activeUnit {
            return QuackTokens.palette(coordinator.effectivePalette(for: active))
        }
        return QuackTokens.citrus
    }

    private func handleIncomingURL(_ url: URL) {
        guard url.scheme?.lowercased() == "quack" else { return }
        if url.host == "switch-unit" {
            coordinator.unitStore.clearActiveUnit()
        }
    }
}

private struct RootAppView: View {
    @Bindable var coordinator: FlockCoordinator
    let demoConfig: DemoLaunchConfig

    var body: some View {
        Group {
            if let activeUnit = coordinator.unitStore.activeUnit {
                DisplayWorkspaceView(
                    coordinator: coordinator,
                    unit: activeUnit,
                    initialTab: initialWorkspaceTab
                )
            } else {
                FlockHomeView(
                    coordinator: coordinator,
                    autoPresentDemoPairing: demoConfig.enabled && demoConfig.screen == "pairing"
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
