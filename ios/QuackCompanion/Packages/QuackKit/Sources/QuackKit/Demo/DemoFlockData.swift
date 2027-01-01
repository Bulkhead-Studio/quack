// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation

/// Deterministic demo flock dataset using RFC 5737 documentation addresses (`192.0.2.x` / `quack.example`)
/// for SwiftUI Previews and automated iOS Simulator visual verification (`--demo-mode`).
public enum DemoFlockData {
    public static let kitchenUnitId = "unit-kitchen-demo"
    public static let livingRoomUnitId = "unit-living-demo"
    public static let bedroomUnitId = "unit-bedroom-demo"

    public static let homes: [QuackHome] = [
        QuackHome(
            id: QuackHome.defaultHomeId,
            name: "My Home",
            defaults: HomeDefaults(
                palette: .citrus,
                clockFace: .flip,
                screensaverEnabled: true,
                screensaverStyle: "memories",
                screensaverIdleSeconds: 60,
                screensaverSlideSeconds: 18,
                screensaverShowClock: true,
                screensaverShowCaption: true,
                screensaverOnThisDay: true
            )
        ),
        QuackHome(
            id: "home-parents-demo",
            name: "Parents",
            defaults: HomeDefaults(
                palette: .lagoon,
                clockFace: .minimal,
                screensaverEnabled: true,
                screensaverStyle: "memories"
            )
        )
    ]

    public static let discoveredUnits: [DiscoveredUnit] = [
        DiscoveredUnit(
            id: bedroomUnitId,
            serviceName: "Bedroom",
            friendlyName: "Bedroom",
            host: "192.0.2.12",
            port: 8080,
            probedInfo: UnitInfoResponse(
                name: "Bedroom",
                unitId: bedroomUnitId,
                friendlyUrl: "http://bedroom.quack.example:8080",
                version: "0.3.2",
                paired: false,
                role: nil
            )
        ),
        DiscoveredUnit(
            id: kitchenUnitId,
            serviceName: "Kitchen",
            friendlyName: "Kitchen",
            host: "192.0.2.10",
            port: 8080,
            probedInfo: UnitInfoResponse(
                name: "Kitchen",
                unitId: kitchenUnitId,
                friendlyUrl: "http://kitchen.quack.example:8080",
                version: "0.3.2",
                paired: true,
                role: .owner
            )
        ),
        DiscoveredUnit(
            id: livingRoomUnitId,
            serviceName: "Living Room",
            friendlyName: "Living Room",
            host: "192.0.2.11",
            port: 8080,
            probedInfo: UnitInfoResponse(
                name: "Living Room",
                unitId: livingRoomUnitId,
                friendlyUrl: "http://living.quack.example:8080",
                version: "0.3.2",
                paired: true,
                role: .owner
            )
        )
    ]

    public static let calendars = [
        CalendarSourceInfo(id: "cal-family", title: "Family", sourceTitle: "iCloud", isBirthdays: false),
        CalendarSourceInfo(id: "cal-birthdays", title: "Birthdays", sourceTitle: "Other", isBirthdays: true)
    ]

    public static let savedUnits: [SavedUnit] = [
        SavedUnit(
            id: kitchenUnitId,
            friendlyName: "Kitchen",
            bonjourServiceName: "Kitchen",
            remoteURLString: "https://kitchen.quack-demo.ts.net/",
            lastKnownEndpointURLString: "http://192.0.2.10:8080/",
            routes: [
                UnitRoute(urlString: "http://192.0.2.10:8080/", kind: .lan, isLearned: false, lastLatencyMs: 4, lastSuccessAt: Date()),
                UnitRoute(urlString: "https://kitchen.quack-demo.ts.net/", kind: .tailscale, isLearned: true, lastLatencyMs: 28, lastSuccessAt: Date())
            ],
            pairedOverHTTPSOnly: false,
            linkedAlbums: [
                LinkedAlbum(
                    id: "apple-album-favorites",
                    slug: "family-favorites-9a21bc",
                    label: "Family Favorites",
                    lastSyncedAt: Date().addingTimeInterval(-1400),
                    syncedCount: 42
                )
            ],
            lastConnectedAt: Date(),
            homeGroup: .myHome,
            calendarSyncEnabled: true,
            syncedCalendarIds: calendars.map(\.id),
            lastKnownVersion: "0.3.2",
            lastKnownPalette: .citrus
        ),
        SavedUnit(
            id: livingRoomUnitId,
            friendlyName: "Living Room",
            bonjourServiceName: "Living Room",
            remoteURLString: nil,
            lastKnownEndpointURLString: "http://192.0.2.11:8080/",
            routes: [
                UnitRoute(urlString: "http://192.0.2.11:8080/", kind: .lan, isLearned: false, lastLatencyMs: 6, lastSuccessAt: Date())
            ],
            pairedOverHTTPSOnly: false,
            linkedAlbums: [],
            lastConnectedAt: Date().addingTimeInterval(-320),
            homeGroup: .myHome,
            calendarSyncEnabled: false,
            syncedCalendarIds: [],
            lastKnownVersion: "0.3.2",
            lastKnownPalette: .lagoon
        )
    ]

    public static func makeState(for unitId: String, paletteOverride: QuackPaletteID? = nil) -> CompanionStateResponse {
        let isLiving = unitId == livingRoomUnitId
        let effectivePalette = paletteOverride ?? (isLiving ? .lagoon : .citrus)
        let isNight = effectivePalette == .night
        let focus = isNight ? "sleep" : (isLiving ? "do_not_disturb" : "off")
        let accent = isNight ? "citrus" : effectivePalette.rawValue
        let name = isLiving ? "Living Room" : "Kitchen"

        let settings = DeviceSettingsSnapshot(
            revision: isLiving ? 9 : 14,
            volume: isLiving ? 45 : 65,
            brightness: isNight ? 20 : 80,
            nightMode: isNight,
            focusMode: focus,
            clockFace: isLiving ? "mint_light" : "flip",
            accent: accent,
            muted: false,
            activeApp: isLiving ? "clock" : "photos",
            orientationMode: "auto",
            locale: LocaleSettings(uiLanguage: "en", spokenLanguages: ["en", "he", "ru"], followSpokenLanguage: true),
            wakeSensitivity: "normal",
            wakeChime: true,
            activeWakeWords: ["hey_quack"],
            screensaverEnabled: true,
            screensaverIdleSeconds: 60,
            screensaverSlideSeconds: 18,
            screensaverStyle: "memories",
            screensaverAlbumMix: "alternate",
            screensaverShowClock: true,
            screensaverShowCaption: true,
            screensaverOnThisDay: true,
            presenceAutoWake: true,
            presenceDarkSleep: false,
            presenceWaveGestures: true,
            morningWeatherEnabled: true,
            weatherLocationName: "Tel Aviv",
            weatherFahrenheit: false,
            imageProvider: ImageProviderOption.auto.rawValue,
            homeOverrides: isLiving ? [HomeOverrideKey.palette.rawValue, HomeOverrideKey.clockFace.rawValue] : []
        )

        return CompanionStateResponse(
            unit: CompanionUnitIdentity(
                name: name,
                unitId: unitId,
                friendlyUrl: isLiving ? "http://living.quack.example:8080" : "http://kitchen.quack.example:8080",
                version: "0.3.2",
                endpoints: isLiving
                    ? [DirectEndpointSummary(kind: "lan", url: "http://192.0.2.11:8080/")]
                    : [
                        DirectEndpointSummary(kind: "lan", url: "http://192.0.2.10:8080/"),
                        DirectEndpointSummary(kind: "tailnet", url: "https://kitchen.quack-demo.ts.net/")
                    ]
            ),
            device: DeviceStatusSnapshot(
                activeApp: settings.activeApp,
                clockFace: settings.clockFace,
                accent: settings.accent,
                palette: effectivePalette.rawValue,
                volume: settings.volume,
                brightness: settings.brightness,
                nightMode: settings.nightMode,
                focusMode: settings.focusMode,
                muted: settings.muted,
                revision: settings.revision,
                activeTimers: 1,
                homeConfigured: true,
                linkedUnitsCount: 1
            ),
            settings: SettingsWrapperResponse(settings: settings, undoDepth: 3),
            screensaver: ScreensaverStatusSnapshot(
                enabled: true,
                active: !isLiving,
                paused: false,
                style: "memories",
                slideSeconds: 18,
                idleSeconds: 60,
                albumMix: "alternate",
                showClock: true,
                showCaption: true,
                onThisDayPriority: true,
                onThisDayCount: 4,
                selectedAlbums: ["companion_family-favorites-9a21bc", "icloud_summer_trip"],
                albums: [
                    AlbumSummary(
                        id: "companion_family-favorites-9a21bc",
                        label: "Family Favorites",
                        kind: "local_folder",
                        enabled: true,
                        priority: 10,
                        photoCount: 42,
                        cachedCount: 42,
                        lastSyncEpoch: Int64(Date().timeIntervalSince1970) - 900
                    ),
                    AlbumSummary(
                        id: "icloud_summer_trip",
                        label: "Summer Coast",
                        kind: "icloud_shared_album",
                        enabled: true,
                        priority: 15,
                        photoCount: 28,
                        cachedCount: 28,
                        lastSyncEpoch: Int64(Date().timeIntervalSince1970) - 1800
                    ),
                    AlbumSummary(
                        id: "gphotos_autumn",
                        label: "Autumn Weekend",
                        kind: "google_photos_shared_album",
                        enabled: false,
                        priority: 20,
                        photoCount: 19,
                        cachedCount: 19,
                        lastSyncEpoch: Int64(Date().timeIntervalSince1970) - 7200
                    )
                ],
                currentSlide: CurrentSlideSummary(
                    layout: "memories",
                    primary: SlidePhotoSummary(
                        albumId: "companion_family-favorites-9a21bc",
                        albumLabel: "Family Favorites",
                        caption: "Golden hour at the harbor",
                        locationLabel: "Haifa · 2 years ago",
                        yearsAgo: 2
                    )
                ),
                photoCount: 89,
                hiddenCount: 2,
                hiddenPeople: []
            ),
            music: MusicStatusSnapshot(
                defaultProvider: "spotify",
                defaultAccount: "Family Room",
                activeChallenge: nil,
                providers: [
                    MusicProviderSummary(
                        id: "spotify",
                        name: "Spotify",
                        isDefault: true,
                        accounts: [
                            MusicAccountPublic(id: "sp-1", providerId: "spotify", displayName: "Family Room", handle: "@home", active: true)
                        ]
                    ),
                    MusicProviderSummary(id: "youtube_music", name: "YouTube Music", isDefault: false, accounts: []),
                    MusicProviderSummary(id: "apple_music", name: "Apple Music", isDefault: false, accounts: []),
                    MusicProviderSummary(id: "youtube", name: "YouTube", supportsAccountLink: false)
                ]
            ),
            wake: WakeStatusSnapshot(
                models: [
                    WakeModelSummary(id: "hey_quack", phrase: "Hey Quack", engine: "mww", languageHint: "en", active: true),
                    WakeModelSummary(id: "quack_he", phrase: "היי קוואק", engine: "mww", languageHint: "he", active: false)
                ],
                active: ["hey_quack"],
                sensitivity: "normal"
            ),
            auth: AIAuthStatusSnapshot(providers: [
                AIProviderStatus(id: "openai_codex", label: "ChatGPT (Sign in with GPT)", configured: true, source: "oauth", hint: "...gpt1", updatedAt: 1796500000),
                AIProviderStatus(id: "xai_oauth", label: "xAI Grok (Sign in with xAI)", configured: false),
                AIProviderStatus(id: "gemini", label: "Google Gemini", configured: true, source: "saved", hint: "...8f2a", updatedAt: 1796500000),
                AIProviderStatus(id: "openai", label: "OpenAI", configured: false),
                AIProviderStatus(id: "anthropic", label: "Anthropic", configured: false),
                AIProviderStatus(id: "openrouter", label: "OpenRouter", configured: false)
            ]),
            apiUsage: isLiving
                ? ApiUsageSnapshot(
                    estimated: true,
                    pricingNote: "Local estimate from model token/image counts.",
                    todayKey: "2026-12-08",
                    billingCycleStart: "2026-12-01",
                    billingCycleEnd: "2026-12-31",
                    monthlyBudgetUsd: nil,
                    budgetResetDay: 1,
                    todayCostUsd: 0.09,
                    monthCostUsd: 1.15,
                    allTimeCostUsd: 3.42,
                    remainingBudgetUsd: nil,
                    budgetUsedRatio: nil,
                    today: ApiUsageTotals(inputTokens: 18_400, outputTokens: 5_200, cachedTokens: 4_100, audioInputTokens: 11_000, audioOutputTokens: 4_200, turns: 6, imageGenerations: 0, estimatedCostUsd: 0.09),
                    month: ApiUsageTotals(inputTokens: 215_000, outputTokens: 64_000, cachedTokens: 42_000, audioInputTokens: 132_000, audioOutputTokens: 51_000, turns: 28, imageGenerations: 2, estimatedCostUsd: 1.15),
                    allTime: ApiUsageTotals(inputTokens: 610_000, outputTokens: 192_000, cachedTokens: 120_000, audioInputTokens: 380_000, audioOutputTokens: 152_000, turns: 84, imageGenerations: 6, estimatedCostUsd: 3.42),
                    models: [
                        ApiUsageModelBreakdown(provider: "gemini", model: "gemini-4-live", inputTokens: 190_000, outputTokens: 58_000, cachedTokens: 40_000, audioInputTokens: 132_000, audioOutputTokens: 51_000, turns: 24, imageGenerations: 0, estimatedCostUsd: 1.07),
                        ApiUsageModelBreakdown(provider: "gemini", model: "gemini-nano-banana-2.1", inputTokens: 25_000, outputTokens: 6_000, cachedTokens: 2_000, turns: 4, imageGenerations: 2, estimatedCostUsd: 0.08)
                    ],
                    updatedAtUnix: 1796550000
                )
                : ApiUsageSnapshot(
                    estimated: true,
                    pricingNote: "Local estimate from model token/image counts.",
                    todayKey: "2026-12-08",
                    billingCycleStart: "2026-12-01",
                    billingCycleEnd: "2026-12-31",
                    monthlyBudgetUsd: 10.0,
                    budgetResetDay: 1,
                    todayCostUsd: 0.18,
                    monthCostUsd: 2.40,
                    allTimeCostUsd: 8.95,
                    remainingBudgetUsd: 7.60,
                    budgetUsedRatio: 0.24,
                    today: ApiUsageTotals(inputTokens: 34_200, outputTokens: 11_400, cachedTokens: 8_200, audioInputTokens: 21_500, audioOutputTokens: 9_100, turns: 8, imageGenerations: 1, estimatedCostUsd: 0.18),
                    month: ApiUsageTotals(inputTokens: 462_000, outputTokens: 148_000, cachedTokens: 112_000, audioInputTokens: 295_000, audioOutputTokens: 116_000, turns: 42, imageGenerations: 5, estimatedCostUsd: 2.40),
                    allTime: ApiUsageTotals(inputTokens: 1_640_000, outputTokens: 530_000, cachedTokens: 390_000, audioInputTokens: 1_040_000, audioOutputTokens: 415_000, turns: 158, imageGenerations: 18, estimatedCostUsd: 8.95),
                    models: [
                        ApiUsageModelBreakdown(provider: "gemini", model: "gemini-4-live", inputTokens: 412_000, outputTokens: 132_000, cachedTokens: 102_000, audioInputTokens: 295_000, audioOutputTokens: 116_000, turns: 34, imageGenerations: 0, estimatedCostUsd: 2.11),
                        ApiUsageModelBreakdown(provider: "gemini", model: "gemini-nano-banana-2.1", inputTokens: 14_000, outputTokens: 6_450, cachedTokens: 0, turns: 0, imageGenerations: 5, estimatedCostUsd: 0.19),
                        ApiUsageModelBreakdown(provider: "gemini", model: "gemini-3.8-flash", inputTokens: 36_000, outputTokens: 9_550, cachedTokens: 10_000, turns: 8, imageGenerations: 0, estimatedCostUsd: 0.10)
                    ],
                    updatedAtUnix: 1796550000
                ),
            homeAssistant: HomeAssistantStatusSnapshot(
                configured: true,
                linked: true,
                source: "oauth",
                hassUrl: "https://ha.example",
                hasRefreshToken: true,
                runtimeAttached: true,
                refreshFailed: false,
                entityCount: 28
            ),
            currentDevice: CurrentDeviceIdentity(id: "dev-iphone-1", deviceName: "iPhone 17 Pro", role: .owner),
            pairedDevices: [
                PairedDeviceSummary(id: "dev-iphone-1", deviceName: "iPhone 17 Pro", clientKind: "ios", role: .owner, pairedAt: 1796400000, lastSeenAt: 1796550000),
                PairedDeviceSummary(id: "dev-ipad-2", deviceName: "Kitchen iPad", clientKind: "ios", role: .member, pairedAt: 1796450000, lastSeenAt: 1796540000)
            ],
            voiceMemory: VoiceMemoryStatus(enabled: true, roomListening: true, available: true, consent: "enrolled", privateRequest: nil),
            family: FamilySnapshot(
                unitId: unitId,
                unitName: name,
                events: [
                    FamilyEventSummary(id: "ev-1", title: "Maya's Birthday", kind: "birthday", month: 12, day: 18, year: 2019, person: "Maya", shareWithLinked: true),
                    FamilyEventSummary(id: "ev-2", title: "Anniversary", kind: "anniversary", month: 1, day: 6, year: 2017, person: nil, shareWithLinked: true)
                ],
                notes: [
                    FamilyNoteSummary(id: "note-1", fromName: "Living Room", text: "Dinner ready in 10 minutes", receivedAtUnix: 1796548000, expiresAtUnix: 1796584000)
                ],
                peers: [
                    LinkedPeerSummary(
                        id: "peer-1",
                        unitId: isLiving ? kitchenUnitId : livingRoomUnitId,
                        name: isLiving ? "Kitchen" : "Living Room",
                        scope: "same_home",
                        peerUrl: isLiving ? "http://192.0.2.10:8080" : "http://192.0.2.11:8080",
                        capabilities: PeerCapabilities(shareEvents: true, sharePhotos: true, shareNotes: true, syncFocus: true, syncSounds: true, syncMedia: true),
                        linkedAtUnix: 1796300000,
                        lastSyncedAtUnix: UInt64(Date().timeIntervalSince1970) - 240,
                        lastSyncError: nil,
                        syncedEventCount: 18,
                        syncedPhotoCount: 42
                    )
                ],
                sharedPhotoAlbums: ["family-favorites-9a21bc"]
            )
        )
    }

    public static func makeEvents() -> EventBusSnapshot {
        let nowMs = UInt64(Date().timeIntervalSince1970 * 1000)
        return EventBusSnapshot(
            totalPublished: 128,
            recentEvents: [
                EventEnvelope(seq: 128, timestampMs: nowMs - 180_000, event: .screenChanged(surface: "photos", summary: "Photo Frame · Family Favorites")),
                EventEnvelope(seq: 127, timestampMs: nowMs - 640_000, event: .weatherUpdated(condition: "Clear", temperatureC: 22.0, rainSoon: false, location: "Tel Aviv")),
                EventEnvelope(seq: 126, timestampMs: nowMs - 1_400_000, event: .presenceZoneChanged(from: "away", to: "near", source: "vcnl4200", distanceM: 0.7, localHour: 8, localMinute: 12, localDate: "2026-12-06")),
                EventEnvelope(seq: 125, timestampMs: nowMs - 3_200_000, event: .focusModeChanged(from: "sleep", to: "off")),
                EventEnvelope(seq: 124, timestampMs: nowMs - 5_900_000, event: .userInteracted(surface: "clock"))
            ],
            activeMoment: AmbientMomentSnapshot(id: "am-1", app: "weather", silent: true, reason: "First-sight morning reveal", engaged: true),
            lastMorningWeatherDate: "2026-12-06"
        )
    }

    public static let backupStatus = BackupStatusSnapshot(
        recoveryKeyInitialized: true,
        recoveryKeyRevealed: true,
        recoveryKeyLocked: false,
        pullTokenConfigured: true,
        contentEtag: "sha256-demo-014",
        lastBackupAtUnix: UInt64(Date().timeIntervalSince1970) - 3600,
        trackedFiles: 12,
        estimatedBytes: 1_842_000,
        pullUrl: "http://192.0.2.10:8080/api/backup/latest"
    )

    public static let discoveredHomeAssistantServers: [DiscoveredHomeAssistantServer] = [
        DiscoveredHomeAssistantServer(
            id: "ha-demo-home",
            name: "Home",
            url: "https://ha.example",
            version: "2026.4.1",
            isInternal: true
        )
    ]

    public static func makeYouTubePolicy(for unitId: String) -> YouTubePolicySnapshot {
        YouTubePolicySnapshot(
            revision: YouTubePolicyRevision(timestampMs: 1_796_550_000_000, unitId: unitId),
            householdAllowlist: [
                AllowedYouTubeChannel(channelId: "UCdemoChannelRaffi000001", name: "Raffi"),
                AllowedYouTubeChannel(channelId: "UCdemoChannelSciKids0002", name: "SciShow Kids")
            ],
            room: RoomYouTubePolicy(
                calmBrowse: true,
                kidsModeEnabled: unitId == kitchenUnitId,
                dailyLimitMins: 30,
                bedtimeStartHour: 20,
                bedtimeEndHour: 7,
                countAudioOnlyTowardsLimit: false,
                allowMusicDuringBedtime: false,
                blockExternalReceiversInKidsMode: true
            ),
            status: YouTubePolicyStatus(
                usedSecsToday: 420,
                remainingSecsToday: 1380,
                blockedReason: nil,
                unlockedForToday: false
            )
        )
    }

    public static func makeYouTubeLounge(for unitId: String) -> YouTubeLoungeStatus {
        let isLiving = unitId == livingRoomUnitId
        return YouTubeLoungeStatus(
            ok: true,
            dialName: isLiving ? "QuackLivingRoom" : "QuackKitchen",
            screenID: isLiving ? "demo-screen-living-01" : "demo-screen-kitchen-01",
            pairingCode: isLiving ? "987 654 321 098" : "123 456 789 012",
            connected: true
        )
    }

    public static let pinnedMusic = PinnedMusicList(
        totalBytes: 11_534_336,
        maxBytes: PinnedMusicList.defaultMaxBytes,
        items: [
            PinnedMusicItem(
                id: "pin-morning-1",
                title: "Here Comes the Sun",
                artist: "Acoustic Morning",
                sizeBytes: 5_242_880,
                pinnedAtEpoch: 1_796_400_000
            ),
            PinnedMusicItem(
                id: "pin-morning-2",
                title: "Baby Beluga",
                artist: "Raffi",
                sizeBytes: 6_291_456,
                pinnedAtEpoch: 1_796_450_000
            )
        ]
    )
}

/// Interactive in-memory API client used in `--demo-mode` so every toggle/slider/action feels alive.
public actor DemoQuackAPIClient: QuackAPIClientProtocol {
    private var statesByHost: [String: CompanionStateResponse]
    private var events: EventBusSnapshot = DemoFlockData.makeEvents()
    private var backup: BackupStatusSnapshot = DemoFlockData.backupStatus
    private var youtubePoliciesByHost: [String: YouTubePolicySnapshot]
    private var pinnedMusicByHost: [String: PinnedMusicList]

    public init(paletteOverride: QuackPaletteID? = nil) {
        self.statesByHost = [
            "192.0.2.10": DemoFlockData.makeState(for: DemoFlockData.kitchenUnitId, paletteOverride: paletteOverride),
            "192.0.2.11": DemoFlockData.makeState(for: DemoFlockData.livingRoomUnitId, paletteOverride: paletteOverride)
        ]
        self.youtubePoliciesByHost = [
            "192.0.2.10": DemoFlockData.makeYouTubePolicy(for: DemoFlockData.kitchenUnitId),
            "192.0.2.11": DemoFlockData.makeYouTubePolicy(for: DemoFlockData.livingRoomUnitId)
        ]
        self.pinnedMusicByHost = [
            "192.0.2.10": DemoFlockData.pinnedMusic,
            "192.0.2.11": DemoFlockData.pinnedMusic
        ]
    }

    private func hostKey(_ url: URL) -> String {
        url.host ?? "192.0.2.10"
    }

    public func fetchInfo(baseURL: URL, bearerToken: String?) async throws -> UnitInfoResponse {
        if hostKey(baseURL) == "192.0.2.12" {
            return UnitInfoResponse(name: "Bedroom", unitId: DemoFlockData.bedroomUnitId, friendlyUrl: baseURL.absoluteString, version: "0.3.2", paired: bearerToken != nil, role: bearerToken != nil ? .owner : nil)
        }
        let state = statesByHost[hostKey(baseURL)] ?? DemoFlockData.makeState(for: DemoFlockData.kitchenUnitId)
        return UnitInfoResponse(name: state.unit.name, unitId: state.unit.unitId, friendlyUrl: state.unit.friendlyUrl, version: "0.3.2", paired: true, role: .owner)
    }

    public func requestTapPairing(baseURL: URL, deviceName: String, preferredLanguages: [String], timeZone: String) async throws -> PairRequestResponse {
        PairRequestResponse(
            requestId: "demo-req-1",
            verificationCode: "482 917",
            pollToken: "demo-poll-1",
            expiresAt: UInt64(Date().addingTimeInterval(120).timeIntervalSince1970)
        )
    }

    public func pollTapPairing(baseURL: URL, requestId: String, pollToken: String) async throws -> PairStatusResponse {
        PairStatusResponse(status: "pending", expiresAt: UInt64(Date().addingTimeInterval(110).timeIntervalSince1970))
    }

    public func claimQRPairing(baseURL: URL, code: String, deviceName: String, preferredLanguages: [String], timeZone: String) async throws -> PairClaimResponse {
        PairClaimResponse(paired: true, token: "demo-tok-1", bearerToken: nil, unitId: DemoFlockData.bedroomUnitId, unitName: "Bedroom", name: "Bedroom", device: nil, suggestedLanguage: nil)
    }

    public func fetchState(baseURL: URL, bearerToken: String) async throws -> CompanionStateResponse {
        statesByHost[hostKey(baseURL)] ?? DemoFlockData.makeState(for: DemoFlockData.kitchenUnitId)
    }

    public func invokeTool(baseURL: URL, bearerToken: String, tool: String, args: [String: JSONValue]) async throws -> Data {
        let key = hostKey(baseURL)
        var state = statesByHost[key] ?? DemoFlockData.makeState(for: DemoFlockData.kitchenUnitId)
        switch tool {
        case "settings.patch":
            if case .string(let v) = args["image_provider"] { state.settings.settings.imageProvider = v }
            if case .string(let v) = args["clock_face"] { state.settings.settings.clockFace = v; state.device.clockFace = v }
            if case .string(let v) = args["palette"] ?? args["accent"] { state.settings.settings.accent = v; state.device.accent = v; state.device.palette = v }
            if case .int(let v) = args["brightness"] { state.settings.settings.brightness = v; state.device.brightness = v }
            if case .int(let v) = args["volume"] { state.settings.settings.volume = v; state.device.volume = v }
            if case .bool(let v) = args["muted"] { state.settings.settings.muted = v; state.device.muted = v }
            if case .bool(let v) = args["screensaver_enabled"] { state.settings.settings.screensaverEnabled = v; state.screensaver.enabled = v }
            if case .string(let v) = args["screensaver_album_mix"] {
                state.settings.settings.screensaverAlbumMix = v
                state.screensaver.albumMix = v
            }
            if case .string(let v) = args["screensaver_style"] { state.settings.settings.screensaverStyle = v; state.screensaver.style = v }
            if case .int(let v) = args["screensaver_slide_seconds"] { state.settings.settings.screensaverSlideSeconds = v; state.screensaver.slideSeconds = v }
            if case .int(let v) = args["screensaver_idle_seconds"] { state.settings.settings.screensaverIdleSeconds = v; state.screensaver.idleSeconds = v }
            if case .bool(let v) = args["screensaver_show_clock"] { state.settings.settings.screensaverShowClock = v; state.screensaver.showClock = v }
            if case .bool(let v) = args["screensaver_show_caption"] { state.settings.settings.screensaverShowCaption = v; state.screensaver.showCaption = v }
            if case .bool(let v) = args["screensaver_on_this_day"] { state.settings.settings.screensaverOnThisDay = v; state.screensaver.onThisDayPriority = v }
            if case .bool(let v) = args["presence_auto_wake"] { state.settings.settings.presenceAutoWake = v }
            if case .bool(let v) = args["presence_dark_sleep"] { state.settings.settings.presenceDarkSleep = v }
            if case .bool(let v) = args["presence_wave_gestures"] { state.settings.settings.presenceWaveGestures = v }
            if case .bool(let v) = args["morning_weather_enabled"] { state.settings.settings.morningWeatherEnabled = v }
            if case .array(let arr) = args["active_wake_words"] {
                let ids = arr.compactMap { if case .string(let s) = $0 { return s } else { return nil } }
                state.wake = WakeStatusSnapshot(
                    models: state.wake.models.map {
                        WakeModelSummary(id: $0.id, phrase: $0.phrase, engine: $0.engine, languageHint: $0.languageHint, active: ids.contains($0.id))
                    },
                    active: ids,
                    sensitivity: state.wake.sensitivity
                )
            }
            if case .string(let v) = args["wake_sensitivity"] { state.settings.settings.wakeSensitivity = v }
            if case .bool(let v) = args["wake_chime"] { state.settings.settings.wakeChime = v }
            if case .bool(let v) = args["thinking_chime"] { state.settings.settings.thinkingChime = v }
            if case .bool(let v) = args["conversation_end_chime"] { state.settings.settings.conversationEndChime = v }
            if case .string(let lang) = args["add_spoken_language"] {
                if !state.settings.settings.locale.spokenLanguages.contains(lang) {
                    state.settings.settings.locale.spokenLanguages.append(lang)
                }
            }
            if case .string(let lang) = args["remove_spoken_language"] {
                state.settings.settings.locale.spokenLanguages.removeAll { $0 == lang }
            }
            if case .array(let arr) = args["home_overrides"] {
                state.settings.settings.homeOverrides = arr.compactMap {
                    if case .string(let s) = $0 { return s } else { return nil }
                }
            }
            state.settings.settings.revision += 1
            state.device.revision = state.settings.settings.revision
        case "settings.undo":
            if state.settings.undoDepth > 0 {
                state.settings.undoDepth -= 1
                state.settings.settings.revision += 1
                state.device.revision = state.settings.settings.revision
            }
        case "focus.set":
            if case .string(let mode) = args["mode"] {
                state.settings.settings.focusMode = mode
                state.settings.settings.nightMode = (mode == "sleep")
                state.device.focusMode = mode
                state.device.nightMode = (mode == "sleep")
            }
        case "music.set_default":
            if case .string(let providerId) = args["provider"] {
                let updatedProviders = state.music.providers.map { p in
                    MusicProviderSummary(
                        id: p.id,
                        name: p.name,
                        isDefault: p.id == providerId,
                        accounts: p.accounts,
                        supportsAccountLink: p.supportsAccountLink
                    )
                }
                state.music = MusicStatusSnapshot(
                    defaultProvider: providerId,
                    defaultAccount: state.music.defaultAccount,
                    activeChallenge: state.music.activeChallenge,
                    providers: updatedProviders
                )
            }
        case "screensaver.start":
            state.screensaver.active = true
            state.screensaver.paused = false
        case "screensaver.stop":
            state.screensaver.active = false
        case "screensaver.pause":
            if case .bool(let p) = args["paused"] { state.screensaver.paused = p } else { state.screensaver.paused.toggle() }
        case "screensaver.restore_hidden":
            state.screensaver.hiddenCount = 0
        case "screensaver.add_album":
            guard case .string(let label) = args["label"], case .string(let url) = args["url_or_token"] else {
                throw QuackAPIError.conflict("Missing album link.")
            }
            let google = url.contains("google") || url.contains("goo.gl")
            let album = AlbumSummary(
                id: "demo_\(state.screensaver.albums.count)",
                label: label.isEmpty ? (google ? "Google Photos" : "iCloud Photos") : label,
                kind: google ? "google_photos_shared_album" : "icloud_shared_album"
            )
            state.screensaver.albums.append(album)
            statesByHost[key] = state
            return try JSONEncoder().encode(["result": ["album": album]])
        case "screensaver.sync_now":
            let albums = state.screensaver.albums.filter { album in
                if case .string(let id) = args["album_id"] { return album.id == id }
                return true
            }
            return try JSONEncoder().encode(["result": ["synced": albums]])
        case "screensaver.set_albums":
            if case .array(let arr) = args["album_ids"] {
                state.screensaver.selectedAlbums = arr.compactMap { if case .string(let s) = $0 { return s } else { return nil } }
            }
        case "screensaver.remove_album":
            if case .string(let id) = args["album_id"] {
                state.screensaver.albums.removeAll { $0.id == id }
                state.screensaver.selectedAlbums.removeAll { $0 == id }
            }
        case "weather.set_location":
            if case .string(let loc) = args["location"] {
                state.settings.settings.weatherLocationName = (loc == "auto") ? nil : loc
            }
        default:
            break
        }
        statesByHost[key] = state
        return Data(#"{"ok":true}"#.utf8)
    }

    public func fetchRecentEvents(baseURL: URL, bearerToken: String) async throws -> EventBusSnapshot { events }
    public func fetchPhotoThumb(baseURL: URL, bearerToken: String, albumSlug: String, filename: String) async throws -> Data { Data() }
    public func fetchSyncedManifest(baseURL: URL, bearerToken: String, albumSlug: String) async throws -> SyncedAssetsManifest { SyncedAssetsManifest(albumId: "companion_\(albumSlug)", slug: albumSlug, assets: []) }
    public func updatePhotoFocalPoints(baseURL: URL, bearerToken: String, albumSlug: String, updates: [PhotoFocalUpdateItem]) async throws -> PhotoFocalBackfillResponse { PhotoFocalBackfillResponse(ok: true, albumId: "companion_\(albumSlug)", updated: updates.count, unchanged: 0, skipped: 0) }
    public func saveAIProviderKey(baseURL: URL, bearerToken: String, provider: String, apiKey: String) async throws -> AIAuthStatusSnapshot {
        let key = hostKey(baseURL)
        var state = statesByHost[key] ?? DemoFlockData.makeState(for: DemoFlockData.kitchenUnitId)
        let suffix = String(apiKey.trimmingCharacters(in: .whitespacesAndNewlines).suffix(4))
        let updated = state.auth.providers.map { p in
            p.id == provider
                ? AIProviderStatus(id: p.id, label: p.label, configured: true, source: "saved", hint: "...\(suffix.isEmpty ? "demo" : suffix)", updatedAt: UInt64(Date().timeIntervalSince1970))
                : p
        }
        state.auth = AIAuthStatusSnapshot(providers: updated)
        statesByHost[key] = state
        return state.auth
    }
    public func disconnectAIProvider(baseURL: URL, bearerToken: String, provider: String) async throws -> AIAuthStatusSnapshot {
        let key = hostKey(baseURL)
        var state = statesByHost[key] ?? DemoFlockData.makeState(for: DemoFlockData.kitchenUnitId)
        let updated = state.auth.providers.map { p in
            p.id == provider ? AIProviderStatus(id: p.id, label: p.label, configured: false) : p
        }
        state.auth = AIAuthStatusSnapshot(providers: updated)
        statesByHost[key] = state
        return state.auth
    }
    public func startVoiceDeviceSignIn(baseURL: URL, bearerToken: String, kind: VoiceDeviceAuthKind) async throws -> VoiceDeviceCodeChallenge {
        VoiceDeviceCodeChallenge(
            kind: kind,
            userCode: kind == .openaiCodex ? "QUACK-GPT" : "QUACK-XAI",
            verificationUrl: kind.defaultVerificationURL,
            verificationUri: kind.defaultVerificationURL,
            intervalSecs: 2,
            expiresAt: UInt64(Date().addingTimeInterval(600).timeIntervalSince1970)
        )
    }
    public func pollVoiceDeviceSignIn(baseURL: URL, bearerToken: String, kind: VoiceDeviceAuthKind) async throws -> VoiceDeviceCodePollResponse {
        let key = hostKey(baseURL)
        var state = statesByHost[key] ?? DemoFlockData.makeState(for: DemoFlockData.kitchenUnitId)
        let updated = state.auth.providers.map { p in
            p.id == kind.rawValue
                ? AIProviderStatus(id: p.id, label: p.label, configured: true, source: "oauth", hint: "...demo", updatedAt: UInt64(Date().timeIntervalSince1970))
                : p
        }
        state.auth = AIAuthStatusSnapshot(providers: updated)
        statesByHost[key] = state
        return VoiceDeviceCodePollResponse(ok: true, status: "authorized", auth: state.auth)
    }
    public func updateVoiceProviderPreferences(
        baseURL: URL,
        bearerToken: String,
        voiceProvider: String?,
        codexVoice: String?,
        xaiVoice: String?
    ) async throws -> VoiceProviderPreferences {
        let key = hostKey(baseURL)
        var state = statesByHost[key] ?? DemoFlockData.makeState(for: DemoFlockData.kitchenUnitId)
        if let voiceProvider { state.settings.settings.voiceProvider = voiceProvider }
        if let codexVoice { state.settings.settings.codexVoice = codexVoice }
        if let xaiVoice { state.settings.settings.xaiVoice = xaiVoice }
        statesByHost[key] = state
        return VoiceProviderPreferences(
            voiceProvider: state.settings.settings.voiceProvider,
            codexVoice: state.settings.settings.codexVoice,
            xaiVoice: state.settings.settings.xaiVoice
        )
    }
    public func probeAIServer(
        baseURL: URL,
        bearerToken: String,
        serverURL: String?,
        apiKey: String?,
        allowLanHttp: Bool,
        allowLoopback: Bool,
        allowTailscale: Bool
    ) async throws -> AiServerProbeResultSnapshot {
        AiServerProbeResultSnapshot(
            ok: true,
            baseUrl: serverURL ?? "http://192.0.2.50:8080",
            latencyMs: 3,
            healthStatus: "ok",
            capabilities: AiServerCapabilitiesSnapshot(chat: true, realtime: true, asr: true, tts: true),
            models: [
                DiscoveredAiModelSnapshot(id: "qwen4-35b-a3b", role: "chat"),
                DiscoveredAiModelSnapshot(id: "orin-voice-trilingual", role: "realtime"),
                DiscoveredAiModelSnapshot(id: "whisper-large-v3-turbo-trilingual", role: "asr"),
                DiscoveredAiModelSnapshot(id: "qwen3-tts-trilingual", role: "tts")
            ],
            voices: VoiceProviderPreferences.localCanonicalVoices,
            languages: ["en", "he", "ru"],
            recommended: RecommendedAiModelsSnapshot(
                realtime: "orin-voice-trilingual",
                asr: "whisper-large-v3-turbo-trilingual",
                chat: "qwen4-35b-a3b",
                tts: "qwen3-tts-trilingual"
            ),
            tjC: 48.9,
            gpuMhz: 1300.5
        )
    }
    public func saveLocalAIServer(
        baseURL: URL,
        bearerToken: String,
        serverURL: String,
        apiKey: String?,
        clearApiKey: Bool,
        allowLanHttp: Bool,
        allowLoopback: Bool,
        allowTailscale: Bool,
        applyPreset: String?,
        discoveredModels: RecommendedAiModelsSnapshot?,
        voice: String?
    ) async throws -> RuntimeAiConfigSnapshot {
        let key = hostKey(baseURL)
        var state = statesByHost[key] ?? DemoFlockData.makeState(for: DemoFlockData.kitchenUnitId)
        var cfg = state.aiConfig ?? RuntimeAiConfigSnapshot()
        cfg.localServer.baseUrl = serverURL
        cfg.localServer.allowLanHttp = allowLanHttp
        cfg.localServer.allowLoopback = allowLoopback
        cfg.localServer.allowTailscale = allowTailscale
        if clearApiKey {
            cfg.localServer.hasApiKey = false
            cfg.localServer.apiKeyHint = nil
        } else if let apiKey, !apiKey.isEmpty {
            cfg.localServer.hasApiKey = true
            cfg.localServer.apiKeyHint = "...demo"
        }
        if let rec = discoveredModels {
            if let rt = rec.realtime { cfg.localRealtime.model = rt }
            if let asr = rec.asr { cfg.localModular.asrModel = asr }
            if let chat = rec.chat {
                cfg.localModular.llmModel = chat
                cfg.system2.model = chat
            }
            if let tts = rec.tts { cfg.localModular.ttsModel = tts }
        }
        if let voice, !voice.isEmpty {
            cfg.localRealtime.voice = voice
            cfg.localModular.ttsVoice = voice
        }
        if applyPreset == "voice_and_brain" || applyPreset == "voice_realtime_and_brain" {
            cfg.localRealtime.enabled = true
            state.settings.settings.voiceProvider = "local_realtime"
            cfg.system2.preset = "local_server"
            cfg.system2Active = [System2ActiveProviderSummary(id: "s2-primary-local_server", roles: ["fast_template", "creative_canvas", "repair", "sound_author", "reasoning"])]
            cfg.system2Revision &+= 1
        }
        state.aiConfig = cfg
        statesByHost[key] = state
        return cfg
    }
    public func updateAIVoiceConfig(
        baseURL: URL,
        bearerToken: String,
        voiceProvider: String?,
        codexVoice: String?,
        xaiVoice: String?,
        geminiVoice: String?,
        localRealtime: LocalRealtimeVoiceConfigSnapshot?,
        localModular: LocalModularVoiceConfigSnapshot?,
        roomOverride: Bool = false,
        skipFlockBroadcast: Bool = false
    ) async throws -> RuntimeAiConfigSnapshot {
        let key = hostKey(baseURL)
        var state = statesByHost[key] ?? DemoFlockData.makeState(for: DemoFlockData.kitchenUnitId)
        var cfg = state.aiConfig ?? RuntimeAiConfigSnapshot()
        if let voiceProvider { state.settings.settings.voiceProvider = voiceProvider }
        if let codexVoice { state.settings.settings.codexVoice = codexVoice }
        if let xaiVoice { state.settings.settings.xaiVoice = xaiVoice }
        if let geminiVoice { cfg.geminiVoice = geminiVoice }
        if let localRealtime { cfg.localRealtime = localRealtime }
        if let localModular { cfg.localModular = localModular }
        state.aiConfig = cfg
        statesByHost[key] = state
        return cfg
    }
    public func updateAISystem2Config(
        baseURL: URL,
        bearerToken: String,
        config: RuntimeSystem2ConfigSnapshot
    ) async throws -> RuntimeAiConfigSnapshot {
        let key = hostKey(baseURL)
        var state = statesByHost[key] ?? DemoFlockData.makeState(for: DemoFlockData.kitchenUnitId)
        var cfg = state.aiConfig ?? RuntimeAiConfigSnapshot()
        cfg.system2 = config
        cfg.system2Revision &+= 1
        cfg.system2Active = [System2ActiveProviderSummary(id: "s2-primary-\(config.preset)", roles: ["fast_template", "creative_canvas", "repair", "sound_author", "reasoning"])]
        state.aiConfig = cfg
        statesByHost[key] = state
        return cfg
    }
    public func updateApiUsageBudget(baseURL: URL, bearerToken: String, monthlyBudgetUsd: Double?, budgetResetDay: Int?) async throws -> ApiUsageSnapshot {
        let key = hostKey(baseURL)
        var state = statesByHost[key] ?? DemoFlockData.makeState(for: DemoFlockData.kitchenUnitId)
        var usage = state.apiUsage ?? ApiUsageSnapshot()
        usage.monthlyBudgetUsd = monthlyBudgetUsd
        if let resetDay = budgetResetDay {
            usage.budgetResetDay = max(1, min(28, resetDay))
        }
        if let cap = monthlyBudgetUsd, cap > 0 {
            usage.remainingBudgetUsd = max(cap - usage.monthCostUsd, 0)
            usage.budgetUsedRatio = usage.monthCostUsd / cap
        } else {
            usage.remainingBudgetUsd = nil
            usage.budgetUsedRatio = nil
        }
        state.apiUsage = usage
        state.settings.settings.monthlyBudgetUsd = monthlyBudgetUsd
        state.settings.settings.budgetResetDay = usage.budgetResetDay
        statesByHost[key] = state
        return usage
    }
    public func startOAuth(baseURL: URL, bearerToken: String, provider: String, redirectURI: String) async throws -> OAuthStartResponse {
        OAuthStartResponse(provider: provider, authorizeUrl: "https://quack.example/oauth", state: "demo-state", expiresAt: UInt64(Date().addingTimeInterval(300).timeIntervalSince1970))
    }
    public func exchangeOAuth(baseURL: URL, bearerToken: String, provider: String, state: String, code: String) async throws {}
    public func updateVoiceMemory(baseURL: URL, bearerToken: String, action: String, requestId: String?) async throws -> VoiceMemoryStatus {
        let key = hostKey(baseURL)
        var state = statesByHost[key] ?? DemoFlockData.makeState(for: DemoFlockData.kitchenUnitId)
        let next = VoiceMemoryStatus(
            enabled: action == "enable" || action == "arm" || action == "confirm",
            roomListening: action == "room" || action == "enable",
            available: true,
            consent: action == "erase" || action == "forget_me" ? "idle" : "enrolled"
        )
        state.voiceMemory = next
        statesByHost[key] = state
        return next
    }
    public func setDeviceRole(baseURL: URL, bearerToken: String, deviceId: String, role: DeviceRole) async throws {}
    public func revokeDevice(baseURL: URL, bearerToken: String, deviceId: String) async throws {}
    public func createLinkInvite(baseURL: URL, bearerToken: String, scope: String) async throws -> LinkInviteResponse {
        LinkInviteResponse(code: "QUACK-DEMO-1234", scope: scope, unitId: DemoFlockData.kitchenUnitId, unitName: "Kitchen", expiresAtUnix: UInt64(Date().addingTimeInterval(300).timeIntervalSince1970), inviteUrl: nil)
    }
    public func joinLinkPeer(baseURL: URL, bearerToken: String, peerURL: String, inviteCode: String, peerName: String?, scope: String) async throws {}
    public func updateLinkPeer(baseURL: URL, bearerToken: String, peerId: String, capabilities: PeerCapabilities) async throws {}
    public func syncLinkedPeers(baseURL: URL, bearerToken: String, peerId: String?) async throws -> LinkSyncResponse {
        LinkSyncResponse(ok: true, reports: [
            PeerSyncReport(peerId: "peer-1", peerName: "Living Room", ok: true, eventsSynced: 18, photosDownloaded: 42, photosRemoved: 0)
        ])
    }
    public func unlinkPeer(baseURL: URL, bearerToken: String, peerId: String) async throws {}
    public func setSharedPhotoAlbums(baseURL: URL, bearerToken: String, albumSlugs: [String]) async throws -> [String] { albumSlugs }
    public func addFamilyEvent(baseURL: URL, bearerToken: String, title: String, kind: String, month: Int, day: Int, year: Int?, shareWithLinked: Bool) async throws {}
    public func deleteFamilyEvent(baseURL: URL, bearerToken: String, id: String) async throws {}
    public func sendFamilyNote(baseURL: URL, bearerToken: String, peerId: String, text: String, fromName: String?) async throws {}
    public func dismissFamilyNote(baseURL: URL, bearerToken: String, id: String) async throws {}
    public func fetchBackupStatus(baseURL: URL, bearerToken: String) async throws -> BackupStatusSnapshot { backup }
    public func revealRecoveryKey(baseURL: URL, bearerToken: String) async throws -> RecoveryKeyRevealResponse {
        RecoveryKeyRevealResponse(revealed: true, oneTimeReveal: true, rotated: false, locked: false, recoveryKey: "DEMO-KEY-0000-0000")
    }
    public func rotateRecoveryKey(baseURL: URL, bearerToken: String, currentRecoveryKey: String) async throws -> RecoveryKeyRevealResponse {
        RecoveryKeyRevealResponse(revealed: true, oneTimeReveal: true, rotated: true, locked: false, recoveryKey: "DEMO-ROTATED-9999")
    }
    public func generateBackupPullToken(baseURL: URL, bearerToken: String) async throws -> PullTokenResponse {
        PullTokenResponse(token: nil, pullToken: "pull-demo-1", pullUrl: "http://192.0.2.10:8080/api/backup/latest")
    }
    public func downloadLatestBackup(baseURL: URL, bearerToken: String, includePacks: Bool) async throws -> Data {
        Data("QUACK-DEMO-BACKUP".utf8)
    }
    public func restoreBackup(baseURL: URL, bearerToken: String, archiveData: Data, recoveryKey: String) async throws -> BackupRestoreResponse {
        BackupRestoreResponse(ok: true, error: nil)
    }
    public func startMusicAccountLink(baseURL: URL, bearerToken: String, provider: String) async throws -> MusicLinkChallenge {
        switch provider {
        case "apple_music":
            return MusicLinkChallenge(providerId: provider, authMethod: .airplay, instructions: "Select this display from AirPlay in Apple Music.")
        case "spotify":
            return MusicLinkChallenge(providerId: provider, authMethod: .sameWifi, instructions: "Select this display from Spotify Connect.")
        default:
            return MusicLinkChallenge(providerId: provider, authMethod: .sameWifi, instructions: "Select this display using Cast in YouTube Music.")
        }
    }

    public func finishMusicAccountLink(baseURL: URL, bearerToken: String, challengeId: String, code: String?) async throws -> MusicLinkResult {
        MusicLinkResult(status: .linked)
    }

    public func fetchHomeAssistantStatus(baseURL: URL, bearerToken: String) async throws -> HomeAssistantStatusSnapshot {
        (statesByHost[hostKey(baseURL)] ?? DemoFlockData.makeState(for: DemoFlockData.kitchenUnitId)).homeAssistant
    }
    public func startHomeAssistantOAuth(baseURL: URL, bearerToken: String, hassURL: String, redirectURI: String) async throws -> HAOAuthStartResponse {
        HAOAuthStartResponse(
            hassUrl: hassURL,
            authorizeUrl: "\(hassURL)/auth/authorize?response_type=code&state=demo-ha-state",
            clientId: baseURL.absoluteString,
            state: "demo-ha-state",
            expiresAt: UInt64(Date().addingTimeInterval(600).timeIntervalSince1970)
        )
    }
    public func connectHomeAssistantToken(baseURL: URL, bearerToken: String, hassURL: String, token: String) async throws -> HomeAssistantStatusSnapshot {
        let key = hostKey(baseURL)
        var state = statesByHost[key] ?? DemoFlockData.makeState(for: DemoFlockData.kitchenUnitId)
        let connected = HomeAssistantStatusSnapshot(
            configured: true,
            linked: true,
            source: "token",
            hassUrl: hassURL,
            hasRefreshToken: false,
            runtimeAttached: true,
            refreshFailed: false,
            entityCount: 28
        )
        state.homeAssistant = connected
        state.device.homeConfigured = true
        statesByHost[key] = state
        return connected
    }
    public func disconnectHomeAssistant(baseURL: URL, bearerToken: String) async throws -> HomeAssistantStatusSnapshot {
        let key = hostKey(baseURL)
        var state = statesByHost[key] ?? DemoFlockData.makeState(for: DemoFlockData.kitchenUnitId)
        let disconnected = HomeAssistantStatusSnapshot()
        state.homeAssistant = disconnected
        state.device.homeConfigured = false
        statesByHost[key] = state
        return disconnected
    }

    public func fetchYouTubePolicy(baseURL: URL, bearerToken: String) async throws -> YouTubePolicySnapshot {
        let key = hostKey(baseURL)
        return youtubePoliciesByHost[key] ?? DemoFlockData.makeYouTubePolicy(for: DemoFlockData.kitchenUnitId)
    }

    public func updateYouTubePolicy(
        baseURL: URL,
        bearerToken: String,
        _ update: YouTubePolicyUpdate
    ) async throws -> YouTubePolicySnapshot {
        let key = hostKey(baseURL)
        var policy = youtubePoliciesByHost[key] ?? DemoFlockData.makeYouTubePolicy(for: DemoFlockData.kitchenUnitId)
        if let allowlist = update.householdAllowlist {
            policy.householdAllowlist = allowlist
            for host in youtubePoliciesByHost.keys {
                youtubePoliciesByHost[host]?.householdAllowlist = allowlist
            }
        }
        if let room = update.room {
            policy.room = room
        }
        let used = update.resetUsedToday == true ? 0 : policy.status.usedSecsToday
        let unlocked = update.unlockToday ?? policy.status.unlockedForToday
        let remaining: Int? = policy.room.dailyLimitMins > 0
            ? max(0, policy.room.dailyLimitMins * 60 - used)
            : nil
        let blockedReason: String? = (!unlocked && policy.room.kidsModeEnabled && remaining == 0)
            ? "daily_limit_reached"
            : nil
        policy.status = YouTubePolicyStatus(
            usedSecsToday: used,
            remainingSecsToday: remaining,
            blockedReason: blockedReason,
            unlockedForToday: unlocked
        )
        policy.revision = YouTubePolicyRevision(
            timestampMs: max(policy.revision.timestampMs + 1, UInt64(Date().timeIntervalSince1970 * 1000)),
            unitId: policy.revision.unitId
        )
        youtubePoliciesByHost[key] = policy
        return policy
    }

    public func fetchPinnedMusic(baseURL: URL, bearerToken: String) async throws -> PinnedMusicList {
        pinnedMusicByHost[hostKey(baseURL)] ?? DemoFlockData.pinnedMusic
    }

    public func playYouTube(
        baseURL: URL,
        bearerToken: String,
        url: String,
        videoID: String?,
        positionSecs: UInt64?
    ) async throws -> YouTubePlayResponse {
        let parsed = YouTubeShareURLParser.parse(urlString: url)
        let resolvedID = videoID ?? parsed?.videoID
        guard let resolvedID, YouTubeShareURLParser.isValidVideoID(resolvedID) else {
            throw QuackAPIError.httpError(statusCode: 400, message: "Invalid YouTube URL.")
        }
        return YouTubePlayResponse(
            ok: true,
            videoID: resolvedID,
            title: parsed?.shareTitle ?? "Demo YouTube Video",
            status: "playing"
        )
    }

    public func fetchYouTubeLounge(baseURL: URL, bearerToken: String) async throws -> YouTubeLoungeStatus {
        let unitId = hostKey(baseURL) == "192.0.2.11" ? DemoFlockData.livingRoomUnitId : DemoFlockData.kitchenUnitId
        return DemoFlockData.makeYouTubeLounge(for: unitId)
    }

    public func deletePinnedMusic(baseURL: URL, bearerToken: String, id: String) async throws -> Bool {
        let key = hostKey(baseURL)
        let current = pinnedMusicByHost[key] ?? DemoFlockData.pinnedMusic
        let filtered = current.items.filter { $0.id != id }
        let removed = filtered.count != current.items.count
        let total = filtered.reduce(UInt64(0)) { $0 + $1.sizeBytes }
        pinnedMusicByHost[key] = PinnedMusicList(totalBytes: total, maxBytes: current.maxBytes, items: filtered)
        return removed
    }

    public func fetchDeviceLogs(
        baseURL: URL,
        bearerToken: String,
        severity: DeviceLogSeverityFilter,
        type: DeviceLogTypeFilter,
        timeframe: DeviceLogTimeframe,
        search: String?,
        limit: Int
    ) async throws -> DeviceLogsResponse {
        let unitId = hostKey(baseURL) == "192.0.2.11" ? DemoFlockData.livingRoomUnitId : DemoFlockData.kitchenUnitId
        return DemoFlockData.makeDeviceLogs(
            for: unitId,
            severity: severity,
            type: type,
            timeframe: timeframe,
            search: search,
            limit: limit
        )
    }
}

public extension DemoFlockData {
    static func makeDeviceLogs(
        for unitId: String,
        severity: DeviceLogSeverityFilter = .all,
        type: DeviceLogTypeFilter = .all,
        timeframe: DeviceLogTimeframe = .hour24,
        search: String? = nil,
        limit: Int = 200
    ) -> DeviceLogsResponse {
        let now = Date()
        let fmt = ISO8601DateFormatter()
        fmt.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        let unitName = unitId == livingRoomUnitId ? "Living Room" : "Kitchen"

        let seed: [UnifiedDeviceLogItem] = [
            UnifiedDeviceLogItem(
                id: "demo-log-1",
                timestamp: fmt.string(from: now.addingTimeInterval(-90)),
                severity: .warn,
                type: .log,
                category: "voice",
                event: "quack_voice_not_configured",
                title: "Voice Not Configured",
                summary: "openai_codex · Sign in with ChatGPT is not connected",
                target: "quack::core",
                message: "Project Quack voice not configured (provider=openai_codex): Sign in with ChatGPT is not connected on this display.",
                details: [
                    "provider": .string("openai_codex"),
                    "trigger": .string("wake"),
                    "reason": .string("Sign in with ChatGPT is not connected"),
                    "git_sha": .string("demo001")
                ]
            ),
            UnifiedDeviceLogItem(
                id: "demo-trace-1",
                timestamp: fmt.string(from: now.addingTimeInterval(-320)),
                severity: .info,
                type: .trace,
                category: "voice",
                event: "turn_trace",
                title: "Voice Turn #14 · OK",
                summary: "orin-voice-trilingual · TTFA 380ms · total 1.42s · 1 tool",
                target: "quack_agent::trace",
                message: "Voice turn #14 completed with status=ok (orin-voice-trilingual · TTFA 380ms · total 1.42s · 1 tool)",
                details: [
                    "turn_id": .int(14),
                    "status": .string("ok"),
                    "trigger": .string("wake"),
                    "voice_model_id": .string("orin-voice-trilingual"),
                    "ws_ready_ms": .int(92),
                    "end_of_speech_ms": .int(180),
                    "tool_call_ms": .int(240),
                    "tool_done_ms": .int(295),
                    "first_audio_ms": .int(380),
                    "total_ms": .int(1420),
                    "aec_erle_db": .double(12.4),
                    "mic_snr_db": .double(24.1),
                    "tools": .array([
                        .object(["tool": .string("timer.set"), "ok": .bool(true), "duration_ms": .int(55)])
                    ]),
                    "git_sha": .string("demo001")
                ]
            ),
            UnifiedDeviceLogItem(
                id: "demo-wake-1",
                timestamp: fmt.string(from: now.addingTimeInterval(-330)),
                severity: .info,
                type: .wake,
                category: "wake",
                event: "wake_detected",
                title: "Wake Detected · hey_quack",
                summary: "whisper_wake · score 1.48 / thr 0.54",
                target: "quack_agent::wake_telemetry",
                message: "Wake Detected · hey_quack (whisper_wake · score 1.48 / thr 0.54)",
                details: [
                    "kind": .string("wake_detected"),
                    "wake_engine": .string("whisper_wake"),
                    "wake_phrase_id": .string("hey_quack"),
                    "score": .double(1.48),
                    "threshold": .double(0.54),
                    "margin": .double(0.94),
                    "git_sha": .string("demo001")
                ]
            ),
            UnifiedDeviceLogItem(
                id: "demo-trace-2",
                timestamp: fmt.string(from: now.addingTimeInterval(-2400)),
                severity: .error,
                type: .trace,
                category: "voice",
                event: "turn_trace",
                title: "Voice Turn #11 · Error",
                summary: "orin-voice-trilingual · ws_timeout · total 4.10s",
                target: "quack_agent::trace",
                message: "Voice turn #11 completed with status=error (ws_timeout)",
                details: [
                    "turn_id": .int(11),
                    "status": .string("error"),
                    "error_kind": .string("ws_timeout"),
                    "voice_model_id": .string("orin-voice-trilingual"),
                    "total_ms": .int(4100),
                    "git_sha": .string("demo001")
                ]
            ),
            UnifiedDeviceLogItem(
                id: "demo-log-2",
                timestamp: fmt.string(from: now.addingTimeInterval(-7200)),
                severity: .info,
                type: .log,
                category: "audio",
                event: "audio_started",
                title: "Audio Started",
                summary: "alsa · dual_pre_beamform · stft_mvdr_cdr_256",
                target: "audio",
                message: "audio: started (alsa hw:0,0 period 960 frames, spatial stft_mvdr_cdr_256)",
                details: [
                    "backend": .string("alsa"),
                    "aec_mode": .string("dual_pre_beamform"),
                    "spatial_frontend": .string("stft_mvdr_cdr_256")
                ]
            )
        ]

        let cutoff = timeframe.intervalSeconds.map { now.addingTimeInterval(-$0) }
        let needle = search?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()

        let inWindow = seed.filter { item in
            if let cutoff, let date = item.date, date < cutoff {
                return false
            }
            if let needle, !needle.isEmpty {
                let hay = "\(item.title) \(item.summary) \(item.message) \(item.category) \(item.target) \(item.event ?? "")".lowercased()
                if !hay.contains(needle) {
                    return false
                }
            }
            return true
        }

        var bySeverity: [String: Int] = ["error": 0, "warn": 0, "info": 0, "debug": 0]
        var byType: [String: Int] = ["log": 0, "trace": 0, "wake": 0]
        for item in inWindow {
            bySeverity[item.severity.rawValue, default: 0] += 1
            byType[item.type.rawValue, default: 0] += 1
        }

        let filtered = inWindow.filter { severity.matches($0.severity) && type.matches($0.type) }
        let clampedLimit = max(1, min(limit, 500))
        let sliced = Array(filtered.prefix(clampedLimit))

        return DeviceLogsResponse(
            generatedAt: fmt.string(from: now),
            unitName: unitName,
            gitSha: "demo001",
            timeframe: timeframe.rawValue,
            totalMatched: filtered.count,
            truncated: filtered.count > clampedLimit,
            counts: DeviceLogsCounts(bySeverity: bySeverity, byType: byType),
            items: sliced
        )
    }
}
