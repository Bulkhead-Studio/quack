// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import Testing
@testable import QuackKit

@Suite("Event History & Version Decoding")
struct HistoryDecodingTests {
    @Test("Decodes real EventBusSnapshot JSON with all QuackEvent variants")
    func decodesEventBusSnapshot() throws {
        let json = Data(#"""
        {
          "total_published": 42,
          "last_morning_weather_date": "2026-12-06",
          "active_moment": {
            "id": "m-1",
            "app": "weather",
            "silent": true,
            "reason": "morning first sight",
            "engaged": false
          },
          "recent_events": [
            {
              "seq": 40,
              "timestamp_ms": 1796544000000,
              "event": {
                "type": "presence_zone_changed",
                "from": "away",
                "to": "near",
                "source": "vcnl4200",
                "distance_m": 0.65,
                "local_hour": 8,
                "local_minute": 15,
                "local_date": "2026-12-06"
              }
            },
            {
              "seq": 41,
              "timestamp_ms": 1796544300000,
              "event": {
                "type": "weather_updated",
                "condition": "Partly Cloudy",
                "temperature_c": 21.6,
                "rain_soon": false,
                "location": "Tel Aviv"
              }
            },
            {
              "seq": 42,
              "timestamp_ms": 1796544600000,
              "event": {
                "type": "focus_mode_changed",
                "from": "sleep",
                "to": "off"
              }
            },
            {
              "seq": 43,
              "timestamp_ms": 1796544900000,
              "event": {
                "type": "screen_changed",
                "surface": "photos",
                "summary": "Photo Frame · Family"
              }
            },
            {
              "seq": 44,
              "timestamp_ms": 1796545000000,
              "event": {
                "type": "future_event_type"
              }
            }
          ]
        }
        """#.utf8)

        let snap = try JSONDecoder().decode(EventBusSnapshot.self, from: json)
        #expect(snap.totalPublished == 42)
        #expect(snap.lastMorningWeatherDate == "2026-12-06")
        #expect(snap.activeMoment?.app == "weather")
        #expect(snap.recentEvents.count == 5)
        #expect(snap.recentEvents[0].event.category == .presence)
        #expect(snap.recentEvents[1].event.badge == "22°C")
        #expect(snap.recentEvents[2].event.title == "Focus → Off")
        #expect(snap.recentEvents[3].event.title == "Photo Frame · Family")
        #expect(snap.recentEvents[4].event.category == .interaction)
    }
}
