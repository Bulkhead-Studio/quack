// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Typed, offline-capable reference boards. Both renderers consume the same projected rows.
//! A document contains content only. The device owns progress, timers and display lifetime.

use crate::canvas_templates::{is_safe_slug, validate_common_meta, validate_text_field as text};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RowKind {
    #[default]
    Check,
    Row,
    Heading,
    Metric,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoardRow {
    pub id: String,
    #[serde(default)]
    pub kind: RowKind,
    pub label: String,
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub alternate: String,
    #[serde(default)]
    pub scalable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoardStep {
    pub id: String,
    pub heading: String,
    pub body: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub timer_secs: Option<u32>,
    #[serde(default)]
    pub timer_label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoardDoc {
    pub title: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default = "crate::canvas_templates::default_lang")]
    pub lang: String,
    #[serde(default)]
    pub section: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_labels: Option<[String; 2]>,
    #[serde(default)]
    pub rows: Vec<BoardRow>,
    #[serde(default)]
    pub steps: Vec<BoardStep>,
    #[serde(default)]
    pub stay_on: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BoardProgress {
    pub checked: BTreeSet<String>,
    pub alternate: bool,
    pub scale: Option<u8>,
    /// Device-issued timer IDs keyed by stable step ID, never accepted from generated content.
    pub timers: BTreeMap<String, String>,
}

impl BoardRow {
    pub fn display_value(&self, progress: &BoardProgress) -> String {
        let value = if progress.alternate && !self.alternate.is_empty() {
            &self.alternate
        } else {
            &self.value
        };
        let scale = progress.scale.unwrap_or(1);
        if self.scalable && scale > 1 {
            let (n, unit) = value.split_once(' ').unwrap_or((value, ""));
            if let Ok(amount) = n.parse::<f64>() {
                let scaled = format!("{:.4}", amount * f64::from(scale));
                return format!(
                    "{} {unit}",
                    scaled.trim_end_matches('0').trim_end_matches('.')
                )
                .trim_end()
                .to_string();
            }
        }
        value.clone()
    }
}

impl BoardDoc {
    /// WHY: large maxItems on nested objects exhaust Gemini's constrained decoder.
    /// Require the two lists so it cannot stop at the title. Enforce counts in validate().
    pub(crate) fn schema(lang: &str) -> Value {
        let text = json!({"type":"string"});
        json!({
            "type":"object","required":["template_kind","title","lang","stay_on","rows","steps"],
            "properties":{
                "template_kind":{"type":"string","enum":["board"]},
                "title":text,"subtitle":text,"lang":{"type":"string","enum":[lang]},
                "stay_on":{"type":"boolean"},"section":text,
                "unit_labels":{"type":"array","minItems":2,"maxItems":2,"items":{"type":"string","maxLength":8}},
                "rows":{"type":"array","items":{
                    "type":"object","required":["id","kind","label","value","alternate","scalable"],
                    "properties":{"id":text,"label":text,"value":{"type":"string","maxLength":96},
                        "alternate":{"type":"string","maxLength":96},
                        "scalable":{"type":"boolean"},
                        "kind":{"type":"string","enum":["check","row","metric","heading"]}}}},
                "steps":{"type":"array","items":{
                    "type":"object","required":["id","heading","body"],
                    "properties":{"id":text,"heading":text,"body":text,"detail":text,
                        "timer_secs":{"type":"integer","minimum":1,"maximum":86400},"timer_label":text}}}
            }
        })
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_common_meta(
            &self.title,
            &self.subtitle,
            &self.lang,
            "older",
            "sfx_only",
            None,
        )?;
        text("section", &self.section, 0, 72)?;
        if let Some(labels) = &self.unit_labels {
            for label in labels {
                text("unit label", label, 1, 8)?;
            }
        }
        if self.rows.len() > 48
            || self.steps.len() > 32
            || (self.steps.is_empty() && self.rows.is_empty())
        {
            return Err("board needs content, at most 48 rows and 32 steps".into());
        }
        let mut ids = BTreeSet::new();
        for id in self
            .rows
            .iter()
            .map(|r| &r.id)
            .chain(self.steps.iter().map(|s| &s.id))
        {
            if !is_safe_slug(id, 48) || !ids.insert(id) {
                return Err("invalid or duplicate board id".into());
            }
        }
        for row in &self.rows {
            text("label", &row.label, 1, 140)?;
            text("value", &row.value, 0, 96)?;
            text("alternate", &row.alternate, 0, 96)?;
            if row.scalable {
                for value in std::iter::once(&row.value)
                    .chain((!row.alternate.is_empty()).then_some(&row.alternate))
                {
                    let number = value.split(' ').next().unwrap_or("");
                    if !number
                        .parse::<f64>()
                        .is_ok_and(|n| (0.0001..=1_000_000.).contains(&n))
                        || !number.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                        || number.split_once('.').is_some_and(|(_, d)| d.len() > 4)
                    {
                        return Err("scalable rows need decimal amounts followed by a space and optional unit".into());
                    }
                }
            }
        }
        for step in &self.steps {
            text("heading", &step.heading, 1, 120)?;
            text("body", &step.body, 1, 600)?;
            text("detail", &step.detail, 0, 200)?;
            if let Some(label) = &step.timer_label {
                text("timer_label", label, 1, 80)?;
            }
            if step.timer_secs.is_some_and(|s| !(1..=86400).contains(&s)) {
                return Err("timer_secs outside 1..=86400".into());
            }
        }
        Ok(())
    }

    pub fn has_scale(&self) -> bool {
        self.rows.iter().any(|r| r.scalable)
    }
    pub fn has_units(&self) -> bool {
        self.rows.iter().any(|r| !r.alternate.is_empty())
    }

    /// Atomic, ID-addressed content edit. Neither IDs nor device state are writable.
    pub fn patched(&self, args: &Value, scale: u8) -> Result<Self, String> {
        let id = args["id"].as_str().ok_or("missing board id")?;
        let mut copy = self.clone();
        fn edit<T: Serialize + serde::de::DeserializeOwned>(
            item: &mut T,
            args: &Value,
            allowed: &[&str],
        ) -> Result<(), String> {
            let mut patched = serde_json::to_value(&*item).map_err(|e| e.to_string())?;
            let fields = args.as_object().ok_or("expected board patch")?;
            if fields.len() < 2 {
                return Err("empty board patch".into());
            }
            for (key, value) in fields {
                if key == "id" {
                    continue;
                }
                if !allowed.contains(&key.as_str()) {
                    return Err("unsupported board field".into());
                }
                patched[key] = value.clone();
            }
            *item = serde_json::from_value(patched).map_err(|_| "invalid board field type")?;
            Ok(())
        }
        if let Some(row) = copy.rows.iter_mut().find(|r| r.id == id) {
            edit(row, args, &["label", "value", "alternate", "scalable"])?;
            // Voice edits name the displayed quantity. Reject unrepresentable base
            // amounts rather than silently rounding, then applying the scale twice.
            if row.scalable && scale > 1 {
                for (key, value) in [("value", &mut row.value), ("alternate", &mut row.alternate)] {
                    if args.get(key).is_none() || value.is_empty() {
                        continue;
                    }
                    let (number, unit) = value.split_once(' ').unwrap_or((value, ""));
                    let n = number.parse::<f64>().map_err(|_| "invalid quantity")?;
                    let base = n / f64::from(scale);
                    if (base * 10000. - (base * 10000.).round()).abs() > 0.00001 {
                        return Err("set quantity at 1x for this precision".into());
                    }
                    let amount = format!("{base:.4}");
                    *value = format!(
                        "{} {unit}",
                        amount.trim_end_matches('0').trim_end_matches('.')
                    )
                    .trim_end()
                    .into();
                }
            }
            // Equivalents depend on the item as well as its quantity.
            if (args.get("label").is_some() || args.get("value").is_some())
                && args.get("alternate").is_none()
            {
                row.alternate.clear();
            }
        } else if let Some(step) = copy.steps.iter_mut().find(|s| s.id == id) {
            edit(
                step,
                args,
                &["heading", "body", "detail", "timer_secs", "timer_label"],
            )?;
        } else {
            return Err("unknown board id".into());
        }
        copy.validate()?;
        Ok(copy)
    }

    pub fn summary(&self, index: usize, p: &BoardProgress) -> Value {
        let step = self.steps.get(index);
        let rows: Vec<_> = self
            .rows
            .iter()
            .map(|r| json!([r.id, r.label, r.display_value(p)]))
            .collect();
        json!({"step":step.map(|_|index+1),"total":self.steps.len(),"current":step,
            "next":self.steps.get(index+1).map(|s|&s.heading),"scale":p.scale.unwrap_or(1),
            "units":if p.alternate {"alternate"} else {"primary"},
            "checked":p.checked,"rows":rows,"timers":p.timers})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn board_generation_requires_content_lists_and_enforces_counts_locally() {
        let schema = BoardDoc::schema("en");
        for key in ["rows", "steps"] {
            assert!(schema["required"].as_array().unwrap().contains(&json!(key)));
            assert!(schema["properties"][key].get("maxItems").is_none());
        }
        let mut doc: BoardDoc = serde_json::from_value(json!({"title":"Checklist"})).unwrap();
        assert!(doc.validate().is_err());
        for i in 0..49 {
            doc.rows.push(
                serde_json::from_value(json!({
                    "id":format!("r{i}"), "label":"Item"
                }))
                .unwrap(),
            );
            assert_eq!(doc.validate().is_ok(), i < 48);
        }
        doc.rows.clear();
        for i in 0..33 {
            doc.steps.push(
                serde_json::from_value(json!({
                    "id":format!("s{i}"), "heading":"Start", "body":"Go"
                }))
                .unwrap(),
            );
            assert_eq!(doc.validate().is_ok(), i < 32);
        }
    }
}
