// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation

// MARK: - Public /api/info

public struct UnitCapabilities: Codable, Hashable, Sendable {
    public let photos: Bool
    public let photoFocal: Bool
    public let photoMetadata: Bool
    public let stateStream: Bool
    public let oauth: Bool
    public let tools: Bool
    public let backup: Bool
    public let family: Bool
    public let linkedUnits: Bool
    public let homeAssistant: Bool

    enum CodingKeys: String, CodingKey {
        case photos, oauth, tools, backup, family
        case photoFocal = "photo_focal"
        case photoMetadata = "photo_metadata"
        case stateStream = "state_stream"
        case linkedUnits = "linked_units"
        case homeAssistant = "home_assistant"
    }

    public init(
        photos: Bool = true,
        photoFocal: Bool = true,
        photoMetadata: Bool = false,
        stateStream: Bool = false,
        oauth: Bool = true,
        tools: Bool = true,
        backup: Bool = true,
        family: Bool = true,
        linkedUnits: Bool = true,
        homeAssistant: Bool = true
    ) {
        self.photos = photos
        self.photoFocal = photoFocal
        self.photoMetadata = photoMetadata
        self.stateStream = stateStream
        self.oauth = oauth
        self.tools = tools
        self.backup = backup
        self.family = family
        self.linkedUnits = linkedUnits
        self.homeAssistant = homeAssistant
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        photos = try c.decodeIfPresent(Bool.self, forKey: .photos) ?? false
        photoMetadata = try c.decodeIfPresent(Bool.self, forKey: .photoMetadata) ?? false
        stateStream = try c.decodeIfPresent(Bool.self, forKey: .stateStream) ?? false
        photoFocal = try c.decodeIfPresent(Bool.self, forKey: .photoFocal) ?? false
        oauth = try c.decodeIfPresent(Bool.self, forKey: .oauth) ?? false
        tools = try c.decodeIfPresent(Bool.self, forKey: .tools) ?? false
        backup = try c.decodeIfPresent(Bool.self, forKey: .backup) ?? false
        family = try c.decodeIfPresent(Bool.self, forKey: .family) ?? false
        linkedUnits = try c.decodeIfPresent(Bool.self, forKey: .linkedUnits) ?? false
        homeAssistant = try c.decodeIfPresent(Bool.self, forKey: .homeAssistant) ?? false
    }
}

public enum DeviceRole: String, Codable, Hashable, Sendable {
    case owner
    case member
}

public struct DirectEndpointSummary: Codable, Hashable, Sendable {
    public let kind: String // "lan" | "tailnet"
    public let url: String

    public init(kind: String, url: String) {
        self.kind = kind
        self.url = url
    }
}

public struct UnitInfoResponse: Codable, Hashable, Sendable {
    public let name: String
    public let unitId: String?
    public let friendlyUrl: String?
    public let version: String
    public let paired: Bool
    public let role: DeviceRole?
    public let capabilities: UnitCapabilities
    public let endpoints: [DirectEndpointSummary]

    enum CodingKeys: String, CodingKey {
        case name
        case unitId = "unit_id"
        case friendlyUrl = "friendly_url"
        case version
        case paired
        case role
        case capabilities
        case endpoints
    }

    public init(
        name: String,
        unitId: String?,
        friendlyUrl: String?,
        version: String,
        paired: Bool,
        role: DeviceRole?,
        capabilities: UnitCapabilities = UnitCapabilities(),
        endpoints: [DirectEndpointSummary] = []
    ) {
        self.name = name
        self.unitId = unitId
        self.friendlyUrl = friendlyUrl
        self.version = version
        self.paired = paired
        self.role = role
        self.capabilities = capabilities
        self.endpoints = endpoints
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        name = try c.decodeIfPresent(String.self, forKey: .name) ?? "Quack"
        unitId = try c.decodeIfPresent(String.self, forKey: .unitId)
        friendlyUrl = try c.decodeIfPresent(String.self, forKey: .friendlyUrl)
        version = try c.decodeIfPresent(String.self, forKey: .version) ?? "0.1.0"
        paired = try c.decodeIfPresent(Bool.self, forKey: .paired) ?? false
        role = try c.decodeIfPresent(DeviceRole.self, forKey: .role)
        capabilities = try c.decodeIfPresent(UnitCapabilities.self, forKey: .capabilities) ?? UnitCapabilities()
        endpoints = try c.decodeIfPresent([DirectEndpointSummary].self, forKey: .endpoints) ?? []
    }
}

// MARK: - Authenticated /api/state

public struct CompanionUnitIdentity: Codable, Hashable, Sendable {
    public let name: String
    public let unitId: String
    public let friendlyUrl: String
    public let version: String?
    public let endpoints: [DirectEndpointSummary]

    enum CodingKeys: String, CodingKey {
        case name
        case unitId = "unit_id"
        case friendlyUrl = "friendly_url"
        case version
        case endpoints
    }

    public init(
        name: String,
        unitId: String,
        friendlyUrl: String,
        version: String? = nil,
        endpoints: [DirectEndpointSummary] = []
    ) {
        self.name = name
        self.unitId = unitId
        self.friendlyUrl = friendlyUrl
        self.version = version
        self.endpoints = endpoints
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        name = try c.decodeIfPresent(String.self, forKey: .name) ?? "Quack"
        unitId = try c.decodeIfPresent(String.self, forKey: .unitId) ?? ""
        friendlyUrl = try c.decodeIfPresent(String.self, forKey: .friendlyUrl) ?? ""
        version = try c.decodeIfPresent(String.self, forKey: .version)
        endpoints = try c.decodeIfPresent([DirectEndpointSummary].self, forKey: .endpoints) ?? []
    }
}

public struct CurrentDeviceIdentity: Codable, Hashable, Sendable {
    public let id: String
    public let deviceName: String
    public let role: DeviceRole

    enum CodingKeys: String, CodingKey {
        case id
        case deviceName = "device_name"
        case role
    }

    public init(id: String, deviceName: String, role: DeviceRole) {
        self.id = id
        self.deviceName = deviceName
        self.role = role
    }
}

public struct PairedDeviceSummary: Codable, Identifiable, Hashable, Sendable {
    public let id: String
    public let deviceName: String
    public let clientKind: String
    public let role: DeviceRole
    public let pairedAt: UInt64
    public let lastSeenAt: UInt64

    enum CodingKeys: String, CodingKey {
        case id
        case deviceName = "device_name"
        case clientKind = "client_kind"
        case role
        case pairedAt = "paired_at"
        case lastSeenAt = "last_seen_at"
    }

    public init(
        id: String,
        deviceName: String,
        clientKind: String,
        role: DeviceRole,
        pairedAt: UInt64,
        lastSeenAt: UInt64
    ) {
        self.id = id
        self.deviceName = deviceName
        self.clientKind = clientKind
        self.role = role
        self.pairedAt = pairedAt
        self.lastSeenAt = lastSeenAt
    }
}

public struct LocaleSettings: Codable, Hashable, Sendable {
    public var uiLanguage: String
    public var spokenLanguages: [String]
    public var followSpokenLanguage: Bool

    enum CodingKeys: String, CodingKey {
        case uiLanguage = "ui_language"
        case spokenLanguages = "spoken_languages"
        case followSpokenLanguage = "follow_spoken_language"
    }

    public init(uiLanguage: String = "en", spokenLanguages: [String] = ["en"], followSpokenLanguage: Bool = true) {
        self.uiLanguage = uiLanguage
        self.spokenLanguages = spokenLanguages
        self.followSpokenLanguage = followSpokenLanguage
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        uiLanguage = try c.decodeIfPresent(String.self, forKey: .uiLanguage) ?? "en"
        spokenLanguages = try c.decodeIfPresent([String].self, forKey: .spokenLanguages) ?? ["en"]
        followSpokenLanguage = try c.decodeIfPresent(Bool.self, forKey: .followSpokenLanguage) ?? true
    }
}

public enum QuackClockFace: String, Codable, CaseIterable, Hashable, Sendable, Identifiable {
    case flip
    case minimal = "mint_light"
    case analog
    case night

    public var id: String { rawValue }

    public var displayName: String {
        switch self {
        case .flip: "Flip"
        case .minimal: "Minimal"
        case .analog: "Analog"
        case .night: "Night"
        }
    }

    public static func parse(_ raw: String?) -> QuackClockFace {
        switch (raw ?? "").lowercased() {
        case "flip": .flip
        case "mint_light", "mint", "minimal": .minimal
        case "analog": .analog
        case "night": .night
        default: .flip
        }
    }
}

public enum QuackFocusMode: String, Codable, CaseIterable, Hashable, Sendable, Identifiable {
    case off
    case doNotDisturb = "do_not_disturb"
    case sleep

    public var id: String { rawValue }

    public var displayName: String {
        switch self {
        case .off: "Off"
        case .doNotDisturb: "Do not disturb"
        case .sleep: "Sleep"
        }
    }

    public static func parse(_ raw: String?) -> QuackFocusMode {
        switch (raw ?? "").lowercased() {
        case "do_not_disturb", "dnd": .doNotDisturb
        case "sleep", "night": .sleep
        default: .off
        }
    }
}

public enum ScreensaverStyle: String, Codable, CaseIterable, Hashable, Sendable, Identifiable {
    case memories
    case classic
    case diptych

    public var id: String { rawValue }

    public var displayName: String {
        switch self {
        case .memories: "Auto"
        case .classic: "Single"
        case .diptych: "Split"
        }
    }
}

public struct DeviceSettingsSnapshot: Codable, Hashable, Sendable {
    public var revision: UInt64
    public var volume: Int
    public var brightness: Int
    public var nightMode: Bool
    public var focusMode: String
    public var clockFace: String
    public var accent: String
    public var muted: Bool
    public var activeApp: String
    public var orientationMode: String
    public var locale: LocaleSettings
    public var wakeSensitivity: String
    public var wakeChime: Bool
    public var thinkingChime: Bool
    public var conversationEndChime: Bool
    public var activeWakeWords: [String]
    public var screensaverEnabled: Bool
    public var screensaverIdleSeconds: Int
    public var screensaverSlideSeconds: Int
    public var screensaverStyle: String
    public var screensaverAlbumMix: String
    public var screensaverShowClock: Bool
    public var screensaverShowCaption: Bool
    public var screensaverOnThisDay: Bool
    public var presenceAutoWake: Bool
    public var presenceDarkSleep: Bool
    public var presenceWaveGestures: Bool
    public var morningWeatherEnabled: Bool
    public var weatherLocationName: String?
    public var weatherFahrenheit: Bool?
    public var monthlyBudgetUsd: Double?
    public var budgetResetDay: Int
    public var voiceProvider: String
    public var imageProvider: String?
    public var codexVoice: String
    public var xaiVoice: String
    public var homeOverrides: [String]

    enum CodingKeys: String, CodingKey {
        case revision, volume, brightness, accent, muted, locale
        case nightMode = "night_mode"
        case focusMode = "focus_mode"
        case clockFace = "clock_face"
        case activeApp = "active_app"
        case orientationMode = "orientation_mode"
        case wakeSensitivity = "wake_sensitivity"
        case wakeChime = "wake_chime"
        case thinkingChime = "thinking_chime"
        case conversationEndChime = "conversation_end_chime"
        case activeWakeWords = "active_wake_words"
        case screensaverEnabled = "screensaver_enabled"
        case screensaverIdleSeconds = "screensaver_idle_seconds"
        case screensaverSlideSeconds = "screensaver_slide_seconds"
        case screensaverStyle = "screensaver_style"
        case screensaverAlbumMix = "screensaver_album_mix"
        case screensaverShowClock = "screensaver_show_clock"
        case screensaverShowCaption = "screensaver_show_caption"
        case screensaverOnThisDay = "screensaver_on_this_day"
        case presenceAutoWake = "presence_auto_wake"
        case presenceDarkSleep = "presence_dark_sleep"
        case presenceWaveGestures = "presence_wave_gestures"
        case morningWeatherEnabled = "morning_weather_enabled"
        case weatherLocationName = "weather_location_name"
        case weatherFahrenheit = "weather_fahrenheit"
        case monthlyBudgetUsd = "monthly_budget_usd"
        case budgetResetDay = "budget_reset_day"
        case voiceProvider = "voice_provider"
        case imageProvider = "image_provider"
        case codexVoice = "codex_voice"
        case xaiVoice = "xai_voice"
        case homeOverrides = "home_overrides"
    }

    public init(
        revision: UInt64 = 1,
        volume: Int = 65,
        brightness: Int = 80,
        nightMode: Bool = false,
        focusMode: String = "off",
        clockFace: String = "flip",
        accent: String = "citrus",
        muted: Bool = false,
        activeApp: String = "clock",
        orientationMode: String = "auto",
        locale: LocaleSettings = LocaleSettings(),
        wakeSensitivity: String = "normal",
        wakeChime: Bool = true,
        thinkingChime: Bool = true,
        conversationEndChime: Bool = false,
        activeWakeWords: [String] = ["hey_quack"],
        screensaverEnabled: Bool = true,
        screensaverIdleSeconds: Int = 60,
        screensaverSlideSeconds: Int = 18,
        screensaverStyle: String = "memories",
        screensaverAlbumMix: String = "alternate",
        screensaverShowClock: Bool = true,
        screensaverShowCaption: Bool = true,
        screensaverOnThisDay: Bool = true,
        presenceAutoWake: Bool = true,
        presenceDarkSleep: Bool = false,
        presenceWaveGestures: Bool = true,
        morningWeatherEnabled: Bool = true,
        weatherLocationName: String? = nil,
        weatherFahrenheit: Bool? = nil,
        monthlyBudgetUsd: Double? = nil,
        budgetResetDay: Int = 1,
        voiceProvider: String = "auto",
        imageProvider: String? = nil,
        codexVoice: String = "sol",
        xaiVoice: String = "ara",
        homeOverrides: [String] = []
    ) {
        self.revision = revision
        self.volume = volume
        self.brightness = brightness
        self.nightMode = nightMode
        self.focusMode = focusMode
        self.clockFace = clockFace
        self.accent = accent
        self.muted = muted
        self.activeApp = activeApp
        self.orientationMode = orientationMode
        self.locale = locale
        self.wakeSensitivity = wakeSensitivity
        self.wakeChime = wakeChime
        self.thinkingChime = thinkingChime
        self.conversationEndChime = conversationEndChime
        self.activeWakeWords = activeWakeWords
        self.screensaverEnabled = screensaverEnabled
        self.screensaverIdleSeconds = screensaverIdleSeconds
        self.screensaverSlideSeconds = screensaverSlideSeconds
        self.screensaverStyle = screensaverStyle
        self.screensaverAlbumMix = screensaverAlbumMix
        self.screensaverShowClock = screensaverShowClock
        self.screensaverShowCaption = screensaverShowCaption
        self.screensaverOnThisDay = screensaverOnThisDay
        self.presenceAutoWake = presenceAutoWake
        self.presenceDarkSleep = presenceDarkSleep
        self.presenceWaveGestures = presenceWaveGestures
        self.morningWeatherEnabled = morningWeatherEnabled
        self.weatherLocationName = weatherLocationName
        self.weatherFahrenheit = weatherFahrenheit
        self.monthlyBudgetUsd = monthlyBudgetUsd
        self.budgetResetDay = budgetResetDay
        self.voiceProvider = voiceProvider
        self.imageProvider = imageProvider
        self.codexVoice = codexVoice
        self.xaiVoice = xaiVoice
        self.homeOverrides = homeOverrides
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        revision = try c.decodeIfPresent(UInt64.self, forKey: .revision) ?? 1
        volume = try c.decodeIfPresent(Int.self, forKey: .volume) ?? 65
        brightness = try c.decodeIfPresent(Int.self, forKey: .brightness) ?? 80
        nightMode = try c.decodeIfPresent(Bool.self, forKey: .nightMode) ?? false
        focusMode = try c.decodeIfPresent(String.self, forKey: .focusMode) ?? (nightMode ? "sleep" : "off")
        clockFace = try c.decodeIfPresent(String.self, forKey: .clockFace) ?? "flip"
        accent = try c.decodeIfPresent(String.self, forKey: .accent) ?? "citrus"
        muted = try c.decodeIfPresent(Bool.self, forKey: .muted) ?? false
        activeApp = try c.decodeIfPresent(String.self, forKey: .activeApp) ?? "clock"
        orientationMode = try c.decodeIfPresent(String.self, forKey: .orientationMode) ?? "auto"
        locale = try c.decodeIfPresent(LocaleSettings.self, forKey: .locale) ?? LocaleSettings()
        wakeSensitivity = try c.decodeIfPresent(String.self, forKey: .wakeSensitivity) ?? "normal"
        wakeChime = try c.decodeIfPresent(Bool.self, forKey: .wakeChime) ?? true
        thinkingChime = try c.decodeIfPresent(Bool.self, forKey: .thinkingChime) ?? true
        conversationEndChime = try c.decodeIfPresent(Bool.self, forKey: .conversationEndChime) ?? false
        activeWakeWords = try c.decodeIfPresent([String].self, forKey: .activeWakeWords) ?? []
        screensaverEnabled = try c.decodeIfPresent(Bool.self, forKey: .screensaverEnabled) ?? false
        screensaverIdleSeconds = try c.decodeIfPresent(Int.self, forKey: .screensaverIdleSeconds) ?? 60
        screensaverSlideSeconds = try c.decodeIfPresent(Int.self, forKey: .screensaverSlideSeconds) ?? 18
        screensaverStyle = try c.decodeIfPresent(String.self, forKey: .screensaverStyle) ?? "memories"
        screensaverAlbumMix = try c.decodeIfPresent(String.self, forKey: .screensaverAlbumMix) ?? "alternate"
        screensaverShowClock = try c.decodeIfPresent(Bool.self, forKey: .screensaverShowClock) ?? true
        screensaverShowCaption = try c.decodeIfPresent(Bool.self, forKey: .screensaverShowCaption) ?? true
        screensaverOnThisDay = try c.decodeIfPresent(Bool.self, forKey: .screensaverOnThisDay) ?? true
        presenceAutoWake = try c.decodeIfPresent(Bool.self, forKey: .presenceAutoWake) ?? true
        presenceDarkSleep = try c.decodeIfPresent(Bool.self, forKey: .presenceDarkSleep) ?? false
        presenceWaveGestures = try c.decodeIfPresent(Bool.self, forKey: .presenceWaveGestures) ?? true
        morningWeatherEnabled = try c.decodeIfPresent(Bool.self, forKey: .morningWeatherEnabled) ?? true
        weatherLocationName = try c.decodeIfPresent(String.self, forKey: .weatherLocationName)
        weatherFahrenheit = try c.decodeIfPresent(Bool.self, forKey: .weatherFahrenheit)
        monthlyBudgetUsd = try c.decodeIfPresent(Double.self, forKey: .monthlyBudgetUsd)
        budgetResetDay = try c.decodeIfPresent(Int.self, forKey: .budgetResetDay) ?? 1
        voiceProvider = try c.decodeIfPresent(String.self, forKey: .voiceProvider) ?? "auto"
        imageProvider = try c.decodeIfPresent(String.self, forKey: .imageProvider)
        codexVoice = try c.decodeIfPresent(String.self, forKey: .codexVoice) ?? "sol"
        xaiVoice = try c.decodeIfPresent(String.self, forKey: .xaiVoice) ?? "ara"
        homeOverrides = try c.decodeIfPresent([String].self, forKey: .homeOverrides) ?? []
    }

    public func isOverridingHome(_ key: HomeOverrideKey) -> Bool {
        homeOverrides.contains(key.rawValue)
    }

    public func isFollowingHome(_ key: HomeOverrideKey) -> Bool {
        !isOverridingHome(key)
    }

    public var isFollowingHomeLook: Bool {
        isFollowingHome(.palette) && isFollowingHome(.clockFace)
    }

    public var isFollowingHomeScreensaver: Bool {
        isFollowingHome(.screensaver)
    }

    public var isFollowingHomeVoice: Bool {
        isFollowingHome(.voiceProvider)
    }

    public var resolvedPalette: QuackPaletteID {
        let isSleep = QuackFocusMode.parse(focusMode) == .sleep || nightMode
        return QuackPaletteID.resolve(fromBackend: accent, isNight: isSleep)
    }

    public var resolvedDayPalette: QuackPaletteID {
        QuackPaletteID.resolve(fromBackend: accent, isNight: false)
    }

    public var resolvedFocus: QuackFocusMode {
        QuackFocusMode.parse(focusMode)
    }

    public var resolvedClockFace: QuackClockFace {
        QuackClockFace.parse(clockFace)
    }
}

/// Settings fields that a single display may pin locally instead of following its `QuackHome` default.
/// Matches `HOME_OVERRIDE_KEYS` in `crates/quack-agent/src/state.rs`.
public enum HomeOverrideKey: String, CaseIterable, Codable, Hashable, Identifiable, Sendable {
    case palette
    case clockFace = "clock_face"
    case screensaver
    case voiceProvider = "voice_provider"

    public var id: String { rawValue }

    public var displayName: String {
        switch self {
        case .palette: "Theme"
        case .clockFace: "Clock Face"
        case .screensaver: "Screensaver"
        case .voiceProvider: "Voice Route"
        }
    }
}

public struct SettingsWrapperResponse: Codable, Hashable, Sendable {
    public var settings: DeviceSettingsSnapshot
    public var undoDepth: Int

    enum CodingKeys: String, CodingKey {
        case settings
        case undoDepth = "undo_depth"
    }

    public init(settings: DeviceSettingsSnapshot = DeviceSettingsSnapshot(), undoDepth: Int = 0) {
        self.settings = settings
        self.undoDepth = undoDepth
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        settings = try c.decodeIfPresent(DeviceSettingsSnapshot.self, forKey: .settings) ?? DeviceSettingsSnapshot()
        undoDepth = try c.decodeIfPresent(Int.self, forKey: .undoDepth) ?? 0
    }
}

public struct DeviceStatusSnapshot: Codable, Hashable, Sendable {
    public var activeApp: String
    public var clockFace: String
    public var accent: String
    public var palette: String?
    public var volume: Int
    public var brightness: Int
    public var nightMode: Bool
    public var focusMode: String
    public var muted: Bool
    public var revision: UInt64
    public var activeTimers: Int
    public var homeConfigured: Bool
    public var linkedUnitsCount: Int

    enum CodingKeys: String, CodingKey {
        case accent, palette, volume, brightness, muted, revision
        case activeApp = "active_app"
        case clockFace = "clock_face"
        case nightMode = "night_mode"
        case focusMode = "focus_mode"
        case activeTimers = "active_timers"
        case homeConfigured = "home_configured"
        case linkedUnitsCount = "linked_units_count"
    }

    public init(
        activeApp: String = "clock",
        clockFace: String = "flip",
        accent: String = "citrus",
        palette: String? = "citrus",
        volume: Int = 65,
        brightness: Int = 80,
        nightMode: Bool = false,
        focusMode: String = "off",
        muted: Bool = false,
        revision: UInt64 = 1,
        activeTimers: Int = 0,
        homeConfigured: Bool = false,
        linkedUnitsCount: Int = 0
    ) {
        self.activeApp = activeApp
        self.clockFace = clockFace
        self.accent = accent
        self.palette = palette
        self.volume = volume
        self.brightness = brightness
        self.nightMode = nightMode
        self.focusMode = focusMode
        self.muted = muted
        self.revision = revision
        self.activeTimers = activeTimers
        self.homeConfigured = homeConfigured
        self.linkedUnitsCount = linkedUnitsCount
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        activeApp = try c.decodeIfPresent(String.self, forKey: .activeApp) ?? "clock"
        clockFace = try c.decodeIfPresent(String.self, forKey: .clockFace) ?? "flip"
        accent = try c.decodeIfPresent(String.self, forKey: .accent) ?? "citrus"
        palette = try c.decodeIfPresent(String.self, forKey: .palette)
        volume = try c.decodeIfPresent(Int.self, forKey: .volume) ?? 65
        brightness = try c.decodeIfPresent(Int.self, forKey: .brightness) ?? 80
        nightMode = try c.decodeIfPresent(Bool.self, forKey: .nightMode) ?? false
        focusMode = try c.decodeIfPresent(String.self, forKey: .focusMode) ?? "off"
        muted = try c.decodeIfPresent(Bool.self, forKey: .muted) ?? false
        revision = try c.decodeIfPresent(UInt64.self, forKey: .revision) ?? 1
        activeTimers = try c.decodeIfPresent(Int.self, forKey: .activeTimers) ?? 0
        homeConfigured = try c.decodeIfPresent(Bool.self, forKey: .homeConfigured) ?? false
        linkedUnitsCount = try c.decodeIfPresent(Int.self, forKey: .linkedUnitsCount) ?? 0
    }
}

// MARK: - Screensaver & Albums

public struct AlbumSummary: Codable, Identifiable, Hashable, Sendable {
    public let id: String
    public let label: String
    public let kind: String
    public let enabled: Bool
    public let priority: Int
    public let photoCount: Int
    public let cachedCount: Int
    public let lastSyncEpoch: Int64?
    public let lastError: String?

    enum CodingKeys: String, CodingKey {
        case id, label, kind, enabled, priority
        case photoCount = "photo_count"
        case cachedCount = "cached_count"
        case lastSyncEpoch = "last_sync_epoch"
        case lastError = "last_error"
    }

    public init(
        id: String,
        label: String,
        kind: String,
        enabled: Bool = true,
        priority: Int = 10,
        photoCount: Int = 0,
        cachedCount: Int = 0,
        lastSyncEpoch: Int64? = nil,
        lastError: String? = nil
    ) {
        self.id = id
        self.label = label
        self.kind = kind
        self.enabled = enabled
        self.priority = priority
        self.photoCount = photoCount
        self.cachedCount = cachedCount
        self.lastSyncEpoch = lastSyncEpoch
        self.lastError = lastError
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        label = try c.decodeIfPresent(String.self, forKey: .label) ?? id
        kind = try c.decodeIfPresent(String.self, forKey: .kind) ?? "local_folder"
        enabled = try c.decodeIfPresent(Bool.self, forKey: .enabled) ?? true
        priority = try c.decodeIfPresent(Int.self, forKey: .priority) ?? 20
        photoCount = try c.decodeIfPresent(Int.self, forKey: .photoCount) ?? 0
        cachedCount = try c.decodeIfPresent(Int.self, forKey: .cachedCount) ?? 0
        lastSyncEpoch = try c.decodeIfPresent(Int64.self, forKey: .lastSyncEpoch)
        lastError = try c.decodeIfPresent(String.self, forKey: .lastError)
    }

    public var isCompanionUploaded: Bool {
        id.hasPrefix("companion_")
    }

    public var companionSlug: String? {
        guard id.hasPrefix("companion_") else { return nil }
        return String(id.dropFirst("companion_".count))
    }

    public var sourceBadge: String {
        if isCompanionUploaded { return "iPhone" }
        switch kind {
        case "icloud_shared_album": return "iCloud"
        case "google_photos_shared_album": return "Google Photos"
        case "local_folder": return "Local"
        case "http_plugin": return "Plugin"
        default: return kind
        }
    }
}

public struct SlidePhotoSummary: Codable, Hashable, Sendable {
    public let albumId: String?
    public let albumLabel: String?
    public let caption: String?
    public let locationLabel: String?
    public let yearsAgo: Int?

    enum CodingKeys: String, CodingKey {
        case albumId = "album_id"
        case albumLabel = "album_label"
        case caption
        case locationLabel = "location_label"
        case yearsAgo = "years_ago"
    }

    public init(
        albumId: String? = nil,
        albumLabel: String? = nil,
        caption: String? = nil,
        locationLabel: String? = nil,
        yearsAgo: Int? = nil
    ) {
        self.albumId = albumId
        self.albumLabel = albumLabel
        self.caption = caption
        self.locationLabel = locationLabel
        self.yearsAgo = yearsAgo
    }
}

public struct CurrentSlideSummary: Codable, Hashable, Sendable {
    public let layout: String?
    public let primary: SlidePhotoSummary?

    public init(layout: String? = nil, primary: SlidePhotoSummary? = nil) {
        self.layout = layout
        self.primary = primary
    }
}

public struct ScreensaverStatusSnapshot: Codable, Hashable, Sendable {
    public var enabled: Bool
    public var active: Bool
    public var paused: Bool
    public var style: String
    public var slideSeconds: Int
    public var idleSeconds: Int
    public var albumMix: String
    public var showClock: Bool
    public var showCaption: Bool
    public var onThisDayPriority: Bool
    public var onThisDayCount: Int
    public var selectedAlbums: [String]
    public var albums: [AlbumSummary]
    public var currentSlide: CurrentSlideSummary?
    public var photoCount: Int
    public var hiddenCount: Int
    public var hiddenPeople: [String]

    enum CodingKeys: String, CodingKey {
        case enabled, active, paused, style, albums
        case slideSeconds = "slide_seconds"
        case idleSeconds = "idle_seconds"
        case albumMix = "album_mix"
        case showClock = "show_clock"
        case showCaption = "show_caption"
        case onThisDayPriority = "on_this_day_priority"
        case onThisDayCount = "on_this_day_count"
        case selectedAlbums = "selected_albums"
        case currentSlide = "current_slide"
        case photoCount = "photo_count"
        case hiddenCount = "hidden_count"
        case hiddenPeople = "hidden_people"
    }

    public init(
        enabled: Bool = false,
        active: Bool = false,
        paused: Bool = false,
        style: String = "memories",
        slideSeconds: Int = 18,
        idleSeconds: Int = 60,
        albumMix: String = "alternate",
        showClock: Bool = true,
        showCaption: Bool = true,
        onThisDayPriority: Bool = true,
        onThisDayCount: Int = 0,
        selectedAlbums: [String] = [],
        albums: [AlbumSummary] = [],
        currentSlide: CurrentSlideSummary? = nil,
        photoCount: Int = 0,
        hiddenCount: Int = 0,
        hiddenPeople: [String] = []
    ) {
        self.enabled = enabled
        self.active = active
        self.paused = paused
        self.style = style
        self.slideSeconds = slideSeconds
        self.idleSeconds = idleSeconds
        self.albumMix = albumMix
        self.showClock = showClock
        self.showCaption = showCaption
        self.onThisDayPriority = onThisDayPriority
        self.onThisDayCount = onThisDayCount
        self.selectedAlbums = selectedAlbums
        self.albums = albums
        self.currentSlide = currentSlide
        self.photoCount = photoCount
        self.hiddenCount = hiddenCount
        self.hiddenPeople = hiddenPeople
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        enabled = try c.decodeIfPresent(Bool.self, forKey: .enabled) ?? false
        active = try c.decodeIfPresent(Bool.self, forKey: .active) ?? false
        paused = try c.decodeIfPresent(Bool.self, forKey: .paused) ?? false
        style = try c.decodeIfPresent(String.self, forKey: .style) ?? "memories"
        slideSeconds = try c.decodeIfPresent(Int.self, forKey: .slideSeconds) ?? 18
        idleSeconds = try c.decodeIfPresent(Int.self, forKey: .idleSeconds) ?? 60
        albumMix = try c.decodeIfPresent(String.self, forKey: .albumMix) ?? "alternate"
        showClock = try c.decodeIfPresent(Bool.self, forKey: .showClock) ?? true
        showCaption = try c.decodeIfPresent(Bool.self, forKey: .showCaption) ?? true
        onThisDayPriority = try c.decodeIfPresent(Bool.self, forKey: .onThisDayPriority) ?? true
        onThisDayCount = try c.decodeIfPresent(Int.self, forKey: .onThisDayCount) ?? 0
        selectedAlbums = try c.decodeIfPresent([String].self, forKey: .selectedAlbums) ?? []
        albums = try c.decodeIfPresent([AlbumSummary].self, forKey: .albums) ?? []
        currentSlide = try c.decodeIfPresent(CurrentSlideSummary.self, forKey: .currentSlide)
        photoCount = try c.decodeIfPresent(Int.self, forKey: .photoCount) ?? 0
        hiddenCount = try c.decodeIfPresent(Int.self, forKey: .hiddenCount) ?? 0
        hiddenPeople = try c.decodeIfPresent([String].self, forKey: .hiddenPeople) ?? []
    }
}

// MARK: - Accounts, Music, Wake, Voice Memory, Family, Backup

public struct AIProviderStatus: Codable, Identifiable, Hashable, Sendable {
    public let id: String
    public let label: String
    public let configured: Bool
    public let source: String?
    public let hint: String?
    public let updatedAt: UInt64?

    enum CodingKeys: String, CodingKey {
        case id, label, configured, source, hint
        case updatedAt = "updated_at"
    }

    public init(
        id: String,
        label: String,
        configured: Bool,
        source: String? = nil,
        hint: String? = nil,
        updatedAt: UInt64? = nil
    ) {
        self.id = id
        self.label = label
        self.configured = configured
        self.source = source
        self.hint = hint
        self.updatedAt = updatedAt
    }

    public var supportsOAuth: Bool {
        id == "openai" || id == "openrouter"
    }
}

public struct AIAuthStatusSnapshot: Codable, Hashable, Sendable {
    public let providers: [AIProviderStatus]

    public init(providers: [AIProviderStatus] = []) {
        self.providers = providers
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        providers = try c.decodeIfPresent([AIProviderStatus].self, forKey: .providers) ?? []
    }
}

/// Device-code subscription sign-in providers supported by Quack Live Voice.
public enum VoiceDeviceAuthKind: String, CaseIterable, Codable, Hashable, Identifiable, Sendable {
    case openaiCodex = "openai_codex"
    case xaiOauth = "xai_oauth"

    public var id: String { rawValue }

    public var displayTitle: String {
        switch self {
        case .openaiCodex: "ChatGPT"
        case .xaiOauth: "xAI Grok"
        }
    }

    public var signInTitle: String {
        switch self {
        case .openaiCodex: "Sign in with ChatGPT"
        case .xaiOauth: "Sign in with xAI"
        }
    }

    public var subtitle: String {
        switch self {
        case .openaiCodex: "ChatGPT subscription · Live Voice"
        case .xaiOauth: "SuperGrok / X · Grok Voice"
        }
    }

    public var startPath: String {
        switch self {
        case .openaiCodex: "api/auth/codex/device/start"
        case .xaiOauth: "api/auth/xai/device/start"
        }
    }

    public var pollPath: String {
        switch self {
        case .openaiCodex: "api/auth/codex/device/poll"
        case .xaiOauth: "api/auth/xai/device/poll"
        }
    }

    public var defaultVerificationURL: String {
        switch self {
        case .openaiCodex: "https://auth.openai.com/codex/device"
        case .xaiOauth: "https://accounts.x.ai/device"
        }
    }
}

public struct VoiceDeviceCodeChallenge: Codable, Hashable, Identifiable, Sendable {
    public let kind: VoiceDeviceAuthKind
    public let userCode: String
    public let verificationUrl: String
    public let verificationUri: String?
    public let intervalSecs: Int
    public let expiresAt: UInt64

    public var id: String { "\(kind.rawValue):\(userCode):\(expiresAt)" }

    public var preferredVerificationURLString: String {
        let primary = verificationUrl.trimmingCharacters(in: .whitespacesAndNewlines)
        if !primary.isEmpty { return primary }
        if let fallback = verificationUri?.trimmingCharacters(in: .whitespacesAndNewlines), !fallback.isEmpty {
            return fallback
        }
        return kind.defaultVerificationURL
    }

    public var safePollIntervalSeconds: Int {
        max(2, min(intervalSecs, 30))
    }

    public init(
        kind: VoiceDeviceAuthKind,
        userCode: String,
        verificationUrl: String,
        verificationUri: String? = nil,
        intervalSecs: Int = 5,
        expiresAt: UInt64
    ) {
        self.kind = kind
        self.userCode = userCode
        self.verificationUrl = verificationUrl
        self.verificationUri = verificationUri
        self.intervalSecs = intervalSecs
        self.expiresAt = expiresAt
    }
}

public struct VoiceDeviceCodePollResponse: Codable, Hashable, Sendable {
    public enum Outcome: Equatable, Sendable {
        case pending
        case slowDown(extraSecs: Int)
        case authorized(AIAuthStatusSnapshot?)
    }

    public let ok: Bool
    public let status: String
    public let extraSecs: Int?
    public let auth: AIAuthStatusSnapshot?

    enum CodingKeys: String, CodingKey {
        case ok, status, auth
        case extraSecs = "extra_secs"
    }

    public init(
        ok: Bool = true,
        status: String,
        extraSecs: Int? = nil,
        auth: AIAuthStatusSnapshot? = nil
    ) {
        self.ok = ok
        self.status = status
        self.extraSecs = extraSecs
        self.auth = auth
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        ok = try c.decodeIfPresent(Bool.self, forKey: .ok) ?? true
        status = try c.decodeIfPresent(String.self, forKey: .status) ?? "pending"
        extraSecs = try c.decodeIfPresent(Int.self, forKey: .extraSecs)
        auth = try c.decodeIfPresent(AIAuthStatusSnapshot.self, forKey: .auth)
    }

    public var outcome: Outcome {
        switch status.lowercased() {
        case "authorized":
            return .authorized(auth)
        case "slow_down":
            return .slowDown(extraSecs: max(1, extraSecs ?? 5))
        default:
            return .pending
        }
    }
}

public struct VoiceProviderPreferences: Codable, Hashable, Sendable {
    public let voiceProvider: String
    public let codexVoice: String
    public let xaiVoice: String

    enum CodingKeys: String, CodingKey {
        case voiceProvider = "voice_provider"
        case codexVoice = "codex_voice"
        case xaiVoice = "xai_voice"
    }

    public init(
        voiceProvider: String = "auto",
        codexVoice: String = "sol",
        xaiVoice: String = "ara"
    ) {
        self.voiceProvider = voiceProvider
        self.codexVoice = codexVoice
        self.xaiVoice = xaiVoice
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        voiceProvider = try c.decodeIfPresent(String.self, forKey: .voiceProvider) ?? "auto"
        codexVoice = try c.decodeIfPresent(String.self, forKey: .codexVoice) ?? "sol"
        xaiVoice = try c.decodeIfPresent(String.self, forKey: .xaiVoice) ?? "ara"
    }

    public static let chatgptLiveVoices: [String] = [
        "sol", "arbor", "breeze", "cove", "ember", "juniper", "maple", "spruce", "vale"
    ]

    public static let xaiLiveVoices: [String] = [
        "ara", "eve", "rex", "sal", "leo"
    ]

    public static let localCanonicalVoices: [String] = [
        "serena", "ryan", "aiden", "vivian"
    ]

    public static let geminiLiveVoices: [String] = [
        "Kore", "Aoede", "Puck", "Charon", "Fenrir"
    ]
}

public enum ImageProviderOption: String, CaseIterable, Sendable {
    case auto, gemini, openai, xai

    public var settingsPatch: [String: JSONValue] {
        ["image_provider": .string(rawValue)]
    }
}

public enum VoiceRoutingOption: String, CaseIterable, Hashable, Identifiable, Sendable {
    case auto = "auto"
    case localRealtime = "local_realtime"
    case localModular = "local_modular"
    case openaiCodex = "openai_codex"
    case xaiGrok = "xai_grok"
    case gemini = "gemini"

    public var id: String { rawValue }

    public var displayName: String {
        switch self {
        case .auto: "Choose automatically"
        case .localRealtime: "Live voice at home"
        case .localModular: "Custom voice at home"
        case .openaiCodex: "ChatGPT"
        case .xaiGrok: "Grok"
        case .gemini: "Gemini"
        }
    }

    public var shortLabel: String {
        switch self {
        case .auto: "Auto"
        case .localRealtime: "Live voice"
        case .localModular: "Custom voice"
        case .openaiCodex: "ChatGPT"
        case .xaiGrok: "xAI Grok"
        case .gemini: "Gemini"
        }
    }

    public static func parse(_ raw: String?) -> VoiceRoutingOption {
        VoiceRoutingOption(rawValue: (raw ?? "").trimmingCharacters(in: .whitespacesAndNewlines).lowercased()) ?? .auto
    }
}

public enum System2PresetOption: String, CaseIterable, Hashable, Identifiable, Sendable {
    case auto = "auto"
    case localServer = "local_server"
    case gemini = "gemini"
    case openai = "openai"
    case anthropic = "anthropic"
    case openrouter = "openrouter"
    case customOpenai = "custom_openai"

    public var id: String { rawValue }

    public var displayName: String {
        switch self {
        case .auto: "Choose automatically"
        case .localServer: "Home server"
        case .gemini: "Google Gemini"
        case .openai: "OpenAI"
        case .anthropic: "Anthropic"
        case .openrouter: "OpenRouter"
        case .customOpenai: "Custom server"
        }
    }

    public var shortLabel: String {
        switch self {
        case .auto: "Auto"
        case .localServer: "Local"
        case .gemini: "Gemini"
        case .openai: "OpenAI"
        case .anthropic: "Anthropic"
        case .openrouter: "OpenRouter"
        case .customOpenai: "Custom"
        }
    }

    public static func parse(_ raw: String?) -> System2PresetOption {
        System2PresetOption(rawValue: (raw ?? "").trimmingCharacters(in: .whitespacesAndNewlines).lowercased()) ?? .auto
    }
}

// MARK: - Local AI Server, Voice (System 1) & Brain (System 2) Config

public struct LocalServerSnapshot: Codable, Hashable, Sendable {
    public var baseUrl: String
    public var allowLanHttp: Bool
    public var allowLoopback: Bool
    public var allowTailscale: Bool
    public var hasApiKey: Bool
    public var apiKeyHint: String?

    enum CodingKeys: String, CodingKey {
        case baseUrl = "base_url"
        case allowLanHttp = "allow_lan_http"
        case allowLoopback = "allow_loopback"
        case allowTailscale = "allow_tailscale"
        case hasApiKey = "has_api_key"
        case apiKeyHint = "api_key_hint"
    }

    public init(
        baseUrl: String = "",
        allowLanHttp: Bool = true,
        allowLoopback: Bool = false,
        allowTailscale: Bool = true,
        hasApiKey: Bool = false,
        apiKeyHint: String? = nil
    ) {
        self.baseUrl = baseUrl
        self.allowLanHttp = allowLanHttp
        self.allowLoopback = allowLoopback
        self.allowTailscale = allowTailscale
        self.hasApiKey = hasApiKey
        self.apiKeyHint = apiKeyHint
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        baseUrl = try c.decodeIfPresent(String.self, forKey: .baseUrl) ?? ""
        allowLanHttp = try c.decodeIfPresent(Bool.self, forKey: .allowLanHttp) ?? true
        allowLoopback = try c.decodeIfPresent(Bool.self, forKey: .allowLoopback) ?? false
        allowTailscale = try c.decodeIfPresent(Bool.self, forKey: .allowTailscale) ?? true
        hasApiKey = try c.decodeIfPresent(Bool.self, forKey: .hasApiKey) ?? false
        apiKeyHint = try c.decodeIfPresent(String.self, forKey: .apiKeyHint)
    }
}

public struct LocalRealtimeVoiceConfigSnapshot: Codable, Hashable, Sendable {
    public var enabled: Bool
    public var useSharedServer: Bool
    public var baseUrl: String
    public var model: String
    public var voice: String
    public var allowLanHttp: Bool
    public var allowLoopback: Bool
    public var allowTailscale: Bool
    public var silenceDurationMs: Int
    public var uplinkBatchMs: Int

    enum CodingKeys: String, CodingKey {
        case enabled, model, voice
        case useSharedServer = "use_shared_server"
        case baseUrl = "base_url"
        case allowLanHttp = "allow_lan_http"
        case allowLoopback = "allow_loopback"
        case allowTailscale = "allow_tailscale"
        case silenceDurationMs = "silence_duration_ms"
        case uplinkBatchMs = "uplink_batch_ms"
    }

    public init(
        enabled: Bool = false,
        useSharedServer: Bool = true,
        baseUrl: String = "",
        model: String = "orin-voice-trilingual",
        voice: String = "serena",
        allowLanHttp: Bool = true,
        allowLoopback: Bool = false,
        allowTailscale: Bool = true,
        silenceDurationMs: Int = 450,
        uplinkBatchMs: Int = 40
    ) {
        self.enabled = enabled
        self.useSharedServer = useSharedServer
        self.baseUrl = baseUrl
        self.model = model
        self.voice = voice
        self.allowLanHttp = allowLanHttp
        self.allowLoopback = allowLoopback
        self.allowTailscale = allowTailscale
        self.silenceDurationMs = silenceDurationMs
        self.uplinkBatchMs = uplinkBatchMs
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        enabled = try c.decodeIfPresent(Bool.self, forKey: .enabled) ?? false
        useSharedServer = try c.decodeIfPresent(Bool.self, forKey: .useSharedServer) ?? true
        baseUrl = try c.decodeIfPresent(String.self, forKey: .baseUrl) ?? ""
        model = try c.decodeIfPresent(String.self, forKey: .model) ?? "orin-voice-trilingual"
        voice = try c.decodeIfPresent(String.self, forKey: .voice) ?? "serena"
        allowLanHttp = try c.decodeIfPresent(Bool.self, forKey: .allowLanHttp) ?? true
        allowLoopback = try c.decodeIfPresent(Bool.self, forKey: .allowLoopback) ?? false
        allowTailscale = try c.decodeIfPresent(Bool.self, forKey: .allowTailscale) ?? true
        silenceDurationMs = try c.decodeIfPresent(Int.self, forKey: .silenceDurationMs) ?? 450
        uplinkBatchMs = try c.decodeIfPresent(Int.self, forKey: .uplinkBatchMs) ?? 40
    }
}

public struct LocalModularVoiceConfigSnapshot: Codable, Hashable, Sendable {
    public var enabled: Bool
    public var useSharedServer: Bool
    public var asrBaseUrl: String
    public var asrModel: String
    public var llmBaseUrl: String
    public var llmModel: String
    public var ttsBaseUrl: String
    public var ttsModel: String
    public var ttsVoice: String
    public var ttsStyleMode: String
    public var allowLanHttp: Bool
    public var allowLoopback: Bool
    public var allowTailscale: Bool
    public var silenceDurationMs: Int

    enum CodingKeys: String, CodingKey {
        case enabled
        case useSharedServer = "use_shared_server"
        case asrBaseUrl = "asr_base_url"
        case asrModel = "asr_model"
        case llmBaseUrl = "llm_base_url"
        case llmModel = "llm_model"
        case ttsBaseUrl = "tts_base_url"
        case ttsModel = "tts_model"
        case ttsVoice = "tts_voice"
        case ttsStyleMode = "tts_style_mode"
        case allowLanHttp = "allow_lan_http"
        case allowLoopback = "allow_loopback"
        case allowTailscale = "allow_tailscale"
        case silenceDurationMs = "silence_duration_ms"
    }

    public init(
        enabled: Bool = false,
        useSharedServer: Bool = true,
        asrBaseUrl: String = "",
        asrModel: String = "whisper-large-v3-turbo-trilingual",
        llmBaseUrl: String = "",
        llmModel: String = "qwen4-35b-a3b",
        ttsBaseUrl: String = "",
        ttsModel: String = "qwen3-tts-trilingual",
        ttsVoice: String = "serena",
        ttsStyleMode: String = "auto",
        allowLanHttp: Bool = true,
        allowLoopback: Bool = false,
        allowTailscale: Bool = true,
        silenceDurationMs: Int = 500
    ) {
        self.enabled = enabled
        self.useSharedServer = useSharedServer
        self.asrBaseUrl = asrBaseUrl
        self.asrModel = asrModel
        self.llmBaseUrl = llmBaseUrl
        self.llmModel = llmModel
        self.ttsBaseUrl = ttsBaseUrl
        self.ttsModel = ttsModel
        self.ttsVoice = ttsVoice
        self.ttsStyleMode = ttsStyleMode
        self.allowLanHttp = allowLanHttp
        self.allowLoopback = allowLoopback
        self.allowTailscale = allowTailscale
        self.silenceDurationMs = silenceDurationMs
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        enabled = try c.decodeIfPresent(Bool.self, forKey: .enabled) ?? false
        useSharedServer = try c.decodeIfPresent(Bool.self, forKey: .useSharedServer) ?? true
        asrBaseUrl = try c.decodeIfPresent(String.self, forKey: .asrBaseUrl) ?? ""
        asrModel = try c.decodeIfPresent(String.self, forKey: .asrModel) ?? "whisper-large-v3-turbo-trilingual"
        llmBaseUrl = try c.decodeIfPresent(String.self, forKey: .llmBaseUrl) ?? ""
        llmModel = try c.decodeIfPresent(String.self, forKey: .llmModel) ?? "qwen4-35b-a3b"
        ttsBaseUrl = try c.decodeIfPresent(String.self, forKey: .ttsBaseUrl) ?? ""
        ttsModel = try c.decodeIfPresent(String.self, forKey: .ttsModel) ?? "qwen3-tts-trilingual"
        ttsVoice = try c.decodeIfPresent(String.self, forKey: .ttsVoice) ?? "serena"
        ttsStyleMode = try c.decodeIfPresent(String.self, forKey: .ttsStyleMode) ?? "auto"
        allowLanHttp = try c.decodeIfPresent(Bool.self, forKey: .allowLanHttp) ?? true
        allowLoopback = try c.decodeIfPresent(Bool.self, forKey: .allowLoopback) ?? false
        allowTailscale = try c.decodeIfPresent(Bool.self, forKey: .allowTailscale) ?? true
        silenceDurationMs = try c.decodeIfPresent(Int.self, forKey: .silenceDurationMs) ?? 500
    }
}

public struct System2RoleOverrideSnapshot: Codable, Hashable, Sendable {
    public var enabled: Bool
    public var provider: String
    public var model: String
    public var baseUrl: String

    enum CodingKeys: String, CodingKey {
        case enabled, provider, model
        case baseUrl = "base_url"
    }

    public init(enabled: Bool = false, provider: String = "", model: String = "", baseUrl: String = "") {
        self.enabled = enabled
        self.provider = provider
        self.model = model
        self.baseUrl = baseUrl
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        enabled = try c.decodeIfPresent(Bool.self, forKey: .enabled) ?? false
        provider = try c.decodeIfPresent(String.self, forKey: .provider) ?? ""
        model = try c.decodeIfPresent(String.self, forKey: .model) ?? ""
        baseUrl = try c.decodeIfPresent(String.self, forKey: .baseUrl) ?? ""
    }
}

public struct RuntimeSystem2ConfigSnapshot: Codable, Hashable, Sendable {
    public var preset: String
    public var model: String
    public var customBaseUrl: String
    public var allowLanHttp: Bool
    public var allowLoopback: Bool
    public var allowTailscale: Bool
    public var boardsOverride: System2RoleOverrideSnapshot
    public var canvasOverride: System2RoleOverrideSnapshot
    public var reasoningOverride: System2RoleOverrideSnapshot

    enum CodingKeys: String, CodingKey {
        case preset, model
        case customBaseUrl = "custom_base_url"
        case allowLanHttp = "allow_lan_http"
        case allowLoopback = "allow_loopback"
        case allowTailscale = "allow_tailscale"
        case boardsOverride = "boards_override"
        case canvasOverride = "canvas_override"
        case reasoningOverride = "reasoning_override"
    }

    public init(
        preset: String = "auto",
        model: String = "",
        customBaseUrl: String = "",
        allowLanHttp: Bool = true,
        allowLoopback: Bool = false,
        allowTailscale: Bool = true,
        boardsOverride: System2RoleOverrideSnapshot = System2RoleOverrideSnapshot(),
        canvasOverride: System2RoleOverrideSnapshot = System2RoleOverrideSnapshot(),
        reasoningOverride: System2RoleOverrideSnapshot = System2RoleOverrideSnapshot()
    ) {
        self.preset = preset
        self.model = model
        self.customBaseUrl = customBaseUrl
        self.allowLanHttp = allowLanHttp
        self.allowLoopback = allowLoopback
        self.allowTailscale = allowTailscale
        self.boardsOverride = boardsOverride
        self.canvasOverride = canvasOverride
        self.reasoningOverride = reasoningOverride
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        preset = try c.decodeIfPresent(String.self, forKey: .preset) ?? "auto"
        model = try c.decodeIfPresent(String.self, forKey: .model) ?? ""
        customBaseUrl = try c.decodeIfPresent(String.self, forKey: .customBaseUrl) ?? ""
        allowLanHttp = try c.decodeIfPresent(Bool.self, forKey: .allowLanHttp) ?? true
        allowLoopback = try c.decodeIfPresent(Bool.self, forKey: .allowLoopback) ?? false
        allowTailscale = try c.decodeIfPresent(Bool.self, forKey: .allowTailscale) ?? true
        boardsOverride = try c.decodeIfPresent(System2RoleOverrideSnapshot.self, forKey: .boardsOverride) ?? System2RoleOverrideSnapshot()
        canvasOverride = try c.decodeIfPresent(System2RoleOverrideSnapshot.self, forKey: .canvasOverride) ?? System2RoleOverrideSnapshot()
        reasoningOverride = try c.decodeIfPresent(System2RoleOverrideSnapshot.self, forKey: .reasoningOverride) ?? System2RoleOverrideSnapshot()
    }
}

public struct BillingAlerts: Codable, Hashable, Sendable {
    public let geminiCreditsDepleted: Bool?
    public let cooldownReason: String?

    enum CodingKeys: String, CodingKey {
        case geminiCreditsDepleted = "gemini_credits_depleted"
        case cooldownReason = "cooldown_reason"
    }
}

public struct ProviderUsage: Codable, Hashable, Sendable {
    public let turns: UInt64?
    public let audioSeconds: Double?
    public let estimatedUsd: Double?
    public let billingMode: String?

    public var billingLabel: String {
        switch billingMode {
        case "subscription_included", "included": return "Included with account"
        case "metered", "mixed":
            guard let estimatedUsd else { return "Metered" }
            return "Metered · " + ApiUsageSnapshot.formatUSD(estimatedUsd)
        default: return turns == 0 ? "No activity" : "Cost unavailable"
        }
    }

    enum CodingKeys: String, CodingKey {
        case turns
        case audioSeconds = "audio_seconds"
        case estimatedUsd = "estimated_usd"
        case billingMode = "billing_mode"
    }
}

public struct VoiceRuntimeStatusSnapshot: Codable, Hashable, Sendable {
    public var billingAlerts: BillingAlerts?
    public var byProvider: [String: ProviderUsage]?
    public var activeProvider: String?
    public var activeModel: String?
    public var effectiveVoiceProvider: String?
    public var voiceReady: Bool?
    public var voiceUnreadyReason: String?
    public var cooldownsUntil: [String: UInt64]

    enum CodingKeys: String, CodingKey {
        case billingAlerts = "billing_alerts"
        case byProvider = "by_provider"
        case activeProvider = "active_provider"
        case activeModel = "active_model"
        case effectiveVoiceProvider = "effective_voice_provider"
        case voiceReady = "voice_ready"
        case voiceUnreadyReason = "voice_unready_reason"
        case cooldownsUntil = "cooldowns_until"
    }

    public init(
        activeProvider: String? = nil,
        activeModel: String? = nil,
        effectiveVoiceProvider: String? = nil,
        voiceReady: Bool? = nil,
        voiceUnreadyReason: String? = nil,
        cooldownsUntil: [String: UInt64] = [:],
        billingAlerts: BillingAlerts? = nil,
        byProvider: [String: ProviderUsage]? = nil
    ) {
        self.billingAlerts = billingAlerts
        self.byProvider = byProvider
        self.activeProvider = activeProvider
        self.activeModel = activeModel
        self.effectiveVoiceProvider = effectiveVoiceProvider
        self.voiceReady = voiceReady
        self.voiceUnreadyReason = voiceUnreadyReason
        self.cooldownsUntil = cooldownsUntil
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        billingAlerts = try c.decodeIfPresent(BillingAlerts.self, forKey: .billingAlerts)
        byProvider = try c.decodeIfPresent([String: ProviderUsage].self, forKey: .byProvider)
        activeProvider = try c.decodeIfPresent(String.self, forKey: .activeProvider)
        activeModel = try c.decodeIfPresent(String.self, forKey: .activeModel)
        effectiveVoiceProvider = try c.decodeIfPresent(String.self, forKey: .effectiveVoiceProvider)
        voiceReady = try c.decodeIfPresent(Bool.self, forKey: .voiceReady)
        voiceUnreadyReason = try c.decodeIfPresent(String.self, forKey: .voiceUnreadyReason)
        cooldownsUntil = try c.decodeIfPresent([String: UInt64].self, forKey: .cooldownsUntil) ?? [:]
    }
}

public struct System2ActiveProviderSummary: Codable, Hashable, Identifiable, Sendable {
    public let id: String
    public let roles: [String]

    public init(id: String, roles: [String] = []) {
        self.id = id
        self.roles = roles
    }
}

public struct RuntimeAiConfigSnapshot: Codable, Hashable, Sendable {
    public var localServer: LocalServerSnapshot
    public var localRealtime: LocalRealtimeVoiceConfigSnapshot
    public var localModular: LocalModularVoiceConfigSnapshot
    public var system2: RuntimeSystem2ConfigSnapshot
    public var geminiVoice: String
    public var voiceRuntime: VoiceRuntimeStatusSnapshot
    public var system2Active: [System2ActiveProviderSummary]
    public var system2Revision: UInt64

    enum CodingKeys: String, CodingKey {
        case localServer = "local_server"
        case localRealtime = "local_realtime"
        case localModular = "local_modular"
        case system2
        case geminiVoice = "gemini_voice"
        case voiceRuntime = "voice_runtime"
        case system2Active = "system2_active"
        case system2Revision = "system2_revision"
    }

    public init(
        localServer: LocalServerSnapshot = LocalServerSnapshot(),
        localRealtime: LocalRealtimeVoiceConfigSnapshot = LocalRealtimeVoiceConfigSnapshot(),
        localModular: LocalModularVoiceConfigSnapshot = LocalModularVoiceConfigSnapshot(),
        system2: RuntimeSystem2ConfigSnapshot = RuntimeSystem2ConfigSnapshot(),
        geminiVoice: String = "",
        voiceRuntime: VoiceRuntimeStatusSnapshot = VoiceRuntimeStatusSnapshot(),
        system2Active: [System2ActiveProviderSummary] = [],
        system2Revision: UInt64 = 1
    ) {
        self.localServer = localServer
        self.localRealtime = localRealtime
        self.localModular = localModular
        self.system2 = system2
        self.geminiVoice = geminiVoice
        self.voiceRuntime = voiceRuntime
        self.system2Active = system2Active
        self.system2Revision = system2Revision
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        localServer = try c.decodeIfPresent(LocalServerSnapshot.self, forKey: .localServer) ?? LocalServerSnapshot()
        localRealtime = try c.decodeIfPresent(LocalRealtimeVoiceConfigSnapshot.self, forKey: .localRealtime) ?? LocalRealtimeVoiceConfigSnapshot()
        localModular = try c.decodeIfPresent(LocalModularVoiceConfigSnapshot.self, forKey: .localModular) ?? LocalModularVoiceConfigSnapshot()
        system2 = try c.decodeIfPresent(RuntimeSystem2ConfigSnapshot.self, forKey: .system2) ?? RuntimeSystem2ConfigSnapshot()
        geminiVoice = try c.decodeIfPresent(String.self, forKey: .geminiVoice) ?? ""
        voiceRuntime = try c.decodeIfPresent(VoiceRuntimeStatusSnapshot.self, forKey: .voiceRuntime) ?? VoiceRuntimeStatusSnapshot()
        system2Active = try c.decodeIfPresent([System2ActiveProviderSummary].self, forKey: .system2Active) ?? []
        system2Revision = try c.decodeIfPresent(UInt64.self, forKey: .system2Revision) ?? 1
    }

    /// Mirrors Rust `RuntimeAiConfig::effective_realtime_base_url`.
    public var effectiveRealtimeBaseUrl: String {
        let rtUrl = localRealtime.baseUrl.trimmingCharacters(in: .whitespacesAndNewlines)
        if localRealtime.useSharedServer || rtUrl.isEmpty {
            return localServer.baseUrl.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        return rtUrl
    }

    /// Mirrors Rust `RuntimeAiConfig::effective_modular_urls`.
    public var effectiveModularUrls: (asr: String, llm: String, tts: String) {
        let shared = localServer.baseUrl.trimmingCharacters(in: .whitespacesAndNewlines)
        func pick(_ raw: String) -> String {
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            return (localModular.useSharedServer || trimmed.isEmpty) ? shared : trimmed
        }
        return (
            pick(localModular.asrBaseUrl),
            pick(localModular.llmBaseUrl),
            pick(localModular.ttsBaseUrl)
        )
    }

    /// Mirrors Rust `RuntimeAiConfig::has_local_realtime`.
    public var hasLocalRealtime: Bool {
        localRealtime.enabled && !effectiveRealtimeBaseUrl.isEmpty
    }

    /// Mirrors Rust `RuntimeAiConfig::has_local_modular`.
    public var hasLocalModular: Bool {
        guard localModular.enabled else { return false }
        let urls = effectiveModularUrls
        return !urls.asr.isEmpty && !urls.llm.isEmpty && !urls.tts.isEmpty
    }

    /// Adapts a Home anchor's Local AI Server preset for a sibling display so siblings with a
    /// custom room voice override receive Local Server URL & Brain updates without losing their
    /// pinned room voice route.
    public static func siblingLocalAIServerPreset(
        anchorPreset: String?,
        siblingFollowsHomeVoice: Bool
    ) -> String? {
        guard let raw = anchorPreset?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased(),
              !raw.isEmpty else {
            return nil
        }
        if siblingFollowsHomeVoice {
            return raw
        }
        switch raw {
        case "voice_and_brain", "voice_realtime_and_brain", "voice_modular_and_brain":
            return "brain_only"
        case "voice_only":
            return nil
        default:
            return raw
        }
    }
}

/// Truthful per-display audit comparing a display's actual active voice route & credentials
/// against its Home anchor, so LAN-only Homes never mask per-display drift behind "Follows Home".
public struct DisplayVoiceAudit: Hashable, Sendable {
    public let actualRoute: VoiceRoutingOption
    public let homeRoute: VoiceRoutingOption?
    public let followsHome: Bool
    public let isReady: Bool
    public let isRouteDrifted: Bool
    public let isLocalServerDrifted: Bool

    public init(
        actualRoute: VoiceRoutingOption,
        homeRoute: VoiceRoutingOption?,
        followsHome: Bool,
        isReady: Bool,
        isRouteDrifted: Bool,
        isLocalServerDrifted: Bool
    ) {
        self.actualRoute = actualRoute
        self.homeRoute = homeRoute
        self.followsHome = followsHome
        self.isReady = isReady
        self.isRouteDrifted = isRouteDrifted
        self.isLocalServerDrifted = isLocalServerDrifted
    }

    public var hasDrift: Bool { isRouteDrifted || isLocalServerDrifted }
    public var needsAttention: Bool { !isReady || hasDrift }
}

public extension CompanionStateResponse {
    var voiceRouting: VoiceRoutingOption {
        VoiceRoutingOption.parse(settings.settings.voiceProvider)
    }

    var trimmedLocalAIServerUrl: String {
        aiConfig?.localServer.baseUrl.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
    }

    /// True when this display has endpoints/credentials configured for `route` (or its active
    /// `voiceRouting` when `route == nil`), matching Rust `resolve_voice_candidates`.
    func isVoiceRoutingReady(_ route: VoiceRoutingOption? = nil) -> Bool {
        let target = route ?? voiceRouting
        let hasLocalRt = aiConfig?.hasLocalRealtime ?? false
        let hasLocalMod = aiConfig?.hasLocalModular ?? false
        let hasCodex = auth.providers.first(where: { $0.id.lowercased() == "openai_codex" })?.configured ?? false
        let hasXai = auth.providers.first(where: { $0.id.lowercased() == "xai_oauth" })?.configured ?? false
        let hasGemini = auth.providers.first(where: { $0.id.lowercased() == "gemini" })?.configured ?? false
        switch target {
        case .auto:
            return hasLocalRt || hasLocalMod || hasCodex || hasXai || hasGemini
        case .localRealtime:
            return hasLocalRt
        case .localModular:
            return hasLocalMod
        case .openaiCodex:
            return hasCodex
        case .xaiGrok:
            return hasXai
        case .gemini:
            return hasGemini
        }
    }

    /// Evaluates whether this display's live voice route is configured and in sync with `anchorState`.
    func voiceAudit(against anchorState: CompanionStateResponse?) -> DisplayVoiceAudit {
        let actual = voiceRouting
        let followsHome = settings.settings.isFollowingHomeVoice
        let homeRoute = anchorState?.voiceRouting
        let ready = isVoiceRoutingReady(actual)
        let routeDrifted = followsHome && homeRoute != nil && homeRoute != actual
        let anchorLocalUrl = anchorState?.trimmedLocalAIServerUrl ?? ""
        let anchorLocalRt = anchorState?.aiConfig?.hasLocalRealtime ?? false
        let anchorLocalMod = anchorState?.aiConfig?.hasLocalModular ?? false
        let anchorUsesLocal = (homeRoute == .localRealtime || homeRoute == .localModular)
            || (homeRoute == .auto && (anchorLocalRt || anchorLocalMod))
        let anchorRtEnabled = anchorState?.aiConfig?.localRealtime.enabled ?? false
        let anchorModEnabled = anchorState?.aiConfig?.localModular.enabled ?? false
        let localRtEnabled = aiConfig?.localRealtime.enabled ?? false
        let localModEnabled = aiConfig?.localModular.enabled ?? false
        let enablementDrifted = (homeRoute == .localRealtime && localRtEnabled != anchorRtEnabled)
            || (homeRoute == .localModular && localModEnabled != anchorModEnabled)
            || (homeRoute == .auto && (localRtEnabled != anchorRtEnabled || localModEnabled != anchorModEnabled))
        let localDrifted = followsHome
            && !anchorLocalUrl.isEmpty
            && anchorUsesLocal
            && (trimmedLocalAIServerUrl != anchorLocalUrl || enablementDrifted)
        return DisplayVoiceAudit(
            actualRoute: actual,
            homeRoute: homeRoute,
            followsHome: followsHome,
            isReady: ready,
            isRouteDrifted: routeDrifted,
            isLocalServerDrifted: localDrifted
        )
    }
}

public struct AiServerCapabilitiesSnapshot: Codable, Hashable, Sendable {
    public var chat: Bool
    public var realtime: Bool
    public var asr: Bool
    public var tts: Bool

    public init(chat: Bool = false, realtime: Bool = false, asr: Bool = false, tts: Bool = false) {
        self.chat = chat
        self.realtime = realtime
        self.asr = asr
        self.tts = tts
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        chat = try c.decodeIfPresent(Bool.self, forKey: .chat) ?? false
        realtime = try c.decodeIfPresent(Bool.self, forKey: .realtime) ?? false
        asr = try c.decodeIfPresent(Bool.self, forKey: .asr) ?? false
        tts = try c.decodeIfPresent(Bool.self, forKey: .tts) ?? false
    }
}

public struct DiscoveredAiModelSnapshot: Codable, Hashable, Identifiable, Sendable {
    public let id: String
    public let role: String?

    public init(id: String, role: String? = nil) {
        self.id = id
        self.role = role
    }
}

public struct RecommendedAiModelsSnapshot: Codable, Hashable, Sendable {
    public var realtime: String?
    public var asr: String?
    public var chat: String?
    public var tts: String?

    public init(realtime: String? = nil, asr: String? = nil, chat: String? = nil, tts: String? = nil) {
        self.realtime = realtime
        self.asr = asr
        self.chat = chat
        self.tts = tts
    }
}

public struct AiServerProbeResultSnapshot: Codable, Hashable, Sendable {
    public var ok: Bool
    public var baseUrl: String
    public var latencyMs: UInt64
    public var healthStatus: String?
    public var capabilities: AiServerCapabilitiesSnapshot
    public var models: [DiscoveredAiModelSnapshot]
    public var voices: [String]
    public var languages: [String]
    public var recommended: RecommendedAiModelsSnapshot
    public var tjC: Double?
    public var gpuMhz: Double?
    public var error: String?

    enum CodingKeys: String, CodingKey {
        case ok, capabilities, models, voices, languages, recommended, error
        case baseUrl = "base_url"
        case latencyMs = "latency_ms"
        case healthStatus = "health_status"
        case tjC = "tj_c"
        case gpuMhz = "gpu_mhz"
    }

    public init(
        ok: Bool,
        baseUrl: String,
        latencyMs: UInt64 = 0,
        healthStatus: String? = nil,
        capabilities: AiServerCapabilitiesSnapshot = AiServerCapabilitiesSnapshot(),
        models: [DiscoveredAiModelSnapshot] = [],
        voices: [String] = [],
        languages: [String] = [],
        recommended: RecommendedAiModelsSnapshot = RecommendedAiModelsSnapshot(),
        tjC: Double? = nil,
        gpuMhz: Double? = nil,
        error: String? = nil
    ) {
        self.ok = ok
        self.baseUrl = baseUrl
        self.latencyMs = latencyMs
        self.healthStatus = healthStatus
        self.capabilities = capabilities
        self.models = models
        self.voices = voices
        self.languages = languages
        self.recommended = recommended
        self.tjC = tjC
        self.gpuMhz = gpuMhz
        self.error = error
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        ok = try c.decodeIfPresent(Bool.self, forKey: .ok) ?? false
        baseUrl = try c.decodeIfPresent(String.self, forKey: .baseUrl) ?? ""
        latencyMs = try c.decodeIfPresent(UInt64.self, forKey: .latencyMs) ?? 0
        healthStatus = try c.decodeIfPresent(String.self, forKey: .healthStatus)
        capabilities = try c.decodeIfPresent(AiServerCapabilitiesSnapshot.self, forKey: .capabilities) ?? AiServerCapabilitiesSnapshot()
        models = try c.decodeIfPresent([DiscoveredAiModelSnapshot].self, forKey: .models) ?? []
        voices = try c.decodeIfPresent([String].self, forKey: .voices) ?? []
        languages = try c.decodeIfPresent([String].self, forKey: .languages) ?? []
        recommended = try c.decodeIfPresent(RecommendedAiModelsSnapshot.self, forKey: .recommended) ?? RecommendedAiModelsSnapshot()
        tjC = try c.decodeIfPresent(Double.self, forKey: .tjC)
        gpuMhz = try c.decodeIfPresent(Double.self, forKey: .gpuMhz)
        error = try c.decodeIfPresent(String.self, forKey: .error)
    }
}

// MARK: - API Usage & Monthly Credit Budget

public struct ApiUsageTotals: Codable, Hashable, Sendable {
    public var inputTokens: UInt64
    public var outputTokens: UInt64
    public var cachedTokens: UInt64
    public var audioInputTokens: UInt64
    public var audioOutputTokens: UInt64
    public var turns: UInt64
    public var imageGenerations: UInt64
    public var estimatedCostUsd: Double

    enum CodingKeys: String, CodingKey {
        case turns
        case inputTokens = "input_tokens"
        case outputTokens = "output_tokens"
        case cachedTokens = "cached_tokens"
        case audioInputTokens = "audio_input_tokens"
        case audioOutputTokens = "audio_output_tokens"
        case imageGenerations = "image_generations"
        case estimatedCostUsd = "estimated_cost_usd"
    }

    public init(
        inputTokens: UInt64 = 0,
        outputTokens: UInt64 = 0,
        cachedTokens: UInt64 = 0,
        audioInputTokens: UInt64 = 0,
        audioOutputTokens: UInt64 = 0,
        turns: UInt64 = 0,
        imageGenerations: UInt64 = 0,
        estimatedCostUsd: Double = 0
    ) {
        self.inputTokens = inputTokens
        self.outputTokens = outputTokens
        self.cachedTokens = cachedTokens
        self.audioInputTokens = audioInputTokens
        self.audioOutputTokens = audioOutputTokens
        self.turns = turns
        self.imageGenerations = imageGenerations
        self.estimatedCostUsd = estimatedCostUsd
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        inputTokens = try c.decodeIfPresent(UInt64.self, forKey: .inputTokens) ?? 0
        outputTokens = try c.decodeIfPresent(UInt64.self, forKey: .outputTokens) ?? 0
        cachedTokens = try c.decodeIfPresent(UInt64.self, forKey: .cachedTokens) ?? 0
        audioInputTokens = try c.decodeIfPresent(UInt64.self, forKey: .audioInputTokens) ?? 0
        audioOutputTokens = try c.decodeIfPresent(UInt64.self, forKey: .audioOutputTokens) ?? 0
        turns = try c.decodeIfPresent(UInt64.self, forKey: .turns) ?? 0
        imageGenerations = try c.decodeIfPresent(UInt64.self, forKey: .imageGenerations) ?? 0
        estimatedCostUsd = try c.decodeIfPresent(Double.self, forKey: .estimatedCostUsd) ?? 0
    }

    public var totalTokens: UInt64 {
        inputTokens &+ outputTokens
    }
}

public struct ApiUsageModelBreakdown: Codable, Identifiable, Hashable, Sendable {
    public var provider: String
    public var model: String
    public var inputTokens: UInt64
    public var outputTokens: UInt64
    public var cachedTokens: UInt64
    public var audioInputTokens: UInt64
    public var audioOutputTokens: UInt64
    public var turns: UInt64
    public var imageGenerations: UInt64
    public var estimatedCostUsd: Double

    public var id: String { "\(provider)/\(model)" }

    enum CodingKeys: String, CodingKey {
        case provider, model, turns
        case inputTokens = "input_tokens"
        case outputTokens = "output_tokens"
        case cachedTokens = "cached_tokens"
        case audioInputTokens = "audio_input_tokens"
        case audioOutputTokens = "audio_output_tokens"
        case imageGenerations = "image_generations"
        case estimatedCostUsd = "estimated_cost_usd"
    }

    public init(
        provider: String,
        model: String,
        inputTokens: UInt64 = 0,
        outputTokens: UInt64 = 0,
        cachedTokens: UInt64 = 0,
        audioInputTokens: UInt64 = 0,
        audioOutputTokens: UInt64 = 0,
        turns: UInt64 = 0,
        imageGenerations: UInt64 = 0,
        estimatedCostUsd: Double = 0
    ) {
        self.provider = provider
        self.model = model
        self.inputTokens = inputTokens
        self.outputTokens = outputTokens
        self.cachedTokens = cachedTokens
        self.audioInputTokens = audioInputTokens
        self.audioOutputTokens = audioOutputTokens
        self.turns = turns
        self.imageGenerations = imageGenerations
        self.estimatedCostUsd = estimatedCostUsd
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        provider = try c.decodeIfPresent(String.self, forKey: .provider) ?? "unknown"
        model = try c.decodeIfPresent(String.self, forKey: .model) ?? "unknown"
        inputTokens = try c.decodeIfPresent(UInt64.self, forKey: .inputTokens) ?? 0
        outputTokens = try c.decodeIfPresent(UInt64.self, forKey: .outputTokens) ?? 0
        cachedTokens = try c.decodeIfPresent(UInt64.self, forKey: .cachedTokens) ?? 0
        audioInputTokens = try c.decodeIfPresent(UInt64.self, forKey: .audioInputTokens) ?? 0
        audioOutputTokens = try c.decodeIfPresent(UInt64.self, forKey: .audioOutputTokens) ?? 0
        turns = try c.decodeIfPresent(UInt64.self, forKey: .turns) ?? 0
        imageGenerations = try c.decodeIfPresent(UInt64.self, forKey: .imageGenerations) ?? 0
        estimatedCostUsd = try c.decodeIfPresent(Double.self, forKey: .estimatedCostUsd) ?? 0
    }
}

public struct ApiUsageSnapshot: Codable, Hashable, Sendable {
    public var billingAlerts: BillingAlerts?
    public var byProvider: [String: ProviderUsage]?
    public var budgetSpendUsd: Double?
    public var estimated: Bool
    public var pricingNote: String?
    public var todayKey: String
    public var billingCycleStart: String
    public var billingCycleEnd: String
    public var monthlyBudgetUsd: Double?
    public var budgetResetDay: Int
    public var todayCostUsd: Double
    public var monthCostUsd: Double
    public var allTimeCostUsd: Double
    public var remainingBudgetUsd: Double?
    public var budgetUsedRatio: Double?
    public var today: ApiUsageTotals
    public var month: ApiUsageTotals
    public var allTime: ApiUsageTotals
    public var models: [ApiUsageModelBreakdown]
    public var updatedAtUnix: UInt64?

    enum CodingKeys: String, CodingKey {
        case billingAlerts = "billing_alerts"
        case byProvider = "by_provider"
        case budgetSpendUsd = "budget_spend_usd"
        case estimated, today, month, models
        case pricingNote = "pricing_note"
        case todayKey = "today_key"
        case billingCycleStart = "billing_cycle_start"
        case billingCycleEnd = "billing_cycle_end"
        case monthlyBudgetUsd = "monthly_budget_usd"
        case budgetResetDay = "budget_reset_day"
        case todayCostUsd = "today_cost_usd"
        case monthCostUsd = "month_cost_usd"
        case allTimeCostUsd = "all_time_cost_usd"
        case remainingBudgetUsd = "remaining_budget_usd"
        case budgetUsedRatio = "budget_used_ratio"
        case allTime = "all_time"
        case updatedAtUnix = "updated_at_unix"
    }

    public init(
        budgetSpendUsd: Double? = nil,
        estimated: Bool = true,
        pricingNote: String? = nil,
        todayKey: String = "",
        billingCycleStart: String = "",
        billingCycleEnd: String = "",
        monthlyBudgetUsd: Double? = nil,
        budgetResetDay: Int = 1,
        todayCostUsd: Double = 0,
        monthCostUsd: Double = 0,
        allTimeCostUsd: Double = 0,
        remainingBudgetUsd: Double? = nil,
        budgetUsedRatio: Double? = nil,
        today: ApiUsageTotals = ApiUsageTotals(),
        month: ApiUsageTotals = ApiUsageTotals(),
        allTime: ApiUsageTotals = ApiUsageTotals(),
        models: [ApiUsageModelBreakdown] = [],
        updatedAtUnix: UInt64? = nil,
        billingAlerts: BillingAlerts? = nil,
        byProvider: [String: ProviderUsage]? = nil
    ) {
        self.billingAlerts = billingAlerts
        self.byProvider = byProvider
        self.budgetSpendUsd = budgetSpendUsd
        self.estimated = estimated
        self.pricingNote = pricingNote
        self.todayKey = todayKey
        self.billingCycleStart = billingCycleStart
        self.billingCycleEnd = billingCycleEnd
        self.monthlyBudgetUsd = monthlyBudgetUsd
        self.budgetResetDay = budgetResetDay
        self.todayCostUsd = todayCostUsd
        self.monthCostUsd = monthCostUsd
        self.allTimeCostUsd = allTimeCostUsd
        self.remainingBudgetUsd = remainingBudgetUsd
        self.budgetUsedRatio = budgetUsedRatio
        self.today = today
        self.month = month
        self.allTime = allTime
        self.models = models
        self.updatedAtUnix = updatedAtUnix
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        billingAlerts = try c.decodeIfPresent(BillingAlerts.self, forKey: .billingAlerts)
        byProvider = try c.decodeIfPresent([String: ProviderUsage].self, forKey: .byProvider)
        budgetSpendUsd = try c.decodeIfPresent(Double.self, forKey: .budgetSpendUsd)
        estimated = try c.decodeIfPresent(Bool.self, forKey: .estimated) ?? true
        pricingNote = try c.decodeIfPresent(String.self, forKey: .pricingNote)
        todayKey = try c.decodeIfPresent(String.self, forKey: .todayKey) ?? ""
        billingCycleStart = try c.decodeIfPresent(String.self, forKey: .billingCycleStart) ?? ""
        billingCycleEnd = try c.decodeIfPresent(String.self, forKey: .billingCycleEnd) ?? ""
        monthlyBudgetUsd = try c.decodeIfPresent(Double.self, forKey: .monthlyBudgetUsd)
        budgetResetDay = max(1, min(28, try c.decodeIfPresent(Int.self, forKey: .budgetResetDay) ?? 1))
        todayCostUsd = try c.decodeIfPresent(Double.self, forKey: .todayCostUsd) ?? 0
        monthCostUsd = try c.decodeIfPresent(Double.self, forKey: .monthCostUsd) ?? 0
        allTimeCostUsd = try c.decodeIfPresent(Double.self, forKey: .allTimeCostUsd) ?? 0
        remainingBudgetUsd = try c.decodeIfPresent(Double.self, forKey: .remainingBudgetUsd)
        budgetUsedRatio = try c.decodeIfPresent(Double.self, forKey: .budgetUsedRatio)
        today = try c.decodeIfPresent(ApiUsageTotals.self, forKey: .today) ?? ApiUsageTotals()
        month = try c.decodeIfPresent(ApiUsageTotals.self, forKey: .month) ?? ApiUsageTotals()
        allTime = try c.decodeIfPresent(ApiUsageTotals.self, forKey: .allTime) ?? ApiUsageTotals()
        models = try c.decodeIfPresent([ApiUsageModelBreakdown].self, forKey: .models) ?? []
        updatedAtUnix = try c.decodeIfPresent(UInt64.self, forKey: .updatedAtUnix)
    }

    public var budgetSpend: Double {
        budgetSpendUsd ?? byProvider?["gemini"]?.estimatedUsd ?? (byProvider == nil ? monthCostUsd : 0)
    }

    public var isOverBudget: Bool {
        guard let cap = monthlyBudgetUsd, cap > 0 else { return false }
        return budgetSpend > cap
    }

    public var clampedProgress: Double {
        if let ratio = budgetUsedRatio, ratio.isFinite {
            return min(max(ratio, 0), 1)
        }
        guard let cap = monthlyBudgetUsd, cap > 0 else { return 0 }
        return min(max(budgetSpend / cap, 0), 1)
    }

    public static func formatUSD(_ value: Double) -> String {
        let clamped = value.isFinite && value > 0 ? value : 0
        return String(format: "$%.2f", clamped)
    }

    public static func formatCompactCap(_ value: Double) -> String {
        let clamped = value.isFinite && value > 0 ? value : 0
        if abs(clamped - clamped.rounded()) < 0.005 {
            return String(format: "$%.0f", clamped.rounded())
        }
        return String(format: "$%.2f", clamped)
    }

    public static func formatCompactTokens(_ count: UInt64) -> String {
        if count >= 1_000_000 {
            return String(format: "%.1fM", Double(count) / 1_000_000.0)
        }
        if count >= 1_000 {
            return String(format: "%.1fk", Double(count) / 1_000.0)
        }
        return "\(count)"
    }

    /// Parse a user-entered monthly credit budget string in USD (`$0.01`–`$100,000`), rounding to
    /// cents before bounds checking to stay in parity with Rust `validate_monthly_budget_usd`.
    ///
    /// A single `,` with no `.` and 1–2 trailing digits is treated as a decimal separator
    /// (`"10,50"` → `10.50`); otherwise `,` is validated strictly as thousands grouping
    /// (`"1,000"` → `1000.0`, `"1,000.50"` → `1000.50`).
    public static func parseMonthlyBudgetInput(_ raw: String) -> Double? {
        var s = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if s.hasPrefix("$") {
            s.removeFirst()
            s = s.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        guard !s.isEmpty else { return nil }

        let isAsciiDigits: (Substring) -> Bool = { part in
            !part.isEmpty && part.allSatisfy { $0.isASCII && $0.isNumber }
        }

        let normalized: String
        if s.contains(",") {
            let commaParts = s.split(separator: ",", omittingEmptySubsequences: false)
            if !s.contains("."),
               commaParts.count == 2,
               (1...2).contains(commaParts[1].count),
               isAsciiDigits(commaParts[1]),
               (commaParts[0].isEmpty || isAsciiDigits(commaParts[0])) {
                normalized = "\(commaParts[0]).\(commaParts[1])"
            } else {
                let dotParts = s.split(separator: ".", omittingEmptySubsequences: false)
                guard dotParts.count <= 2 else { return nil }
                let intPart = dotParts[0]
                let fracPart = dotParts.count == 2 ? dotParts[1] : nil
                if let fracPart, (fracPart.contains(",") || !isAsciiDigits(fracPart)) {
                    return nil
                }
                let groups = intPart.split(separator: ",", omittingEmptySubsequences: false)
                guard groups.count >= 2,
                      (1...3).contains(groups[0].count),
                      isAsciiDigits(groups[0]),
                      groups[0].first != "0",
                      groups.dropFirst().allSatisfy({ $0.count == 3 && isAsciiDigits($0) }) else {
                    return nil
                }
                let joinedInt = groups.joined()
                normalized = fracPart.map { "\(joinedInt).\($0)" } ?? joinedInt
            }
        } else {
            let dotParts = s.split(separator: ".", omittingEmptySubsequences: false)
            guard dotParts.count <= 2 else { return nil }
            if dotParts.count == 1 {
                guard isAsciiDigits(dotParts[0]) else { return nil }
            } else {
                guard (dotParts[0].isEmpty || isAsciiDigits(dotParts[0])),
                      isAsciiDigits(dotParts[1]) else {
                    return nil
                }
            }
            normalized = s
        }

        guard let value = Double(normalized), value.isFinite else {
            return nil
        }
        let rounded = (value * 100).rounded(.toNearestOrAwayFromZero) / 100
        guard rounded.isFinite, rounded >= 0.01, rounded <= 100_000 else {
            return nil
        }
        return rounded
    }

    public func conciseUsageLine(canSetCap: Bool) -> String {
        let spent = Self.formatUSD(budgetSpend)
        if let cap = monthlyBudgetUsd, cap > 0 {
            let capText = Self.formatCompactCap(cap)
            if budgetSpend > cap {
                let over = Self.formatUSD(budgetSpend - cap)
                return "Est. \(spent) / \(capText) this month · \(over) over"
            }
            let left = Self.formatUSD(remainingBudgetUsd ?? max(cap - budgetSpend, 0))
            return "Est. \(spent) / \(capText) this month · \(left) left"
        }
        return canSetCap
            ? "Est. \(spent) this month · Set credit cap"
            : "Est. \(spent) this month"
    }
}

public struct MusicAccountPublic: Codable, Identifiable, Hashable, Sendable {
    public let id: String
    public let providerId: String
    public let displayName: String
    public let handle: String?
    public let active: Bool

    enum CodingKeys: String, CodingKey {
        case id = "account_id"
        case legacyId = "id"
        case handle, active
        case providerId = "provider_id"
        case displayName = "display_name"
    }

    public init(id: String, providerId: String, displayName: String, handle: String? = nil, active: Bool = false) {
        self.id = id
        self.providerId = providerId
        self.displayName = displayName
        self.handle = handle
        self.active = active
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        providerId = try c.decodeIfPresent(String.self, forKey: .providerId) ?? ""
        displayName = try c.decodeIfPresent(String.self, forKey: .displayName) ?? "Account"
        handle = try c.decodeIfPresent(String.self, forKey: .handle)
        active = try c.decodeIfPresent(Bool.self, forKey: .active) ?? false
        let accountId = try c.decodeIfPresent(String.self, forKey: .id)
        let fallbackId = try c.decodeIfPresent(String.self, forKey: .legacyId)
        id = (accountId?.isEmpty == false ? accountId : nil)
            ?? (fallbackId?.isEmpty == false ? fallbackId : nil)
            ?? "\(providerId):\(displayName)"
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encode(providerId, forKey: .providerId)
        try c.encode(displayName, forKey: .displayName)
        try c.encodeIfPresent(handle, forKey: .handle)
        try c.encode(active, forKey: .active)
    }
}

public struct MusicProviderSummary: Codable, Identifiable, Hashable, Sendable {
    public var available: Bool?
    public var receiverActive: Bool?
    public var oauthConfigured: Bool?
    public let id: String
    public let name: String
    public let isDefault: Bool
    public let accounts: [MusicAccountPublic]
    public let supportsAccountLink: Bool
    private let kind: String?

    public var accountLinkTitle: String? {
        guard available != false, supportsAccountLink else { return nil }
        if (kind ?? id) == "apple_music" { return "Set Up" }
        return accounts.isEmpty ? "Link" : "Add"
    }

    public var accountStatusText: String {
        if available == false { return "Not installed on this display" }
        if !accounts.isEmpty { return accounts.map(\.displayName).joined(separator: ", ") }
        if (kind ?? id) == "youtube" { return "Built in" }
        return supportsAccountLink ? "Not linked" : "Ready"
    }

    enum CodingKeys: String, CodingKey {
        case available
        case receiverActive = "receiver_active"
        case oauthConfigured = "oauth_configured"
        case id, name, accounts, kind
        case isDefault = "is_default"
        case supportsAccountLink = "supports_account_link"
    }

    public init(
        id: String, name: String, isDefault: Bool = false,
        accounts: [MusicAccountPublic] = [], supportsAccountLink: Bool? = nil,
        available: Bool? = nil,
        receiverActive: Bool? = nil,
        oauthConfigured: Bool? = nil
    ) {
        self.available = available
        self.receiverActive = receiverActive
        self.oauthConfigured = oauthConfigured
        self.id = id
        self.name = name
        self.isDefault = isDefault
        self.accounts = accounts
        self.kind = nil
        self.supportsAccountLink = supportsAccountLink ?? Self.legacySupportsAccountLink(id)
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        available = try c.decodeIfPresent(Bool.self, forKey: .available)
        receiverActive = try c.decodeIfPresent(Bool.self, forKey: .receiverActive)
        oauthConfigured = try c.decodeIfPresent(Bool.self, forKey: .oauthConfigured)
        id = try c.decode(String.self, forKey: .id)
        name = try c.decodeIfPresent(String.self, forKey: .name) ?? id
        isDefault = try c.decodeIfPresent(Bool.self, forKey: .isDefault) ?? false
        accounts = try c.decodeIfPresent([MusicAccountPublic].self, forKey: .accounts) ?? []
        kind = try c.decodeIfPresent(String.self, forKey: .kind)
        supportsAccountLink = try c.decodeIfPresent(Bool.self, forKey: .supportsAccountLink)
            ?? Self.legacySupportsAccountLink(kind ?? id)
    }

    private static func legacySupportsAccountLink(_ provider: String) -> Bool {
        ["spotify", "youtube_music", "apple_music"].contains(provider)
    }
}

public enum MusicLinkMethod: String, Codable, Hashable, Sendable {
    case spotify = "pkce_bounce_qr"
    case youtube = "device_code_qr"
    case airplay = "air_play_direct"
    case sameWifi = "same_wifi_zero_login"
    case plugin = "plugin_qr"
}

public struct MusicLinkResult: Codable, Hashable, Sendable {
    public enum Status: String, Codable, Hashable, Sendable {
        case pending, linked
    }

    public let status: Status

    public init(status: Status) {
        self.status = status
    }
}

public struct MusicLinkChallenge: Codable, Hashable, Sendable {
    public let challengeId: String?
    public let providerId: String
    public let authMethod: MusicLinkMethod?
    public let qrUrl: String?
    public let userCode: String?
    public let expiresInSecs: UInt64?
    public let instructions: String

    enum CodingKeys: String, CodingKey {
        case challengeId = "challenge_id"
        case providerId = "provider_id"
        case authMethod = "auth_method"
        case qrUrl = "qr_url"
        case userCode = "user_code"
        case expiresInSecs = "expires_in_secs"
        case instructions
    }

    public init(
        challengeId: String? = nil,
        providerId: String,
        authMethod: MusicLinkMethod? = nil,
        qrUrl: String? = nil,
        userCode: String? = nil,
        expiresInSecs: UInt64? = nil,
        instructions: String = ""
    ) {
        self.challengeId = challengeId
        self.providerId = providerId
        self.authMethod = authMethod
        self.qrUrl = qrUrl
        self.userCode = userCode
        self.expiresInSecs = expiresInSecs
        self.instructions = instructions
    }
}

public struct MusicStatusSnapshot: Codable, Hashable, Sendable {
    public let defaultProvider: String?
    public let defaultAccount: String?
    public let activeChallenge: MusicLinkChallenge?
    public let providers: [MusicProviderSummary]

    enum CodingKeys: String, CodingKey {
        case defaultProvider = "default_provider"
        case defaultAccount = "default_account"
        case activeChallenge = "active_challenge"
        case providers
    }

    public init(
        defaultProvider: String? = nil,
        defaultAccount: String? = nil,
        activeChallenge: MusicLinkChallenge? = nil,
        providers: [MusicProviderSummary] = []
    ) {
        self.defaultProvider = defaultProvider
        self.defaultAccount = defaultAccount
        self.activeChallenge = activeChallenge
        self.providers = providers
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        defaultProvider = try c.decodeIfPresent(String.self, forKey: .defaultProvider)
        defaultAccount = try c.decodeIfPresent(String.self, forKey: .defaultAccount)
        activeChallenge = try c.decodeIfPresent(MusicLinkChallenge.self, forKey: .activeChallenge)
        providers = try c.decodeIfPresent([MusicProviderSummary].self, forKey: .providers) ?? []
    }
}

public struct WakeModelSummary: Codable, Identifiable, Hashable, Sendable {
    public let id: String
    public let phrase: String
    public let engine: String
    public let languageHint: String?
    public let active: Bool

    enum CodingKeys: String, CodingKey {
        case id, phrase, engine, active
        case languageHint = "language_hint"
    }

    public init(id: String, phrase: String, engine: String = "mww", languageHint: String? = nil, active: Bool = false) {
        self.id = id
        self.phrase = phrase
        self.engine = engine
        self.languageHint = languageHint
        self.active = active
    }
}

public struct WakeStatusSnapshot: Codable, Hashable, Sendable {
    public let models: [WakeModelSummary]
    public let active: [String]
    public let sensitivity: String

    public init(models: [WakeModelSummary] = [], active: [String] = [], sensitivity: String = "normal") {
        self.models = models
        self.active = active
        self.sensitivity = sensitivity
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        models = try c.decodeIfPresent([WakeModelSummary].self, forKey: .models) ?? []
        active = try c.decodeIfPresent([String].self, forKey: .active) ?? []
        sensitivity = try c.decodeIfPresent(String.self, forKey: .sensitivity) ?? "normal"
    }
}

public struct VoiceMemoryStatus: Codable, Hashable, Sendable {
    public let enabled: Bool
    public let roomListening: Bool
    public let available: Bool
    public let consent: String
    public let privateRequest: String?

    enum CodingKeys: String, CodingKey {
        case enabled, available, consent
        case roomListening = "room_listening"
        case privateRequest = "private_request"
    }

    public init(
        enabled: Bool = false,
        roomListening: Bool = false,
        available: Bool = false,
        consent: String = "idle",
        privateRequest: String? = nil
    ) {
        self.enabled = enabled
        self.roomListening = roomListening
        self.available = available
        self.consent = consent
        self.privateRequest = privateRequest
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        enabled = try c.decodeIfPresent(Bool.self, forKey: .enabled) ?? false
        roomListening = try c.decodeIfPresent(Bool.self, forKey: .roomListening) ?? false
        available = try c.decodeIfPresent(Bool.self, forKey: .available) ?? false
        consent = try c.decodeIfPresent(String.self, forKey: .consent) ?? "idle"
        privateRequest = try c.decodeIfPresent(String.self, forKey: .privateRequest)
    }
}

public struct PeerCapabilities: Codable, Hashable, Sendable {
    public var shareEvents: Bool
    public var sharePhotos: Bool
    public var shareNotes: Bool
    public var syncFocus: Bool
    public var syncSounds: Bool
    public var syncMedia: Bool

    enum CodingKeys: String, CodingKey {
        case shareEvents = "share_events"
        case sharePhotos = "share_photos"
        case shareNotes = "share_notes"
        case syncFocus = "sync_focus"
        case syncSounds = "sync_sounds"
        case syncMedia = "sync_media"
    }

    public init(
        shareEvents: Bool = true,
        sharePhotos: Bool = true,
        shareNotes: Bool = true,
        syncFocus: Bool = true,
        syncSounds: Bool = true,
        syncMedia: Bool = true
    ) {
        self.shareEvents = shareEvents
        self.sharePhotos = sharePhotos
        self.shareNotes = shareNotes
        self.syncFocus = syncFocus
        self.syncSounds = syncSounds
        self.syncMedia = syncMedia
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        shareEvents = try c.decodeIfPresent(Bool.self, forKey: .shareEvents) ?? true
        sharePhotos = try c.decodeIfPresent(Bool.self, forKey: .sharePhotos) ?? true
        shareNotes = try c.decodeIfPresent(Bool.self, forKey: .shareNotes) ?? true
        syncFocus = try c.decodeIfPresent(Bool.self, forKey: .syncFocus) ?? false
        syncSounds = try c.decodeIfPresent(Bool.self, forKey: .syncSounds) ?? false
        syncMedia = try c.decodeIfPresent(Bool.self, forKey: .syncMedia) ?? false
    }
}

public struct LinkedPeerSummary: Codable, Identifiable, Hashable, Sendable {
    public let id: String
    public let unitId: String
    public let name: String
    public let scope: String
    public let peerUrl: String?
    public let capabilities: PeerCapabilities
    public let linkedAtUnix: UInt64
    public let lastSyncedAtUnix: UInt64?
    public let lastSyncError: String?
    public let syncedEventCount: Int
    public let syncedPhotoCount: Int

    enum CodingKeys: String, CodingKey {
        case id, name, scope, capabilities
        case unitId = "unit_id"
        case peerUrl = "peer_url"
        case linkedAtUnix = "linked_at_unix"
        case lastSyncedAtUnix = "last_synced_at_unix"
        case lastSyncError = "last_sync_error"
        case syncedEventCount = "synced_event_count"
        case syncedPhotoCount = "synced_photo_count"
    }

    public init(
        id: String,
        unitId: String,
        name: String,
        scope: String,
        peerUrl: String? = nil,
        capabilities: PeerCapabilities = PeerCapabilities(),
        linkedAtUnix: UInt64 = 0,
        lastSyncedAtUnix: UInt64? = nil,
        lastSyncError: String? = nil,
        syncedEventCount: Int = 0,
        syncedPhotoCount: Int = 0
    ) {
        self.id = id
        self.unitId = unitId
        self.name = name
        self.scope = scope
        self.peerUrl = peerUrl
        self.capabilities = capabilities
        self.linkedAtUnix = linkedAtUnix
        self.lastSyncedAtUnix = lastSyncedAtUnix
        self.lastSyncError = lastSyncError
        self.syncedEventCount = syncedEventCount
        self.syncedPhotoCount = syncedPhotoCount
    }
}

public struct FamilyEventSummary: Codable, Identifiable, Hashable, Sendable {
    public let id: String
    public let title: String
    public let kind: String
    public let month: Int
    public let day: Int
    public let year: Int?
    public let person: String?
    public let shareWithLinked: Bool

    enum CodingKeys: String, CodingKey {
        case id, title, kind, month, day, year, person
        case shareWithLinked = "share_with_linked"
    }

    public init(
        id: String,
        title: String,
        kind: String,
        month: Int,
        day: Int,
        year: Int? = nil,
        person: String? = nil,
        shareWithLinked: Bool = true
    ) {
        self.id = id
        self.title = title
        self.kind = kind
        self.month = month
        self.day = day
        self.year = year
        self.person = person
        self.shareWithLinked = shareWithLinked
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        title = try c.decode(String.self, forKey: .title)
        kind = try c.decodeIfPresent(String.self, forKey: .kind) ?? "event"
        month = try c.decodeIfPresent(Int.self, forKey: .month) ?? 1
        day = try c.decodeIfPresent(Int.self, forKey: .day) ?? 1
        year = try c.decodeIfPresent(Int.self, forKey: .year)
        person = try c.decodeIfPresent(String.self, forKey: .person)
        shareWithLinked = try c.decodeIfPresent(Bool.self, forKey: .shareWithLinked) ?? true
    }
}

public struct FamilyNoteSummary: Codable, Identifiable, Hashable, Sendable {
    public let id: String
    public let fromName: String
    public let text: String
    public let receivedAtUnix: UInt64
    public let expiresAtUnix: UInt64

    enum CodingKeys: String, CodingKey {
        case id, text
        case fromName = "from_name"
        case receivedAtUnix = "received_at_unix"
        case expiresAtUnix = "expires_at_unix"
    }

    public init(id: String, fromName: String, text: String, receivedAtUnix: UInt64 = 0, expiresAtUnix: UInt64 = 0) {
        self.id = id
        self.fromName = fromName
        self.text = text
        self.receivedAtUnix = receivedAtUnix
        self.expiresAtUnix = expiresAtUnix
    }
}

public struct FamilySnapshot: Codable, Hashable, Sendable {
    public let unitId: String
    public let unitName: String
    public let events: [FamilyEventSummary]
    public let notes: [FamilyNoteSummary]
    public let peers: [LinkedPeerSummary]
    public let sharedPhotoAlbums: [String]

    enum CodingKeys: String, CodingKey {
        case events, notes, peers
        case unitId = "unit_id"
        case unitName = "unit_name"
        case sharedPhotoAlbums = "shared_photo_albums"
    }

    public init(
        unitId: String = "",
        unitName: String = "",
        events: [FamilyEventSummary] = [],
        notes: [FamilyNoteSummary] = [],
        peers: [LinkedPeerSummary] = [],
        sharedPhotoAlbums: [String] = []
    ) {
        self.unitId = unitId
        self.unitName = unitName
        self.events = events
        self.notes = notes
        self.peers = peers
        self.sharedPhotoAlbums = sharedPhotoAlbums
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        unitId = try c.decodeIfPresent(String.self, forKey: .unitId) ?? ""
        unitName = try c.decodeIfPresent(String.self, forKey: .unitName) ?? ""
        events = try c.decodeIfPresent([FamilyEventSummary].self, forKey: .events) ?? []
        notes = try c.decodeIfPresent([FamilyNoteSummary].self, forKey: .notes) ?? []
        peers = try c.decodeIfPresent([LinkedPeerSummary].self, forKey: .peers) ?? []
        sharedPhotoAlbums = try c.decodeIfPresent([String].self, forKey: .sharedPhotoAlbums) ?? []
    }
}

public struct BackupStatusSnapshot: Codable, Hashable, Sendable {
    public let recoveryKeyInitialized: Bool
    public let recoveryKeyRevealed: Bool
    public let recoveryKeyLocked: Bool
    public let pullTokenConfigured: Bool
    public let contentEtag: String
    public let lastBackupAtUnix: UInt64?
    public let trackedFiles: Int
    public let estimatedBytes: UInt64
    public let pullUrl: String?

    enum CodingKeys: String, CodingKey {
        case recoveryKeyInitialized = "recovery_key_initialized"
        case recoveryKeyRevealed = "recovery_key_revealed"
        case recoveryKeyLocked = "recovery_key_locked"
        case pullTokenConfigured = "pull_token_configured"
        case contentEtag = "content_etag"
        case lastBackupAtUnix = "last_backup_at_unix"
        case trackedFiles = "tracked_files"
        case estimatedBytes = "estimated_bytes"
        case pullUrl = "pull_url"
    }

    public init(
        recoveryKeyInitialized: Bool = false,
        recoveryKeyRevealed: Bool = false,
        recoveryKeyLocked: Bool = false,
        pullTokenConfigured: Bool = false,
        contentEtag: String = "",
        lastBackupAtUnix: UInt64? = nil,
        trackedFiles: Int = 0,
        estimatedBytes: UInt64 = 0,
        pullUrl: String? = nil
    ) {
        self.recoveryKeyInitialized = recoveryKeyInitialized
        self.recoveryKeyRevealed = recoveryKeyRevealed
        self.recoveryKeyLocked = recoveryKeyLocked
        self.pullTokenConfigured = pullTokenConfigured
        self.contentEtag = contentEtag
        self.lastBackupAtUnix = lastBackupAtUnix
        self.trackedFiles = trackedFiles
        self.estimatedBytes = estimatedBytes
        self.pullUrl = pullUrl
    }
}

public struct HomeAssistantFlockRevision: Codable, Hashable, Sendable {
    public let timestampMs: UInt64
    public let unitId: String

    enum CodingKeys: String, CodingKey {
        case timestampMs = "timestamp_ms"
        case unitId = "unit_id"
    }

    public init(timestampMs: UInt64, unitId: String) {
        self.timestampMs = timestampMs
        self.unitId = unitId
    }
}

public struct HomeAssistantFlockPeer: Codable, Hashable, Identifiable, Sendable {
    public let unitId: String
    public let name: String
    public let secure: Bool
    public let synced: Bool
    public var id: String { unitId }

    enum CodingKeys: String, CodingKey {
        case unitId = "unit_id"
        case name, secure, synced
    }

    public init(unitId: String, name: String, secure: Bool, synced: Bool) {
        self.unitId = unitId
        self.name = name
        self.secure = secure
        self.synced = synced
    }

    public enum SyncState: Sendable {
        case secureLinkNeeded, ready, synced, pending

        public var label: String {
            switch self {
            case .secureLinkNeeded: "Secure link needed"
            case .ready: "Ready"
            case .synced: "Synced"
            case .pending: "Waiting to sync"
            }
        }
    }

    public func syncState(source: HomeAssistantFlockRevision?, peer: HomeAssistantStatusSnapshot?) -> SyncState {
        guard secure else { return .secureLinkNeeded }
        guard let source else { return .ready }
        if let peerRevision = peer?.flockRevision,
           (peerRevision.timestampMs, peerRevision.unitId) >= (source.timestampMs, source.unitId) {
            return peerRevision == source ? .synced : .pending
        }
        return synced ? .synced : .pending
    }
}

public struct HomeAssistantStatusSnapshot: Codable, Hashable, Sendable {
    public let configured: Bool
    public let linked: Bool
    public let source: String
    public let hassUrl: String?
    public let hasRefreshToken: Bool
    public let runtimeAttached: Bool
    public let refreshFailed: Bool
    public let entityCount: Int
    public let flockRevision: HomeAssistantFlockRevision?
    public let flockPeers: [HomeAssistantFlockPeer]

    enum CodingKeys: String, CodingKey {
        case configured, linked, source
        case hassUrl = "hass_url"
        case hasRefreshToken = "has_refresh_token"
        case runtimeAttached = "runtime_attached"
        case refreshFailed = "refresh_failed"
        case entityCount = "entity_count"
        case flockRevision = "flock_revision"
        case flockPeers = "flock_peers"
    }

    public init(
        configured: Bool = false,
        linked: Bool = false,
        source: String = "none",
        hassUrl: String? = nil,
        hasRefreshToken: Bool = false,
        runtimeAttached: Bool = false,
        refreshFailed: Bool = false,
        entityCount: Int = 0,
        flockRevision: HomeAssistantFlockRevision? = nil,
        flockPeers: [HomeAssistantFlockPeer] = []
    ) {
        self.configured = configured
        self.linked = linked
        self.source = source
        self.hassUrl = hassUrl
        self.hasRefreshToken = hasRefreshToken
        self.runtimeAttached = runtimeAttached
        self.refreshFailed = refreshFailed
        self.entityCount = entityCount
        self.flockRevision = flockRevision
        self.flockPeers = flockPeers
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        configured = try c.decodeIfPresent(Bool.self, forKey: .configured) ?? false
        linked = try c.decodeIfPresent(Bool.self, forKey: .linked) ?? false
        source = try c.decodeIfPresent(String.self, forKey: .source) ?? "none"
        hassUrl = try c.decodeIfPresent(String.self, forKey: .hassUrl)
        hasRefreshToken = try c.decodeIfPresent(Bool.self, forKey: .hasRefreshToken) ?? false
        runtimeAttached = try c.decodeIfPresent(Bool.self, forKey: .runtimeAttached) ?? false
        refreshFailed = try c.decodeIfPresent(Bool.self, forKey: .refreshFailed) ?? false
        entityCount = try c.decodeIfPresent(Int.self, forKey: .entityCount) ?? 0
        flockRevision = try c.decodeIfPresent(HomeAssistantFlockRevision.self, forKey: .flockRevision)
        flockPeers = try c.decodeIfPresent([HomeAssistantFlockPeer].self, forKey: .flockPeers) ?? []
    }

    public var sourceLabel: String {
        switch source {
        case "oauth": return "Linked via Safari OAuth"
        case "token": return "Long-Lived Access Token"
        case "external": return "Configured on display"
        default: return "Not connected"
        }
    }
}

public struct HAOAuthStartResponse: Codable, Hashable, Sendable {
    public let hassUrl: String
    public let authorizeUrl: String
    public let clientId: String
    public let state: String
    public let expiresAt: UInt64

    enum CodingKeys: String, CodingKey {
        case state
        case hassUrl = "hass_url"
        case authorizeUrl = "authorize_url"
        case clientId = "client_id"
        case expiresAt = "expires_at"
    }

    public init(hassUrl: String, authorizeUrl: String, clientId: String, state: String, expiresAt: UInt64) {
        self.hassUrl = hassUrl
        self.authorizeUrl = authorizeUrl
        self.clientId = clientId
        self.state = state
        self.expiresAt = expiresAt
    }
}

public struct DiscoveredHomeAssistantServer: Identifiable, Hashable, Sendable {
    public let id: String
    public let name: String
    public let url: String
    public let version: String?
    public let isInternal: Bool

    public init(id: String, name: String, url: String, version: String? = nil, isInternal: Bool = true) {
        self.id = id
        self.name = name
        self.url = url
        self.version = version
        self.isInternal = isInternal
    }
}

public struct CompanionStateResponse: Codable, Hashable, Sendable {
    public var unit: CompanionUnitIdentity
    public var device: DeviceStatusSnapshot
    public var settings: SettingsWrapperResponse
    public var screensaver: ScreensaverStatusSnapshot
    public var music: MusicStatusSnapshot
    public var wake: WakeStatusSnapshot
    public var auth: AIAuthStatusSnapshot
    public var aiConfig: RuntimeAiConfigSnapshot?
    public var apiUsage: ApiUsageSnapshot?
    public var homeAssistant: HomeAssistantStatusSnapshot
    public var soundRequestCount: Int? = nil
    public var currentDevice: CurrentDeviceIdentity
    public var pairedDevices: [PairedDeviceSummary]
    public var voiceMemory: VoiceMemoryStatus
    public var family: FamilySnapshot

    enum CodingKeys: String, CodingKey {
        case unit, device, settings, screensaver, music, wake, auth, family
        case aiConfig = "ai_config"
        case apiUsage = "api_usage"
        case homeAssistant = "home_assistant"
        case soundRequestCount = "sound_request_count"
        case currentDevice = "current_device"
        case pairedDevices = "paired_devices"
        case voiceMemory = "voice_memory"
    }

    public init(
        unit: CompanionUnitIdentity,
        device: DeviceStatusSnapshot,
        settings: SettingsWrapperResponse,
        screensaver: ScreensaverStatusSnapshot,
        music: MusicStatusSnapshot,
        wake: WakeStatusSnapshot,
        auth: AIAuthStatusSnapshot,
        aiConfig: RuntimeAiConfigSnapshot? = nil,
        apiUsage: ApiUsageSnapshot? = nil,
        homeAssistant: HomeAssistantStatusSnapshot = HomeAssistantStatusSnapshot(),
        currentDevice: CurrentDeviceIdentity,
        pairedDevices: [PairedDeviceSummary],
        voiceMemory: VoiceMemoryStatus,
        family: FamilySnapshot
    ) {
        self.unit = unit
        self.device = device
        self.settings = settings
        self.screensaver = screensaver
        self.music = music
        self.wake = wake
        self.auth = auth
        self.aiConfig = aiConfig
        self.apiUsage = apiUsage
        self.homeAssistant = homeAssistant
        self.currentDevice = currentDevice
        self.pairedDevices = pairedDevices
        self.voiceMemory = voiceMemory
        self.family = family
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        unit = try c.decode(CompanionUnitIdentity.self, forKey: .unit)
        device = try c.decode(DeviceStatusSnapshot.self, forKey: .device)
        settings = try c.decode(SettingsWrapperResponse.self, forKey: .settings)
        screensaver = try c.decode(ScreensaverStatusSnapshot.self, forKey: .screensaver)
        music = try c.decode(MusicStatusSnapshot.self, forKey: .music)
        wake = try c.decode(WakeStatusSnapshot.self, forKey: .wake)
        auth = try c.decode(AIAuthStatusSnapshot.self, forKey: .auth)
        aiConfig = try c.decodeIfPresent(RuntimeAiConfigSnapshot.self, forKey: .aiConfig)
        apiUsage = try c.decodeIfPresent(ApiUsageSnapshot.self, forKey: .apiUsage)
        homeAssistant = try c.decodeIfPresent(HomeAssistantStatusSnapshot.self, forKey: .homeAssistant)
            ?? HomeAssistantStatusSnapshot(
                configured: device.homeConfigured,
                linked: false,
                source: device.homeConfigured ? "external" : "none",
                runtimeAttached: device.homeConfigured
            )
        soundRequestCount = try c.decodeIfPresent(Int.self, forKey: .soundRequestCount)
        currentDevice = try c.decode(CurrentDeviceIdentity.self, forKey: .currentDevice)
        pairedDevices = try c.decode([PairedDeviceSummary].self, forKey: .pairedDevices)
        voiceMemory = try c.decode(VoiceMemoryStatus.self, forKey: .voiceMemory)
        family = try c.decode(FamilySnapshot.self, forKey: .family)
    }

    public var isOwner: Bool {
        currentDevice.role == .owner
    }
}

public struct LinkInviteResponse: Codable, Hashable, Sendable {
    public let code: String
    public let scope: String
    public let unitId: String
    public let unitName: String
    public let expiresAtUnix: UInt64
    public let inviteUrl: String?

    enum CodingKeys: String, CodingKey {
        case code, scope
        case unitId = "unit_id"
        case unitName = "unit_name"
        case expiresAtUnix = "expires_at_unix"
        case inviteUrl = "invite_url"
    }
}

public struct OAuthStartResponse: Codable, Hashable, Sendable {
    public let provider: String
    public let authorizeUrl: String
    public let state: String
    public let expiresAt: UInt64

    enum CodingKeys: String, CodingKey {
        case provider, state
        case authorizeUrl = "authorize_url"
        case expiresAt = "expires_at"
    }
}

public struct PhotoManifestEntry: Codable, Hashable, Sendable {
    public var locationLabel: String?
    public var city: String?
    public var country: String?
    public let assetId: String
    public let filename: String
    public let sha256: String
    public let uploadedAt: UInt64
    public let focalX: Double?
    public let focalY: Double?
    public let focalSource: String?

    enum CodingKeys: String, CodingKey {
        case locationLabel = "location_label"
        case city
        case country
        case filename, sha256
        case assetId = "asset_id"
        case uploadedAt = "uploaded_at"
        case focalX = "focal_x"
        case focalY = "focal_y"
        case focalSource = "focal_source"
    }

    public init(
        assetId: String,
        filename: String,
        sha256: String,
        uploadedAt: UInt64,
        focalX: Double? = nil,
        focalY: Double? = nil,
        focalSource: String? = nil,
        locationLabel: String? = nil,
        city: String? = nil,
        country: String? = nil
    ) {
        self.locationLabel = locationLabel
        self.city = city
        self.country = country
        self.assetId = assetId
        self.filename = filename
        self.sha256 = sha256
        self.uploadedAt = uploadedAt
        self.focalX = focalX
        self.focalY = focalY
        self.focalSource = focalSource
    }

    /// True once this already-synced asset has authoritative on-device Vision or manual focal metadata.
    public var hasAuthoritativeFocal: Bool {
        guard let focalSource else { return false }
        return PhotoFocalSource(rawValue: focalSource)?.isClientAuthoritative ?? false
    }
}

public struct SyncedAssetsManifest: Codable, Hashable, Sendable {
    public let albumId: String?
    public let slug: String?
    public let assets: [PhotoManifestEntry]

    enum CodingKeys: String, CodingKey {
        case slug, assets
        case albumId = "album_id"
    }

    public init(albumId: String? = nil, slug: String? = nil, assets: [PhotoManifestEntry] = []) {
        self.albumId = albumId
        self.slug = slug
        self.assets = assets
    }
}

// MARK: - YouTube Kids Mode Policy & Pinned Music

public struct AllowedYouTubeChannel: Codable, Identifiable, Hashable, Sendable {
    public let channelId: String
    public let name: String

    public var id: String { channelId }

    enum CodingKeys: String, CodingKey {
        case channelId = "channel_id"
        case name
    }

    public init(channelId: String, name: String) {
        self.channelId = channelId
        self.name = name
    }
}

public struct YouTubePolicyRevision: Codable, Hashable, Sendable {
    public let timestampMs: UInt64
    public let unitId: String

    enum CodingKeys: String, CodingKey {
        case timestampMs = "timestamp_ms"
        case unitId = "unit_id"
    }

    public init(timestampMs: UInt64 = 0, unitId: String = "") {
        self.timestampMs = timestampMs
        self.unitId = unitId
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        timestampMs = try c.decodeIfPresent(UInt64.self, forKey: .timestampMs) ?? 0
        unitId = try c.decodeIfPresent(String.self, forKey: .unitId) ?? ""
    }
}

public struct RoomYouTubePolicy: Codable, Hashable, Sendable {
    public var calmBrowse: Bool
    public var kidsModeEnabled: Bool
    public var dailyLimitMins: Int
    public var bedtimeStartHour: Int
    public var bedtimeEndHour: Int
    public var countAudioOnlyTowardsLimit: Bool
    public var allowMusicDuringBedtime: Bool
    public var blockExternalReceiversInKidsMode: Bool

    enum CodingKeys: String, CodingKey {
        case calmBrowse = "calm_browse"
        case kidsModeEnabled = "kids_mode_enabled"
        case dailyLimitMins = "daily_limit_mins"
        case bedtimeStartHour = "bedtime_start_hour"
        case bedtimeEndHour = "bedtime_end_hour"
        case countAudioOnlyTowardsLimit = "count_audio_only_towards_limit"
        case allowMusicDuringBedtime = "allow_music_during_bedtime"
        case blockExternalReceiversInKidsMode = "block_external_receivers_in_kids_mode"
    }

    public init(
        calmBrowse: Bool = true,
        kidsModeEnabled: Bool = false,
        dailyLimitMins: Int = 30,
        bedtimeStartHour: Int = 20,
        bedtimeEndHour: Int = 7,
        countAudioOnlyTowardsLimit: Bool = false,
        allowMusicDuringBedtime: Bool = false,
        blockExternalReceiversInKidsMode: Bool = true
    ) {
        self.calmBrowse = calmBrowse
        self.kidsModeEnabled = kidsModeEnabled
        self.dailyLimitMins = dailyLimitMins
        self.bedtimeStartHour = bedtimeStartHour
        self.bedtimeEndHour = bedtimeEndHour
        self.countAudioOnlyTowardsLimit = countAudioOnlyTowardsLimit
        self.allowMusicDuringBedtime = allowMusicDuringBedtime
        self.blockExternalReceiversInKidsMode = blockExternalReceiversInKidsMode
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        calmBrowse = try c.decodeIfPresent(Bool.self, forKey: .calmBrowse) ?? false
        kidsModeEnabled = try c.decodeIfPresent(Bool.self, forKey: .kidsModeEnabled) ?? false
        dailyLimitMins = try c.decodeIfPresent(Int.self, forKey: .dailyLimitMins) ?? 30
        bedtimeStartHour = try c.decodeIfPresent(Int.self, forKey: .bedtimeStartHour) ?? 20
        bedtimeEndHour = try c.decodeIfPresent(Int.self, forKey: .bedtimeEndHour) ?? 7
        countAudioOnlyTowardsLimit = try c.decodeIfPresent(Bool.self, forKey: .countAudioOnlyTowardsLimit) ?? false
        allowMusicDuringBedtime = try c.decodeIfPresent(Bool.self, forKey: .allowMusicDuringBedtime) ?? false
        blockExternalReceiversInKidsMode = try c.decodeIfPresent(Bool.self, forKey: .blockExternalReceiversInKidsMode) ?? true
    }
}

public struct YouTubePolicyStatus: Codable, Hashable, Sendable {
    public let usedSecsToday: Int
    public let remainingSecsToday: Int?
    public let blockedReason: String?
    public let unlockedForToday: Bool

    enum CodingKeys: String, CodingKey {
        case usedSecsToday = "used_secs_today"
        case remainingSecsToday = "remaining_secs_today"
        case blockedReason = "blocked_reason"
        case unlockedForToday = "unlocked_for_today"
    }

    public init(
        usedSecsToday: Int = 0,
        remainingSecsToday: Int? = nil,
        blockedReason: String? = nil,
        unlockedForToday: Bool = false
    ) {
        self.usedSecsToday = usedSecsToday
        self.remainingSecsToday = remainingSecsToday
        self.blockedReason = blockedReason
        self.unlockedForToday = unlockedForToday
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        usedSecsToday = try c.decodeIfPresent(Int.self, forKey: .usedSecsToday) ?? 0
        remainingSecsToday = try c.decodeIfPresent(Int.self, forKey: .remainingSecsToday)
        blockedReason = try c.decodeIfPresent(String.self, forKey: .blockedReason)
        unlockedForToday = try c.decodeIfPresent(Bool.self, forKey: .unlockedForToday) ?? false
    }

    public var usedMinutesToday: Int {
        max(0, usedSecsToday) / 60
    }

    public var remainingMinutesToday: Int? {
        guard let remainingSecsToday else { return nil }
        return remainingSecsToday <= 0 ? 0 : (remainingSecsToday + 59) / 60
    }
}

public struct YouTubePolicySnapshot: Codable, Hashable, Sendable {
    public var revision: YouTubePolicyRevision
    public var householdAllowlist: [AllowedYouTubeChannel]
    public var room: RoomYouTubePolicy
    public var status: YouTubePolicyStatus

    enum CodingKeys: String, CodingKey {
        case revision
        case householdAllowlist = "household_allowlist"
        case room
        case status
    }

    public init(
        revision: YouTubePolicyRevision = YouTubePolicyRevision(),
        householdAllowlist: [AllowedYouTubeChannel] = [],
        room: RoomYouTubePolicy = RoomYouTubePolicy(),
        status: YouTubePolicyStatus = YouTubePolicyStatus()
    ) {
        self.revision = revision
        self.householdAllowlist = householdAllowlist
        self.room = room
        self.status = status
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        revision = try c.decodeIfPresent(YouTubePolicyRevision.self, forKey: .revision) ?? YouTubePolicyRevision()
        householdAllowlist = try c.decodeIfPresent([AllowedYouTubeChannel].self, forKey: .householdAllowlist) ?? []
        room = try c.decodeIfPresent(RoomYouTubePolicy.self, forKey: .room) ?? RoomYouTubePolicy()
        status = try c.decodeIfPresent(YouTubePolicyStatus.self, forKey: .status) ?? YouTubePolicyStatus()
    }
}

public struct YouTubePolicyUpdate: Codable, Hashable, Sendable {
    public var householdAllowlist: [AllowedYouTubeChannel]?
    public var room: RoomYouTubePolicy?
    public var unlockToday: Bool?
    public var resetUsedToday: Bool?

    enum CodingKeys: String, CodingKey {
        case householdAllowlist = "household_allowlist"
        case room
        case unlockToday = "unlock_today"
        case resetUsedToday = "reset_used_today"
    }

    public init(
        householdAllowlist: [AllowedYouTubeChannel]? = nil,
        room: RoomYouTubePolicy? = nil,
        unlockToday: Bool? = nil,
        resetUsedToday: Bool? = nil
    ) {
        self.householdAllowlist = householdAllowlist
        self.room = room
        self.unlockToday = unlockToday
        self.resetUsedToday = resetUsedToday
    }
}

public struct PinnedMusicItem: Codable, Identifiable, Hashable, Sendable {
    public let id: String
    public let title: String
    public let artist: String
    public let sizeBytes: UInt64
    public let pinnedAtEpoch: UInt64

    enum CodingKeys: String, CodingKey {
        case id, title, artist
        case sizeBytes = "size_bytes"
        case pinnedAtEpoch = "pinned_at_epoch"
    }

    public init(
        id: String,
        title: String,
        artist: String,
        sizeBytes: UInt64,
        pinnedAtEpoch: UInt64
    ) {
        self.id = id
        self.title = title
        self.artist = artist
        self.sizeBytes = sizeBytes
        self.pinnedAtEpoch = pinnedAtEpoch
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        title = try c.decodeIfPresent(String.self, forKey: .title) ?? id
        artist = try c.decodeIfPresent(String.self, forKey: .artist) ?? ""
        sizeBytes = try c.decodeIfPresent(UInt64.self, forKey: .sizeBytes) ?? 0
        pinnedAtEpoch = try c.decodeIfPresent(UInt64.self, forKey: .pinnedAtEpoch) ?? 0
    }

    public var formattedSize: String {
        if sizeBytes >= 1_048_576 {
            return String(format: "%.1f MB", Double(sizeBytes) / 1_048_576.0)
        }
        let kb = max(1, (sizeBytes + 512) / 1024)
        return "\(kb) KB"
    }
}

public struct PinnedMusicList: Codable, Hashable, Sendable {
    public static let defaultMaxBytes: UInt64 = 83_886_080

    public let totalBytes: UInt64
    public let maxBytes: UInt64
    public let items: [PinnedMusicItem]

    enum CodingKeys: String, CodingKey {
        case totalBytes = "total_bytes"
        case maxBytes = "max_bytes"
        case items
    }

    public init(
        totalBytes: UInt64 = 0,
        maxBytes: UInt64 = PinnedMusicList.defaultMaxBytes,
        items: [PinnedMusicItem] = []
    ) {
        self.totalBytes = totalBytes
        self.maxBytes = maxBytes
        self.items = items
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        totalBytes = try c.decodeIfPresent(UInt64.self, forKey: .totalBytes) ?? 0
        maxBytes = try c.decodeIfPresent(UInt64.self, forKey: .maxBytes) ?? Self.defaultMaxBytes
        items = try c.decodeIfPresent([PinnedMusicItem].self, forKey: .items) ?? []
    }

    public var usageFraction: Double {
        guard maxBytes > 0 else { return 0 }
        return min(1.0, Double(totalBytes) / Double(maxBytes))
    }

    public var usedMegabytes: Double {
        Double(totalBytes) / 1_048_576.0
    }

    public var maxMegabytes: Double {
        Double(maxBytes) / 1_048_576.0
    }

    public var formattedUsageSummary: String {
        String(format: "%.1f / %.0f MB", usedMegabytes, maxMegabytes)
    }
}

// MARK: - YouTube Share Play & Lounge TV Link

/// Request body for `POST /api/youtube/play`.
public struct YouTubePlayRequest: Codable, Hashable, Sendable {
    public let url: String
    public let videoID: String?
    public let positionSecs: UInt64?

    enum CodingKeys: String, CodingKey {
        case url
        case videoID = "video_id"
        case positionSecs = "position_secs"
    }

    public init(url: String, videoID: String? = nil, positionSecs: UInt64? = nil) {
        self.url = url
        self.videoID = videoID
        self.positionSecs = positionSecs
    }
}

/// Response body for `POST /api/youtube/play`.
public struct YouTubePlayResponse: Codable, Hashable, Sendable {
    public let ok: Bool
    public let videoID: String?
    public let title: String?
    public let status: String?
    public let error: String?

    enum CodingKeys: String, CodingKey {
        case ok, title, status, error
        case videoID = "video_id"
    }

    public init(
        ok: Bool = true,
        videoID: String? = nil,
        title: String? = nil,
        status: String? = "playing",
        error: String? = nil
    ) {
        self.ok = ok
        self.videoID = videoID
        self.title = title
        self.status = status
        self.error = error
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        ok = try c.decodeIfPresent(Bool.self, forKey: .ok) ?? false
        videoID = try c.decodeIfPresent(String.self, forKey: .videoID)
        title = try c.decodeIfPresent(String.self, forKey: .title)
        status = try c.decodeIfPresent(String.self, forKey: .status)
        error = try c.decodeIfPresent(String.self, forKey: .error)
    }
}

/// Response body for `GET /api/youtube/lounge` ("Link with TV code").
public struct YouTubeLoungeStatus: Codable, Hashable, Sendable {
    public let ok: Bool
    public let dialName: String
    public let screenID: String?
    public let pairingCode: String?
    public let connected: Bool
    public let error: String?

    enum CodingKeys: String, CodingKey {
        case ok, connected, error
        case dialName = "dial_name"
        case screenID = "screen_id"
        case pairingCode = "pairing_code"
    }

    public init(
        ok: Bool = true,
        dialName: String = "Quack",
        screenID: String? = nil,
        pairingCode: String? = nil,
        connected: Bool = false,
        error: String? = nil
    ) {
        self.ok = ok
        self.dialName = dialName
        self.screenID = screenID
        self.pairingCode = pairingCode
        self.connected = connected
        self.error = error
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        ok = try c.decodeIfPresent(Bool.self, forKey: .ok) ?? false
        dialName = try c.decodeIfPresent(String.self, forKey: .dialName) ?? "Quack"
        screenID = try c.decodeIfPresent(String.self, forKey: .screenID)
        pairingCode = try c.decodeIfPresent(String.self, forKey: .pairingCode)
        connected = try c.decodeIfPresent(Bool.self, forKey: .connected) ?? false
        error = try c.decodeIfPresent(String.self, forKey: .error)
    }

    /// 12-digit code grouped into 3-digit blocks (`"123 456 789 012"`) for scannable display and paste.
    public var formattedPairingCode: String? {
        guard let raw = pairingCode?.trimmingCharacters(in: .whitespacesAndNewlines),
              !raw.isEmpty else {
            return nil
        }
        let digits = raw.filter { $0.isASCII && $0.isNumber }
        if digits.count == 12 {
            var groups: [String] = []
            groups.reserveCapacity(4)
            var idx = digits.startIndex
            for _ in 0..<4 {
                let next = digits.index(idx, offsetBy: 3)
                groups.append(String(digits[idx..<next]))
                idx = next
            }
            return groups.joined(separator: " ")
        }
        return raw
    }
}
