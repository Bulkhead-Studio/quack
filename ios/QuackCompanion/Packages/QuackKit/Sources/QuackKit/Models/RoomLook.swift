// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

/// Local edit for the two appearance settings shown together in Look & Photos.
public struct RoomLook: Equatable, Sendable {
    public var face: QuackClockFace
    public var colors: QuackPaletteID
    public var followsHome: Bool

    public init(settings: DeviceSettingsSnapshot, defaults: HomeDefaults) {
        followsHome = settings.isFollowingHomeLook
        face = settings.isFollowingHome(.clockFace) ? defaults.clockFace : settings.resolvedClockFace
        colors = settings.isFollowingHome(.palette) ? defaults.palette : settings.resolvedDayPalette
    }

    /// Save the two choices and their scope in one request. Read other overrides at
    /// commit time so an unrelated edit to Photos or Voice is preserved.
    public func patch(preserving settings: DeviceSettingsSnapshot, defaults: HomeDefaults) -> [String: JSONValue] {
        var overrides = Set(settings.homeOverrides)
        let keys = [HomeOverrideKey.clockFace.rawValue, HomeOverrideKey.palette.rawValue]
        if followsHome {
            overrides.subtract(keys)
        } else {
            overrides.formUnion(keys)
        }
        return [
            "palette": .string((followsHome ? defaults.palette : colors).rawValue),
            "clock_face": .string((followsHome ? defaults.clockFace : face).rawValue),
            "home_overrides": .array(overrides.sorted().map { .string($0) })
        ]
    }
}

public extension HomeDefaults {
    /// Only send the defaults the display follows. Without its settings we cannot
    /// distinguish an inherited value from a deliberate room override.
    func patch(for settings: DeviceSettingsSnapshot?) -> [String: JSONValue] {
        guard let settings else { return [:] }
        var args: [String: JSONValue] = [:]
        if settings.isFollowingHome(.palette) {
            args["palette"] = .string(palette.rawValue)
        }
        if settings.isFollowingHome(.clockFace) {
            args["clock_face"] = .string(clockFace.rawValue)
        }
        if settings.isFollowingHome(.screensaver) {
            args["screensaver_enabled"] = .bool(screensaverEnabled)
            args["screensaver_style"] = .string(screensaverStyle)
            args["screensaver_idle_seconds"] = .int(screensaverIdleSeconds)
            args["screensaver_slide_seconds"] = .int(screensaverSlideSeconds)
            args["screensaver_show_clock"] = .bool(screensaverShowClock)
            args["screensaver_show_caption"] = .bool(screensaverShowCaption)
            args["screensaver_on_this_day"] = .bool(screensaverOnThisDay)
        }
        return args
    }
}
