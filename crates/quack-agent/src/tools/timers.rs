// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

use std::collections::BTreeMap;
use std::sync::Arc;

use adk_core::Tool;
use adk_tool::FunctionTool;
use serde_json::{Value, json};

use super::context::RuntimeContext;
use super::schema::{FunctionToolSchemaExt, SchemaFunctionTool, tool_err};
use adk_core::AdkError;

use crate::state::{AlarmSummary, AlarmTarget};


#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct StandaloneAlarmRecord {
    id: u32,
    hour: u8,
    minute: u8,
    days: u8,
    on: bool,
    #[serde(default)]
    rung_minute: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    #[serde(default)]
    sunrise_mins: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tone: Option<String>,
}

impl StandaloneAlarmRecord {
    fn to_summary(&self) -> AlarmSummary {
        AlarmSummary {
            id: self.id,
            hour: self.hour,
            minute: self.minute,
            days: self.days,
            on: self.on,
            label: self.label.clone(),
            sunrise_mins: self.sunrise_mins,
            tone: self.tone.clone(),
        }
    }
}

pub(crate) fn extract_timer_or_alarm_target(args: &Value, tool: &str) -> Result<String, AdkError> {
    if let Some(id_num) = args.get("id").and_then(Value::as_u64) {
        return Ok(id_num.to_string());
    }
    args.get("id")
        .or_else(|| args.get("time"))
        .or_else(|| args.get("label"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| tool_err(format!("{tool} requires id, time, or label")))
}

/// Use the same clock and weekday parsers as alarm.set. Keep distinct
/// labels, days, tones and sunrise settings distinct within one request.
pub fn alarm_set_key(args: &Value) -> Option<String> {
    let (hour, minute) = parse_alarm_time_args(args).ok()?;
    let days = args
        .get("days")
        .map(parse_alarm_days_value)
        .transpose()
        .ok()?
        .unwrap_or(0);
    let label = args["label"].as_str().unwrap_or_default().trim().to_lowercase();
    let tone = args["tone"].as_str().unwrap_or_default().trim();
    let sunrise = args["sunrise_mins"].as_u64().unwrap_or_default().min(30);
    Some(json!([hour, minute, days, label, tone, sunrise]).to_string())
}

pub(super) fn parse_alarm_time_args(args: &Value) -> Result<(u8, u8), AdkError> {
    if let Some(raw_time) = args.get("time").and_then(Value::as_str) {
        return AlarmTarget::time(raw_time).map_err(tool_err);
    }
    let hour = args
        .get("hour")
        .and_then(Value::as_u64)
        .and_then(|v| u8::try_from(v).ok())
        .filter(|&h| h < 24)
        .ok_or_else(|| tool_err("alarm.set requires time (HH:MM) or hour (0..23)"))?;
    let minute = args
        .get("minute")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let minute = u8::try_from(minute)
        .ok()
        .filter(|&m| m < 60)
        .ok_or_else(|| tool_err("alarm minute must be 0..59"))?;
    Ok((hour, minute))
}

pub(super) fn parse_alarm_days_str(raw: &str) -> Result<u8, AdkError> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "once" || lower == "none" {
        return Ok(0);
    }
    if lower == "weekdays" || lower == "weekday" || lower == "workdays" {
        return Ok(0b001_1111);
    }
    if lower == "weekend" || lower == "weekends" {
        return Ok(0b110_0000);
    }
    if matches!(lower.as_str(), "every_day" | "everyday" | "every day" | "daily" | "all") {
        return Ok(0b111_1111);
    }
    let mut mask = 0u8;
    for tok in lower.split([',', ' ', ';']).filter(|t| !t.is_empty()) {
        let bit = match tok {
            "mon" | "monday" => 0,
            "tue" | "tues" | "tuesday" => 1,
            "wed" | "wednesday" => 2,
            "thu" | "thur" | "thurs" | "thursday" => 3,
            "fri" | "friday" => 4,
            "sat" | "saturday" => 5,
            "sun" | "sunday" => 6,
            other => {
                return Err(tool_err(format!("unrecognized alarm day token '{other}'")));
            }
        };
        mask |= 1 << bit;
    }
    Ok(mask)
}

fn parse_alarm_days_value(val: &Value) -> Result<u8, AdkError> {
    if let Some(num) = val.as_u64() {
        return u8::try_from(num)
            .ok()
            .filter(|&m| m <= 0b111_1111)
            .ok_or_else(|| tool_err("alarm days bitmask must be 0..127"));
    }
    if let Some(s) = val.as_str() {
        return parse_alarm_days_str(s);
    }
    if let Some(arr) = val.as_array() {
        let mut mask = 0u8;
        for item in arr {
            mask |= parse_alarm_days_value(item)?;
        }
        return Ok(mask);
    }
    Err(tool_err("alarm days must be a bitmask, string, or day list"))
}

impl RuntimeContext {
    fn load_standalone_alarms_locked(&self) -> Vec<StandaloneAlarmRecord> {
        let path = self.data_dir.join("alarms.json");
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    fn save_standalone_alarms_locked(&self, list: &[StandaloneAlarmRecord]) -> Result<(), String> {
        let path = self.data_dir.join("alarms.json");
        let text = serde_json::to_string_pretty(list).map_err(|e| e.to_string())?;
        crate::backup::write_file_atomic_durable(&path, text.as_bytes(), 0o600)
            .map_err(|e| e.to_string())
    }

    fn standalone_alarm_list(&self) -> Vec<AlarmSummary> {
        let _guard = self.standalone_alarms_lock.lock().unwrap();
        self.load_standalone_alarms_locked()
            .iter()
            .map(StandaloneAlarmRecord::to_summary)
            .collect()
    }

    fn standalone_alarm_set(
        &self,
        hour: u8,
        minute: u8,
        days: u8,
        label: Option<String>,
        sunrise_mins: u8,
        tone: Option<String>,
    ) -> Result<AlarmSummary, String> {
        let _guard = self.standalone_alarms_lock.lock().unwrap();
        let mut list = self.load_standalone_alarms_locked();
        let id = list.iter().map(|a| a.id).max().unwrap_or(0) + 1;
        let rec = StandaloneAlarmRecord {
            id,
            hour: hour.min(23),
            minute: minute.min(59),
            days: days & 0b111_1111,
            on: true,
            rung_minute: 0,
            label: label.map(|s| s.chars().take(64).collect()),
            sunrise_mins: sunrise_mins.min(30),
            tone: tone.map(|s| s.chars().take(64).collect()),
        };
        let summary = rec.to_summary();
        list.push(rec);
        list.sort_by_key(|a| (a.hour, a.minute, a.id));
        self.save_standalone_alarms_locked(&list)?;
        Ok(summary)
    }

    fn standalone_alarm_toggle(
        &self,
        target: &AlarmTarget,
        enabled: Option<bool>,
    ) -> Result<AlarmSummary, String> {
        let _guard = self.standalone_alarms_lock.lock().unwrap();
        let mut list = self.load_standalone_alarms_locked();
        let idx = target.unique_index(list.iter().map(StandaloneAlarmRecord::to_summary))?;
        if enabled.is_none() && target.repeat_toggle(list[idx].id) {
            return Ok(list[idx].to_summary());
        }
        list[idx].on = enabled.unwrap_or(!list[idx].on);
        let summary = list[idx].to_summary();
        self.save_standalone_alarms_locked(&list)?;
        Ok(summary)
    }

    fn standalone_alarm_cancel(&self, target: &AlarmTarget) -> Result<AlarmSummary, String> {
        let _guard = self.standalone_alarms_lock.lock().unwrap();
        let mut list = self.load_standalone_alarms_locked();
        let idx = target.unique_index(list.iter().map(StandaloneAlarmRecord::to_summary))?;
        let summary = list.remove(idx).to_summary();
        self.save_standalone_alarms_locked(&list)?;
        Ok(summary)
    }
}

pub(super) fn register(tools: &mut BTreeMap<String, Arc<dyn Tool>>, ctx: &Arc<RuntimeContext>) {
    let mut add = |tool: SchemaFunctionTool| {
        tools.insert(tool.name().to_string(), Arc::new(tool));
    };

    // 13. timer.set
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "timer.set",
            "Set a local on-device timer (seconds and optional label).",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let secs = args
                        .get("duration_secs")
                        .or_else(|| args.get("seconds"))
                        .and_then(Value::as_u64)
                        .or_else(|| {
                            args.get("minutes")
                                .and_then(Value::as_u64)
                                .map(|m| m.saturating_mul(60))
                        })
                        .ok_or_else(|| {
                            tool_err("timer.set requires duration_secs (or minutes)")
                        })?;
                    let label = args
                        .get("label")
                        .and_then(Value::as_str)
                        .map(String::from);
                    let timer = c.timers.set(secs, label).map_err(tool_err)?;
                    Ok(json!({ "timer": timer }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "duration_secs": { "type": "integer", "description": "Duration in seconds (1..86400)." },
                "label": { "type": "string", "description": "Optional human label (e.g. pasta)." }
            },
            "required": ["duration_secs"]
        })));
    }

    // 14. timer.list
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "timer.list",
            "List active local on-device timers.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    Ok(json!({ "timers": c.timers.list() }))
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 15. timer.cancel
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "timer.cancel",
            "Cancel an active local timer by id or label.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let target = args
                        .get("id")
                        .or_else(|| args.get("label"))
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("timer.cancel requires id or label"))?;
                    let cancelled = c.timers.cancel(target).map_err(tool_err)?;
                    Ok(json!({ "cancelled": cancelled }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Timer ID or label to cancel." }
            },
            "required": ["id"]
        })));
    }

    // 15a. timer.pause
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "timer.pause",
            "Pause an active local timer by id or label.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let target = extract_timer_or_alarm_target(&args, "timer.pause")?;
                    let timer = c.timers.pause(&target).map_err(tool_err)?;
                    Ok(json!({ "timer": timer, "paused": timer.is_paused() }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Timer ID or label." },
                "label": { "type": "string" }
            }
        })));
    }

    // 15b. timer.resume
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "timer.resume",
            "Resume a paused local timer by id or label.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let target = extract_timer_or_alarm_target(&args, "timer.resume")?;
                    let timer = c.timers.resume(&target).map_err(tool_err)?;
                    Ok(json!({ "timer": timer, "paused": timer.is_paused() }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Timer ID or label." },
                "label": { "type": "string" }
            }
        })));
    }

    // 15c. timer.add_secs
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "timer.add_secs",
            "Add seconds to an active or paused local timer.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let target = extract_timer_or_alarm_target(&args, "timer.add_secs")?;
                    let delta = args
                        .get("delta_secs")
                        .or_else(|| args.get("duration_secs"))
                        .or_else(|| args.get("seconds"))
                        .and_then(Value::as_u64)
                        .or_else(|| {
                            args.get("minutes")
                                .and_then(Value::as_u64)
                                .map(|m| m.saturating_mul(60))
                        })
                        .ok_or_else(|| {
                            tool_err("timer.add_secs requires delta_secs (or seconds/minutes)")
                        })?;
                    let timer = c.timers.add_seconds(&target, delta).map_err(tool_err)?;
                    Ok(json!({ "timer": timer }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Timer ID or label." },
                "label": { "type": "string" },
                "delta_secs": { "type": "integer", "description": "Seconds to add (1..86400)." }
            },
            "required": ["delta_secs"]
        })));
    }

    // 15d. alarm.set
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "alarm.set",
            "Create a local alarm (HH:MM, days mask/spec, optional label, sunrise ramp minutes, tone).",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let (hour, minute) = parse_alarm_time_args(&args)?;
                    let days = args.get("days").map(parse_alarm_days_value).transpose()?.unwrap_or(0);
                    let label = args
                        .get("label")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let sunrise_mins = args
                        .get("sunrise_mins")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        .min(30) as u8;
                    let tone = args
                        .get("tone")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let alarm = if let Some(backend) = c.alarm_backend() {
                        tokio::task::spawn_blocking(move || {
                            backend.set_alarm(hour, minute, days, label, sunrise_mins, tone)
                        })
                        .await
                        .map_err(|e| tool_err(format!("alarm worker failed: {e}")))?
                        .map_err(tool_err)?
                    } else {
                        c.standalone_alarm_set(hour, minute, days, label, sunrise_mins, tone)
                            .map_err(tool_err)?
                    };
                    Ok(json!({ "alarm": alarm }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "time": { "type": "string", "description": "24h HH:MM or H:MM am/pm." },
                "hour": { "type": "integer" },
                "minute": { "type": "integer" },
                "days": { "type": "string", "description": "once, weekdays, weekend, every_day, or mon,wed." },
                "label": { "type": "string" },
                "sunrise_mins": { "type": "integer", "description": "Pre-wake ramp 0..30 minutes." },
                "tone": { "type": "string" }
            }
        })));
    }

    // 15e. alarm.list
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "alarm.list",
            "List configured local alarms.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let alarms = if let Some(backend) = c.alarm_backend() {
                        tokio::task::spawn_blocking(move || backend.list_alarms())
                            .await
                            .map_err(|e| tool_err(format!("alarm worker failed: {e}")))?
                    } else {
                        c.standalone_alarm_list()
                    };
                    Ok(json!({ "alarms": alarms }))
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 15f. alarm.toggle
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "alarm.toggle",
            "Enable, disable, or toggle an alarm by ID, HH:MM time, or label.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let target = AlarmTarget::parse(&args).map_err(tool_err)?;
                    let enabled = args
                        .get("enabled")
                        .or_else(|| args.get("on"))
                        .map(|v| {
                            v.as_bool()
                                .ok_or_else(|| tool_err("expected boolean alarm state"))
                        })
                        .transpose()?;
                    let alarm = if let Some(backend) = c.alarm_backend() {
                        tokio::task::spawn_blocking(move || backend.toggle_alarm(target, enabled))
                            .await
                            .map_err(|e| tool_err(format!("alarm worker failed: {e}")))?
                            .map_err(tool_err)?
                    } else {
                        c.standalone_alarm_toggle(&target, enabled).map_err(tool_err)?
                    };
                    Ok(json!({ "alarm": alarm }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Alarm ID, HH:MM time, or label." },
                "time": { "type": "string" },
                "label": { "type": "string" },
                "enabled": { "type": "boolean" }
            }
        })));
    }

    // 15g. alarm.cancel
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "alarm.cancel",
            "Delete a local alarm by ID, HH:MM time, or label.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let target = AlarmTarget::parse(&args).map_err(tool_err)?;
                    let removed = if let Some(backend) = c.alarm_backend() {
                        tokio::task::spawn_blocking(move || backend.cancel_alarm(target))
                            .await
                            .map_err(|e| tool_err(format!("alarm worker failed: {e}")))?
                            .map_err(tool_err)?
                    } else {
                        c.standalone_alarm_cancel(&target).map_err(tool_err)?
                    };
                    Ok(json!({ "cancelled": removed }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Alarm ID, HH:MM time, or label." },
                "time": { "type": "string" },
                "label": { "type": "string" }
            }
        })));
    }

}
