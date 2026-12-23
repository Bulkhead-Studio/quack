// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Pluggable weather provider subsystem (`[[quack.weather.sources]]`).
//!
//! Provides:
//! - Canonical weather data model (`WeatherSnapshot`, `HourlyForecast`, `DailyForecast`)
//! - Declarative source config (`WeatherConfig`, `WeatherSourceConfig`)
//! - Pure WMO code mapper and Open-Meteo JSON parser
//! - Pluggable `WeatherProvider` trait with `OpenMeteoWeatherProvider` and `HttpPluginWeatherProvider`
//! - Priority-ordered `WeatherService` with fallback and in-memory snapshot caching

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use icu_normalizer::DecomposingNormalizer;
use reqwest::{Client, Url};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::policy::sanitize_text;
use crate::voice::ensure_rustls_crypto_provider;

pub const DEFAULT_WEATHER_REFRESH_SECS: u64 = 900;
pub const MIN_WEATHER_REFRESH_SECS: u64 = 60;
pub const MAX_WEATHER_REFRESH_SECS: u64 = 86_400;
pub const MAX_WEATHER_RESPONSE_BYTES: usize = 256 * 1024;
const WEATHER_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const AUTO_LOCATION_TIMEOUT: Duration = Duration::from_secs(8);
const AUTO_LOCATION_MAX_BYTES: usize = 64 * 1024;
const OPEN_METEO_ENDPOINT: &str = "https://api.open-meteo.com/v1/forecast";
const OPEN_METEO_GEOCODING_ENDPOINT: &str = "https://geocoding-api.open-meteo.com/v1/search";
const GEOCODING_TIMEOUT: Duration = Duration::from_secs(8);
const GEOCODING_MAX_BYTES: usize = 32 * 1024;
/// Limit for later spellings once a usable non-exact place is already in hand.
const GEOCODING_EXACT_RETRY_TIMEOUT: Duration = Duration::from_secs(2);
const GEOCODING_RESULT_COUNT: &str = "10";
const GEOCODING_NEAR_HOME_KM: f64 = 400.0;
const EARTH_RADIUS_KM: f64 = 6_371.0;
const GEOJS_ENDPOINT: &str = "https://get.geojs.io/v1/ip/geo.json";

const fn default_true() -> bool {
    true
}

const fn default_priority() -> u8 {
    50
}

const fn default_refresh_interval_secs() -> u64 {
    DEFAULT_WEATHER_REFRESH_SECS
}

fn deserialize_clamped_refresh_interval<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = u64::deserialize(deserializer)?;
    Ok(raw.clamp(MIN_WEATHER_REFRESH_SECS, MAX_WEATHER_REFRESH_SECS))
}

/// One hourly forecast slot in [`WeatherSnapshot::hourly`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HourlyForecast {
    /// Civil date at the forecast location, retained before formatting the hour.
    #[serde(default)]
    pub date: String,
    pub time_label: String,
    pub condition: String,
    pub is_day: bool,
    pub temperature: f64,
    pub precipitation_probability: Option<u8>,
}

/// One daily forecast slot in [`WeatherSnapshot::daily`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DailyForecast {
    pub date: String,
    pub condition: String,
    pub high: f64,
    pub low: f64,
    pub precipitation_probability: Option<u8>,
    pub precipitation_mm: Option<f64>,
    pub sunrise: Option<String>,
    pub sunset: Option<String>,
    pub uv_max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wind_max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apparent_range: Option<[f64; 2]>,
}

/// Normalized weather snapshot displayed on the Clock/Weather surfaces and read by tools.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WeatherSnapshot {
    pub location: String,
    pub condition: String,
    pub is_day: bool,
    pub temperature: f64,
    pub feels_like: Option<f64>,
    pub unit: String,
    pub humidity: Option<u8>,
    pub wind_speed: Option<f64>,
    pub wind_unit: String,
    pub uv_index: Option<f64>,
    pub sunrise: Option<String>,
    pub sunset: Option<String>,
    pub summary: String,
    pub hourly: Vec<HourlyForecast>,
    pub daily: Vec<DailyForecast>,
    pub source: String,
    pub fetched_at_epoch_ms: u64,
}

impl WeatherSnapshot {
    /// Returns `true` if any of the next 6 hourly entries indicates rain/storms or `>= 40%`
    /// precipitation probability.
    pub fn rain_expected_soon(&self) -> bool {
        self.hourly.iter().take(6).any(is_rain_expected_slot)
    }

    /// Build a concise 1-line human-readable summary for the current snapshot.
    pub fn build_summary(&self) -> String {
        let lead = if let Some(wet) = self.hourly.iter().take(6).find(|h| is_rain_expected_slot(h)) {
            let kind = match wet.condition.as_str() {
                "snowy" => "Snow",
                "snowy-rainy" => "Sleet",
                "hail" => "Hail",
                "lightning" | "lightning-rainy" => "Storms",
                _ => "Rain",
            };
            if wet.time_label.eq_ignore_ascii_case("now") {
                format!("{kind} likely now")
            } else {
                format!("{kind} likely around {}", wet.time_label)
            }
        } else {
            condition_display_label(&self.condition).to_string()
        };

        if let Some(today) = self.daily.first() {
            let high = today.high.round() as i64;
            let low = today.low.round() as i64;
            format!("{lead} · High {high}°, Low {low}°")
        } else {
            lead
        }
    }

    /// Generate a realistic 12-hour + 7-day synthetic snapshot for simulator & visual QA.
    pub fn demo_for_condition(condition: &str, is_day: bool) -> Self {
        let canonical = normalize_condition_slug(condition);
        let (temp, feels_like, humidity, wind_speed, uv_index, precip_prob, precip_mm): (
            f64,
            f64,
            u8,
            f64,
            f64,
            u8,
            f64,
        ) =
            match canonical {
                "sunny" => (25.0, 25.5, 40, 11.0, 7.2, 5, 0.0),
                "clear-night" => (16.0, 15.5, 58, 8.0, 0.0, 5, 0.0),
                "partlycloudy" => (21.0, 21.0, 52, 14.0, 5.4, 15, 0.0),
                "cloudy" => (17.5, 17.0, 68, 16.5, 2.5, 25, 0.0),
                "rainy" => (14.0, 12.5, 86, 21.0, 1.4, 75, 4.8),
                "pouring" => (13.0, 11.0, 94, 29.0, 1.0, 95, 18.5),
                "snowy" => (-2.0, -6.5, 88, 18.0, 0.8, 80, 6.2),
                "snowy-rainy" => (1.5, -2.5, 90, 20.0, 0.9, 75, 5.0),
                "lightning" | "lightning-rainy" => (19.0, 18.5, 89, 34.0, 2.1, 90, 14.2),
                "fog" => (11.5, 11.0, 96, 6.0, 1.2, 20, 0.0),
                "hail" => (9.0, 6.5, 85, 30.0, 1.8, 85, 9.5),
                "windy" => (18.0, 16.0, 48, 38.0, 4.6, 15, 0.0),
                _ => (20.0, 20.0, 55, 12.0, 4.0, 15, 0.0),
            };

        let start_hour: u8 = if is_day { 14 } else { 21 };
        let mut hourly = Vec::with_capacity(12);
        for i in 0..12u8 {
            let hour = (start_hour + i) % 24;
            let h_is_day = (6..20).contains(&hour);
            let time_label = if i == 0 {
                "Now".to_string()
            } else {
                format!("{hour:02}:00")
            };
            let delta = match i {
                0 => 0.0,
                1 => 0.5,
                2 => 0.5,
                3 => 0.0,
                4 => -0.8,
                5 => -1.5,
                6 => -2.2,
                7 => -3.0,
                8 => -3.5,
                9 => -3.8,
                10 => -3.5,
                _ => -2.8,
            };
            let h_cond = if i < 4 {
                if canonical == "sunny" && !h_is_day {
                    "clear-night"
                } else if canonical == "clear-night" && h_is_day {
                    "sunny"
                } else {
                    canonical
                }
            } else if i < 8 {
                match canonical {
                    "pouring" => "rainy",
                    "lightning-rainy" => "rainy",
                    "sunny" if !h_is_day => "clear-night",
                    "clear-night" if h_is_day => "sunny",
                    _ => canonical,
                }
            } else if is_precip_or_storm_condition(canonical) {
                "cloudy"
            } else if h_is_day {
                "partlycloudy"
            } else {
                "clear-night"
            };
            let h_prob = if i < 6 {
                precip_prob
            } else {
                precip_prob.saturating_sub(25)
            };

            hourly.push(HourlyForecast {
                date: format!("2026-04-{:02}", 1 + (start_hour + i) / 24),
                time_label,
                condition: h_cond.to_string(),
                is_day: h_is_day,
                temperature: ((temp + delta) * 10.0).round() / 10.0,
                precipitation_probability: Some(h_prob),
            });
        }

        let daily_base_cond = if canonical == "clear-night" {
            "sunny"
        } else {
            canonical
        };
        let mut daily = Vec::with_capacity(7);
        for d in 0..7u8 {
            let day_num = 1 + d;
            let d_cond = match d {
                0 => daily_base_cond,
                1 => daily_base_cond,
                2 | 3 => "partlycloudy",
                4 => {
                    if is_precip_or_storm_condition(daily_base_cond) {
                        "cloudy"
                    } else {
                        "partlycloudy"
                    }
                }
                _ => "sunny",
            };
            let high_offset = match d {
                0 => 2.0,
                1 => 1.5,
                2 => 2.5,
                3 => 3.0,
                4 => 1.0,
                5 => 2.5,
                _ => 3.5,
            };
            let low_offset = match d {
                0 => -6.0,
                1 => -6.5,
                2 => -5.5,
                3 => -5.0,
                4 => -6.5,
                5 => -5.5,
                _ => -4.5,
            };
            let d_prob = if d <= 1 {
                precip_prob
            } else if d == 4 {
                precip_prob.min(35)
            } else {
                10
            };
            let d_mm = if d <= 1 { precip_mm } else { 0.0 };
            daily.push(DailyForecast {
                date: format!("2026-04-{day_num:02}"),
                condition: d_cond.to_string(),
                high: ((temp + high_offset) * 10.0).round() / 10.0,
                low: ((temp + low_offset) * 10.0).round() / 10.0,
                precipitation_probability: Some(d_prob),
                precipitation_mm: Some(d_mm),
                sunrise: Some(format!("06:{:02}", 42 - d)),
                sunset: Some(format!("19:{:02}", 18 + d)),
                uv_max: Some(uv_index),
                wind_max: None,
                apparent_range: None,
            });
        }

        let mut snap = Self {
            location: "Home".to_string(),
            condition: canonical.to_string(),
            is_day,
            temperature: temp,
            feels_like: Some(feels_like),
            unit: "°C".to_string(),
            humidity: Some(humidity),
            wind_speed: Some(wind_speed),
            wind_unit: "km/h".to_string(),
            uv_index: Some(uv_index),
            sunrise: Some("06:42".to_string()),
            sunset: Some("19:18".to_string()),
            summary: String::new(),
            hourly,
            daily,
            source: "demo".to_string(),
            fetched_at_epoch_ms: 0,
        };
        snap.summary = snap.build_summary();
        snap
    }

    /// Default demo snapshot (`partlycloudy`, daytime).
    pub fn demo() -> Self {
        Self::demo_for_condition("partlycloudy", true)
    }
}

fn is_rain_expected_slot(h: &HourlyForecast) -> bool {
    h.precipitation_probability.is_some_and(|p| p >= 40)
        || is_precip_or_storm_condition(&h.condition)
}

fn is_precip_or_storm_condition(condition: &str) -> bool {
    matches!(
        condition,
        "rainy" | "pouring" | "lightning" | "lightning-rainy" | "snowy-rainy" | "hail"
    )
}

fn normalize_condition_slug(condition: &str) -> &str {
    match condition.trim() {
        "sunny" | "clear-night" | "partlycloudy" | "cloudy" | "rainy" | "pouring" | "snowy"
        | "snowy-rainy" | "fog" | "hail" | "lightning" | "lightning-rainy" | "windy" => {
            condition.trim()
        }
        _ => "partlycloudy",
    }
}

fn condition_display_label(condition: &str) -> &'static str {
    match condition {
        "sunny" => "Sunny",
        "clear-night" => "Clear night",
        "partlycloudy" => "Partly cloudy",
        "cloudy" => "Cloudy",
        "rainy" => "Rainy",
        "pouring" => "Heavy rain",
        "snowy" => "Snowy",
        "snowy-rainy" => "Sleet",
        "fog" => "Foggy",
        "hail" => "Hail",
        "lightning" | "lightning-rainy" => "Thunderstorms",
        "windy" => "Windy",
        _ => "Fair",
    }
}

/// One declarative entry inside `[[quack.weather.sources]]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WeatherSourceConfig {
    OpenMeteo {
        #[serde(default)]
        id: String,
        #[serde(default)]
        label: String,
        #[serde(default = "default_true")]
        enabled: bool,
        #[serde(default = "default_priority")]
        priority: u8,
        latitude: f64,
        longitude: f64,
        #[serde(default)]
        location_name: Option<String>,
        #[serde(default)]
        unit: Option<String>,
    },
    HomeAssistant {
        #[serde(default)]
        id: String,
        #[serde(default)]
        label: String,
        #[serde(default = "default_true")]
        enabled: bool,
        #[serde(default = "default_priority")]
        priority: u8,
        #[serde(default)]
        entity_id: Option<String>,
        #[serde(default)]
        location_name: Option<String>,
    },
    HttpPlugin {
        #[serde(default)]
        id: String,
        #[serde(default)]
        label: String,
        #[serde(default = "default_true")]
        enabled: bool,
        #[serde(default = "default_priority")]
        priority: u8,
        endpoint: String,
        #[serde(default)]
        auth_env: Option<String>,
    },
}

impl WeatherSourceConfig {
    pub fn id(&self) -> &str {
        match self {
            Self::OpenMeteo { id, .. }
            | Self::HomeAssistant { id, .. }
            | Self::HttpPlugin { id, .. } => id,
        }
    }

    pub fn label(&self) -> &str {
        match self {
            Self::OpenMeteo { label, .. }
            | Self::HomeAssistant { label, .. }
            | Self::HttpPlugin { label, .. } => label,
        }
    }

    pub fn enabled(&self) -> bool {
        match self {
            Self::OpenMeteo { enabled, .. }
            | Self::HomeAssistant { enabled, .. }
            | Self::HttpPlugin { enabled, .. } => *enabled,
        }
    }

    pub fn priority(&self) -> u8 {
        match self {
            Self::OpenMeteo { priority, .. }
            | Self::HomeAssistant { priority, .. }
            | Self::HttpPlugin { priority, .. } => *priority,
        }
    }
}

/// Declarative `[quack.weather]` configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WeatherConfig {
    pub sources: Vec<WeatherSourceConfig>,
    #[serde(
        default = "default_refresh_interval_secs",
        deserialize_with = "deserialize_clamped_refresh_interval"
    )]
    pub refresh_interval_secs: u64,
}

impl Default for WeatherConfig {
    fn default() -> Self {
        Self {
            sources: Vec::new(),
            refresh_interval_secs: DEFAULT_WEATHER_REFRESH_SECS,
        }
    }
}

impl WeatherConfig {
    /// Returns `refresh_interval_secs` clamped to `60..=86_400`.
    pub fn effective_refresh_interval_secs(&self) -> u64 {
        self.refresh_interval_secs
            .clamp(MIN_WEATHER_REFRESH_SECS, MAX_WEATHER_REFRESH_SECS)
    }
}

/// Map a WMO weather interpretation code (0–99) and day/night flag to a canonical slug.
pub fn wmo_code_to_condition(code: u32, is_day: bool) -> &'static str {
    match code {
        0 => {
            if is_day {
                "sunny"
            } else {
                "clear-night"
            }
        }
        1 | 2 => "partlycloudy",
        3 => "cloudy",
        45 | 48 => "fog",
        51 | 53 | 55 | 56 | 57 | 61 | 63 | 80 | 81 => "rainy",
        65 | 66 | 67 | 82 => "pouring",
        71 | 73 | 75 | 77 | 85 | 86 => "snowy",
        95 => "lightning",
        96 | 99 => "lightning-rainy",
        _ => "cloudy",
    }
}

fn json_bool_or_int(val: &Value) -> Option<bool> {
    val.as_bool()
        .or_else(|| val.as_u64().map(|n| n != 0))
        .or_else(|| val.as_i64().map(|n| n != 0))
}

fn json_u8_percent(val: &Value) -> Option<u8> {
    val.as_u64()
        .map(|n| n.min(100) as u8)
        .or_else(|| val.as_f64().map(|f| f.round().clamp(0.0, 100.0) as u8))
}

fn json_u32(val: &Value) -> Option<u32> {
    val.as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .or_else(|| val.as_f64().map(|f| f.round().max(0.0) as u32))
}

fn extract_hh_mm(iso: &str) -> Option<String> {
    let time_part = iso.split('T').nth(1).unwrap_or(iso).trim();
    let hhmm = time_part.get(..5)?;
    let bytes = hhmm.as_bytes();
    if bytes[0].is_ascii_digit()
        && bytes[1].is_ascii_digit()
        && bytes[2] == b':'
        && bytes[3].is_ascii_digit()
        && bytes[4].is_ascii_digit()
    {
        Some(hhmm.to_string())
    } else {
        None
    }
}

fn extract_hour_label(iso: &str) -> Option<String> {
    let time_part = iso.split('T').nth(1).unwrap_or(iso).trim();
    let hh = time_part.get(..2)?;
    if hh.bytes().all(|b| b.is_ascii_digit()) {
        Some(format!("{hh}:00"))
    } else {
        None
    }
}

fn hourly_start_index(times: &[Value], current_time: Option<&str>) -> usize {
    let Some(cur_hour_prefix) = current_time.and_then(|t| t.get(..13)) else {
        return 0;
    };
    times
        .iter()
        .position(|v| {
            v.as_str()
                .and_then(|s| s.get(..13))
                .is_some_and(|prefix| prefix >= cur_hour_prefix)
        })
        .unwrap_or(0)
}

#[derive(Default)]
struct DayMetrics {
    wind_max: Option<f64>,
    uv_max: Option<f64>,
    apparent_range: Option<[f64; 2]>,
}

fn daily_hourly_metrics(raw: &Value) -> BTreeMap<chrono::NaiveDate, DayMetrics> {
    let hourly = &raw["hourly"];
    let mut days = BTreeMap::new();
    if let Some(times) = hourly["time"].as_array() {
        for (i, time) in times.iter().enumerate() {
            let Some(date) = time.as_str().and_then(provider_date) else {
                continue;
            };
            let value = |key: &str| hourly.get(key)?.get(i)?.as_f64();
            let day: &mut DayMetrics = days.entry(date).or_default();
            if let Some(wind) = value("wind_speed_10m").filter(|v| *v >= 0.0) {
                day.wind_max = Some(day.wind_max.map_or(wind, |max| wind.max(max)));
            }
            if let Some(uv) = value("uv_index").filter(|v| *v >= 0.0) {
                day.uv_max = Some(day.uv_max.map_or(uv, |max| uv.max(max)));
            }
            if let Some(apparent) = value("apparent_temperature") {
                let [min, max] = day.apparent_range.unwrap_or([apparent, apparent]);
                day.apparent_range = Some([apparent.min(min), apparent.max(max)]);
            }
        }
    }
    days
}

fn provider_date(value: &str) -> Option<chrono::NaiveDate> {
    // Open-Meteo returns civil timestamps in the queried location's timezone.
    // Retain that date even when the device is viewing a forecast in another timezone.
    let date = value.split_once('T').map_or(value, |(date, _)| date);
    chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()
}

/// Pure parser turning an Open-Meteo `/v1/forecast` JSON response into a [`WeatherSnapshot`].
pub fn parse_open_meteo_json(
    raw: &Value,
    location_name: &str,
    fahrenheit: bool,
    now_ms: u64,
) -> Result<WeatherSnapshot, String> {
    let current = raw
        .get("current")
        .and_then(Value::as_object)
        .ok_or_else(|| "missing 'current' object in Open-Meteo payload".to_string())?;

    let temperature = current
        .get("temperature_2m")
        .and_then(Value::as_f64)
        .ok_or_else(|| "missing 'current.temperature_2m' in Open-Meteo payload".to_string())?;

    let is_day = current
        .get("is_day")
        .and_then(json_bool_or_int)
        .unwrap_or(true);
    let current_code = current
        .get("weather_code")
        .or_else(|| current.get("weathercode"))
        .and_then(json_u32)
        .unwrap_or(0);
    let condition = wmo_code_to_condition(current_code, is_day).to_string();

    let feels_like = current.get("apparent_temperature").and_then(Value::as_f64);
    let humidity = current
        .get("relative_humidity_2m")
        .and_then(json_u8_percent);
    let wind_speed = current
        .get("wind_speed_10m")
        .or_else(|| current.get("windspeed_10m"))
        .and_then(Value::as_f64);
    let current_time = current.get("time").and_then(Value::as_str);

    let mut hourly = Vec::new();
    if let Some(hourly_obj) = raw.get("hourly").and_then(Value::as_object)
        && let Some(times) = hourly_obj.get("time").and_then(Value::as_array)
    {
        let temps = hourly_obj.get("temperature_2m").and_then(Value::as_array);
        let probs = hourly_obj
            .get("precipitation_probability")
            .and_then(Value::as_array);
        let codes = hourly_obj
            .get("weather_code")
            .or_else(|| hourly_obj.get("weathercode"))
            .and_then(Value::as_array);
        let day_flags = hourly_obj.get("is_day").and_then(Value::as_array);

        let start = hourly_start_index(times, current_time);
        for (offset, idx) in (start..times.len()).take(24).enumerate() {
            let Some(temp) = temps.and_then(|arr| arr.get(idx)).and_then(Value::as_f64) else {
                continue;
            };
            let h_is_day = day_flags
                .and_then(|arr| arr.get(idx))
                .and_then(json_bool_or_int)
                .unwrap_or(is_day);
            let h_code = codes
                .and_then(|arr| arr.get(idx))
                .and_then(json_u32)
                .unwrap_or(current_code);
            let h_prob = probs
                .and_then(|arr| arr.get(idx))
                .and_then(json_u8_percent);
            let time_label = if offset == 0 {
                "Now".to_string()
            } else {
                times[idx]
                    .as_str()
                    .and_then(extract_hour_label)
                    .unwrap_or_else(|| format!("+{offset}h"))
            };

            hourly.push(HourlyForecast {
                date: times[idx].as_str().and_then(provider_date).map(|d| d.to_string()).unwrap_or_default(),
                time_label,
                condition: wmo_code_to_condition(h_code, h_is_day).to_string(),
                is_day: h_is_day,
                temperature: temp,
                precipitation_probability: h_prob,
            });
        }
    }

    let daily_value = |key: &str, idx: usize| raw.get("daily")?.get(key)?.get(idx);
    let sun_time = |key: &str, idx| daily_value(key, idx)?.as_str().and_then(extract_hh_mm);
    let mut daily = Vec::new();
    let metrics_by_day = daily_hourly_metrics(raw);

    if let Some(daily_obj) = raw.get("daily").and_then(Value::as_object) {
        if let Some(dates) = daily_obj.get("time").and_then(Value::as_array) {
            let codes = daily_obj
                .get("weather_code")
                .or_else(|| daily_obj.get("weathercode"))
                .and_then(Value::as_array);
            let highs = daily_obj
                .get("temperature_2m_max")
                .and_then(Value::as_array);
            let lows = daily_obj
                .get("temperature_2m_min")
                .and_then(Value::as_array);
            let probs = daily_obj
                .get("precipitation_probability_max")
                .and_then(Value::as_array);
            let sums = daily_obj
                .get("precipitation_sum")
                .and_then(Value::as_array);

            for idx in 0..dates.len().min(7) {
                let Some(date) = dates[idx].as_str() else {
                    continue;
                };
                let Some(high) = highs.and_then(|arr| arr.get(idx)).and_then(Value::as_f64) else {
                    continue;
                };
                let Some(low) = lows.and_then(|arr| arr.get(idx)).and_then(Value::as_f64) else {
                    continue;
                };
                let d_code = codes
                    .and_then(|arr| arr.get(idx))
                    .and_then(json_u32)
                    .unwrap_or(0);
                let d_prob = probs
                    .and_then(|arr| arr.get(idx))
                    .and_then(json_u8_percent);
                let d_mm = sums.and_then(|arr| arr.get(idx)).and_then(Value::as_f64);

                let metrics = provider_date(date).and_then(|date| metrics_by_day.get(&date));
                daily.push(DailyForecast {
                    date: sanitize_text(date, 32),
                    condition: wmo_code_to_condition(d_code, true).to_string(),
                    high,
                    low,
                    precipitation_probability: d_prob,
                    precipitation_mm: d_mm,
                    sunrise: sun_time("sunrise", idx),
                    sunset: sun_time("sunset", idx),
                    uv_max: daily_value("uv_index_max", idx)
                        .and_then(Value::as_f64)
                        .filter(|uv| *uv >= 0.0)
                        .or_else(|| metrics.and_then(|m| m.uv_max)),
                    wind_max: metrics.and_then(|m| m.wind_max),
                    apparent_range: metrics.and_then(|m| m.apparent_range),
                });
            }
        }
    }

    let sunrise = sun_time("sunrise", 0);
    let sunset = sun_time("sunset", 0);
    let uv_index = daily_value("uv_index_max", 0)
        .and_then(Value::as_f64)
        .or_else(|| current.get("uv_index").and_then(Value::as_f64));
    let clean_loc = sanitize_text(location_name.trim(), 64);
    let location = if clean_loc.is_empty() {
        "Home".to_string()
    } else {
        clean_loc
    };

    let mut snap = WeatherSnapshot {
        location,
        condition,
        is_day,
        temperature,
        feels_like,
        unit: if fahrenheit { "°F" } else { "°C" }.to_string(),
        humidity,
        wind_speed,
        wind_unit: if fahrenheit { "mph" } else { "km/h" }.to_string(),
        uv_index,
        sunrise,
        sunset,
        summary: String::new(),
        hourly,
        daily,
        source: "open_meteo".to_string(),
        fetched_at_epoch_ms: now_ms,
    };
    snap.summary = snap.build_summary();
    Ok(snap)
}

/// Pluggable weather data provider.
#[async_trait]
pub trait WeatherProvider: Send + Sync {
    fn id(&self) -> &str;
    fn priority(&self) -> u8;
    /// `(latitude, longitude)` this provider reports for, when already known without I/O.
    fn coordinates(&self) -> Option<(f64, f64)> {
        None
    }
    async fn fetch(&self) -> Result<WeatherSnapshot, String>;
}

/// Open-Meteo HTTPS forecast provider (zero API key required).
#[derive(Debug, Clone)]
pub struct OpenMeteoWeatherProvider {
    id: String,
    priority: u8,
    latitude: f64,
    longitude: f64,
    location_name: String,
    fahrenheit: bool,
}

impl OpenMeteoWeatherProvider {
    pub fn new(
        id: impl Into<String>,
        priority: u8,
        latitude: f64,
        longitude: f64,
        location_name: impl Into<String>,
        fahrenheit: bool,
    ) -> Self {
        let raw_id = id.into();
        let id = if raw_id.trim().is_empty() {
            "open_meteo".to_string()
        } else {
            raw_id
        };
        let raw_loc = location_name.into();
        let location_name = if raw_loc.trim().is_empty() {
            "Home".to_string()
        } else {
            raw_loc
        };
        Self {
            id,
            priority,
            latitude,
            longitude,
            location_name,
            fahrenheit,
        }
    }
}

#[async_trait]
impl WeatherProvider for OpenMeteoWeatherProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn priority(&self) -> u8 {
        self.priority
    }

    fn coordinates(&self) -> Option<(f64, f64)> {
        Some((self.latitude, self.longitude))
    }

    async fn fetch(&self) -> Result<WeatherSnapshot, String> {
        if !self.latitude.is_finite() || !(-90.0..=90.0).contains(&self.latitude) {
            return Err("invalid latitude for Open-Meteo provider".to_string());
        }
        if !self.longitude.is_finite() || !(-180.0..=180.0).contains(&self.longitude) {
            return Err("invalid longitude for Open-Meteo provider".to_string());
        }

        ensure_rustls_crypto_provider();
        let client = Client::builder()
            .timeout(WEATHER_REQUEST_TIMEOUT)
            .build()
            .map_err(|e| format!("failed to build weather HTTP client: {e}"))?;

        let mut query: Vec<(&str, String)> = vec![
            ("latitude", self.latitude.to_string()),
            ("longitude", self.longitude.to_string()),
            (
                "current",
                "temperature_2m,relative_humidity_2m,apparent_temperature,is_day,weather_code,wind_speed_10m".to_string(),
            ),
            (
                "hourly",
                "temperature_2m,precipitation_probability,weather_code,is_day,wind_speed_10m,uv_index,apparent_temperature".to_string(),
            ),
            (
                "daily",
                "weather_code,temperature_2m_max,temperature_2m_min,sunrise,sunset,uv_index_max,precipitation_sum,precipitation_probability_max".to_string(),
            ),
            ("timezone", "auto".to_string()),
            ("forecast_days", "7".to_string()),
        ];
        if self.fahrenheit {
            query.push(("temperature_unit", "fahrenheit".to_string()));
            query.push(("wind_speed_unit", "mph".to_string()));
        }

        let resp = client
            .get(OPEN_METEO_ENDPOINT)
            .query(&query)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| format!("Open-Meteo request failed: {e}"))?;

        let bytes = read_bounded_bytes(resp, MAX_WEATHER_RESPONSE_BYTES).await?;
        let raw: Value = serde_json::from_slice(&bytes)
            .map_err(|e| format!("invalid Open-Meteo JSON payload: {e}"))?;
        parse_open_meteo_json(&raw, &self.location_name, self.fahrenheit, now_epoch_ms())
    }
}

/// Generic HTTP+JSON weather plugin provider (`[[quack.weather.sources]]` with `type = "http_plugin"`).
#[derive(Debug, Clone)]
pub struct HttpPluginWeatherProvider {
    id: String,
    priority: u8,
    endpoint: String,
    auth_env: Option<String>,
}

impl HttpPluginWeatherProvider {
    pub fn new(
        id: impl Into<String>,
        priority: u8,
        endpoint: impl Into<String>,
        auth_env: Option<String>,
    ) -> Self {
        let raw_id = id.into();
        let id = if raw_id.trim().is_empty() {
            "http_plugin".to_string()
        } else {
            raw_id
        };
        Self {
            id,
            priority,
            endpoint: endpoint.into(),
            auth_env,
        }
    }
}

#[async_trait]
impl WeatherProvider for HttpPluginWeatherProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn priority(&self) -> u8 {
        self.priority
    }

    async fn fetch(&self) -> Result<WeatherSnapshot, String> {
        let url = Url::parse(self.endpoint.trim())
            .map_err(|_| "invalid http_plugin weather endpoint URL".to_string())?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err("http_plugin weather endpoint must use http or https".to_string());
        }

        ensure_rustls_crypto_provider();
        let client = Client::builder()
            .timeout(WEATHER_REQUEST_TIMEOUT)
            .build()
            .map_err(|e| format!("failed to build weather HTTP client: {e}"))?;

        let mut req = client.get(url);
        if let Some(env_key) = self
            .auth_env
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
        {
            let token = std::env::var(env_key)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .ok_or_else(|| format!("missing weather auth env var {env_key}"))?;
            req = req.bearer_auth(token);
        }

        let resp = req
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| format!("http_plugin weather request failed: {e}"))?;

        let bytes = read_bounded_bytes(resp, MAX_WEATHER_RESPONSE_BYTES).await?;
        let mut snap: WeatherSnapshot = serde_json::from_slice(&bytes)
            .map_err(|e| format!("invalid http_plugin weather snapshot JSON: {e}"))?;
        if snap.summary.trim().is_empty() {
            snap.summary = snap.build_summary();
        }
        if snap.fetched_at_epoch_ms == 0 {
            snap.fetched_at_epoch_ms = now_epoch_ms();
        }
        Ok(snap)
    }
}

async fn read_bounded_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length()
        && len as usize > max_bytes
    {
        return Err(format!("weather response exceeds {max_bytes} byte limit"));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("failed reading weather response body: {e}"))?
    {
        if chunk.len() > max_bytes.saturating_sub(buf.len()) {
            return Err(format!("weather response exceeds {max_bytes} byte limit"));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn is_fahrenheit_unit(unit: Option<&str>) -> bool {
    unit.map(str::trim).is_some_and(|u| {
        u.eq_ignore_ascii_case("fahrenheit")
            || u.eq_ignore_ascii_case("imperial")
            || u.eq_ignore_ascii_case("°f")
            || u.eq_ignore_ascii_case("f")
    })
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Geographic coordinates, display label, and temperature unit preference discovered automatically.
#[derive(Debug, Clone, PartialEq)]
pub struct DiscoveredLocation {
    pub latitude: f64,
    pub longitude: f64,
    pub location_name: String,
    pub fahrenheit: bool,
}

fn valid_coordinates(lat: f64, lon: f64) -> bool {
    lat.is_finite()
        && (-90.0..=90.0).contains(&lat)
        && lon.is_finite()
        && (-180.0..=180.0).contains(&lon)
}

fn json_f64_or_str(val: &Value) -> Option<f64> {
    val.as_f64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        .filter(|f| f.is_finite())
}

fn clean_location_name(raw: Option<&str>) -> String {
    let cleaned = raw
        .map(|s| sanitize_text(s.trim(), 64))
        .unwrap_or_default();
    if cleaned.is_empty() {
        "Home".to_string()
    } else {
        cleaned
    }
}

/// Parse Home Assistant `/api/config` JSON into a [`DiscoveredLocation`].
pub fn parse_ha_config_location(raw: &Value) -> Option<DiscoveredLocation> {
    let latitude = raw.get("latitude").and_then(Value::as_f64)?;
    let longitude = raw.get("longitude").and_then(Value::as_f64)?;
    if !valid_coordinates(latitude, longitude) {
        return None;
    }
    let location_name = clean_location_name(raw.get("location_name").and_then(Value::as_str));
    let fahrenheit = raw
        .get("unit_system")
        .and_then(|u| u.get("temperature"))
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|t| t == "°F" || t.eq_ignore_ascii_case("f"));
    Some(DiscoveredLocation {
        latitude,
        longitude,
        location_name,
        fahrenheit,
    })
}

/// Parse GeoJS `/v1/ip/geo.json` payload into a [`DiscoveredLocation`].
pub fn parse_geojs_location(raw: &Value) -> Option<DiscoveredLocation> {
    let latitude = raw.get("latitude").and_then(json_f64_or_str)?;
    let longitude = raw.get("longitude").and_then(json_f64_or_str)?;
    if !valid_coordinates(latitude, longitude) {
        return None;
    }
    let location_name = clean_location_name(raw.get("city").and_then(Value::as_str));
    let fahrenheit = raw
        .get("country_code")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|cc| {
            cc.eq_ignore_ascii_case("US")
                || cc.eq_ignore_ascii_case("LR")
                || cc.eq_ignore_ascii_case("MM")
        });
    Some(DiscoveredLocation {
        latitude,
        longitude,
        location_name,
        fahrenheit,
    })
}

/// Zero-config Open-Meteo weather provider that resolves location once via Home Assistant
/// `/api/config` (if configured) and falls back to GeoJS IP geolocation.
pub struct AutoLocationWeatherProvider {
    ha_url: Option<String>,
    ha_token: Option<String>,
    cached: tokio::sync::RwLock<Option<DiscoveredLocation>>,
}

impl fmt::Debug for AutoLocationWeatherProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AutoLocationWeatherProvider")
            .field("ha_url", &self.ha_url)
            .field("has_ha_token", &self.ha_token.is_some())
            .finish()
    }
}

impl AutoLocationWeatherProvider {
    pub fn new(ha_url: Option<String>, ha_token: Option<String>) -> Self {
        let ha_url = ha_url
            .map(|u| u.trim().trim_end_matches('/').to_string())
            .filter(|u| !u.is_empty());
        let ha_token = ha_token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        Self {
            ha_url,
            ha_token,
            cached: tokio::sync::RwLock::new(None),
        }
    }

    async fn fetch_ha_location(&self, client: &Client) -> Result<DiscoveredLocation, String> {
        let (Some(base), Some(token)) = (self.ha_url.as_deref(), self.ha_token.as_deref()) else {
            return Err("Home Assistant URL/token not configured".to_string());
        };
        let endpoint = format!("{base}/api/config");
        let url = Url::parse(&endpoint)
            .map_err(|_| "invalid Home Assistant URL for weather location".to_string())?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err("Home Assistant URL must use http or https".to_string());
        }
        let resp = client
            .get(url)
            .bearer_auth(token)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| format!("Home Assistant /api/config request failed: {e}"))?;
        let bytes = read_bounded_bytes(resp, AUTO_LOCATION_MAX_BYTES).await?;
        let raw: Value = serde_json::from_slice(&bytes)
            .map_err(|e| format!("invalid Home Assistant /api/config JSON: {e}"))?;
        parse_ha_config_location(&raw)
            .ok_or_else(|| "Home Assistant /api/config missing valid latitude/longitude".to_string())
    }

    async fn fetch_geojs_location(client: &Client) -> Result<DiscoveredLocation, String> {
        let resp = client
            .get(GEOJS_ENDPOINT)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| format!("GeoJS request failed: {e}"))?;
        let bytes = read_bounded_bytes(resp, AUTO_LOCATION_MAX_BYTES).await?;
        let raw: Value = serde_json::from_slice(&bytes)
            .map_err(|e| format!("invalid GeoJS JSON: {e}"))?;
        parse_geojs_location(&raw)
            .ok_or_else(|| "GeoJS payload missing valid latitude/longitude".to_string())
    }

    async fn resolve_location(&self) -> Result<DiscoveredLocation, String> {
        if let Some(loc) = self.cached.read().await.clone() {
            return Ok(loc);
        }

        ensure_rustls_crypto_provider();
        let client = Client::builder()
            .timeout(AUTO_LOCATION_TIMEOUT)
            .build()
            .map_err(|e| format!("failed to build auto-location HTTP client: {e}"))?;

        let mut errors = Vec::new();
        if self.ha_url.is_some() && self.ha_token.is_some() {
            match self.fetch_ha_location(&client).await {
                Ok(loc) => {
                    *self.cached.write().await = Some(loc.clone());
                    return Ok(loc);
                }
                Err(err) => {
                    tracing::debug!(
                        "auto weather location via HA failed, falling back to GeoJS: {err}"
                    );
                    errors.push(err);
                }
            }
        }

        match Self::fetch_geojs_location(&client).await {
            Ok(loc) => {
                *self.cached.write().await = Some(loc.clone());
                Ok(loc)
            }
            Err(err) => {
                errors.push(err);
                Err(format!(
                    "auto weather location discovery failed: {}",
                    errors.join("; ")
                ))
            }
        }
    }
}

#[async_trait]
impl WeatherProvider for AutoLocationWeatherProvider {
    fn id(&self) -> &str {
        "auto_open_meteo"
    }

    fn priority(&self) -> u8 {
        200
    }

    fn coordinates(&self) -> Option<(f64, f64)> {
        let cached = self.cached.try_read().ok()?;
        cached.as_ref().map(|loc| (loc.latitude, loc.longitude))
    }

    async fn fetch(&self) -> Result<WeatherSnapshot, String> {
        let loc = self.resolve_location().await?;
        let provider = OpenMeteoWeatherProvider::new(
            self.id(),
            self.priority(),
            loc.latitude,
            loc.longitude,
            &loc.location_name,
            loc.fahrenheit,
        );
        provider.fetch().await
    }
}

/// Geocoded world place resolved via Open-Meteo Geocoding API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GeocodedPlace {
    pub name: String,
    pub admin1: Option<String>,
    pub country: Option<String>,
    pub country_code: Option<String>,
    pub latitude: f64,
    pub longitude: f64,
    pub display_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GeocodeLookupError {
    NotFound,
    Malformed(String),
}

impl GeocodeLookupError {
    fn into_message(self) -> String {
        match self {
            Self::NotFound => "Location not found".to_string(),
            Self::Malformed(msg) => msg,
        }
    }
}

/// Check the payload shape and return its non-empty result list.
fn geocoding_results(raw: &Value) -> Result<&[Value], GeocodeLookupError> {
    if !raw.is_object() {
        return Err(GeocodeLookupError::Malformed(
            "invalid Open-Meteo geocoding payload: expected object".to_string(),
        ));
    }
    match raw.get("results") {
        None => Err(GeocodeLookupError::NotFound),
        Some(Value::Array(arr)) if arr.is_empty() => Err(GeocodeLookupError::NotFound),
        Some(Value::Array(arr)) => Ok(arr),
        Some(_) => Err(GeocodeLookupError::Malformed(
            "malformed results field in geocoding response".to_string(),
        )),
    }
}

fn parse_geocoded_entry(entry: &Value) -> Result<GeocodedPlace, GeocodeLookupError> {
    let first = entry.as_object().ok_or_else(|| {
        GeocodeLookupError::Malformed("malformed entry in geocoding response".to_string())
    })?;

    let name = first
        .get("name")
        .and_then(Value::as_str)
        .map(|s| sanitize_text(s.trim(), 64))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            GeocodeLookupError::Malformed(
                "missing location name in geocoding response".to_string(),
            )
        })?;

    let latitude = first
        .get("latitude")
        .and_then(Value::as_f64)
        .ok_or_else(|| {
            GeocodeLookupError::Malformed("invalid coordinates in geocoding response".to_string())
        })?;
    let longitude = first
        .get("longitude")
        .and_then(Value::as_f64)
        .ok_or_else(|| {
            GeocodeLookupError::Malformed("invalid coordinates in geocoding response".to_string())
        })?;
    if !valid_coordinates(latitude, longitude) {
        return Err(GeocodeLookupError::Malformed(
            "invalid coordinates in geocoding response".to_string(),
        ));
    }

    let admin1 = first
        .get("admin1")
        .and_then(Value::as_str)
        .map(|s| sanitize_text(s.trim(), 64))
        .filter(|s| !s.is_empty());
    let country = first
        .get("country")
        .and_then(Value::as_str)
        .map(|s| sanitize_text(s.trim(), 64))
        .filter(|s| !s.is_empty());
    let country_code = first
        .get("country_code")
        .and_then(Value::as_str)
        .map(|s| sanitize_text(s.trim(), 8).to_ascii_uppercase())
        .filter(|s| !s.is_empty());

    let display_name = match country.as_deref() {
        Some(c) if !c.is_empty() && c != name => format!("{name}, {c}"),
        _ => name.clone(),
    };

    Ok(GeocodedPlace {
        name,
        admin1,
        country,
        country_code,
        latitude,
        longitude,
        display_name,
    })
}

/// Pure parser turning an Open-Meteo `/v1/search` JSON response into a [`GeocodedPlace`].
pub fn parse_open_meteo_geocoding_json(raw: &Value) -> Result<GeocodedPlace, String> {
    geocoding_results(raw)
        .and_then(|results| parse_geocoded_entry(&results[0]))
        .map_err(GeocodeLookupError::into_message)
}

/// Comparison key for place names: letters and digits only, without case, accents,
/// punctuation, hyphens, spaces or Hebrew points.
fn fold_place_name(name: &str) -> String {
    DecomposingNormalizer::new_nfkd()
        .normalize(&name.to_lowercase())
        .chars()
        // WHY: Hebrew points count as alphabetic in Unicode, so drop them explicitly.
        .filter(|c| c.is_alphanumeric() && !('\u{0591}'..='\u{05C7}').contains(c))
        .collect()
}

fn geocoding_population(entry: &Value) -> u64 {
    entry.get("population").and_then(Value::as_u64).unwrap_or(0)
}

/// Great-circle distance between two `(latitude, longitude)` points in degrees.
fn distance_km(from: (f64, f64), to: (f64, f64)) -> f64 {
    let half_lat = (to.0 - from.0).to_radians() / 2.0;
    let half_lon = (to.1 - from.1).to_radians() / 2.0;
    let a = half_lat.sin().powi(2)
        + from.0.to_radians().cos() * to.0.to_radians().cos() * half_lon.sin().powi(2);
    2.0 * EARTH_RADIUS_KM * a.sqrt().min(1.0).asin()
}

fn is_near_home(entry: &Value, home: Option<(f64, f64)>) -> bool {
    let coordinate = |key: &str| entry.get(key).and_then(Value::as_f64);
    match (home, coordinate("latitude"), coordinate("longitude")) {
        (Some(home), Some(lat), Some(lon)) => {
            distance_km(home, (lat, lon)) <= GEOCODING_NEAR_HOME_KM
        }
        _ => false,
    }
}

/// Pick the result whose name is exactly `query`, or `None` when every result is only similar.
///
/// INVARIANT: a namesake near home wins only with at least 5% of the largest namesake's
/// population, so a village next door never hides the world city people mean by that name.
fn pick_exact_match<'a>(
    results: &'a [Value],
    query: &str,
    home: Option<(f64, f64)>,
) -> Option<&'a Value> {
    let wanted = fold_place_name(query);
    if wanted.is_empty() {
        return None;
    }
    let exact: Vec<&'a Value> = results
        .iter()
        .filter(|entry| {
            entry
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| fold_place_name(name) == wanted)
        })
        .collect();
    let largest = exact.iter().map(|entry| geocoding_population(entry)).max()?;
    // `max_by_key` keeps the last of equals; reversing keeps the provider's best-ranked one.
    exact
        .iter()
        .rev()
        .copied()
        .filter(|entry| {
            is_near_home(entry, home)
                && geocoding_population(entry).saturating_mul(20) >= largest
        })
        .max_by_key(|entry| geocoding_population(entry))
        .or_else(|| {
            exact
                .iter()
                .rev()
                .copied()
                .max_by_key(|entry| geocoding_population(entry))
        })
}

/// Build ordered `(name, language)` geocoding candidates for Open-Meteo.
///
/// Open-Meteo's `language` parameter controls localized name indexing (`"תל אביב"` and
/// `"Москва"` return empty under `language=en`), so match the query's script first.
/// For Hebrew queries beginning with a locative preposition (`ב` / `ל`, e.g. `"בתל אביב"`),
/// keep the untouched name first so genuine `ב`-initial cities (`"באר שבע"`, `"בת ים"`)
/// resolve directly, then try the prefix-stripped form when no result has that exact name.
pub fn geocoding_candidates(query: &str) -> Result<Vec<(String, &'static str)>, String> {
    let normalized = query.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return Err("location query must not be empty".to_string());
    }
    if normalized.chars().count() > 100 {
        return Err("location query must be at most 100 characters".to_string());
    }
    let primary = match crate::classify_transcript_script(&normalized) {
        crate::TranscriptClass::He => "he",
        crate::TranscriptClass::Ru => "ru",
        _ => "en",
    };
    let mut out = vec![(normalized.clone(), primary)];
    if primary == "he"
        && let Some(first) = normalized.chars().next()
        && matches!(first, 'ב' | 'ל')
    {
        let stripped = normalized[first.len_utf8()..].trim_start();
        let he_chars = stripped
            .chars()
            .filter(|c| ('\u{0590}'..='\u{05FF}').contains(c))
            .count();
        if he_chars >= 2 && stripped != normalized {
            out.push((stripped.to_string(), "he"));
        }
    }
    if primary != "en" {
        out.push((normalized, "en"));
    }
    Ok(out)
}

async fn fetch_geocoding(
    client: &Client,
    endpoint: &str,
    name: &str,
    lang: &str,
    timeout: Duration,
) -> Result<Value, String> {
    let resp = client
        .get(endpoint)
        .query(&[
            ("name", name),
            ("count", GEOCODING_RESULT_COUNT),
            ("language", lang),
            ("format", "json"),
        ])
        .timeout(timeout)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| format!("Open-Meteo geocoding request failed: {e}"))?;

    let bytes = read_bounded_bytes(resp, GEOCODING_MAX_BYTES).await?;
    serde_json::from_slice(&bytes)
        .map_err(|e| format!("invalid Open-Meteo geocoding JSON payload: {e}"))
}

async fn geocode_place_with_endpoint(
    endpoint: &str,
    query: &str,
    home: Option<(f64, f64)>,
) -> Result<GeocodedPlace, String> {
    let candidates = geocoding_candidates(query)?;

    ensure_rustls_crypto_provider();
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("failed to build geocoding HTTP client: {e}"))?;

    // WHY: Open-Meteo ranks by size, so `"לוד"` lists Łódź before Lod and `"בלוד"` only finds
    // Bludenz. Any spelling with an exact name beats the first merely similar place.
    // Never swallow a transport or malformed-payload error on a later candidate when only a
    // non-exact `similar` place is in hand (e.g., `"בלוד"` -> Bludenz while `"לוד"` timed out),
    // or `weather.set_location` could permanently persist the wrong city.
    let mut similar: Option<GeocodedPlace> = None;
    for (name, lang) in candidates {
        let timeout = if similar.is_some() {
            GEOCODING_EXACT_RETRY_TIMEOUT
        } else {
            GEOCODING_TIMEOUT
        };
        let raw = fetch_geocoding(&client, endpoint, &name, lang, timeout).await?;
        let results = match geocoding_results(&raw) {
            Ok(results) => results,
            Err(GeocodeLookupError::NotFound) => continue,
            Err(err) => return Err(err.into_message()),
        };
        if let Some(entry) = pick_exact_match(results, &name, home) {
            return parse_geocoded_entry(entry).map_err(GeocodeLookupError::into_message);
        }
        // Validate the leading entry on every candidate so a malformed payload like
        // `{"results":[{}]}` on a stripped confirmation lookup aborts instead of falling
        // back silently to an unverified non-exact `similar` place.
        let parsed_first =
            parse_geocoded_entry(&results[0]).map_err(GeocodeLookupError::into_message)?;
        if similar.is_none() {
            similar = Some(parsed_first);
        }
    }

    similar.ok_or_else(|| GeocodeLookupError::NotFound.into_message())
}

/// Geocode a city or place query anywhere in the world via Open-Meteo Geocoding API.
///
/// `home` (`(latitude, longitude)`) settles which of several places with the same name is meant.
pub async fn geocode_place(
    query: &str,
    home: Option<(f64, f64)>,
) -> Result<GeocodedPlace, String> {
    geocode_place_with_endpoint(OPEN_METEO_GEOCODING_ENDPOINT, query, home).await
}

/// Resolve any world place and fetch its live weather forecast via Open-Meteo.
pub async fn fetch_weather_for_place(
    query: &str,
    fahrenheit: Option<bool>,
    home: Option<(f64, f64)>,
) -> Result<(GeocodedPlace, WeatherSnapshot), String> {
    let place = geocode_place(query, home).await?;
    let use_f = fahrenheit
        .unwrap_or_else(|| matches!(place.country_code.as_deref(), Some("US" | "LR" | "MM")));
    let provider = OpenMeteoWeatherProvider::new(
        "open_meteo_place",
        0,
        place.latitude,
        place.longitude,
        place.display_name.clone(),
        use_f,
    );
    let snap = provider.fetch().await?;
    Ok((place, snap))
}

/// Priority-ordered weather service with snapshot cache (held in `RuntimeContext`).
pub struct WeatherService {
    config: WeatherConfig,
    providers: RwLock<Vec<Arc<dyn WeatherProvider>>>,
    cached: RwLock<Option<WeatherSnapshot>>,
    presented: RwLock<Option<WeatherSnapshot>>,
    home_override: RwLock<Option<DiscoveredLocation>>,
}

impl fmt::Debug for WeatherService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let provider_count = self
            .providers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        f.debug_struct("WeatherService")
            .field("config", &self.config)
            .field("provider_count", &provider_count)
            .field("has_cached_snapshot", &self.snapshot().is_some())
            .finish()
    }
}

impl WeatherService {
    /// Build a [`WeatherService`] from declarative config, instantiating enabled pull providers.
    pub fn new(config: WeatherConfig) -> Self {
        let mut providers: Vec<Arc<dyn WeatherProvider>> = Vec::new();
        for source in config.sources.iter().filter(|s| s.enabled()) {
            match source {
                WeatherSourceConfig::OpenMeteo {
                    id,
                    label,
                    priority,
                    latitude,
                    longitude,
                    location_name,
                    unit,
                    ..
                } => {
                    let loc = location_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            let l = label.trim();
                            (!l.is_empty()).then_some(l)
                        })
                        .unwrap_or("Home");
                    providers.push(Arc::new(OpenMeteoWeatherProvider::new(
                        id,
                        *priority,
                        *latitude,
                        *longitude,
                        loc,
                        is_fahrenheit_unit(unit.as_deref()),
                    )));
                }
                WeatherSourceConfig::HttpPlugin {
                    id,
                    priority,
                    endpoint,
                    auth_env,
                    ..
                } => {
                    providers.push(Arc::new(HttpPluginWeatherProvider::new(
                        id,
                        *priority,
                        endpoint,
                        auth_env.clone(),
                    )));
                }
                WeatherSourceConfig::HomeAssistant { .. } => {
                    // Home Assistant updates are pushed into the cache via `set_snapshot`.
                }
            }
        }
        Self::with_providers(config, providers)
    }

    /// Build a [`WeatherService`] with explicit providers (useful for testing priority/fallback).
    pub fn with_providers(
        config: WeatherConfig,
        mut providers: Vec<Arc<dyn WeatherProvider>>,
    ) -> Self {
        providers.sort_by_key(|p| p.priority());
        Self {
            config,
            providers: RwLock::new(providers),
            cached: RwLock::new(None),
            presented: RwLock::new(None),
            home_override: RwLock::new(None),
        }
    }

    pub fn config(&self) -> &WeatherConfig {
        &self.config
    }

    /// Append a fallback provider (e.g. zero-config [`AutoLocationWeatherProvider`]) and keep
    /// providers ordered by priority.
    pub fn add_fallback_provider(&self, provider: Arc<dyn WeatherProvider>) {
        let mut providers = self.providers.write().unwrap_or_else(|e| e.into_inner());
        providers.push(provider);
        providers.sort_by_key(|p| p.priority());
    }

    pub fn has_configured_sources(&self) -> bool {
        let has_providers = !self
            .providers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty();
        self.config.sources.iter().any(WeatherSourceConfig::enabled) || has_providers
    }

    pub fn snapshot(&self) -> Option<WeatherSnapshot> {
        self.cached
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Snapshot currently displayed in the Weather screen (ephemeral world-city presentation if
    /// active, otherwise the cached Home weather snapshot).
    pub fn active_view_snapshot(&self) -> Option<WeatherSnapshot> {
        self.presented
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .or_else(|| self.snapshot())
    }

    pub fn set_presented_snapshot(&self, snap: Option<WeatherSnapshot>) {
        *self.presented.write().unwrap_or_else(|e| e.into_inner()) = snap;
    }

    pub fn clear_presented_snapshot(&self) {
        *self.presented.write().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn set_home_override(&self, loc: Option<DiscoveredLocation>) {
        *self.home_override.write().unwrap_or_else(|e| e.into_inner()) = loc;
    }

    pub fn home_override(&self) -> Option<DiscoveredLocation> {
        self.home_override
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Home `(latitude, longitude)`: the pinned place, else the highest-priority provider that
    /// already knows where it is (configured coordinates or the discovered location).
    pub fn home_coordinates(&self) -> Option<(f64, f64)> {
        self.home_override()
            .map(|loc| (loc.latitude, loc.longitude))
            .or_else(|| {
                self.providers
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .find_map(|p| p.coordinates())
            })
            .filter(|&(lat, lon)| valid_coordinates(lat, lon))
    }

    /// Store a weather snapshot in the cache (e.g. from HA WebSocket bridge or QA demo seed).
    pub fn set_snapshot(&self, snap: WeatherSnapshot) {
        *self.cached.write().unwrap_or_else(|e| e.into_inner()) = Some(snap);
    }

    pub fn clear_snapshot(&self) {
        *self.cached.write().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Query pinned Home override first (if set), otherwise enabled providers ordered by
    /// `priority` ascending, caching and returning the first successful snapshot.
    pub async fn refresh(&self) -> Result<WeatherSnapshot, String> {
        let mut errors = Vec::new();
        if let Some(loc) = self.home_override() {
            let provider = OpenMeteoWeatherProvider::new(
                "home_override",
                0,
                loc.latitude,
                loc.longitude,
                loc.location_name,
                loc.fahrenheit,
            );
            match provider.fetch().await {
                Ok(snap) => {
                    self.set_snapshot(snap.clone());
                    return Ok(snap);
                }
                Err(err) => {
                    errors.push(format!("home_override: {err}"));
                }
            }
        }

        let ordered = {
            let mut providers = self
                .providers
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            providers.sort_by_key(|p| p.priority());
            providers
        };
        if ordered.is_empty() {
            if errors.is_empty() {
                return Err("no weather providers configured".to_string());
            }
            return Err(format!("all weather providers failed: {}", errors.join("; ")));
        }

        for provider in ordered {
            match provider.fetch().await {
                Ok(snap) => {
                    self.set_snapshot(snap.clone());
                    return Ok(snap);
                }
                Err(err) => errors.push(format!("{}: {err}", provider.id())),
            }
        }

        Err(format!("all weather providers failed: {}", errors.join("; ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct StubProvider {
        id: &'static str,
        priority: u8,
        result: Result<WeatherSnapshot, String>,
    }

    #[async_trait]
    impl WeatherProvider for StubProvider {
        fn id(&self) -> &str {
            self.id
        }

        fn priority(&self) -> u8 {
            self.priority
        }

        async fn fetch(&self) -> Result<WeatherSnapshot, String> {
            self.result.clone()
        }
    }

    #[test]
    fn wmo_code_to_condition_maps_day_night_and_precipitation() {
        assert_eq!(wmo_code_to_condition(0, true), "sunny");
        assert_eq!(wmo_code_to_condition(0, false), "clear-night");
        assert_eq!(wmo_code_to_condition(1, true), "partlycloudy");
        assert_eq!(wmo_code_to_condition(2, false), "partlycloudy");
        assert_eq!(wmo_code_to_condition(3, true), "cloudy");
        assert_eq!(wmo_code_to_condition(45, true), "fog");
        assert_eq!(wmo_code_to_condition(48, false), "fog");
        assert_eq!(wmo_code_to_condition(51, true), "rainy");
        assert_eq!(wmo_code_to_condition(63, false), "rainy");
        assert_eq!(wmo_code_to_condition(80, true), "rainy");
        assert_eq!(wmo_code_to_condition(65, true), "pouring");
        assert_eq!(wmo_code_to_condition(82, false), "pouring");
        assert_eq!(wmo_code_to_condition(71, true), "snowy");
        assert_eq!(wmo_code_to_condition(86, false), "snowy");
        assert_eq!(wmo_code_to_condition(95, true), "lightning");
        assert_eq!(wmo_code_to_condition(96, true), "lightning-rainy");
        assert_eq!(wmo_code_to_condition(99, false), "lightning-rainy");
        assert_eq!(wmo_code_to_condition(123, true), "cloudy");
    }

    #[test]
    fn forecast_metrics_follow_provider_local_dates_and_omit_gaps() {
        let payload = json!({
            "current": {"time": "2026-04-01T23:00", "temperature_2m": 20,
                "apparent_temperature": 999, "wind_speed_10m": 999, "uv_index": 999},
            "hourly": {
                "time": ["2026-04-01T23:00", "2026-04-02T00:00", "2026-04-02T13:00", "2026-04-03T12:00"],
                "temperature_2m": [20, 17, 24, 22],
                "wind_speed_10m": [8, null, 15, null],
                "apparent_temperature": [19, 16, 25, null],
                "uv_index": [0, 0, 6.5, null]
            },
            "daily": {
                "time": ["2026-04-01", "2026-04-02", "2026-04-03"],
                "temperature_2m_max": [21, 24, 22],
                "temperature_2m_min": [18, 17, 18]
            }
        });
        let snap = parse_open_meteo_json(&payload, "Home", false, 0).unwrap();
        assert_eq!(snap.daily[0].wind_max, Some(8.0));
        assert_eq!(snap.daily[1].wind_max, Some(15.0));
        assert_eq!(snap.daily[1].apparent_range, Some([16.0, 25.0]));
        assert_eq!(snap.daily[1].uv_max, Some(6.5));
        assert_eq!(snap.daily[2].wind_max, None);
        assert_eq!(snap.daily[2].apparent_range, None);
        assert_eq!(snap.daily[2].uv_max, None);
    }

    #[test]
    fn parse_open_meteo_json_parses_fixture_payload() {
        let mut hourly_times = Vec::new();
        let mut hourly_temps = Vec::new();
        let mut hourly_probs = Vec::new();
        let mut hourly_codes = Vec::new();
        let mut hourly_day = Vec::new();
        for h in 0..48 {
            let day = 1 + (h / 24);
            let hour = h % 24;
            hourly_times.push(format!("2026-04-{day:02}T{hour:02}:00"));
            hourly_temps.push(15.0 + (hour as f64) * 0.4);
            // Make hour 17:00 rainy (index 17)
            let (prob, code) = if h == 17 { (75, 61) } else { (15, 2) };
            hourly_probs.push(prob);
            hourly_codes.push(code);
            hourly_day.push(if (6..20).contains(&hour) { 1 } else { 0 });
        }

        let payload = json!({
            "current": {
                "time": "2026-04-01T14:15",
                "temperature_2m": 21.4,
                "relative_humidity_2m": 54,
                "apparent_temperature": 21.0,
                "is_day": 1,
                "weather_code": 2,
                "wind_speed_10m": 13.8
            },
            "hourly": {
                "time": hourly_times,
                "temperature_2m": hourly_temps,
                "precipitation_probability": hourly_probs,
                "weather_code": hourly_codes,
                "is_day": hourly_day
            },
            "daily": {
                "time": [
                    "2026-04-01", "2026-04-02", "2026-04-03", "2026-04-04",
                    "2026-04-05", "2026-04-06", "2026-04-07", "2026-04-08"
                ],
                "weather_code": [2, 61, 3, 0, 1, 80, 0, 0],
                "temperature_2m_max": [23.2, 19.0, 18.5, 24.0, 22.1, 17.8, 25.0, 26.0],
                "temperature_2m_min": [14.8, 13.0, 12.2, 14.1, 13.5, 11.9, 15.0, 15.5],
                "sunrise": ["2026-04-01T06:42"],
                "sunset": ["2026-04-01T19:18"],
                "uv_index_max": [6.3, 4.1, 3.0, 7.2, 6.0, 2.5, 7.5, 8.0],
                "precipitation_sum": [1.2, 8.4, 0.0, 0.0, 0.0, 5.1, 0.0, 0.0],
                "precipitation_probability_max": [75, 85, 20, 5, 10, 70, 5, 5]
            }
        });

        let snap = parse_open_meteo_json(&payload, "Home", false, 1_775_000_000_000)
            .expect("open-meteo payload parses");

        assert_eq!(snap.location, "Home");
        assert_eq!(snap.condition, "partlycloudy");
        assert!(snap.is_day);
        assert!((snap.temperature - 21.4).abs() < f64::EPSILON);
        assert_eq!(snap.feels_like, Some(21.0));
        assert_eq!(snap.unit, "°C");
        assert_eq!(snap.humidity, Some(54));
        assert_eq!(snap.wind_speed, Some(13.8));
        assert_eq!(snap.wind_unit, "km/h");
        assert_eq!(snap.uv_index, Some(6.3));
        assert_eq!(snap.sunrise.as_deref(), Some("06:42"));
        assert_eq!(snap.sunset.as_deref(), Some("19:18"));
        assert_eq!(snap.source, "open_meteo");
        assert_eq!(snap.fetched_at_epoch_ms, 1_775_000_000_000);

        assert_eq!(snap.hourly.len(), 24);
        assert_eq!(snap.hourly[0].time_label, "Now");
        assert_eq!(snap.hourly[1].time_label, "15:00");
        assert_eq!(snap.hourly[0].date, snap.daily[0].date);
        assert_eq!(snap.hourly[10].date, snap.daily[1].date);
        assert_eq!(snap.hourly[3].time_label, "17:00");
        assert_eq!(snap.hourly[3].condition, "rainy");
        assert_eq!(snap.hourly[3].precipitation_probability, Some(75));

        assert_eq!(snap.daily.len(), 7);
        assert_eq!(snap.daily[0].date, "2026-04-01");
        assert_eq!(snap.daily[0].sunrise.as_deref(), Some("06:42"));
        assert_eq!(snap.daily[1].sunrise, None);
        assert_eq!(snap.daily[1].uv_max, Some(4.1));
        assert_eq!(snap.daily[1].condition, "rainy");
        assert_eq!(snap.daily[1].precipitation_mm, Some(8.4));

        assert!(snap.rain_expected_soon());
        assert_eq!(snap.summary, "Rain likely around 17:00 · High 23°, Low 15°");
    }

    #[test]
    fn weather_config_toml_deserializes_all_sources_and_clamps_interval() {
        let raw_toml = r#"
            refresh_interval_secs = 10

            [[sources]]
            type = "open_meteo"
            id = "om-main"
            label = "Garden"
            priority = 10
            latitude = 32.0853
            longitude = 34.7818
            location_name = "Home"
            unit = "celsius"

            [[sources]]
            type = "home_assistant"
            id = "ha-weather"
            priority = 20
            entity_id = "weather.forecast_home"
            location_name = "Home"

            [[sources]]
            type = "http_plugin"
            id = "local-station"
            enabled = false
            priority = 30
            endpoint = "http://127.0.0.1:8088/weather"
            auth_env = "QUACK_WEATHER_TOKEN"
        "#;

        let cfg: WeatherConfig = toml::from_str(raw_toml).expect("valid WeatherConfig TOML");
        assert_eq!(cfg.refresh_interval_secs, 60);
        assert_eq!(cfg.effective_refresh_interval_secs(), 60);
        assert_eq!(cfg.sources.len(), 3);

        match &cfg.sources[0] {
            WeatherSourceConfig::OpenMeteo {
                id,
                enabled,
                priority,
                latitude,
                longitude,
                ..
            } => {
                assert_eq!(id, "om-main");
                assert!(*enabled);
                assert_eq!(*priority, 10);
                assert!((*latitude - 32.0853).abs() < 1e-6);
                assert!((*longitude - 34.7818).abs() < 1e-6);
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        assert!(matches!(
            cfg.sources[1],
            WeatherSourceConfig::HomeAssistant { .. }
        ));
        assert!(matches!(
            cfg.sources[2],
            WeatherSourceConfig::HttpPlugin { enabled: false, .. }
        ));

        let json_cfg: WeatherConfig =
            serde_json::from_str(r#"{"refresh_interval_secs": 120000}"#).expect("JSON clamp");
        assert_eq!(json_cfg.refresh_interval_secs, MAX_WEATHER_REFRESH_SECS);
        assert_eq!(WeatherConfig::default().refresh_interval_secs, 900);
    }

    #[tokio::test]
    async fn weather_service_refresh_respects_priority_and_falls_back() {
        let failing_primary = Arc::new(StubProvider {
            id: "primary",
            priority: 10,
            result: Err("timeout".to_string()),
        });
        let backup_snap = WeatherSnapshot::demo_for_condition("sunny", true);
        let succeeding_backup = Arc::new(StubProvider {
            id: "backup",
            priority: 20,
            result: Ok(backup_snap.clone()),
        });
        let lower_priority = Arc::new(StubProvider {
            id: "tertiary",
            priority: 50,
            result: Ok(WeatherSnapshot::demo_for_condition("cloudy", true)),
        });

        // Deliberately pass providers out of priority order.
        let svc = WeatherService::with_providers(
            WeatherConfig::default(),
            vec![lower_priority, succeeding_backup, failing_primary],
        );
        assert!(svc.has_configured_sources());
        assert!(svc.snapshot().is_none());

        let fetched = svc.refresh().await.expect("backup succeeds");
        assert_eq!(fetched.condition, "sunny");
        assert_eq!(svc.snapshot(), Some(backup_snap));

        svc.clear_snapshot();
        assert!(svc.snapshot().is_none());

        let manual = WeatherSnapshot::demo_for_condition("fog", true);
        svc.set_snapshot(manual.clone());
        assert_eq!(svc.snapshot(), Some(manual));
    }

    #[test]
    fn demo_for_condition_covers_all_key_conditions() {
        let cases = [
            ("sunny", true, false),
            ("clear-night", false, false),
            ("partlycloudy", true, false),
            ("cloudy", true, false),
            ("rainy", true, true),
            ("pouring", true, true),
            ("snowy", true, true),
            ("lightning-rainy", false, true),
            ("fog", true, false),
        ];

        for (cond, is_day, expected_rain) in cases {
            let snap = WeatherSnapshot::demo_for_condition(cond, is_day);
            assert_eq!(snap.location, "Home");
            assert_eq!(snap.condition, cond);
            assert_eq!(snap.is_day, is_day);
            assert_eq!(snap.hourly.len(), 12);
            assert_eq!(snap.daily.len(), 7);
            assert_eq!(snap.hourly[0].time_label, "Now");
            assert!(!snap.summary.is_empty());
            assert_eq!(snap.rain_expected_soon(), expected_rain, "cond={cond}");
        }

        let default_demo = WeatherSnapshot::demo();
        assert_eq!(default_demo.condition, "partlycloudy");
        assert!(default_demo.is_day);
    }

    #[test]
    fn parse_ha_config_location_parses_valid_and_rejects_invalid() {
        let us_cfg = json!({
            "latitude": 37.7749,
            "longitude": -122.4194,
            "location_name": "Bay House",
            "unit_system": { "temperature": "°F" }
        });
        assert_eq!(
            parse_ha_config_location(&us_cfg),
            Some(DiscoveredLocation {
                latitude: 37.7749,
                longitude: -122.4194,
                location_name: "Bay House".to_string(),
                fahrenheit: true,
            })
        );

        let fallback_name_f = json!({
            "latitude": 51.5074,
            "longitude": -0.1278,
            "location_name": "   ",
            "unit_system": { "temperature": "F" }
        });
        assert_eq!(
            parse_ha_config_location(&fallback_name_f),
            Some(DiscoveredLocation {
                latitude: 51.5074,
                longitude: -0.1278,
                location_name: "Home".to_string(),
                fahrenheit: true,
            })
        );

        let metric_cfg = json!({
            "latitude": 32.0853,
            "longitude": 34.7818,
            "unit_system": { "temperature": "°C" }
        });
        assert_eq!(
            parse_ha_config_location(&metric_cfg),
            Some(DiscoveredLocation {
                latitude: 32.0853,
                longitude: 34.7818,
                location_name: "Home".to_string(),
                fahrenheit: false,
            })
        );

        assert!(parse_ha_config_location(&json!({ "latitude": 32.0 })).is_none());
        assert!(
            parse_ha_config_location(&json!({ "latitude": 91.0, "longitude": 10.0 })).is_none()
        );
        assert!(
            parse_ha_config_location(&json!({ "latitude": 10.0, "longitude": -181.0 })).is_none()
        );
        assert!(
            parse_ha_config_location(&json!({ "latitude": "32.0", "longitude": "34.7" })).is_none()
        );
    }

    #[test]
    fn parse_geojs_location_parses_strings_floats_and_units() {
        let str_us = json!({
            "latitude": "40.7128",
            "longitude": "-74.0060",
            "city": "New York",
            "country_code": "US"
        });
        assert_eq!(
            parse_geojs_location(&str_us),
            Some(DiscoveredLocation {
                latitude: 40.7128,
                longitude: -74.0060,
                location_name: "New York".to_string(),
                fahrenheit: true,
            })
        );

        let float_metric = json!({
            "latitude": 48.8566,
            "longitude": 2.3522,
            "city": "Paris",
            "country_code": "FR"
        });
        assert_eq!(
            parse_geojs_location(&float_metric),
            Some(DiscoveredLocation {
                latitude: 48.8566,
                longitude: 2.3522,
                location_name: "Paris".to_string(),
                fahrenheit: false,
            })
        );

        for cc in ["US", "LR", "MM"] {
            let payload = json!({
                "latitude": 10.0,
                "longitude": 20.0,
                "country_code": cc
            });
            let parsed = parse_geojs_location(&payload).expect("valid geojs");
            assert_eq!(parsed.location_name, "Home");
            assert!(parsed.fahrenheit, "expected fahrenheit for {cc}");
        }

        assert!(parse_geojs_location(&json!({ "latitude": "abc", "longitude": "1.0" })).is_none());
        assert!(parse_geojs_location(&json!({ "latitude": -95.0, "longitude": 10.0 })).is_none());
        assert!(parse_geojs_location(&json!({ "latitude": 10.0, "longitude": 190.0 })).is_none());
    }

    #[tokio::test]
    async fn weather_service_add_fallback_provider_attaches_in_priority_order() {
        let svc = WeatherService::new(WeatherConfig::default());
        assert!(!svc.has_configured_sources());

        let auto = AutoLocationWeatherProvider::new(None, None);
        assert_eq!(auto.id(), "auto_open_meteo");
        assert_eq!(auto.priority(), 200);

        let snap_fallback = WeatherSnapshot::demo_for_condition("sunny", true);
        svc.add_fallback_provider(Arc::new(StubProvider {
            id: "auto_stub",
            priority: 200,
            result: Ok(snap_fallback.clone()),
        }));
        assert!(svc.has_configured_sources());

        let fetched = svc.refresh().await.expect("fallback succeeds");
        assert_eq!(fetched.condition, "sunny");
        assert_eq!(svc.snapshot(), Some(snap_fallback));

        let snap_primary = WeatherSnapshot::demo_for_condition("rainy", true);
        svc.add_fallback_provider(Arc::new(StubProvider {
            id: "higher_prio",
            priority: 10,
            result: Ok(snap_primary),
        }));
        let fetched2 = svc.refresh().await.expect("higher priority wins");
        assert_eq!(fetched2.condition, "rainy");
    }

    #[test]
    fn parse_open_meteo_geocoding_json_parses_and_validates() {
        let valid = json!({
            "results": [{
                "name": "Tokyo",
                "admin1": "Tokyo",
                "country": "Japan",
                "country_code": "jp",
                "latitude": 35.6895,
                "longitude": 139.6917
            }]
        });
        let place = parse_open_meteo_geocoding_json(&valid).expect("valid Tokyo result");
        assert_eq!(place.name, "Tokyo");
        assert_eq!(place.admin1.as_deref(), Some("Tokyo"));
        assert_eq!(place.country.as_deref(), Some("Japan"));
        assert_eq!(place.country_code.as_deref(), Some("JP"));
        assert!((place.latitude - 35.6895).abs() < 1e-6);
        assert!((place.longitude - 139.6917).abs() < 1e-6);
        assert_eq!(place.display_name, "Tokyo, Japan");

        let city_state = json!({
            "results": [{
                "name": "Singapore",
                "country": "Singapore",
                "country_code": "SG",
                "latitude": 1.28967,
                "longitude": 103.85007
            }]
        });
        let sg = parse_open_meteo_geocoding_json(&city_state).expect("valid city-state");
        assert_eq!(sg.display_name, "Singapore");

        assert_eq!(
            parse_open_meteo_geocoding_json(&json!({})),
            Err("Location not found".to_string())
        );
        assert_eq!(
            parse_open_meteo_geocoding_json(&json!({ "results": [] })),
            Err("Location not found".to_string())
        );

        let bad_lat = json!({
            "results": [{
                "name": "Nowhere",
                "latitude": 91.5,
                "longitude": 10.0
            }]
        });
        assert!(parse_open_meteo_geocoding_json(&bad_lat).is_err());

        let bad_lon = json!({
            "results": [{
                "name": "Nowhere",
                "latitude": 10.0,
                "longitude": -181.0
            }]
        });
        assert!(parse_open_meteo_geocoding_json(&bad_lon).is_err());
    }

    #[test]
    fn weather_service_presented_snapshot_overrides_active_view_without_clobbering_home() {
        let svc = WeatherService::new(WeatherConfig::default());
        assert!(svc.snapshot().is_none());
        assert!(svc.active_view_snapshot().is_none());

        let mut home = WeatherSnapshot::demo_for_condition("sunny", true);
        home.location = "Tel Aviv".to_string();
        svc.set_snapshot(home.clone());
        assert_eq!(svc.snapshot(), Some(home.clone()));
        assert_eq!(svc.active_view_snapshot(), Some(home.clone()));

        let mut tokyo = WeatherSnapshot::demo_for_condition("rainy", false);
        tokyo.location = "Tokyo, Japan".to_string();
        svc.set_presented_snapshot(Some(tokyo.clone()));
        assert_eq!(svc.snapshot(), Some(home.clone()));
        assert_eq!(svc.active_view_snapshot(), Some(tokyo));

        svc.clear_presented_snapshot();
        assert_eq!(svc.snapshot(), Some(home.clone()));
        assert_eq!(svc.active_view_snapshot(), Some(home));

        let pinned = DiscoveredLocation {
            latitude: 35.6895,
            longitude: 139.6917,
            location_name: "Tokyo, Japan".to_string(),
            fahrenheit: false,
        };
        svc.set_home_override(Some(pinned.clone()));
        assert_eq!(svc.home_override(), Some(pinned));
        svc.set_home_override(None);
        assert!(svc.home_override().is_none());
    }

    #[test]
    fn pick_exact_match_prefers_exact_names_then_nearby_then_population() {
        let country = |results: &Value, query: &str, home: Option<(f64, f64)>| {
            pick_exact_match(results.as_array().unwrap(), query, home)
                .and_then(|e| e["country_code"].as_str())
                .map(str::to_string)
        };
        let tel_aviv = Some((32.0853, 34.7818));
        let dallas = Some((32.7767, -96.797));

        let paris = json!([
            { "name": "Paris", "country_code": "FR", "population": 2138551, "latitude": 48.85341, "longitude": 2.3488 },
            { "name": "Paris", "country_code": "US", "population": 24782, "latitude": 33.66094, "longitude": -95.55551 }
        ]);
        assert_eq!(country(&paris, "paris", dallas).as_deref(), Some("FR"));
        assert_eq!(country(&paris, "Paris", None).as_deref(), Some("FR"));

        let lod_ru = json!([
            { "name": "Лодзь", "country_code": "PL", "population": 639890, "latitude": 51.77058, "longitude": 19.47395 },
            { "name": "Лод", "country_code": "GB", "population": 704, "latitude": 52.24122, "longitude": 0.24438 },
            { "name": "Лод", "country_code": "IL", "population": 94189, "latitude": 31.95257, "longitude": 34.89167 }
        ]);
        assert_eq!(country(&lod_ru, "Лод", tel_aviv).as_deref(), Some("IL"));
        assert_eq!(country(&lod_ru, "Лод", None).as_deref(), Some("IL"));

        // An accent or a missing population must not hand the name to a hamlet.
        let malaga = json!([
            { "name": "Málaga", "country_code": "ES", "population": 592346, "latitude": 36.72016, "longitude": -4.42034 },
            { "name": "Malaga", "country_code": "US", "latitude": 47.3726, "longitude": -120.2 }
        ]);
        assert_eq!(country(&malaga, "Malaga", None).as_deref(), Some("ES"));

        // Equal populations keep the provider's order; similar names are never exact.
        let tied = json!([
            { "name": "St. Louis", "country_code": "CA", "latitude": 46.886, "longitude": -64.144 },
            { "name": "St Louis", "country_code": "FR", "latitude": 47.58, "longitude": 7.56 }
        ]);
        assert_eq!(country(&tied, "st louis", None).as_deref(), Some("CA"));
        let tel_aviv_yafo = json!([{ "name": "תל אביב-יפו", "country_code": "IL", "population": 432892 }]);
        assert_eq!(country(&tel_aviv_yafo, "תל אביב", tel_aviv), None);
        assert_eq!(country(&tel_aviv_yafo, "--", tel_aviv), None);

        assert_eq!(fold_place_name("בְּאֵר־שֶׁבַע"), fold_place_name("באר שבע"));
        assert_ne!(fold_place_name("לוד"), fold_place_name("לודז"));
    }

    #[test]
    fn home_coordinates_prefer_pinned_place_then_configured_source() {
        let open_meteo = OpenMeteoWeatherProvider::new("home", 0, 31.25, 34.79, "Home", false);
        let svc = WeatherService::with_providers(
            WeatherConfig::default(),
            vec![
                Arc::new(AutoLocationWeatherProvider::new(None, None)),
                Arc::new(open_meteo),
            ],
        );
        assert_eq!(svc.home_coordinates(), Some((31.25, 34.79)));
        svc.set_home_override(Some(DiscoveredLocation {
            latitude: 32.08,
            longitude: 34.78,
            location_name: "Home".to_string(),
            fahrenheit: false,
        }));
        assert_eq!(svc.home_coordinates(), Some((32.08, 34.78)));

        let auto = AutoLocationWeatherProvider {
            ha_url: None,
            ha_token: None,
            cached: tokio::sync::RwLock::new(Some(DiscoveredLocation {
                latitude: 32.79,
                longitude: 34.98,
                location_name: "Home".to_string(),
                fahrenheit: false,
            })),
        };
        let discovered =
            WeatherService::with_providers(WeatherConfig::default(), vec![Arc::new(auto)]);
        assert_eq!(discovered.home_coordinates(), Some((32.79, 34.98)));

        let unknown = WeatherService::with_providers(
            WeatherConfig::default(),
            vec![Arc::new(AutoLocationWeatherProvider::new(None, None))],
        );
        assert_eq!(unknown.home_coordinates(), None);
    }

    #[tokio::test]
    async fn geocode_place_uses_script_language_and_hebrew_locative_prefix_fallback() {
        use std::sync::Mutex;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        // Pure candidate ordering checks (Hebrew `ב`/`ל`-initial cities stay intact first).
        assert_eq!(
            geocoding_candidates("תל אביב").unwrap(),
            vec![("תל אביב".to_string(), "he"), ("תל אביב".to_string(), "en")]
        );
        assert_eq!(
            geocoding_candidates("בתל אביב").unwrap(),
            vec![
                ("בתל אביב".to_string(), "he"),
                ("תל אביב".to_string(), "he"),
                ("בתל אביב".to_string(), "en"),
            ]
        );
        assert_eq!(
            geocoding_candidates("באר שבע").unwrap(),
            vec![
                ("באר שבע".to_string(), "he"),
                ("אר שבע".to_string(), "he"),
                ("באר שבע".to_string(), "en"),
            ]
        );
        assert_eq!(
            geocoding_candidates("בת ים").unwrap(),
            vec![
                ("בת ים".to_string(), "he"),
                ("ת ים".to_string(), "he"),
                ("בת ים".to_string(), "en"),
            ]
        );
        assert_eq!(
            geocoding_candidates("לוד").unwrap(),
            vec![
                ("לוד".to_string(), "he"),
                ("וד".to_string(), "he"),
                ("לוד".to_string(), "en"),
            ]
        );
        assert_eq!(
            geocoding_candidates("לירושלים").unwrap(),
            vec![
                ("לירושלים".to_string(), "he"),
                ("ירושלים".to_string(), "he"),
                ("לירושלים".to_string(), "en"),
            ]
        );
        assert_eq!(
            geocoding_candidates("Москва").unwrap(),
            vec![("Москва".to_string(), "ru"), ("Москва".to_string(), "en")]
        );
        assert_eq!(
            geocoding_candidates("London").unwrap(),
            vec![("London".to_string(), "en")]
        );
        assert!(geocoding_candidates("   ").is_err());
        assert!(geocoding_candidates(&"א".repeat(101)).is_err());

        // Loopback Open-Meteo stub with bounded shutdown and ordered request recording.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_requests: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = Arc::clone(&seen_requests);
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        let srv = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = &mut shutdown_rx => break,
                    res = listener.accept() => res,
                };
                let Ok((mut stream, _)) = accepted else {
                    break;
                };
                let mut reader = BufReader::new(&mut stream);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    continue;
                }
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                let parsed = reqwest::Url::parse(&format!("http://127.0.0.1{path}")).unwrap();
                let mut name = String::new();
                let mut lang = String::new();
                for (k, v) in parsed.query_pairs() {
                    if k == "name" {
                        name = v.into_owned();
                    } else if k == "language" {
                        lang = v.into_owned();
                    }
                }
                seen_srv.lock().unwrap().push((name.clone(), lang.clone()));

                let (status, body) = match (name.as_str(), lang.as_str()) {
                    ("תל אביב", "he") => (
                        "200 OK",
                        json!({
                            "results": [{
                                "name": "תל אביב-יפו",
                                "country": "ישראל",
                                "country_code": "IL",
                                "latitude": 32.0853,
                                "longitude": 34.7818
                            }]
                        })
                        .to_string(),
                    ),
                    ("באר שבע", "he") => (
                        "200 OK",
                        json!({
                            "results": [{
                                "name": "באר שבע",
                                "country": "ישראל",
                                "country_code": "IL",
                                "latitude": 31.2518,
                                "longitude": 34.7913
                            }]
                        })
                        .to_string(),
                    ),
                    ("בת ים", "he") => (
                        "200 OK",
                        json!({
                            "results": [{
                                "name": "בת ים",
                                "country": "ישראל",
                                "country_code": "IL",
                                "latitude": 32.0171,
                                "longitude": 34.7454
                            }]
                        })
                        .to_string(),
                    ),
                    // Real API order: Łódź outranks Lod, and `"בלוד"` only finds Bludenz.
                    ("לוד", "he") => (
                        "200 OK",
                        json!({
                            "results": [
                                { "name": "לודז", "country": "פולין", "country_code": "PL", "population": 639890, "latitude": 51.77058, "longitude": 19.47395 },
                                { "name": "לוד", "country": "ישראל", "country_code": "IL", "population": 94189, "latitude": 31.95257, "longitude": 34.89167 },
                                { "name": "לודהיאנה", "country": "הודו", "country_code": "IN", "population": 1618879, "latitude": 30.91204, "longitude": 75.85379 },
                                { "name": "לודי", "country": "ארצות הברית", "country_code": "US", "population": 64596, "latitude": 38.1302, "longitude": -121.27245 }
                            ]
                        })
                        .to_string(),
                    ),
                    ("בלוד", "he") => (
                        "200 OK",
                        json!({
                            "results": [
                                { "name": "בלודנץ", "country": "אוסטריה", "country_code": "AT", "population": 13985, "latitude": 47.15476, "longitude": 9.82255 }
                            ]
                        })
                        .to_string(),
                    ),
                    ("ערד", "he") => (
                        "200 OK",
                        json!({
                            "results": [
                                { "name": "ערד", "country": "רומניה", "country_code": "RO", "population": 169065, "latitude": 46.18333, "longitude": 21.31667 },
                                { "name": "ערדקה", "country": "מצרים", "country_code": "EG", "population": 207132, "latitude": 27.25738, "longitude": 33.81291 },
                                { "name": "ערד", "country": "ישראל", "country_code": "IL", "population": 29504, "latitude": 31.25882, "longitude": 35.21282 }
                            ]
                        })
                        .to_string(),
                    ),
                    // Non-exact match in hand when stripped candidate errors vs genuinely misses.
                    ("ברוק", "he") => (
                        "200 OK",
                        json!({
                            "results": [
                                { "name": "ברוקלין", "country": "ארצות הברית", "country_code": "US", "latitude": 40.6501, "longitude": -73.94958 }
                            ]
                        })
                        .to_string(),
                    ),
                    ("רוק", "he") => ("500 Internal Server Error", "upstream error".to_string()),
                    ("בסלע", "he") => (
                        "200 OK",
                        json!({
                            "results": [
                                { "name": "סלעית", "country": "ישראל", "country_code": "IL", "latitude": 32.24, "longitude": 35.04 }
                            ]
                        })
                        .to_string(),
                    ),
                    ("סלע", "he") => ("200 OK", json!({ "results": [{}] }).to_string()),
                    ("ברוקלי", "he") => (
                        "200 OK",
                        json!({
                            "results": [
                                { "name": "ברוקלין", "country": "ארצות הברית", "country_code": "US", "latitude": 40.6501, "longitude": -73.94958 }
                            ]
                        })
                        .to_string(),
                    ),
                    ("Москва", "ru") => (
                        "200 OK",
                        json!({
                            "results": [{
                                "name": "Москва",
                                "country": "Россия",
                                "country_code": "RU",
                                "latitude": 55.7558,
                                "longitude": 37.6173
                            }]
                        })
                        .to_string(),
                    ),
                    ("בחיפה", "he") => ("200 OK", json!({ "results": [{}] }).to_string()),
                    ("בצפת", "he") => ("200 OK", json!({ "results": null }).to_string()),
                    ("בירושלים", "he") => ("500 Internal Server Error", "upstream error".to_string()),
                    _ => ("200 OK", json!({}).to_string()),
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });

        let endpoint = format!("http://{addr}/v1/search");
        let take_requests = || std::mem::take(&mut *seen_requests.lock().unwrap());

        // 1. `"בתל אביב"` misses attempt #1, strips `ב`, and settles for `"תל אביב-יפו"` once no
        //    spelling has an exact match. `"תל אביב"` itself resolves to the same city.
        let tlv = geocode_place_with_endpoint(&endpoint, "בתל אביב", None)
            .await
            .expect("Hebrew locative prefix must resolve");
        assert_eq!(tlv.country_code.as_deref(), Some("IL"));
        assert_eq!(
            take_requests(),
            vec![
                ("בתל אביב".to_string(), "he".to_string()),
                ("תל אביב".to_string(), "he".to_string()),
                ("בתל אביב".to_string(), "en".to_string()),
            ]
        );
        let plain_tlv = geocode_place_with_endpoint(&endpoint, "תל אביב", None)
            .await
            .expect("the similar name must still resolve");
        assert_eq!(plain_tlv.name, "תל אביב-יפו");
        assert_eq!(
            take_requests(),
            vec![
                ("תל אביב".to_string(), "he".to_string()),
                ("תל אביב".to_string(), "en".to_string()),
            ]
        );

        // 2. Genuine `ב`/`ל`-initial cities resolve directly on attempt #1 without stripping.
        for expected in ["באר שבע", "בת ים", "לוד"] {
            let place = geocode_place_with_endpoint(&endpoint, expected, None)
                .await
                .unwrap_or_else(|e| panic!("{expected} must resolve directly: {e}"));
            assert_eq!(place.name, expected);
            assert_eq!(place.country_code.as_deref(), Some("IL"));
            assert_eq!(
                take_requests(),
                vec![(expected.to_string(), "he".to_string())]
            );
        }

        // 2b. `"בלוד"` finds only Bludenz untouched; the exact `"לוד"` beats that similar name.
        let lod = geocode_place_with_endpoint(&endpoint, "בלוד", None)
            .await
            .expect("prefixed Lod must resolve");
        assert_eq!((lod.name.as_str(), lod.country_code.as_deref()), ("לוד", Some("IL")));
        assert_eq!(
            take_requests(),
            vec![
                ("בלוד".to_string(), "he".to_string()),
                ("לוד".to_string(), "he".to_string()),
            ]
        );

        // 2c. Home settles between two places both named exactly `"ערד"`.
        for (home, country) in [
            (Some((32.0853, 34.7818)), "IL"),
            (Some((44.4268, 26.1025)), "RO"),
            (None, "RO"),
        ] {
            let arad = geocode_place_with_endpoint(&endpoint, "בערד", home)
                .await
                .expect("Arad must resolve");
            assert_eq!(arad.country_code.as_deref(), Some(country));
        }
        take_requests();

        // 2d. A failed stripped confirmation request MUST abort instead of silently returning
        //     a non-exact fallback (prevents `"בלוד"` -> Bludenz on `"לוד"` timeout/500), while
        //     a genuine NotFound on later spellings keeps the similar place already found.
        let retry_err = geocode_place_with_endpoint(&endpoint, "ברוק", None)
            .await
            .unwrap_err();
        assert!(
            retry_err.contains("Open-Meteo geocoding request failed"),
            "unexpected retry error: {retry_err}"
        );
        assert_eq!(
            take_requests(),
            vec![
                ("ברוק".to_string(), "he".to_string()),
                ("רוק".to_string(), "he".to_string()),
            ]
        );
        let malformed_retry_err = geocode_place_with_endpoint(&endpoint, "בסלע", None)
            .await
            .unwrap_err();
        assert!(
            malformed_retry_err.contains("missing location name"),
            "malformed stripped confirmation must abort instead of returning similar: {malformed_retry_err}"
        );
        assert_eq!(
            take_requests(),
            vec![
                ("בסלע".to_string(), "he".to_string()),
                ("סלע".to_string(), "he".to_string()),
            ]
        );
        let similar = geocode_place_with_endpoint(&endpoint, "ברוקלי", None)
            .await
            .expect("genuine NotFound on stripped spelling keeps the similar place");
        assert_eq!(similar.name, "ברוקלין");
        assert_eq!(take_requests().len(), 3);

        // 3. `"Москва"` resolves on attempt #1 under `language=ru`.
        let msk = geocode_place_with_endpoint(&endpoint, "Москва", None)
            .await
            .expect("Russian city must resolve under language=ru");
        assert_eq!(msk.country_code.as_deref(), Some("RU"));
        assert_eq!(take_requests(), vec![("Москва".to_string(), "ru".to_string())]);

        // 4. Unknown Hebrew place returns clean "Location not found" after trying all 3 candidates.
        let err = geocode_place_with_endpoint(&endpoint, "בעיר שלא קיימת", None)
            .await
            .unwrap_err();
        assert_eq!(err, "Location not found");
        assert_eq!(
            take_requests(),
            vec![
                ("בעיר שלא קיימת".to_string(), "he".to_string()),
                ("עיר שלא קיימת".to_string(), "he".to_string()),
                ("בעיר שלא קיימת".to_string(), "en".to_string()),
            ]
        );

        // 5. Malformed non-empty result payload (`[{}]`) and explicit `null` results both
        //    abort immediately without retrying the prefix-stripped name.
        let malformed_err = geocode_place_with_endpoint(&endpoint, "בחיפה", None)
            .await
            .unwrap_err();
        assert!(
            malformed_err.contains("missing location name"),
            "unexpected malformed error: {malformed_err}"
        );
        assert_eq!(take_requests(), vec![("בחיפה".to_string(), "he".to_string())]);

        let null_results_err = geocode_place_with_endpoint(&endpoint, "בצפת", None)
            .await
            .unwrap_err();
        assert!(
            null_results_err.contains("malformed results field"),
            "unexpected null-results error: {null_results_err}"
        );
        assert_eq!(take_requests(), vec![("בצפת".to_string(), "he".to_string())]);

        // 6. Transport HTTP 500 aborts immediately without retrying stripped name.
        let http_err = geocode_place_with_endpoint(&endpoint, "בירושלים", None)
            .await
            .unwrap_err();
        assert!(
            http_err.contains("Open-Meteo geocoding request failed"),
            "unexpected HTTP error: {http_err}"
        );
        assert_eq!(
            take_requests(),
            vec![("בירושלים".to_string(), "he".to_string())]
        );

        let _ = shutdown_tx.send(());
        tokio::time::timeout(Duration::from_secs(5), srv)
            .await
            .expect("geocoding stub shutdown must not hang")
            .unwrap();
    }
}
