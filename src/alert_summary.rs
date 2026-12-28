//! Summarize vague weather alerts (e.g. "Special Weather Statement") into concrete,
//! actionable phrases by inspecting the alert description.

use crate::weather::WeatherAlert;
use log::debug;

/// NWS event names not worth announcing. Compared case-insensitively against
/// the full event name, so a related-but-different event (e.g. "Rip Current
/// Warning") is still read aloud. Add entries here to silence more alerts.
const EXCLUDED_EVENTS: &[&str] = &["rip current statement"];

/// True if `event` is on the [`EXCLUDED_EVENTS`] list.
pub fn is_excluded_event(event: &str) -> bool {
    let normalized = event.trim().to_lowercase();
    EXCLUDED_EVENTS.contains(&normalized.as_str())
}

/// True if `description` is a notice that its own alert is over, e.g. "The Coastal Flood Watch
/// has been replaced." OpenWeather keeps listing these, with the original times, beside the
/// alert that took over.
///
/// Only an opening sentence that ends there counts. One that goes on, as in "... has been cancelled
/// for Essex County" or "... has been replaced by a Winter Storm Warning", leaves something live,
/// and a live alert can mention further down that it replaces another. Even then, any sign that something is still in
/// force keeps the alert: reading a stale one is better than silencing a live one.
pub fn is_superseded(description: &str) -> bool {
    const PRODUCTS: &[&str] = &["watch", "warning", "advisory", "statement"];
    const ENDINGS: &[&str] = &[
        "has been replaced",
        "has been cancelled",
        "has been canceled",
        "has expired",
        "is no longer in effect",
    ];
    // A "* WHAT..." section describes a live hazard; the rest mark a partial cancellation.
    const STILL_LIVE: &[&str] = &[
        "* what",
        "remains in effect",
        "remain in effect",
        "still in effect",
        "continues in effect",
        "now in effect",
        "in effect until",
        "in effect from",
        "continues for",
        "continues until",
    ];

    let desc = normalize(description);
    if !desc.starts_with("the ") || STILL_LIVE.iter().any(|phrase| desc.contains(phrase)) {
        return false;
    }
    let opening = desc.split('.').next().unwrap_or_default().trim_end();
    // "... has been cancelled and is no longer in effect" says the same thing twice.
    let opening = opening
        .strip_suffix(" and is no longer in effect")
        .unwrap_or(opening);
    PRODUCTS.iter().any(|product| {
        ENDINGS
            .iter()
            .any(|ending| opening.ends_with(&format!(" {product} {ending}")))
    })
}

/// Lowercase `text` and collapse its whitespace: NWS hard-wraps descriptions, so a phrase can
/// span lines.
fn normalize(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Sort key for reading alerts aloud, most important first: the kind of hazard, then how sure
/// it is. Inferred from the text because OpenWeather provides no severity.
pub fn importance(alert: &WeatherAlert) -> (u8, u8) {
    // The description of a named alert can mention lesser or absent hazards, e.g. a Hurricane
    // Watch that is "unfavorable for tornadoes", so it counts only when the name says nothing.
    let phenomenon = if is_vague_event(&alert.event) {
        extract_phenomenon(&alert.description)
    } else {
        extract_phenomenon(&alert.event)
    };
    let hazard = match phenomenon.as_deref() {
        Some("a tornado") => 0,
        Some("flash flooding") => 1,
        Some(
            "snow" | "hail" | "thunderstorms" | "gusty winds" | "heavy rain" | "icy conditions"
            | "high heat",
        ) => 3,
        Some("dense fog" | "areas of fog" | "freezing conditions" | "cold temperatures") => 4,
        // Includes hazards the rules don't recognize, so that they aren't buried.
        _ => 2,
    };

    let event = alert.event.to_lowercase();
    let is_named_but_vague = is_vague_event(&event) && !event.trim().is_empty();
    let hazard = if contains_word(&event, "hurricane") {
        1
    } else if is_named_but_vague {
        // Statements and outlooks mention even hazards that merely "cannot be ruled out".
        hazard.max(2)
    } else {
        hazard
    };
    // These hazards are usually minor, but NWS issues warnings only for dangerous ones. An
    // unnamed alert has just its description to say so.
    let is_severe = contains_word(&event, "warning")
        || (is_vague_event(&event)
            && normalize(&alert.description).contains("severe thunderstorm"));
    let hazard = if hazard == 3 && is_severe { 2 } else { hazard };

    let certainty = if contains_word(&event, "warning") {
        0
    } else if contains_word(&event, "watch") {
        1
    } else if contains_word(&event, "advisory") || is_named_but_vague {
        2
    } else {
        u8::from(is_only_possible(&alert.description))
    };

    (hazard, certainty)
}

/// True if the hazard is called "possible", as in watches. Only the "* WHAT..." section, which
/// states the hazard itself, is read when there is one: other sections use the word for side
/// effects of a hazard that is expected.
fn is_only_possible(description: &str) -> bool {
    let desc = normalize(description);
    let hazard = desc
        .split("* ")
        .find(|section| section.starts_with("what"))
        .unwrap_or(&desc);
    contains_word(hazard, "possible")
}

/// Drop the alerts not worth announcing, preserving the order of the rest.
///
/// Applied before anything else looks at the alerts, so dropped ones never
/// reach the LLM fallback or the spoken forecast.
pub fn retain_relevant(alerts: Vec<WeatherAlert>) -> Vec<WeatherAlert> {
    alerts
        .into_iter()
        .filter(|alert| {
            let keep = !is_excluded_event(&alert.event) && !is_superseded(&alert.description);
            if !keep {
                debug!("Excluding alert: {:?} {:?}", alert.event, alert.description);
            }
            keep
        })
        .collect()
}

/// NWS event names that are too generic to be useful on their own — they
/// require the description to know what's actually being warned about. A blank
/// name counts too: OpenWeather's One Call 4.0 can return alerts with an empty
/// `event`.
pub fn is_vague_event(event: &str) -> bool {
    let normalized = event.trim().to_lowercase();
    matches!(
        normalized.as_str(),
        "" | "special weather statement" | "hazardous weather outlook" | "weather advisory"
    )
}

/// True if there's at least one vague-event alert whose description doesn't
/// match any rule-based phenomenon, meaning we need the LLM fallback.
/// Callers use this to avoid initializing the Bedrock client (and paying
/// the AWS config/credential load) when no alert needs it.
pub fn needs_llm_fallback(alerts: &[WeatherAlert]) -> bool {
    alerts.iter().any(needs_summary)
}

/// True if `alert` is vague, the rules find nothing, and there is a description for the LLM to
/// read. With a blank description the model has nothing to go on and would only invent a phrase.
pub fn needs_summary(alert: &WeatherAlert) -> bool {
    is_vague_event(&alert.event)
        && !alert.description.trim().is_empty()
        && extract_phenomenon(&alert.description).is_none()
}

/// Scan a description for a concrete weather phenomenon. Returns a short
/// phrase suitable for use after "There will be ..." (e.g. "areas of fog").
///
/// Checks are ordered from most specific to most general so that e.g.
/// "dense fog" wins over "fog", and "heavy snow" wins over plain "snow".
pub fn extract_phenomenon(description: &str) -> Option<String> {
    let desc = description.to_lowercase();

    // Match in specificity order
    let phrase = if contains_word(&desc, "tornado") {
        "a tornado"
    } else if desc.contains("dense fog") {
        "dense fog"
    } else if contains_word(&desc, "fog") {
        "areas of fog"
    } else if desc.contains("freezing rain") {
        "freezing rain"
    } else if desc.contains("heavy snow") || contains_word(&desc, "blizzard") {
        "heavy snow"
    } else if contains_word(&desc, "snow") {
        "snow"
    } else if contains_word(&desc, "hail") {
        "hail"
    } else if contains_word(&desc, "thunderstorm") {
        "thunderstorms"
    } else if desc.contains("flash flood") {
        "flash flooding"
    } else if desc.contains("coastal flood")
        || (contains_word(&desc, "flood")
            && (contains_word(&desc, "shoreline") || contains_word(&desc, "tidal")))
    {
        "coastal flooding"
    } else if contains_word(&desc, "flood") {
        "flooding"
    } else if desc.contains("damaging wind") || desc.contains("high wind") {
        "strong winds"
    } else if desc.contains("wind gust")
        || desc.contains("gusty wind")
        || contains_word(&desc, "gusts")
    {
        "gusty winds"
    } else if desc.contains("heavy rain") || contains_word(&desc, "downpour") {
        "heavy rain"
    } else if contains_word(&desc, "freezing") || contains_word(&desc, "frost") {
        "freezing conditions"
    } else if contains_word(&desc, "ice") || contains_word(&desc, "icy") {
        "icy conditions"
    } else if desc.contains("excessive heat") || desc.contains("extreme heat") {
        "excessive heat"
    } else if contains_word(&desc, "heat") {
        "high heat"
    } else if desc.contains("wind chill") || desc.contains("extreme cold") {
        "dangerous cold"
    } else if contains_word(&desc, "cold") {
        "cold temperatures"
    } else {
        return None;
    };

    Some(phrase.to_string())
}

/// True if any whitespace/punctuation-delimited word in `haystack` begins
/// with `prefix`. Avoids substring false positives like "preheat" matching
/// "heat" or "permafrost" matching "frost", while still allowing inflections
/// like "flooding" to match "flood".
fn contains_word(haystack: &str, prefix: &str) -> bool {
    haystack
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| w.starts_with(prefix))
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::weather::WeatherAlert;
    use chrono::Utc;
    use chrono_tz::Tz;

    #[test]
    fn vague_events_detected() {
        assert!(is_vague_event("Special Weather Statement"));
        assert!(is_vague_event("special weather statement"));
        assert!(is_vague_event("Hazardous Weather Outlook"));
        assert!(is_vague_event("Weather Advisory"));
    }

    #[test]
    fn blank_event_is_vague() {
        assert!(is_vague_event(""));
        assert!(is_vague_event("  "));
    }

    #[test]
    fn specific_events_not_vague() {
        assert!(!is_vague_event("Winter Storm Warning"));
        assert!(!is_vague_event("Flood Watch"));
        assert!(!is_vague_event("Tornado Warning"));
        assert!(!is_vague_event("Small Craft Advisory"));
    }

    #[test]
    fn extracts_fog_from_nws_example() {
        let desc = "Areas of fog continue early this morning, with visibilities in \
                    the fog ranging between one and one- quarter mile. Improvement is \
                    expected to be slow and will continue to impact travelers through \
                    late this morning.";
        assert_eq!(extract_phenomenon(desc), Some("areas of fog".to_string()));
    }

    #[test]
    fn dense_fog_wins_over_fog() {
        assert_eq!(
            extract_phenomenon("Dense fog is expected overnight"),
            Some("dense fog".to_string())
        );
    }

    #[test]
    fn extracts_thunderstorms() {
        assert_eq!(
            extract_phenomenon("Scattered thunderstorms will develop this afternoon"),
            Some("thunderstorms".to_string())
        );
    }

    #[test]
    fn extracts_strong_winds() {
        assert_eq!(
            extract_phenomenon("High wind warning: damaging winds up to 60 mph"),
            Some("strong winds".to_string())
        );
    }

    #[test]
    fn extracts_heavy_snow_over_snow() {
        assert_eq!(
            extract_phenomenon("Heavy snow is expected, with snowfall totals of 8-12 inches"),
            Some("heavy snow".to_string())
        );
    }

    #[test]
    fn extracts_plain_snow() {
        assert_eq!(
            extract_phenomenon("Light snow developing this evening"),
            Some("snow".to_string())
        );
    }

    #[test]
    fn extracts_freezing_rain() {
        assert_eq!(
            extract_phenomenon("Freezing rain will cause icy roads"),
            Some("freezing rain".to_string())
        );
    }

    #[test]
    fn extracts_flash_flooding_over_flooding() {
        assert_eq!(
            extract_phenomenon("Flash flood warning in effect for low lying areas"),
            Some("flash flooding".to_string())
        );
    }

    #[test]
    fn extracts_tornado() {
        assert_eq!(
            extract_phenomenon("A tornado has been spotted on the ground"),
            Some("a tornado".to_string())
        );
    }

    #[test]
    fn extracts_heat() {
        assert_eq!(
            extract_phenomenon("Excessive heat warning with indexes above 105"),
            Some("excessive heat".to_string())
        );
    }

    #[test]
    fn extracts_heavy_rain() {
        assert_eq!(
            extract_phenomenon("Heavy rain and downpours expected"),
            Some("heavy rain".to_string())
        );
    }

    #[test]
    fn no_match_returns_none() {
        assert_eq!(
            extract_phenomenon("A routine weather outlook for the region"),
            None
        );
    }

    #[test]
    fn case_insensitive() {
        assert_eq!(
            extract_phenomenon("AREAS OF FOG CONTINUE"),
            Some("areas of fog".to_string())
        );
    }

    #[test]
    fn word_boundary_avoids_heat_false_positives() {
        // contains_word matches by word prefix, so inflections like "heating"
        // still match "heat" by design; "preheat" must not.
        assert_eq!(
            extract_phenomenon("The oven preheat cycle is unrelated"),
            None
        );
    }

    #[test]
    fn word_boundary_avoids_frost_false_positives() {
        assert_eq!(
            extract_phenomenon("Permafrost layers are stable in this region"),
            None
        );
    }

    #[test]
    fn word_boundary_avoids_cold_false_positives() {
        // "scolded" and "could" would match a naive .contains("cold")
        assert_eq!(
            extract_phenomenon("They scolded the crowd; nothing could stop them"),
            None
        );
    }

    #[test]
    fn word_boundary_avoids_ice_false_positives() {
        // "slice", "dice", "nice" would all match a naive .contains("ice")
        assert_eq!(
            extract_phenomenon("A nice slice of advice for the day"),
            None
        );
    }

    #[test]
    fn flood_still_matches_flooding_inflection() {
        assert_eq!(
            extract_phenomenon("Flooding is expected in low-lying areas"),
            Some("flooding".to_string())
        );
    }

    fn test_alert(event: &str, description: &str) -> WeatherAlert {
        let now = Utc::now().with_timezone(&Tz::UTC);
        WeatherAlert {
            event: event.to_string(),
            sender_name: "NWS".to_string(),
            start: now,
            end: now,
            description: description.to_string(),
        }
    }

    #[test]
    fn needs_llm_fallback_false_when_no_alerts() {
        assert!(!needs_llm_fallback(&[]));
    }

    #[test]
    fn needs_llm_fallback_false_when_all_specific() {
        let alerts = vec![
            test_alert("Winter Storm Warning", "lots of snow"),
            test_alert("Flood Watch", "lots of water"),
        ];
        assert!(!needs_llm_fallback(&alerts));
    }

    #[test]
    fn needs_llm_fallback_false_when_vague_but_rule_matches() {
        let alerts = vec![test_alert("Special Weather Statement", "Areas of fog")];
        assert!(!needs_llm_fallback(&alerts));
    }

    #[test]
    fn needs_llm_fallback_true_when_vague_and_no_rule_match() {
        let alerts = vec![test_alert(
            "Special Weather Statement",
            "Routine outlook with no specific phenomenon",
        )];
        assert!(needs_llm_fallback(&alerts));
    }

    #[test]
    fn excluded_events_detected() {
        assert!(is_excluded_event("Rip Current Statement"));
        assert!(is_excluded_event("rip current statement"));
        assert!(is_excluded_event("  Rip Current Statement  "));
    }

    #[test]
    fn non_excluded_events_kept() {
        assert!(!is_excluded_event("Rip Current Warning"));
        assert!(!is_excluded_event("Special Weather Statement"));
        assert!(!is_excluded_event("Tornado Warning"));
    }

    #[test]
    fn retain_relevant_drops_excluded_and_preserves_order() {
        let alerts = vec![
            test_alert("Tornado Warning", "a tornado"),
            test_alert("Rip Current Statement", "dangerous surf"),
            test_alert("Flood Watch", "lots of water"),
        ];

        let retained = retain_relevant(alerts);

        let events: Vec<_> = retained.iter().map(|a| a.event.as_str()).collect();
        assert_eq!(events, vec!["Tornado Warning", "Flood Watch"]);
    }

    #[test]
    fn retain_relevant_on_empty_returns_empty() {
        assert!(retain_relevant(Vec::new()).is_empty());
    }

    #[test]
    fn superseded_notices_detected() {
        for description in [
            "The Coastal Flood Watch has been replaced. Please see the latest information from \
             NWS Boston/Norton MA on this developing situation.",
            "The Wind Advisory has been cancelled and is no longer in effect.",
            "THE FLOOD WARNING HAS BEEN\nCANCELED.",
            "The Winter Weather Advisory has expired.",
            "The Heat Advisory is no longer in effect.",
        ] {
            assert!(is_superseded(description), "{description}");
        }
    }

    #[test]
    fn active_alerts_are_not_superseded() {
        for description in [
            "",
            "* WHAT...Flooding is possible.\n\n* ADDITIONAL DETAILS...The Flood Watch has been replaced.",
            "Heavy snow is expected. The Winter Storm Watch has been replaced by a warning.",
            "The Tornado Warning has been cancelled for Essex County. A Tornado Warning remains \
             in effect for Suffolk County.",
            "The Tornado Warning has been cancelled for Essex County. The warning continues \
             for Suffolk County.",
            "The Winter Storm Watch has been replaced by a Winter Storm Warning.\n\n\
             * WHAT...Heavy snow expected.",
            "The Flood Warning is in effect until 6 PM.",
            "The bridge that was washed out has been replaced.",
        ] {
            assert!(!is_superseded(description), "{description}");
        }
    }

    #[test]
    fn retain_relevant_drops_superseded() {
        let alerts = vec![
            test_alert("", "The Coastal Flood Watch has been replaced."),
            test_alert("", "* WHAT...Damaging winds."),
        ];

        let retained = retain_relevant(alerts);

        assert_eq!(retained.len(), 1);
        assert_eq!(retained[0].description, "* WHAT...Damaging winds.");
    }

    #[test]
    fn extracts_coastal_flooding() {
        for description in [
            "Coastal flooding is expected",
            "Inundation near shorelines and tidal waterways. Flooding of low lying areas.",
        ] {
            assert_eq!(
                extract_phenomenon(description),
                Some("coastal flooding".to_string())
            );
        }
        assert_eq!(
            extract_phenomenon("Flooding from rain associated with a coastal storm"),
            Some("flooding".to_string())
        );
    }

    #[test]
    fn severe_thunderstorms_outrank_a_flood_watch() {
        let flood_watch = importance(&test_alert("Flood Watch", "Flooding is possible."));
        for (event, description) in [
            ("Severe Thunderstorm Warning", "60 mph wind gusts."),
            ("", "A severe thunderstorm was located\nnear Boston. Hail."),
        ] {
            let severe = importance(&test_alert(event, description));
            assert!(severe < flood_watch, "{event:?} {description}");
        }
        assert!(importance(&test_alert("", "Scattered thunderstorms.")) > flood_watch);
    }

    #[test]
    fn named_alerts_are_not_ranked_by_incidental_hazards() {
        let warning = importance(&test_alert("Flash Flood Warning", "Flash flooding."));
        let advisory = importance(&test_alert("Small Craft Advisory", "Rough seas."));
        for description in [
            "Situation is unfavorable for tornadoes.",
            "Patchy fog and gusty winds.",
        ] {
            let watch = importance(&test_alert("Hurricane Watch", description));
            assert!(warning < watch && watch < advisory, "{description}");
        }
    }

    #[test]
    fn outlooks_and_statements_rank_below_a_watch() {
        let watch = importance(&test_alert("Tornado Watch", ""));
        for event in ["Hazardous Weather Outlook", "Special Weather Statement"] {
            assert!(watch < importance(&test_alert(event, "A tornado is possible.")));
        }
    }

    #[test]
    fn importance_orders_most_serious_first() {
        let mut alerts = [
            test_alert("Dense Fog Advisory", "* WHAT...Dense fog."),
            test_alert(
                "",
                "* WHAT...Flooding continues to be\npossible.\n\n* WHERE...Here",
            ),
            test_alert("Tornado Watch", "Tornadoes possible"),
            test_alert(
                "",
                "* WHAT...Flooding expected.\n\n* IMPACTS...Closures possible.",
            ),
            test_alert("Tornado Warning", "A tornado was sighted"),
        ];

        alerts.sort_by_key(importance);

        let order: Vec<_> = alerts
            .iter()
            .map(|a| (a.event.as_str(), a.description.contains("continues")))
            .collect();
        assert_eq!(
            order,
            vec![
                ("Tornado Warning", false),
                ("Tornado Watch", false),
                ("", false),
                ("", true),
                ("Dense Fog Advisory", false),
            ]
        );
    }

    #[test]
    fn partly_cancelled_or_succeeded_alerts_are_not_superseded() {
        for description in [
            "The Flood Warning is no longer in effect for the Charles River. Flooding continues \
             on the Neponset River near Dedham.",
            "The Heat Advisory has been cancelled. An Excessive Heat Warning is now in effect \
             until 8 PM.",
            "The Winter Storm Watch has been replaced by a Winter Storm Warning. Total snow 8 to \
             12 inches.",
        ] {
            assert!(!is_superseded(description), "{description}");
        }
    }

    #[test]
    fn outlook_mentioning_a_tornado_ranks_below_warnings() {
        let outlook = test_alert(
            "Hazardous Weather Outlook",
            "An isolated tornado cannot be ruled out.",
        );
        for event in ["Flash Flood Warning", "Hurricane Warning", "Flood Warning"] {
            assert!(
                importance(&test_alert(event, "")) < importance(&outlook),
                "{event}"
            );
        }
    }

    #[test]
    fn hurricane_warning_ranks_above_other_unrecognized_hazards() {
        assert!(
            importance(&test_alert("Hurricane Warning", ""))
                < importance(&test_alert("High Wind Warning", ""))
        );
    }

    #[test]
    fn possible_hazard_without_a_what_section_ranks_below_a_certain_one() {
        assert!(
            importance(&test_alert("", "Flooding is expected in low-lying areas."))
                < importance(&test_alert("", "Flooding is possible in low-lying areas."))
        );
    }
}
