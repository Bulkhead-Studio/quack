// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Legacy memory entity name used when unlinking older installations.

/// `sensor.<slug>_memory`: lower-case ASCII letters and digits, anything else `_`, collapsed
/// and trimmed; an empty slug is `companion`.
pub fn entity_id(name: &str) -> String {
    let mut slug = String::new();
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.ends_with('_') {
            slug.push('_');
        }
    }
    let slug = slug.trim_matches('_');
    let slug = if slug.is_empty() { "companion" } else { slug };
    format!("sensor.{slug}_memory")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p1_entity_ids() {
        assert_eq!(entity_id("Alfred"), "sensor.alfred_memory");
        assert_eq!(entity_id("Señor Bot 2"), "sensor.se_or_bot_2_memory");
        assert_eq!(entity_id(""), "sensor.companion_memory");
        assert_eq!(entity_id("  --  "), "sensor.companion_memory");
    }
}
