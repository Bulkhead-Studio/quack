// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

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

enum QuackRootTab: String, CaseIterable, Hashable {
    case home
    case talk
    case settings
}

@main
struct QuackCompanionApp: App {
    @UIApplicationDelegateAdaptor(QuackAppDelegate.self) private var appDelegate
    @Environment(\.scenePhase) private var scenePhase
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    @State private var coordinator: FlockCoordinator
    @State private var voiceController: QuackVoiceController
    @State private var selectedTab: QuackRootTab
    @State private var workspaceTabOverride: DisplayWorkspaceTab?
    @State private var showLicensesSheet = false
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
            _voiceController = State(initialValue: QuackVoiceController(isDemoMode: true))
            let initialTab: QuackRootTab = switch config.screen {
            case "voice": .talk
            case "settings": .settings
            default: .home
            }
            _selectedTab = State(initialValue: initialTab)
            _showLicensesSheet = State(initialValue: config.screen == "licenses")
        } else {
            _coordinator = State(initialValue: FlockCoordinator())
            _voiceController = State(initialValue: QuackVoiceController(isDemoMode: false))
            _selectedTab = State(initialValue: .home)
        }
    }

    var body: some Scene {
        WindowGroup {
            RootAppView(
                coordinator: coordinator,
                voiceController: voiceController,
                selectedTab: $selectedTab,
                demoConfig: demoConfig,
                workspaceTabOverride: $workspaceTabOverride,
                onSyncHome: {
                    voiceController.updateFlockContext(from: coordinator)
                    Task { await voiceController.syncFromHomeIfPaired() }
                },
                onOpenDisplayAccounts: { unit in
                    coordinator.unitStore.activeUnitId = unit.id
                    workspaceTabOverride = .accounts
                    selectedTab = .home
                },
                onOpenLicenses: { showLicensesSheet = true },
                onToggleDemoMode: toggleDemoMode
            )
            .environment(\.quackPalette, activePalette)
            .environment(\.quackStill, activePalette.id == .night || reduceMotion)
            .preferredColorScheme(activePalette.id.isLight ? .light : .dark)
            .tint(activePalette.id.isLight ? activePalette.panelAccent.color : activePalette.butter.color)
            .onOpenURL { url in
                handleIncomingURL(url)
            }
            .onChange(of: QuackVoiceLaunchBridge.shared.pending?.id, initial: true) {
                guard let request = QuackVoiceLaunchBridge.shared.take() else { return }
                openVoice(trigger: request.trigger, prompt: request.prompt)
            }
            .onChange(of: selectedTab, initial: true) { _, tab in
                if tab == .talk {
                    voiceController.updateFlockContext(from: coordinator)
                    Task {
                        await voiceController.syncFromHomeIfPaired()
                        if demoConfig.enabled && demoConfig.screen == "voice" && voiceController.phase == .idle {
                            await voiceController.startTurn(trigger: "tap")
                        }
                    }
                }
            }
            .sheet(isPresented: $showLicensesSheet) {
                OpenSourceLicensesView()
                    .environment(\.quackPalette, activePalette)
                    .environment(\.quackStill, activePalette.id == .night || reduceMotion)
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
                Task {
                    await coordinator.refreshFlock()
                    voiceController.updateFlockContext(from: coordinator)
                    await voiceController.syncFromHomeIfPaired()
                }
            case .background:
                // Keep active user-started voice turns alive for AirPods / Dynamic Island continuity;
                // stop camera vision (iOS pauses capture in background) and drop to 0% idle if not active.
                voiceController.stopCameraVision()
                if !voiceController.phase.isActive {
                    voiceController.stop()
                }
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
        voiceController.stop()
        if enable {
            coordinator.stopConnectivity()
            workspaceTabOverride = nil
            coordinator = FlockCoordinator.makeDemo()
            voiceController = QuackVoiceController(isDemoMode: true)
        } else {
            workspaceTabOverride = nil
            let live = FlockCoordinator()
            live.startConnectivity()
            coordinator = live
            voiceController = QuackVoiceController(isDemoMode: false)
        }
    }

    private func openVoice(trigger: String, prompt: String? = nil) {
        voiceController.updateFlockContext(from: coordinator)
        selectedTab = .talk
        guard voiceController.hasAPIKey else { return }
        if voiceController.phase.isActive {
            if let prompt { Task { await voiceController.sendText(prompt) } }
        } else {
            Task { await voiceController.startTurn(trigger: trigger, initialText: prompt) }
        }
    }

    private func handleIncomingURL(_ url: URL) {
        guard url.scheme?.lowercased() == "quack" else { return }
        switch url.host?.lowercased() {
        case "voice":
            let comps = URLComponents(url: url, resolvingAgainstBaseURL: false)
            let trigger = comps?.queryItems?.first(where: { $0.name == "trigger" })?.value ?? "deeplink"
            let prompt = comps?.queryItems?.first(where: { $0.name == "q" || $0.name == "prompt" })?.value
            openVoice(trigger: trigger, prompt: prompt)
        case "voice-stop":
            voiceController.stop()
        case "licenses":
            showLicensesSheet = true
        case "switch-unit":
            coordinator.unitStore.clearActiveUnit()
            selectedTab = .home
        case "pair":
            selectedTab = .home
            Task { await coordinator.handlePairingDeepLink(url) }
        case "demo":
            let screen = url.path.trimmingCharacters(in: CharacterSet(charactersIn: "/")).lowercased()
            let comps = URLComponents(url: url, resolvingAgainstBaseURL: false)
            let paletteParam = comps?.queryItems?.first(where: { $0.name == "palette" })?.value?.lowercased()
            let palette = paletteParam.flatMap(QuackPaletteID.init(rawValue:))
            coordinator.stopConnectivity()
            let demo = FlockCoordinator.makeDemo(palette: palette)
            voiceController = QuackVoiceController(isDemoMode: true)
            switch screen {
            case "voice":
                demo.unitStore.activeUnitId = nil
                workspaceTabOverride = nil
                selectedTab = .talk
            case "settings":
                demo.unitStore.activeUnitId = nil
                workspaceTabOverride = nil
                selectedTab = .settings
            case "licenses":
                demo.unitStore.activeUnitId = nil
                workspaceTabOverride = nil
                selectedTab = .home
                showLicensesSheet = true
            case "display":
                demo.unitStore.activeUnitId = DemoFlockData.kitchenUnitId
                workspaceTabOverride = .display
                selectedTab = .home
            case "photos":
                demo.unitStore.activeUnitId = DemoFlockData.kitchenUnitId
                workspaceTabOverride = .photos
                selectedTab = .home
            case "accounts":
                demo.unitStore.activeUnitId = DemoFlockData.kitchenUnitId
                workspaceTabOverride = .accounts
                selectedTab = .home
            case "history":
                demo.unitStore.activeUnitId = DemoFlockData.kitchenUnitId
                workspaceTabOverride = .history
                selectedTab = .home
            default:
                demo.unitStore.activeUnitId = nil
                workspaceTabOverride = nil
                selectedTab = .home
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
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill

    @Bindable var coordinator: FlockCoordinator
    @Bindable var voiceController: QuackVoiceController
    @Binding var selectedTab: QuackRootTab
    let demoConfig: DemoLaunchConfig
    @Binding var workspaceTabOverride: DisplayWorkspaceTab?
    let onSyncHome: () -> Void
    let onOpenDisplayAccounts: (SavedUnit) -> Void
    let onOpenLicenses: () -> Void
    let onToggleDemoMode: (Bool) -> Void

    private var activeUnitBinding: Binding<SavedUnit?> {
        Binding(
            get: { coordinator.unitStore.activeUnit },
            set: { newValue in
                if let newValue {
                    coordinator.unitStore.activeUnitId = newValue.id
                } else {
                    coordinator.clearMessages()
                    coordinator.unitStore.clearActiveUnit()
                    workspaceTabOverride = nil
                }
            }
        )
    }

    var body: some View {
        TabView(selection: $selectedTab) {
            NavigationStack {
                FlockHomeView(
                    coordinator: coordinator,
                    autoPresentDemoPairing: demoConfig.enabled && demoConfig.screen == "pairing",
                    onToggleDemoMode: onToggleDemoMode
                )
                .navigationDestination(item: activeUnitBinding) { unit in
                    DisplayWorkspaceView(
                        coordinator: coordinator,
                        unit: unit,
                        initialTab: workspaceTabOverride ?? initialWorkspaceTab
                    )
                    .id("\(unit.id)-\(workspaceTabOverride?.rawValue ?? "default")")
                }
            }
            .tag(QuackRootTab.home)
            .tabItem {
                Label("Home", systemImage: "house.fill")
            }

            QuackVoiceView(
                voice: voiceController,
                showsDismissButton: false,
                onSyncHome: onSyncHome,
                onOpenLicenses: onOpenLicenses
            )
            .task {
                voiceController.updateFlockContext(from: coordinator)
                await voiceController.syncFromHomeIfPaired()
            }
            .tag(QuackRootTab.talk)
            .tabItem {
                Label("Talk", systemImage: "waveform")
            }

            NavigationStack {
                QuackSettingsView(
                    coordinator: coordinator,
                    voice: voiceController,
                    onSyncHome: onSyncHome,
                    onOpenDisplayAccounts: onOpenDisplayAccounts,
                    onToggleDemoMode: onToggleDemoMode
                )
            }
            .tag(QuackRootTab.settings)
            .tabItem {
                Label("Settings", systemImage: "gearshape.fill")
            }
        }
        .tint(palette.id.isLight ? palette.panelAccent.color : palette.butter.color)
        .modifier(QuackTabBarMinimizeModifier())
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

private struct QuackTabBarMinimizeModifier: ViewModifier {
    func body(content: Content) -> some View {
        if #available(iOS 26.0, *) {
            content.tabBarMinimizeBehavior(.onScrollDown)
        } else {
            content
        }
    }
}
