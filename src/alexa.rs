use crate::ai::AlertSummarize;
use crate::alert_summary::{extract_phenomenon, importance, is_vague_event, needs_summary};
use crate::weather::{Weather, WeatherAlert};
use anyhow::{Result, anyhow};
use chrono::{DateTime, Duration, NaiveDate, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use log::{info, warn};
use serde_json::{Value, json};
use tokio::time::{Instant, timeout_at};

/// How many alerts are read with their times. Any others are only named, which keeps a busy day
/// short without hiding anything.
const MAX_TIMED_ALERTS: usize = 3;

/// Total time for summarizing alerts, however many need it. On top of the Lambda's 3-second
/// weather timeout, this keeps the response inside Alexa's 8-second limit.
const SUMMARY_BUDGET: std::time::Duration = std::time::Duration::from_secs(4);

/// How to refer to an alert when reading it aloud.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AlertSubject {
    /// Use the event name as a noun (e.g. "winter storm warning"). Spoken with
    /// an article and "is": "There is a winter storm warning ...".
    Event(String),
    /// Use a concrete phenomenon extracted from the description (e.g.
    /// "areas of fog"). Spoken without an article and with "will be":
    /// "There will be areas of fog ...".
    Phenomenon(String),
}

async fn alert_subject<S: AlertSummarize>(
    alert: &WeatherAlert,
    summarizer: Option<&S>,
    deadline: Instant,
) -> AlertSubject {
    let event_lower = alert.event.to_lowercase();

    if !is_vague_event(&alert.event) {
        return AlertSubject::Event(event_lower);
    }

    if let Some(phenomenon) = extract_phenomenon(&alert.description) {
        return AlertSubject::Phenomenon(phenomenon);
    }

    if let Some(summarizer) = summarizer.filter(|_| needs_summary(alert)) {
        let summary = summarizer.summarize_alert(&alert.event, &alert.description);
        match timeout_at(deadline, summary).await {
            Ok(Ok(phrase)) => return AlertSubject::Phenomenon(phrase),
            Ok(Err(e)) => warn!("Bedrock summarization failed for {:?}: {e:#}", alert.event),
            Err(_) => warn!("No time left to summarize {:?}", alert.event),
        }
    }

    if event_lower.trim().is_empty() {
        return AlertSubject::Event("weather alert".to_string());
    }
    AlertSubject::Event(event_lower)
}

pub async fn forecast<S: AlertSummarize>(
    weather: Vec<Weather>,
    alerts: Vec<WeatherAlert>,
    summarizer: Option<&S>,
) -> Result<Value> {
    let forecast = to_forecast(weather, alerts, summarizer).await?.join(" ");

    info!(r#"Forecast: "{forecast}""#);

    Ok(speech(&forecast))
}

/// An Alexa response that reads `text` aloud.
pub fn speech(text: &str) -> Value {
    json!({
        "version": "1.0",
        "response": {
            "outputSpeech": {
                "type": "PlainText",
                "text": text,
            }
        }
    })
}

async fn to_forecast<S: AlertSummarize>(
    weather: Vec<Weather>,
    alerts: Vec<WeatherAlert>,
    summarizer: Option<&S>,
) -> Result<Vec<String>> {
    let [current, upcoming @ ..] = weather.as_slice() else {
        return Err(anyhow!("Weather cannot be empty"));
    };

    let mut forecast = Vec::with_capacity(weather.len());

    forecast.push(format!("It's currently {}.", speakable_weather(current)));

    if let [middle @ .., last] = upcoming {
        for w in middle {
            forecast.push(format!(
                "At {}, it will be {}.",
                speakable_timestamp(&w.timestamp),
                speakable_weather(w)
            ));
        }

        forecast.push(format!(
            "{} {} it will be {}.",
            if middle.is_empty() { "At" } else { "And at" },
            speakable_timestamp(&last.timestamp),
            speakable_weather(last),
        ));
    }

    if !alerts.is_empty() {
        forecast.push(format_alerts(&alerts, summarizer).await);
    }

    Ok(forecast)
}

fn speakable_timestamp(timestamp: &DateTime<Tz>) -> String {
    match timestamp.hour() {
        0 => "midnight".to_string(),
        12 => "noon".to_string(),
        _ => timestamp.format("%-I%P").to_string(),
    }
}

fn speakable_weather(weather: &Weather) -> String {
    // `as` alone truncates toward zero, which would read 71.9 as 71.
    let temp = weather.apparent_temp.unwrap_or(weather.temp).round() as i64;
    format_temp_and_summary(temp, &weather.summary)
}

fn format_temp_and_summary(temp: i64, summary: &str) -> String {
    format!(
        "{}{} and {}",
        temp.abs(),
        if temp < 0 { " below" } else { "" },
        summary
    )
}

/// An alert, or several overlapping ones about the same thing, as it will be read aloud.
struct SpokenAlert {
    subject: AlertSubject,
    start: DateTime<Tz>,
    end: DateTime<Tz>,
}

impl SpokenAlert {
    /// True if `other` is about the same thing at an overlapping time.
    fn overlaps(&self, other: &Self) -> bool {
        self.subject == other.subject && self.start <= other.end && other.start <= self.end
    }

    fn name(&self) -> String {
        match &self.subject {
            AlertSubject::Event(name) => {
                let article = if name.starts_with(['a', 'e', 'i', 'o', 'u']) {
                    "an"
                } else {
                    "a"
                };
                format!("{article} {name}")
            }
            AlertSubject::Phenomenon(phenomenon) => phenomenon.clone(),
        }
    }

    fn name_and_times(&self) -> String {
        format!(
            "{} {}",
            self.name(),
            format_alert_timerange(&self.start, &self.end)
        )
    }
}

/// Every alert, most important first, with overlapping alerts about the same thing merged.
async fn spoken_alerts<S: AlertSummarize>(
    alerts: &[WeatherAlert],
    summarizer: Option<&S>,
) -> Vec<SpokenAlert> {
    let mut alerts: Vec<_> = alerts.iter().collect();
    alerts.sort_by_cached_key(|alert| importance(alert));

    let deadline = Instant::now() + SUMMARY_BUDGET;
    let mut spoken: Vec<SpokenAlert> = Vec::with_capacity(alerts.len());
    for alert in alerts {
        let subject = alert_subject(alert, summarizer, deadline).await;
        // Two alerts that nothing could identify aren't known to be about the same thing.
        let unidentified =
            is_vague_event(&alert.event) && matches!(subject, AlertSubject::Event(_));
        let mut merged = SpokenAlert {
            subject,
            start: alert.start,
            end: alert.end,
        };
        let mut position = spoken.len();
        // An alert can bridge several earlier ones that didn't overlap each other.
        while !unidentified && let Some(index) = spoken.iter().position(|s| s.overlaps(&merged)) {
            let same = spoken.remove(index);
            merged.start = merged.start.min(same.start);
            merged.end = merged.end.max(same.end);
            position = position.min(index);
        }
        spoken.insert(position, merged);
    }
    spoken
}

async fn format_alerts<S: AlertSummarize>(
    alerts: &[WeatherAlert],
    summarizer: Option<&S>,
) -> String {
    let spoken = spoken_alerts(alerts, summarizer).await;
    let (timed, untimed) = spoken.split_at(spoken.len().min(MAX_TIMED_ALERTS));

    let opening = match timed.first().map(|alert| &alert.subject) {
        Some(AlertSubject::Event(_)) => "There is",
        Some(AlertSubject::Phenomenon(_)) => "There will be",
        None => return String::new(),
    };
    let timed: Vec<_> = timed.iter().map(SpokenAlert::name_and_times).collect();
    let mut text = format!("{opening} {}.", join_spoken(&timed));

    if !untimed.is_empty() {
        // Without times, separate periods of the same thing would sound like a mistake.
        let mut names: Vec<String> = Vec::with_capacity(untimed.len());
        for name in untimed.iter().map(SpokenAlert::name) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        text.push_str(&format!(" Also, {}.", join_spoken(&names)));
    }

    text
}

/// "a", "a and b", or "a, b, and c".
fn join_spoken(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [only] => only.clone(),
        [first, second] => format!("{first} and {second}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
    }
}

fn format_alert_timerange(start: &DateTime<Tz>, end: &DateTime<Tz>) -> String {
    // Format as "from 7am tomorrow through 8pm Monday" or "from midnight through 11am today"
    let start_time = speakable_timestamp(start);
    let end_time = speakable_timestamp(end);

    let now = start.timezone().from_utc_datetime(&Utc::now().naive_utc());
    let start_day = relative_day(start, &now);
    let end_day = relative_day(end, &now);

    // Omit start time if alert started in the past
    if start < &now {
        format!("until {}", speakable_moment(end, &now))
    } else if start_day == end_day {
        format!("from {} through {} {}", start_time, end_time, end_day)
    } else {
        format!(
            "from {} through {}",
            speakable_moment(start, &now),
            speakable_moment(end, &now)
        )
    }
}

/// Spoken "time day" for a moment, e.g. "8am tomorrow" or "midnight tonight".
///
/// Midnight (00:00) is reframed as belonging to the previous evening: a
/// listener hears "midnight tonight" for the upcoming midnight, not "midnight
/// tomorrow", since the instant caps today rather than opening tomorrow.
fn speakable_moment(dt: &DateTime<Tz>, now: &DateTime<Tz>) -> String {
    if dt.hour() == 0 {
        return format!("midnight {}", night_label(dt, now));
    }
    format!("{} {}", speakable_timestamp(dt), relative_day(dt, now))
}

/// Day label for a midnight, framed as the night it caps (the previous day).
fn night_label(midnight: &DateTime<Tz>, now: &DateTime<Tz>) -> String {
    let evening_date = midnight.date_naive() - Duration::days(1);
    match relative_day_from_date(evening_date, now.date_naive()).as_str() {
        "today" => "tonight".to_string(),
        "yesterday" => "last night".to_string(),
        "tomorrow" => "tomorrow night".to_string(),
        weekday => format!("{} night", weekday),
    }
}

fn relative_day(dt: &DateTime<Tz>, now: &DateTime<Tz>) -> String {
    relative_day_from_date(dt.date_naive(), now.date_naive())
}

/// Day label ("today", "tomorrow", "yesterday", or the weekday name) for a
/// calendar date relative to another, computed purely on `NaiveDate` so it's
/// unaffected by DST transitions in either date's original timezone.
fn relative_day_from_date(date: NaiveDate, now: NaiveDate) -> String {
    let days_diff = date.signed_duration_since(now).num_days();
    match days_diff {
        0 => "today".to_string(),
        1 => "tomorrow".to_string(),
        -1 => "yesterday".to_string(),
        _ => date.format("%A").to_string(), // Day of week
    }
}

#[cfg(test)]
mod test {
    use super::*;

    /// Stub summarizer for exercising the LLM fallback path without hitting
    /// AWS. `phrase: Some(..)` produces a successful response; `None`
    /// produces an error so the caller's fallback-to-event-name can be
    /// tested.
    struct StubSummarizer {
        phrase: Option<String>,
    }

    impl AlertSummarize for StubSummarizer {
        async fn summarize_alert(&self, _event: &str, _description: &str) -> Result<String> {
            self.phrase
                .clone()
                .ok_or_else(|| anyhow!("stub summarizer failure"))
        }
    }

    /// Typed `None` for tests that don't need a summarizer, so type
    /// inference picks up the generic parameter.
    const NO_SUMMARIZER: Option<&StubSummarizer> = None;

    #[test]
    fn test_speakable_weather() {
        assert!(format_temp_and_summary(72, "foo").starts_with("72 and"));
        assert!(format_temp_and_summary(-72, "foo").starts_with("72 below and"));
    }

    #[test]
    fn test_speakable_weather_rounds_to_nearest_degree() {
        for (temp, expected) in [
            (71.9, "72 and sunny"),
            (71.4, "71 and sunny"),
            (0.6, "1 and sunny"),
            (0.4, "0 and sunny"),
            (-0.4, "0 and sunny"),
            (-0.6, "1 below and sunny"),
            (-0.9, "1 below and sunny"),
            (-5.4, "5 below and sunny"),
            (-5.6, "6 below and sunny"),
        ] {
            let actual = Weather {
                temp,
                ..Weather::test(Some("sunny"))
            };
            assert_eq!(speakable_weather(&actual), expected, "temp {temp}");

            let apparent = Weather {
                apparent_temp: Some(temp),
                ..Weather::test(Some("sunny"))
            };
            assert_eq!(speakable_weather(&apparent), expected, "apparent {temp}");
        }
    }

    #[tokio::test]
    async fn test_to_forecast_empty() {
        assert!(
            to_forecast(Vec::new(), Vec::new(), NO_SUMMARIZER)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_to_forecast_one_weather() -> Result<()> {
        let weather = vec![Weather::test(Some("1"))];
        let forecast = to_forecast(weather, Vec::new(), NO_SUMMARIZER).await?;

        assert_eq!(1, forecast.len());
        assert!(!forecast[0].contains("And"));

        Ok(())
    }

    #[tokio::test]
    async fn test_to_forecast_two_weather() -> Result<()> {
        let weather = vec![Weather::test(Some("1")), Weather::test(Some("2"))];
        let forecast = to_forecast(weather, Vec::new(), NO_SUMMARIZER).await?;

        assert_eq!(2, forecast.len());
        assert!(!forecast[1].contains("And"));

        Ok(())
    }

    #[tokio::test]
    async fn test_to_forecast_multiple_weather() -> Result<()> {
        let weather = vec![
            Weather::test(Some("1")),
            Weather::test(Some("2")),
            Weather::test(Some("3")),
        ];
        let forecast = to_forecast(weather, Vec::new(), NO_SUMMARIZER).await?;

        assert_eq!(3, forecast.len());
        assert!(!forecast[1].contains("And"));
        assert!(forecast[2].contains("And"));

        Ok(())
    }

    fn unnamed_alert(description: &str) -> WeatherAlert {
        let now = Utc::now().with_timezone(&Tz::UTC);
        WeatherAlert {
            event: String::new(),
            sender_name: "NWS".to_string(),
            start: now + Duration::hours(2),
            end: now + Duration::hours(18),
            description: description.to_string(),
        }
    }

    #[tokio::test]
    async fn test_unnamed_alert_uses_description_phenomenon() -> Result<()> {
        let weather = vec![Weather::test(Some("sunny"))];
        let alerts = vec![unnamed_alert("Areas of dense fog are expected.")];

        let forecast = to_forecast(weather, alerts, NO_SUMMARIZER).await?;

        assert!(
            forecast[1].starts_with("There will be dense fog"),
            "{}",
            forecast[1]
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_unnamed_alert_without_phenomenon_is_a_weather_alert() -> Result<()> {
        let weather = vec![Weather::test(Some("sunny"))];
        let alerts = vec![unnamed_alert("Something unusual.")];

        let forecast = to_forecast(weather, alerts, NO_SUMMARIZER).await?;

        assert!(
            forecast[1].starts_with("There is a weather alert "),
            "{}",
            forecast[1]
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_blank_alert_is_not_sent_to_summarizer() -> Result<()> {
        let weather = vec![Weather::test(Some("sunny"))];
        let alerts = vec![unnamed_alert("  ")];
        let stub = StubSummarizer {
            phrase: Some("invented phenomenon".to_string()),
        };

        let forecast = to_forecast(weather, alerts, Some(&stub)).await?;

        assert!(
            forecast[1].starts_with("There is a weather alert "),
            "{}",
            forecast[1]
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_to_forecast_with_one_alert() -> Result<()> {
        use chrono::Duration;

        let weather = vec![Weather::test(Some("sunny"))];
        let now = Utc::now().with_timezone(&Tz::UTC);

        let alerts = vec![WeatherAlert {
            event: "Small Craft Advisory".to_string(),
            sender_name: "NWS".to_string(),
            start: now + Duration::hours(2),
            end: now + Duration::hours(18),
            description: "Test alert".to_string(),
        }];

        let forecast = to_forecast(weather, alerts, NO_SUMMARIZER).await?;

        assert_eq!(2, forecast.len());
        assert!(forecast[1].contains("There is a"));
        assert!(forecast[1].contains("small craft advisory"));

        Ok(())
    }

    #[tokio::test]
    async fn test_to_forecast_with_multiple_alerts() -> Result<()> {
        use chrono::Duration;

        let weather = vec![Weather::test(Some("sunny"))];
        let now = Utc::now().with_timezone(&Tz::UTC);

        let alerts = vec![
            WeatherAlert {
                event: "Winter Storm Warning".to_string(),
                sender_name: "NWS".to_string(),
                start: now + Duration::hours(6),
                end: now + Duration::hours(30),
                description: "Test alert 1".to_string(),
            },
            WeatherAlert {
                event: "Flood Watch".to_string(),
                sender_name: "NWS".to_string(),
                start: now + Duration::hours(8),
                end: now + Duration::hours(32),
                description: "Test alert 2".to_string(),
            },
            WeatherAlert {
                event: "High Wind Warning".to_string(),
                sender_name: "NWS".to_string(),
                start: now + Duration::hours(10),
                end: now + Duration::hours(34),
                description: "Test alert 3".to_string(),
            },
        ];

        let forecast = to_forecast(weather, alerts, NO_SUMMARIZER).await?;

        assert_eq!(2, forecast.len());
        assert!(forecast[1].contains("There is a"));
        assert!(forecast[1].contains("winter storm warning"));
        assert!(forecast[1].contains("flood watch"));
        assert!(forecast[1].contains("high wind warning"));

        Ok(())
    }

    #[tokio::test]
    async fn test_to_forecast_vague_alert_with_phenomenon_uses_will_be() -> Result<()> {
        use chrono::Duration;

        let weather = vec![Weather::test(Some("sunny"))];
        let now = Utc::now().with_timezone(&Tz::UTC);

        let alerts = vec![WeatherAlert {
            event: "Special Weather Statement".to_string(),
            sender_name: "NWS".to_string(),
            start: now - Duration::hours(1),
            end: now + Duration::hours(2),
            description: "Areas of fog continue early this morning, with visibilities \
                          ranging between one and one-quarter mile."
                .to_string(),
        }];

        let forecast = to_forecast(weather, alerts, NO_SUMMARIZER).await?;

        assert_eq!(2, forecast.len());
        assert!(
            forecast[1].contains("There will be areas of fog"),
            "Expected phenomenon-based phrasing, got: {}",
            forecast[1]
        );
        assert!(!forecast[1].contains("special weather statement"));

        Ok(())
    }

    #[tokio::test]
    async fn test_to_forecast_vague_alert_without_phenomenon_falls_back() -> Result<()> {
        use chrono::Duration;

        let weather = vec![Weather::test(Some("sunny"))];
        let now = Utc::now().with_timezone(&Tz::UTC);

        let alerts = vec![WeatherAlert {
            event: "Special Weather Statement".to_string(),
            sender_name: "NWS".to_string(),
            start: now - Duration::hours(1),
            end: now + Duration::hours(2),
            description: "A generic advisory with no specific phenomenon mentioned.".to_string(),
        }];

        let forecast = to_forecast(weather, alerts, NO_SUMMARIZER).await?;

        assert_eq!(2, forecast.len());
        assert!(forecast[1].contains("There is a special weather statement"));

        Ok(())
    }

    #[tokio::test]
    async fn test_to_forecast_mixed_alerts() -> Result<()> {
        use chrono::Duration;

        let weather = vec![Weather::test(Some("sunny"))];
        let now = Utc::now().with_timezone(&Tz::UTC);

        let alerts = vec![
            WeatherAlert {
                event: "Special Weather Statement".to_string(),
                sender_name: "NWS".to_string(),
                start: now - Duration::hours(1),
                end: now + Duration::hours(2),
                description: "Areas of dense fog through late morning.".to_string(),
            },
            WeatherAlert {
                event: "Flood Watch".to_string(),
                sender_name: "NWS".to_string(),
                start: now + Duration::hours(3),
                end: now + Duration::hours(12),
                description: "Flooding possible in low areas.".to_string(),
            },
        ];

        let forecast = to_forecast(weather, alerts, NO_SUMMARIZER).await?;

        assert_eq!(2, forecast.len());
        assert!(forecast[1].contains("There is a flood watch"));
        assert!(forecast[1].contains(" and dense fog until"));

        Ok(())
    }

    #[test]
    fn test_speakable_timestamp_midnight() {
        use chrono::NaiveDate;
        let dt = Tz::UTC
            .from_local_datetime(
                &NaiveDate::from_ymd_opt(2024, 1, 15)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(speakable_timestamp(&dt), "midnight");
    }

    #[test]
    fn test_speakable_timestamp_noon() {
        use chrono::NaiveDate;
        let dt = Tz::UTC
            .from_local_datetime(
                &NaiveDate::from_ymd_opt(2024, 1, 15)
                    .unwrap()
                    .and_hms_opt(12, 0, 0)
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(speakable_timestamp(&dt), "noon");
    }

    #[test]
    fn test_speakable_timestamp_normal_hours() {
        use chrono::NaiveDate;

        let am_time = Tz::UTC
            .from_local_datetime(
                &NaiveDate::from_ymd_opt(2024, 1, 15)
                    .unwrap()
                    .and_hms_opt(8, 0, 0)
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(speakable_timestamp(&am_time), "8am");

        let pm_time = Tz::UTC
            .from_local_datetime(
                &NaiveDate::from_ymd_opt(2024, 1, 15)
                    .unwrap()
                    .and_hms_opt(18, 0, 0)
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(speakable_timestamp(&pm_time), "6pm");
    }

    #[test]
    fn test_format_alert_timerange_same_day() {
        use chrono::NaiveDate;

        // Use fixed noon time so start and end always stay on the same day regardless of when
        // the test runs. noon + 6h = 6pm, both on the same date.
        let noon = Tz::UTC
            .from_local_datetime(
                &NaiveDate::from_ymd_opt(2099, 6, 15)
                    .unwrap()
                    .and_hms_opt(12, 0, 0)
                    .unwrap(),
            )
            .unwrap();
        let start = noon;
        let end = noon + chrono::Duration::hours(6);

        let result = format_alert_timerange(&start, &end);
        // speakable_timestamp(noon) = "noon", speakable_timestamp(6pm) = "6pm"
        // Same day → day label should appear only once at the end
        assert!(
            result.starts_with("from noon through 6pm "),
            "Expected 'from noon through 6pm <day>', got: {}",
            result
        );
    }

    #[test]
    fn test_format_alert_timerange_different_days() {
        use chrono::Duration;

        // Use tomorrow to ensure start is always in the future
        let now = Utc::now().with_timezone(&Tz::UTC);
        let tomorrow = (now + Duration::days(1)).date_naive();

        let start = Tz::UTC
            .from_local_datetime(&tomorrow.and_hms_opt(8, 0, 0).unwrap())
            .unwrap();

        let end = start + Duration::days(2) + Duration::hours(4); // 12pm two days later

        let result = format_alert_timerange(&start, &end);
        assert!(result.contains("from 8am"));
        assert!(result.contains("through noon"));
        // Should have two day mentions (different days)
        assert!(result.contains("8am "));
        assert!(result.contains(" noon "));
        // Verify format has both day mentions
        let parts: Vec<&str> = result.split_whitespace().collect();
        assert!(parts.len() >= 6); // "from 8am [day] through noon [day]"
    }

    #[test]
    fn test_format_alert_timerange_yesterday_to_today() {
        use chrono::Duration;

        // Create an alert that started yesterday and ends today
        let now = Utc::now().with_timezone(&Tz::UTC);
        let today = now.date_naive();
        let yesterday = today - Duration::days(1);

        let start = Tz::UTC
            .from_local_datetime(&yesterday.and_hms_opt(23, 0, 0).unwrap()) // 11pm yesterday
            .unwrap();

        let end = Tz::UTC
            .from_local_datetime(&today.and_hms_opt(10, 0, 0).unwrap()) // 10am today
            .unwrap();

        let result = format_alert_timerange(&start, &end);
        // Should omit "yesterday" and "from", use "until" for past alerts
        assert!(
            !result.contains("yesterday"),
            "Result should not contain 'yesterday': {}",
            result
        );
        assert!(
            !result.contains("from"),
            "Result should not contain 'from': {}",
            result
        );
        assert!(
            result.starts_with("until"),
            "Result should start with 'until': {}",
            result
        );
        assert!(result.contains("10am"));
        assert!(result.contains("today"));
    }

    #[test]
    fn test_format_alert_timerange_midnight_ending_tonight() {
        use chrono::Duration;

        // An alert ending at the upcoming midnight (00:00 tomorrow) should read
        // "midnight tonight", not "midnight tomorrow" — the instant belongs to
        // the end of today.
        let now = Utc::now().with_timezone(&Tz::UTC);
        let tomorrow = now.date_naive() + Duration::days(1);

        let start = now - Duration::hours(2); // started in the past
        let end = Tz::UTC
            .from_local_datetime(&tomorrow.and_hms_opt(0, 0, 0).unwrap())
            .unwrap();

        let result = format_alert_timerange(&start, &end);
        assert_eq!(
            result, "until midnight tonight",
            "Expected 'until midnight tonight', got: {}",
            result
        );
    }

    #[test]
    fn test_format_alert_timerange_midnight_ending_tomorrow_night() {
        use chrono::Duration;

        // An alert ending at 00:00 the day after tomorrow caps tomorrow night,
        // so it should read "midnight tomorrow night".
        let now = Utc::now().with_timezone(&Tz::UTC);
        let day_after_tomorrow = now.date_naive() + Duration::days(2);

        let start = now - Duration::hours(2); // started in the past
        let end = Tz::UTC
            .from_local_datetime(&day_after_tomorrow.and_hms_opt(0, 0, 0).unwrap())
            .unwrap();

        let result = format_alert_timerange(&start, &end);
        assert_eq!(
            result, "until midnight tomorrow night",
            "Expected 'until midnight tomorrow night', got: {}",
            result
        );
    }

    #[test]
    fn test_format_alert_timerange_midnight_start_cross_day() {
        use chrono::Duration;

        // A future alert starting at the upcoming midnight (00:00 tomorrow) and
        // ending on a later day exercises the cross-day "from … through …"
        // branch, routing the midnight `start` through speakable_moment so it
        // reads "midnight tonight" rather than "midnight tomorrow".
        let now = Utc::now().with_timezone(&Tz::UTC);
        let tomorrow = now.date_naive() + Duration::days(1);
        let day_after_tomorrow = now.date_naive() + Duration::days(2);
        let expected_end_day = day_after_tomorrow.format("%A").to_string();

        let start = Tz::UTC
            .from_local_datetime(&tomorrow.and_hms_opt(0, 0, 0).unwrap())
            .unwrap();
        let end = Tz::UTC
            .from_local_datetime(&day_after_tomorrow.and_hms_opt(8, 0, 0).unwrap())
            .unwrap();

        let result = format_alert_timerange(&start, &end);
        assert_eq!(
            result,
            format!("from midnight tonight through 8am {}", expected_end_day),
            "Expected midnight start to read 'midnight tonight', got: {}",
            result
        );
    }

    #[tokio::test]
    async fn test_vague_alert_uses_stub_summarizer() -> Result<()> {
        use chrono::Duration;

        let weather = vec![Weather::test(Some("sunny"))];
        let now = Utc::now().with_timezone(&Tz::UTC);

        let alerts = vec![WeatherAlert {
            event: "Special Weather Statement".to_string(),
            sender_name: "NWS".to_string(),
            start: now - Duration::hours(1),
            end: now + Duration::hours(2),
            // Description that won't match any rule-based phenomenon
            description: "Unusual conditions in the area today.".to_string(),
        }];

        let stub = StubSummarizer {
            phrase: Some("gusty crosswinds".to_string()),
        };

        let forecast = to_forecast(weather, alerts, Some(&stub)).await?;

        assert_eq!(2, forecast.len());
        assert!(
            forecast[1].contains("There will be gusty crosswinds"),
            "Expected phenomenon from stub summarizer, got: {}",
            forecast[1]
        );
        assert!(!forecast[1].contains("special weather statement"));

        Ok(())
    }

    #[tokio::test]
    async fn test_vague_alert_falls_back_on_summarizer_error() -> Result<()> {
        use chrono::Duration;

        let weather = vec![Weather::test(Some("sunny"))];
        let now = Utc::now().with_timezone(&Tz::UTC);

        let alerts = vec![WeatherAlert {
            event: "Special Weather Statement".to_string(),
            sender_name: "NWS".to_string(),
            start: now - Duration::hours(1),
            end: now + Duration::hours(2),
            description: "Unusual conditions in the area today.".to_string(),
        }];

        let stub = StubSummarizer { phrase: None };

        let forecast = to_forecast(weather, alerts, Some(&stub)).await?;

        assert_eq!(2, forecast.len());
        assert!(
            forecast[1].contains("There is a special weather statement"),
            "Expected event-name fallback, got: {}",
            forecast[1]
        );

        Ok(())
    }

    fn alert_until(event: &str, description: &str, end: DateTime<Tz>) -> WeatherAlert {
        WeatherAlert {
            event: event.to_string(),
            sender_name: "NWS".to_string(),
            start: Utc::now().with_timezone(&Tz::UTC) - Duration::hours(1),
            end,
            description: description.to_string(),
        }
    }

    /// Descriptions abridged from four real alerts OpenWeather returned together, all unnamed.
    #[tokio::test]
    async fn test_speaks_every_unnamed_alert_and_skips_replaced() {
        let now = Utc::now().with_timezone(&Tz::UTC);
        let end = now + Duration::hours(18);
        let until = format!("until {}", speakable_moment(&end, &now));
        let alerts = crate::alert_summary::retain_relevant(vec![
            alert_until("", "The Coastal Flood Watch has been replaced.", end),
            alert_until(
                "",
                "* WHAT...One to two feet of inundation in low-lying areas near shorelines and \
                 tidal\nwaterways.\n\n* IMPACTS...Shallow pockets of flooding.",
                end,
            ),
            alert_until(
                "",
                "* WHAT...East winds 25 to 35 mph with gusts up to 65 mph expected.\n\n\
                 * IMPACTS...Damaging winds will blow down trees.",
                end,
            ),
            alert_until(
                "",
                "* WHAT...Flooding caused by excessive rainfall continues to be\npossible.",
                end,
            ),
        ]);

        assert_eq!(
            format_alerts(&alerts, NO_SUMMARIZER).await,
            format!(
                "There will be coastal flooding {until}, strong winds {until}, \
                 and flooding {until}."
            )
        );
    }

    #[tokio::test]
    async fn test_alerts_past_the_timed_limit_are_named_without_times() {
        let now = Utc::now().with_timezone(&Tz::UTC);
        let end = now + Duration::hours(18);
        let until = format!("until {}", speakable_moment(&end, &now));
        let alerts = vec![
            alert_until("Dense Fog Advisory", "Dense fog", end),
            alert_until("Frost Advisory", "Frost", end),
            alert_until("Flood Warning", "Flooding", end),
            alert_until("High Wind Warning", "Damaging winds", end),
            alert_until("Tornado Warning", "A tornado", end),
        ];

        assert_eq!(
            format_alerts(&alerts, NO_SUMMARIZER).await,
            format!(
                "There is a tornado warning {until}, a flood warning {until}, and a high wind \
                 warning {until}. Also, a dense fog advisory and a frost advisory."
            )
        );
    }

    #[tokio::test]
    async fn test_overlapping_alerts_for_the_same_thing_are_merged() {
        let now = Utc::now().with_timezone(&Tz::UTC);
        let end = now + Duration::hours(18);
        let alerts = vec![
            alert_until("", "Flooding", now + Duration::hours(3)),
            alert_until("", "Flooding", end),
        ];

        assert_eq!(
            format_alerts(&alerts, NO_SUMMARIZER).await,
            format!(
                "There will be flooding until {}.",
                speakable_moment(&end, &now)
            )
        );
    }

    #[tokio::test]
    async fn test_alert_bridging_two_others_merges_all_three() {
        let now = Utc::now().with_timezone(&Tz::UTC);
        let end = now + Duration::hours(18);
        let mut later = alert_until("", "Flooding", end);
        later.start = now + Duration::hours(10);
        let mut bridge = alert_until("", "Flooding", now + Duration::hours(12));
        bridge.start = now + Duration::hours(2);
        let alerts = vec![
            alert_until("", "Flooding", now + Duration::hours(3)),
            later,
            bridge,
        ];

        assert_eq!(
            format_alerts(&alerts, NO_SUMMARIZER).await,
            format!(
                "There will be flooding until {}.",
                speakable_moment(&end, &now)
            )
        );
    }

    #[tokio::test]
    async fn test_unidentified_alerts_are_not_merged() {
        let end = Utc::now().with_timezone(&Tz::UTC) + Duration::hours(18);
        let alerts = vec![
            alert_until("", "Something unusual.", end),
            alert_until("", "Something else.", end),
        ];

        let spoken = format_alerts(&alerts, NO_SUMMARIZER).await;
        assert_eq!(spoken.matches("weather alert").count(), 2, "{spoken}");
    }

    #[tokio::test]
    async fn test_separate_periods_of_the_same_thing_are_both_spoken() {
        let now = Utc::now().with_timezone(&Tz::UTC);
        let mut later = alert_until("", "Flooding", now + Duration::hours(50));
        later.start = now + Duration::hours(40);
        let alerts = vec![alert_until("", "Flooding", now + Duration::hours(3)), later];

        let spoken = format_alerts(&alerts, NO_SUMMARIZER).await;
        assert_eq!(spoken.matches("flooding").count(), 2, "{spoken}");
    }

    #[tokio::test(start_paused = true)]
    async fn test_slow_summaries_share_one_budget() {
        struct SlowSummarizer;
        impl AlertSummarize for SlowSummarizer {
            async fn summarize_alert(&self, _: &str, _: &str) -> Result<String> {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                Err(anyhow!("timed out"))
            }
        }
        let end = Utc::now().with_timezone(&Tz::UTC) + Duration::hours(18);
        let alerts = vec![alert_until("", "Something unusual.", end); 5];

        let started = tokio::time::Instant::now();
        format_alerts(&alerts, Some(&SlowSummarizer)).await;

        assert!(started.elapsed() <= SUMMARY_BUDGET + std::time::Duration::from_millis(10));
    }

    #[tokio::test]
    async fn test_untimed_alerts_are_not_repeated() {
        let now = Utc::now().with_timezone(&Tz::UTC);
        let end = now + Duration::hours(3);
        let mut later = alert_until("Dense Fog Advisory", "", now + Duration::hours(50));
        later.start = now + Duration::hours(40);
        let alerts = vec![
            alert_until("Tornado Warning", "", end),
            alert_until("Flood Warning", "", end),
            alert_until("High Wind Warning", "", end),
            alert_until("Dense Fog Advisory", "", end),
            later,
        ];

        let spoken = format_alerts(&alerts, NO_SUMMARIZER).await;
        assert!(spoken.ends_with(" Also, a dense fog advisory."), "{spoken}");
    }

    #[tokio::test]
    async fn test_event_starting_with_a_vowel_takes_an() {
        let end = Utc::now().with_timezone(&Tz::UTC) + Duration::hours(3);
        let alerts = vec![alert_until("Ice Storm Warning", "", end)];

        let spoken = format_alerts(&alerts, NO_SUMMARIZER).await;
        assert!(
            spoken.starts_with("There is an ice storm warning "),
            "{spoken}"
        );
    }
}
