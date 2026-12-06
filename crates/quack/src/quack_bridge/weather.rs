// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Weather view-model formatting and UI synchronization.

use super::*;

impl QuackUiDriver {
    pub(super) fn sync_weather_ui(&mut self, screen: &impl Screen) {
        let home_snap = self.controller.runtime.ctx.weather.snapshot();
        let view_snap = self.controller.runtime.ctx.weather.active_view_snapshot();
        let active_moment = self.controller.runtime.ctx.events.active_moment();
        let view = match view_snap.as_ref() {
            Some(snap) => build_quack_weather_view(
                snap,
                active_moment.as_ref(),
                &self.controller.runtime.ctx.locale().ui_language,
            ),
            None => QuackWeatherView::default(),
        };
        if self.weather_last_view.as_ref() != Some(&view) {
            match home_snap.as_ref() {
                Some(home) => {
                    let rounded = format!("{}°", home.temperature.round() as i64);
                    let cond_label = weather_condition_label(&home.condition);
                    screen.set_weather(Some((&home.condition, cond_label, &rounded)));
                }
                None => {
                    if self
                        .weather_last_view
                        .as_ref()
                        .is_some_and(|prev| prev.ready)
                    {
                        screen.set_weather(None);
                    }
                }
            }
            screen.set_quack_weather(&view);
            self.weather_last_view = Some(view);
        }
    }
}

pub(super) fn local_clock_parts() -> (u8, u8, String) {
    // SAFETY: time(NULL) and localtime_r only write into the zeroed stack `tm`.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        let hour = tm.tm_hour.clamp(0, 23) as u8;
        let minute = tm.tm_min.clamp(0, 59) as u8;
        let date = format!(
            "{:04}-{:02}-{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday
        );
        (hour, minute, date)
    }
}

pub(super) fn weather_condition_label(condition: &str) -> &'static str {
    match condition.trim() {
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
        "windy" | "windy-variant" => "Windy",
        _ => "Fair",
    }
}

fn forecast_date(date: &str) -> Option<(String, &str)> {
    let ymd = date.get(..10)?;
    let mut parts = ymd.split('-');
    let (Some(y), Some(m), Some(d)) = (
        parts.next().and_then(|s| s.parse::<i64>().ok()),
        parts.next().and_then(|s| s.parse::<i64>().ok()),
        parts.next().and_then(|s| s.parse::<i64>().ok()),
    ) else {
        return None;
    };
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // Howard Hinnant civil-from-days / days-from-civil; 1970-01-01 was Thursday (4).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    Some((
        format!("{} {d}", MONTHS[(m - 1) as usize]),
        WEEKDAYS[(days + 4).rem_euclid(7) as usize],
    ))
}

fn precipitation_detail(probability: Option<u8>, amount: Option<f64>) -> String {
    match (probability, amount) {
        (Some(p), Some(mm)) => format!("{p}% chance of precipitation · {mm:.1} mm"),
        (Some(p), None) => format!("{p}% chance of precipitation"),
        (None, Some(mm)) => format!("{mm:.1} mm of precipitation"),
        (None, None) => String::new(),
    }
}

fn weather_cue(day: &quack_agent::DailyForecast, wind_unit: &str, language: &str) -> String {
    let (umbrella, sun_protection, windy) = match language {
        "he" => ("כדאי לקחת מטרייה", "כדאי להתגונן מהשמש", "צפויה רוח חזקה"),
        "ru" => ("Возьмите зонт", "Защищайтесь от солнца", "Ожидается сильный ветер"),
        _ => ("Take an umbrella", "Use sun protection", "Expect strong winds"),
    };
    let wind_threshold = if wind_unit == "mph" { 25.0 } else { 40.0 };
    if day.precipitation_probability.is_some_and(|p| p >= 50) {
        umbrella
    } else if day.uv_max.is_some_and(|uv| uv >= 6.0) {
        sun_protection
    } else if day.wind_max.is_some_and(|speed| speed >= wind_threshold) {
        windy
    } else {
        ""
    }.into()
}

pub(super) fn build_quack_weather_view(
    snap: &quack_agent::WeatherSnapshot,
    active_moment: Option<&quack_agent::AmbientMoment>,
    language: &str,
) -> QuackWeatherView {
    let ambient_moment = active_moment.is_some_and(|m| m.app == "weather" && !m.engaged);
    let condition_label = weather_condition_label(&snap.condition).to_string();
    let temperature = format!("{}°", snap.temperature.round() as i64);
    let high_low = match snap.daily.first() {
        Some(today) => format!(
            "H: {}°  L: {}°",
            today.high.round() as i64,
            today.low.round() as i64
        ),
        None => String::new(),
    };
    let summary = if snap.summary.trim().is_empty() {
        snap.build_summary()
    } else {
        snap.summary.clone()
    };
    let feels_like = snap
        .feels_like
        .map_or_else(|| "—".to_string(), |f| format!("{}°", f.round() as i64));
    let humidity = snap
        .humidity
        .map_or_else(|| "—".to_string(), |h| format!("{h}%"));
    let wind = snap.wind_speed.map_or_else(
        || "—".to_string(),
        |w| format!("{} {}", w.round() as i64, snap.wind_unit),
    );
    let sun_time = if snap.is_day {
        snap.sunset.as_deref().or(snap.sunrise.as_deref())
    } else {
        snap.sunrise.as_deref().or(snap.sunset.as_deref())
    };
    let uv_label = match language {
        "he" => "קרינה",
        "ru" => "УФ",
        _ => "UV",
    };
    let uv_sun = match (snap.uv_index, sun_time) {
        (Some(uv), Some(t)) => format!("{uv_label} {} · {t}", uv.round() as i64),
        (Some(uv), None) => format!("{uv_label} {}", uv.round() as i64),
        (None, Some(t)) => t.to_string(),
        (None, None) => "—".to_string(),
    };
    let ambient_hint = if ambient_moment {
        "Good morning · Tap to explore".to_string()
    } else {
        String::new()
    };

    let hour_view = |h: &quack_agent::HourlyForecast| QuackWeatherHourView {
        detail: match h.precipitation_probability {
            Some(p) => format!(
                "{} · {p}% chance of precipitation",
                weather_condition_label(&h.condition),
            ),
            None => weather_condition_label(&h.condition).to_owned(),
        },
        time: h.time_label.clone(),
        kind: h.condition.clone(),
        temp: format!("{}°", h.temperature.round() as i64),
        precip: h
            .precipitation_probability
            .filter(|&p| p >= 20)
            .map_or_else(String::new, |p| format!("{p}%")),
    };
    let hourly = snap.hourly.iter().take(12).map(hour_view).collect();

    let daily_slice: Vec<&quack_agent::DailyForecast> = snap.daily.iter().take(7).collect();
    let week_min = daily_slice
        .iter()
        .map(|d| d.low)
        .fold(f64::INFINITY, f64::min);
    let week_max = daily_slice
        .iter()
        .map(|d| d.high)
        .fold(f64::NEG_INFINITY, f64::max);
    let span = if week_min.is_finite() && week_max.is_finite() {
        (week_max - week_min).max(1.0)
    } else {
        1.0
    };
    let (daily, day_readings) = daily_slice
        .iter()
        .enumerate()
        .map(|(idx, d)| {
            let low_frac = if week_min.is_finite() {
                ((d.low - week_min) / span).clamp(0.0, 1.0) as f32
            } else {
                0.0
            };
            let high_frac = if week_min.is_finite() {
                (((d.high - week_min) / span) as f32).clamp(low_frac, 1.0)
            } else {
                1.0
            };
            let show_current_dot = idx == 0 && week_min.is_finite();
            let current_frac = if show_current_dot {
                ((snap.temperature - week_min) / span).clamp(0.0, 1.0) as f32
            } else {
                0.0
            };
            let (date, weekday) =
                forecast_date(&d.date).unwrap_or_else(|| (d.date.clone(), d.date.as_str()));
            let sunlight = match (&d.sunrise, &d.sunset) {
                (Some(rise), Some(set)) => format!("{rise} – {set}"),
                (Some(time), None) | (None, Some(time)) => time.clone(),
                _ => String::new(),
            };
            let local_date = d.date.get(..10).unwrap_or(&d.date);
            let readings = QuackWeatherDayReadingsView {
                date: date.clone(),
                hours: snap.hourly.iter()
                    .filter(|h| !h.date.is_empty() && h.date == local_date)
                    .map(hour_view)
                    .collect(),
                sunlight: sunlight.clone(),
                wind: d.wind_max.map(|w| format!("{w:.0} {}", snap.wind_unit)).unwrap_or_default(),
                uv: d.uv_max.map(|uv| format!("{uv:.0}")).unwrap_or_default(),
                feels: d.apparent_range.map(|[lo, hi]| {
                    if lo.round() == hi.round() {
                        format!("{lo:.0}{}", snap.unit)
                    } else {
                        format!("{lo:.0}–{hi:.0}{}", snap.unit)
                    }
                }).unwrap_or_default(),
                cue: weather_cue(d, &snap.wind_unit, language),
            };
            let day = QuackWeatherDayView {
                condition: weather_condition_label(&d.condition).to_owned(),
                date,
                sunlight,
                rain: precipitation_detail(d.precipitation_probability, d.precipitation_mm),
                day: match idx {
                    0 => match language {
                        "he" => "היום",
                        "ru" => "Сегодня",
                        _ => "Today",
                    },
                    1 => match language {
                        "he" => "מחר",
                        "ru" => "Завтра",
                        _ => "Tomorrow",
                    },
                    _ => weekday,
                }
                .to_owned(),
                kind: d.condition.clone(),
                precip: d
                    .precipitation_probability
                    .filter(|&p| p >= 20)
                    .map_or_else(String::new, |p| format!("{p}%")),
                low: format!("{}°", d.low.round() as i64),
                high: format!("{}°", d.high.round() as i64),
                low_frac,
                high_frac,
                show_current_dot,
                current_frac,
            };
            (day, readings)
        })
        .unzip();

    QuackWeatherView {
        ready: true,
        ambient_moment,
        location: snap.location.clone(),
        condition_kind: snap.condition.clone(),
        condition_label,
        is_day: snap.is_day,
        temperature,
        high_low,
        summary,
        feels_like,
        humidity,
        wind,
        uv_sun,
        ambient_hint,
        hourly,
        daily,
        day_readings,
    }
}

#[cfg(test)]
mod daily_page_tests {
    use super::*;

    #[test]
    fn selected_day_projects_its_own_date_and_available_sun_data() {
        let mut snap = quack_agent::WeatherSnapshot::demo();
        snap.daily[1].date = "2026-04-02T00:00:00".into();
        snap.daily[1].sunrise = None;
        snap.daily[1].uv_max = Some(3.0);
        snap.daily[1].wind_max = Some(17.0);
        snap.daily[1].apparent_range = Some([12.0, 21.0]);
        snap.daily[1].precipitation_probability = None;
        snap.daily[2].sunrise = None;
        snap.daily[2].sunset = None;
        snap.daily[2].uv_max = None;
        snap.daily[2].precipitation_probability = None;
        snap.wind_speed = Some(99.0);
        snap.uv_index = Some(99.0);
        snap.feels_like = Some(99.0);
        let view = build_quack_weather_view(&snap, None, "en");
        assert_eq!(view.daily[1].day, "Tomorrow");
        assert_eq!(view.daily[1].date, "Apr 2");
        let tomorrow = &view.day_readings[1];
        assert_eq!(tomorrow.date, view.daily[1].date);
        assert_eq!(tomorrow.sunlight, "19:19");
        assert_eq!(tomorrow.uv, "3");
        assert_eq!(tomorrow.wind, "17 km/h");
        assert_eq!(tomorrow.feels, "12–21°C");
        assert_eq!(tomorrow.hours[0].time, "00:00");
        assert!(view.day_readings[0].hours.iter().all(|h| h.time != "00:00"));
        assert!(view.day_readings[2].hours.is_empty());
        assert!(view.day_readings[2].uv.is_empty());
        assert_eq!(view.daily[2].day, "Fri");
        assert!(view.daily[2].sunlight.is_empty());
        snap.daily[1].precipitation_probability = Some(70);
        let rtl = build_quack_weather_view(&snap, None, "he");
        assert_eq!(rtl.day_readings[1].cue, "כדאי לקחת מטרייה");
        assert!(rtl.uv_sun.starts_with("קרינה"));
        assert!(forecast_date("unknown").is_none());
    }
}
