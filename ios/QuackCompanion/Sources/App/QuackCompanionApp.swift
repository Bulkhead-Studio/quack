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
        QuackVoiceActivityManager.clearOrphanedActivities()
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

/// Unified route resolution shared by `--demo-screen` launch flags and `quack://demo/<screen>` URLs.
struct DemoScreenRoute: Equatable {
    let rootTab: QuackRootTab
    let activeUnitId: String?
    let workspaceTab: DisplayWorkspaceTab?
    let showLicenses: Bool

    static func resolve(_ rawScreen: String) -> DemoScreenRoute {
        switch rawScreen.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "voice":
            DemoScreenRoute(rootTab: .talk, activeUnitId: nil, workspaceTab: nil, showLicenses: false)
        case "settings", "accounts":
            DemoScreenRoute(rootTab: .settings, activeUnitId: nil, workspaceTab: nil, showLicenses: false)
        case "licenses":
            DemoScreenRoute(rootTab: .home, activeUnitId: nil, workspaceTab: nil, showLicenses: true)
        case "display", "controls":
            DemoScreenRoute(rootTab: .home, activeUnitId: DemoFlockData.kitchenUnitId, workspaceTab: .controls, showLicenses: false)
        case "photos", "look":
            DemoScreenRoute(rootTab: .home, activeUnitId: DemoFlockData.kitchenUnitId, workspaceTab: .look, showLicenses: false)
        case "history", "activity":
            DemoScreenRoute(rootTab: .home, activeUnitId: DemoFlockData.kitchenUnitId, workspaceTab: .activity, showLicenses: false)
        case "media", "youtube":
            DemoScreenRoute(rootTab: .home, activeUnitId: DemoFlockData.kitchenUnitId, workspaceTab: .media, showLicenses: false)
        case "room-voice", "room_voice":
            DemoScreenRoute(rootTab: .home, activeUnitId: DemoFlockData.kitchenUnitId, workspaceTab: .roomVoice, showLicenses: false)
        default:
            DemoScreenRoute(rootTab: .home, activeUnitId: nil, workspaceTab: nil, showLicenses: false)
        }
    }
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
    @State private var workspaceRouteToken: Int = 0
    @State private var showLicensesSheet = false
    #if DEBUG
    @State private var repairLaunch: Task<Void, Never>?
    @State private var repairFinished = false
    @State private var showHome = false
    #endif
    private let demoConfig: DemoLaunchConfig

    init() {
        let config = DemoLaunchConfig.parse()
        self.demoConfig = config
        if config.enabled {
            let route = DemoScreenRoute.resolve(config.screen)
            let demo = FlockCoordinator.makeDemo(palette: config.palette)
            demo.unitStore.activeUnitId = route.activeUnitId
            _coordinator = State(initialValue: demo)
            _voiceController = State(initialValue: QuackVoiceController(isDemoMode: true))
            _selectedTab = State(initialValue: route.rootTab)
            _workspaceTabOverride = State(initialValue: route.workspaceTab)
            _showLicensesSheet = State(initialValue: route.showLicenses)
        } else {
            let live = FlockCoordinator()
            _coordinator = State(initialValue: live)
            _voiceController = State(initialValue: QuackVoiceController(memberDeviceName: live.unitStore.memberDeviceName))
            _selectedTab = State(initialValue: .home)
        }
    }

    var body: some Scene {
        WindowGroup {
            #if DEBUG
            if let launch = PhotoRepairLaunch.requested, !showHome, !coordinator.isDemoMode {
                VStack(spacing: 16) {
                    if repairFinished {
                        Text("Album check finished")
                        Button("Open Quack") { showHome = true }
                    } else {
                        ProgressView("Verifying iPhone albums…")
                        Button("Cancel") { repairLaunch?.cancel() }
                    }
                }
                .onChange(of: scenePhase, initial: true) { _, phase in
                    if phase == .active, repairLaunch == nil {
                        repairLaunch = Task {
                            await PhotoRepairActivity.keepingAwake {
                                await launch.run(on: coordinator)
                            }
                            repairFinished = true
                        }
                    } else if phase == .background {
                        repairLaunch?.cancel()
                    }
                }
            } else {
                appContent
            }
            #else
            appContent
            #endif
        }
        .onChange(of: scenePhase) { _, newPhase in
            guard !coordinator.isDemoMode else { return }
            #if DEBUG
            if PhotoRepairLaunch.requested != nil && !showHome { return }
            #endif
            switch newPhase {
            case .active:
                voiceController.ensureLiveActivityOnForeground()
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

    private var appContent: some View {
        RootAppView(
            coordinator: coordinator,
            voiceController: voiceController,
            selectedTab: $selectedTab,
            demoConfig: demoConfig,
            workspaceTabOverride: $workspaceTabOverride,
            workspaceRouteToken: workspaceRouteToken,
            onSyncHome: {
                voiceController.updateFlockContext(from: coordinator)
                Task { await voiceController.syncFromHomeIfPaired() }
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

    private var activePalette: QuackPaletteTokens {
        if let active = coordinator.unitStore.activeUnit {
            return QuackTokens.palette(coordinator.effectivePalette(for: active))
        }
        return QuackTokens.palette(coordinator.activeHome.defaults.palette)
    }

    private func toggleDemoMode(_ enable: Bool) {
        voiceController.stop()
        if enable {
            coordinator.stopConnectivity()
            workspaceTabOverride = nil
            workspaceRouteToken &+= 1
            coordinator = FlockCoordinator.makeDemo()
            voiceController = QuackVoiceController(isDemoMode: true)
        } else {
            workspaceTabOverride = nil
            workspaceRouteToken &+= 1
            let live = FlockCoordinator()
            live.startConnectivity()
            coordinator = live
            voiceController = QuackVoiceController(memberDeviceName: live.unitStore.memberDeviceName)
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
            let route = DemoScreenRoute.resolve(screen)
            coordinator.stopConnectivity()
            let demo = FlockCoordinator.makeDemo(palette: palette)
            demo.unitStore.activeUnitId = route.activeUnitId
            voiceController = QuackVoiceController(isDemoMode: true)
            workspaceTabOverride = route.workspaceTab
            workspaceRouteToken &+= 1
            selectedTab = route.rootTab
            showLicensesSheet = route.showLicenses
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
    let workspaceRouteToken: Int
    let onSyncHome: () -> Void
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
                        initialTab: workspaceTabOverride ?? .controls,
                        routeToken: workspaceRouteToken
                    )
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
