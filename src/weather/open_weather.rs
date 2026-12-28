use crate::weather::{ApiKey, Weather, WeatherAlert, WeatherForecast};
use anyhow::{Context, Result, anyhow};
use chrono::serde::ts_seconds;
use chrono::{DateTime, TimeZone, Utc};
use chrono_tz::Tz;
use jluszcz_rust_utils::cache::{CacheMode, dated_cache_path, try_cached_query_json};
use jluszcz_rust_utils::query;
use log::warn;
use serde::Deserialize;
use std::str::FromStr;
use std::time::Duration;
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout_at};

/// One Call API 4.0. Unlike 3.0's single `onecall` request, current conditions, the hourly
/// timeline and each alert are separate (separately billed) endpoints.
const BASE_URL: &str = "https://api.openweathermap.org/data/4.0/onecall";

/// Alerts are fetched in a second round trip after current conditions and the hourly timeline,
/// all inside the Lambda's 3-second weather timeout. Past this budget, the forecast is read
/// without the alerts that haven't arrived, rather than failing into the spoken apology.
const ALERT_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Deserialize, Debug)]
struct CurrentResponse {
    timezone: String,
    data: Vec<WeatherItem>,
}

#[derive(Deserialize, Debug)]
struct TimelineResponse {
    data: Vec<WeatherItem>,
}

/// The docs show the alert endpoint returning the alert as the top-level object but also call
/// it "1 record", which every other 4.0 endpoint wraps in `data`; accept either.
#[derive(Deserialize, Debug)]
#[serde(untagged)]
enum AlertResponse {
    Wrapped { data: Vec<Alert> },
    Bare(Alert),
}

impl AlertResponse {
    fn into_alert(self) -> Result<Alert> {
        match self {
            Self::Bare(alert) => Ok(alert),
            Self::Wrapped { data } => data
                .into_iter()
                .next()
                .ok_or_else(|| anyhow!("Alert response contained no records")),
        }
    }
}

#[derive(Deserialize, Debug)]
struct Alert {
    sender_name: String,
    event: String,
    #[serde(with = "ts_seconds")]
    start: DateTime<Utc>,
    #[serde(with = "ts_seconds")]
    end: DateTime<Utc>,
    description: AlertDescription,
}

/// 4.0 documents the description as one entry per language, while its migration guide calls
/// the field unchanged from 3.0's plain string; accept either.
#[derive(Deserialize, Debug)]
#[serde(untagged)]
enum AlertDescription {
    Text(String),
    Localized(Vec<LocalizedText>),
}

#[derive(Deserialize, Debug)]
struct LocalizedText {
    #[serde(default)]
    language: String,
    description: String,
}

impl AlertDescription {
    /// The English text, since it is read aloud by an English voice; otherwise the first.
    fn into_english(self) -> String {
        match self {
            Self::Text(text) => text,
            Self::Localized(mut texts) => {
                let index = texts
                    .iter()
                    .position(|t| t.language.to_ascii_lowercase().starts_with("en"))
                    .unwrap_or(0);
                if texts.is_empty() {
                    String::new()
                } else {
                    texts.swap_remove(index).description
                }
            }
        }
    }
}

#[derive(Deserialize, Debug)]
struct WeatherItem {
    #[serde(alias = "dt", with = "ts_seconds")]
    timestamp: DateTime<Utc>,

    weather: Vec<InnerWeather>,

    temp: f64,

    #[serde(alias = "feels_like", default)]
    apparent_temp: Option<f64>,

    /// IDs of the alerts in effect, each fetched separately from the alert endpoint.
    #[serde(default)]
    alerts: Vec<String>,
}

#[derive(Deserialize, Debug)]
struct InnerWeather {
    main: String,
}

/// OpenWeather's condition group, reworded to be spoken after a temperature: "38 and Raining".
fn normalize_weather(weather: &str) -> String {
    match weather.to_ascii_lowercase().as_str() {
        "clouds" => "Cloudy",
        "rain" => "Raining",
        "drizzle" => "Drizzling",
        "snow" => "Snowing",
        "mist" => "Misty",
        "fog" => "Foggy",
        "haze" => "Hazy",
        "smoke" => "Smoky",
        _ => weather,
    }
    .to_string()
}

fn weather_summary(item: &WeatherItem) -> Result<String> {
    if item.weather.is_empty() {
        return Err(anyhow!("Weather not found in {:?}", item));
    }

    let parts: Vec<String> = item
        .weather
        .iter()
        .map(|w| normalize_weather(&w.main))
        .collect();

    Ok(if parts.len() == 1 {
        parts.into_iter().next().unwrap()
    } else {
        let (rest, last) = parts.split_at(parts.len() - 1);
        rest.join(", ") + " and " + &last[0]
    })
}

fn to_weather(tz: Tz, item: &WeatherItem) -> Result<Weather> {
    let summary = weather_summary(item)
        .with_context(|| "Failed to extract weather summary from OpenWeather data")?;

    Ok(Weather {
        timestamp: tz.from_utc_datetime(&item.timestamp.naive_utc()),
        summary,
        temp: item.temp,
        apparent_temp: item.apparent_temp,
    })
}

fn filter_alerts(alerts: Vec<Alert>, timezone: Tz) -> Vec<WeatherAlert> {
    let now = Utc::now().with_timezone(&timezone);
    let cutoff_time = now + chrono::Duration::days(5);

    alerts
        .into_iter()
        .filter_map(|alert| {
            let start = alert.start.with_timezone(&timezone);
            let end = alert.end.with_timezone(&timezone);

            // Include alerts that haven't ended, start within the cutoff, and have valid duration
            if end > now && start <= cutoff_time && start <= end {
                Some(WeatherAlert {
                    event: alert.event,
                    sender_name: alert.sender_name,
                    start,
                    end,
                    description: alert.description.into_english(),
                })
            } else {
                None
            }
        })
        .collect()
}

fn parse_weather(
    current: &WeatherItem,
    hourly: &[WeatherItem],
    timezone: Tz,
) -> Result<Vec<Weather>> {
    let mut weather = Vec::with_capacity(1 + hourly.len());
    weather.push(
        to_weather(timezone, current)
            .with_context(|| "Failed to parse current weather from OpenWeather")?,
    );

    for (index, item) in hourly.iter().enumerate() {
        weather.push(to_weather(timezone, item).with_context(|| {
            format!("Failed to parse hourly weather entry {index} from OpenWeather")
        })?);
    }

    Ok(weather)
}

pub async fn get_weather(
    cache_mode: CacheMode,
    api_key: &ApiKey,
    latitude: f64,
    longitude: f64,
) -> Result<WeatherForecast> {
    let location = format!("{latitude:.1}_{longitude:.1}");
    let current_path = dated_cache_path(&format!("openweather_current_{location}"));
    let hourly_path = dated_cache_path(&format!("openweather_hourly_{location}"));

    let (current, hourly) = tokio::try_join!(
        async {
            try_cached_query_json::<CurrentResponse, _>(cache_mode, &current_path, || {
                query_location("current", api_key, latitude, longitude)
            })
            .await
            .with_context(|| {
                format!(
                    "Failed to get current weather from OpenWeather for {latitude}, {longitude}"
                )
            })
        },
        async {
            try_cached_query_json::<TimelineResponse, _>(cache_mode, &hourly_path, || {
                query_location("timeline/1h", api_key, latitude, longitude)
            })
            .await
            .with_context(|| {
                format!("Failed to get hourly weather from OpenWeather for {latitude}, {longitude}")
            })
        },
    )?;

    let timezone = Tz::from_str(&current.timezone).with_context(|| {
        format!(
            "Failed to parse timezone '{}' from OpenWeather API",
            current.timezone
        )
    })?;

    let mut current_items = current.data;
    if current_items.is_empty() {
        return Err(anyhow!("OpenWeather returned no current weather"));
    }
    let current_item = current_items.swap_remove(0);

    let weather = parse_weather(&current_item, &hourly.data, timezone)
        .with_context(|| "Failed to parse OpenWeather API response")?;

    // An alert that starts later is listed only on the hours it covers, not on current conditions.
    let mut alert_ids: Vec<String> = Vec::new();
    for id in current_item
        .alerts
        .iter()
        .chain(hourly.data.iter().flat_map(|item| item.alerts.iter()))
    {
        if !alert_ids.contains(id) {
            alert_ids.push(id.clone());
        }
    }

    let alerts = get_alerts(cache_mode, api_key, alert_ids).await;
    let alerts = filter_alerts(alerts, timezone);

    let mut weather = weather.into_iter();
    Ok(WeatherForecast {
        timezone,
        current: weather
            .next()
            .expect("parse_weather always yields current weather"),
        upcoming: weather.collect(),
        alerts,
    })
}

/// Fetches every alert concurrently, in the order OpenWeather listed them. An alert that cannot
/// be fetched within [`ALERT_TIMEOUT`] is logged and left out: the forecast is still worth
/// reading without it.
async fn get_alerts(cache_mode: CacheMode, api_key: &ApiKey, ids: Vec<String>) -> Vec<Alert> {
    let mut tasks = JoinSet::new();
    for (index, id) in ids.into_iter().enumerate() {
        let api_key = api_key.clone();
        tasks.spawn(async move {
            let alert = get_alert(cache_mode, &api_key, &id)
                .await
                .with_context(|| format!("Failed to get OpenWeather alert {id}"));
            (index, alert)
        });
    }

    let deadline = Instant::now() + ALERT_TIMEOUT;
    let mut alerts = Vec::with_capacity(tasks.len());
    loop {
        match timeout_at(deadline, tasks.join_next()).await {
            Ok(None) => break,
            Ok(Some(Ok((index, Ok(alert))))) => alerts.push((index, alert)),
            Ok(Some(Ok((_, Err(e))))) => warn!("{e:#}"),
            Ok(Some(Err(e))) => warn!("OpenWeather alert task failed: {e}"),
            Err(_) => {
                // Dropping the JoinSet aborts the fetches still in flight.
                warn!(
                    "Gave up on {} OpenWeather alert(s) after {ALERT_TIMEOUT:?}",
                    tasks.len()
                );
                break;
            }
        }
    }

    alerts.sort_by_key(|(index, _)| *index);
    alerts.into_iter().map(|(_, alert)| alert).collect()
}

async fn get_alert(cache_mode: CacheMode, api_key: &ApiKey, id: &str) -> Result<Alert> {
    let cache_path = dated_cache_path(&format!("openweather_alert_{}", cache_safe(id)));
    let url = format!("{BASE_URL}/alert/{}", path_escape(id));

    try_cached_query_json::<AlertResponse, _>(cache_mode, &cache_path, || async {
        query::http_get(&url, &[("appid", api_key.as_str())])
            .await
            .with_context(|| "Failed to make HTTP request to OpenWeather alert API")
    })
    .await?
    .into_alert()
}

async fn query_location(
    endpoint: &str,
    api_key: &ApiKey,
    latitude: f64,
    longitude: f64,
) -> Result<String> {
    let lat = latitude.to_string();
    let lon = longitude.to_string();
    query::http_get(
        &format!("{BASE_URL}/{endpoint}"),
        &[
            ("units", "imperial"),
            ("appid", api_key.as_str()),
            ("lat", &lat),
            ("lon", &lon),
        ],
    )
    .await
    .with_context(|| format!("Failed to make HTTP request to OpenWeather {endpoint} API"))
}

/// Alert IDs are opaque strings from the network (NWS ones contain `:` and `.`), so anything
/// outside a conservative set is percent-encoded before it becomes a path segment.
fn path_escape(segment: &str) -> String {
    segment
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b':' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn cache_safe(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

#[cfg(test)]
mod test {
    use super::*;

    const CURRENT_RESPONSE: &str = r#"{"lat":42.341,"lon":-71.052,"timezone":"America/New_York","timezone_offset":-18000,"data":[{"dt":1671203024,"sunrise":1671192428,"sunset":1671225160,"temp":42.53,"feels_like":32.11,"pressure":1012,"humidity":92,"dew_point":40.37,"uvi":0.1,"clouds":100,"visibility":4828,"wind_speed":28.77,"wind_deg":80,"wind_gust":35.68,"weather":[{"id":501,"main":"Rain","description":"moderate rain","icon":"10d"},{"id":701,"main":"Mist","description":"mist","icon":"50d"}],"rain":{"1h":3.33},"alerts":["8B46C632-DCA7-44D7-8BDF-02445621BAFF","29F58A35-BB91-4A73-9F46-9FC64BDF604F"]}]}"#;

    const HOURLY_RESPONSE: &str = r#"{"lat":42.341,"lon":-71.052,"timezone":"America/New_York","timezone_offset":-18000,"data":[{"dt":1671202800,"temp":42.53,"feels_like":34.07,"pressure":1012,"humidity":92,"dew_point":40.37,"uvi":0.1,"clouds":100,"visibility":7127,"wind_speed":18.86,"wind_deg":86,"wind_gust":31.61,"weather":[{"id":501,"main":"Rain","description":"moderate rain","icon":"10d"}],"pop":1,"rain":{"1h":2.05}},{"dt":1671206400,"temp":42.3,"feels_like":33.62,"pressure":1011,"humidity":93,"dew_point":40.42,"uvi":0.13,"clouds":100,"visibility":4159,"wind_speed":19.42,"wind_deg":89,"wind_gust":33.08,"weather":[{"id":804,"main":"Clouds","description":"overcast clouds","icon":"04d"}],"pop":1,"alerts":[]}],"next":"https://api.openweathermap.org/data/4.0/onecall/timeline/1h?lat=42.341&lon=-71.052&start=1671274800"}"#;

    const ALERT_RESPONSE: &str = r#"{"id":"2.49.0.0.250.0.FR.20260827100603.644023:FR615:a512b287066f8f19b5b02accccec835d","sender_name":"METEO-FRANCE","event":"","start":1787817940,"end":1787868000,"description":[{"language":"fr-FR","description":"Orages"},{"language":"en-GB","description":"Thunderstorms"}],"tags":["Thunderstorm"]}"#;

    #[test]
    fn test_deserialize() -> Result<()> {
        let current: CurrentResponse = serde_json::from_str(CURRENT_RESPONSE)?;
        let hourly: TimelineResponse = serde_json::from_str(HOURLY_RESPONSE)?;
        let timezone = Tz::from_str(&current.timezone)?;

        let weathers = parse_weather(&current.data[0], &hourly.data, timezone)?;

        assert_eq!(weathers.len(), 3);
        assert_eq!(weathers[0].summary, "Raining and Misty");
        assert_eq!(weathers[2].summary, "Cloudy");
        assert_eq!(current.data[0].alerts.len(), 2);
        Ok(())
    }

    #[test]
    fn test_normalize_weather_reads_naturally_after_a_temperature() {
        for (condition, expected) in [
            ("Clouds", "Cloudy"),
            ("Rain", "Raining"),
            ("rain", "Raining"),
            ("Drizzle", "Drizzling"),
            ("Snow", "Snowing"),
            ("Mist", "Misty"),
            ("Fog", "Foggy"),
            ("Haze", "Hazy"),
            ("Smoke", "Smoky"),
            ("Clear", "Clear"),
        ] {
            assert_eq!(normalize_weather(condition), expected);
        }
    }

    #[test]
    fn test_alert_prefers_english_description() -> Result<()> {
        let alert = serde_json::from_str::<AlertResponse>(ALERT_RESPONSE)?.into_alert()?;
        assert_eq!(alert.sender_name, "METEO-FRANCE");
        assert_eq!(alert.description.into_english(), "Thunderstorms");
        Ok(())
    }

    #[test]
    fn test_alert_wrapped_in_data_with_plain_description() -> Result<()> {
        let json = r#"{"data":[{"sender_name":"NWS Boston MA","event":"High Wind Watch","start":1787817940,"end":1787868000,"description":"Wind gusts up to 60 mph."}]}"#;
        let alert = serde_json::from_str::<AlertResponse>(json)?.into_alert()?;
        assert_eq!(alert.event, "High Wind Watch");
        assert_eq!(alert.description.into_english(), "Wind gusts up to 60 mph.");
        Ok(())
    }

    #[test]
    fn test_alert_description_without_english_uses_first() {
        let description = AlertDescription::Localized(vec![LocalizedText {
            language: "fr-FR".to_string(),
            description: "Orages".to_string(),
        }]);
        assert_eq!(description.into_english(), "Orages");
        assert_eq!(AlertDescription::Localized(vec![]).into_english(), "");
    }

    #[test]
    fn test_path_escape() {
        assert_eq!(
            path_escape("2.49.0:FR615:a512/b?c#d"),
            "2.49.0:FR615:a512%2Fb%3Fc%23d"
        );
    }
}
