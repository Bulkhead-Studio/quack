// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

import SwiftUI
import UIKit

final class QuackAppDelegate: NSObject, UIApplicationDelegate {
    func application(
        _ application: UIApplication,
        didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]? = nil
    ) -> Bool {
        // BGTaskScheduler requires registration before didFinishLaunching returns.
        PhotoKitSyncBridge.registerBackgroundSync()
        EventKitSyncBridge.registerBackgroundSync()
        return true
    }
}

@main
struct QuackCompanionApp: App {
    @UIApplicationDelegateAdaptor(QuackAppDelegate.self) private var appDelegate
    @Environment(\.scenePhase) private var scenePhase

    @StateObject private var unitStore = UnitStore()
    @StateObject private var discovery = BonjourDiscovery()

    var body: some Scene {
        WindowGroup {
            Group {
                if let activeUnit = unitStore.activeUnit {
                    CompanionWebView(
                        unitStore: unitStore,
                        discovery: discovery,
                        unit: activeUnit
                    )
                } else {
                    UnitPickerView(
                        unitStore: unitStore,
                        discovery: discovery
                    )
                }
            }
            .preferredColorScheme(.dark)
            .tint(QuackTheme.gold)
            .onOpenURL { url in
                handleIncomingURL(url)
            }
        }
        .onChange(of: scenePhase) { _, newPhase in
            switch newPhase {
            case .active:
                discovery.start()
            case .background:
                discovery.stop()
                if unitStore.savedUnits.contains(where: { !$0.linkedAlbums.isEmpty }) {
                    PhotoKitSyncBridge.scheduleBackgroundSync()
                }
                if unitStore.savedUnits.contains(where: \.calendarSyncEnabled),
                   EventKitSyncBridge.hasFullAccess() {
                    EventKitSyncBridge.scheduleBackgroundSync()
                }
            default:
                break
            }
        }
    }

    private func handleIncomingURL(_ url: URL) {
        guard url.scheme?.lowercased() == "quack" else { return }
        if url.host == "switch-unit" {
            unitStore.clearActiveUnit()
        }
    }
}
