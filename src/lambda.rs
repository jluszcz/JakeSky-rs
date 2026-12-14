#![recursion_limit = "256"]

use anyhow::{Context, Result};
use jakesky::ai::{self, BedrockSummarizer};
use jakesky::weather::{ApiKey, WeatherProvider, WeatherReport};
use jakesky::{APP_NAME, alexa};
use jluszcz_rust_utils::cache::CacheMode;
use jluszcz_rust_utils::{lambda, ssm, tls};
use lambda_runtime::LambdaEvent;
use log::error;
use serde_json::{Value, json};
use std::env;
use std::future::Future;
use std::time::Duration;
use tokio::sync::OnceCell;

/// Budget for the weather API, retries included. Alexa gives a skill 8 seconds
/// to answer, and up to two sequential Bedrock calls (2s each, see `ai.rs`) and
/// rendering still follow — past this, a spoken apology beats Alexa's generic
/// "problem with the skill".
const WEATHER_TIMEOUT: Duration = Duration::from_secs(3);

const WEATHER_UNAVAILABLE: &str = "Sorry, I couldn't get the weather right now.";

/// Read once per container rather than per invocation.
struct State {
    api_key: ApiKey,
    latitude: f64,
    longitude: f64,
    /// Built on first need: a run with no vague alerts never loads AWS config.
    summarizer: OnceCell<BedrockSummarizer>,
}

impl State {
    async fn from_env() -> Result<Self> {
        Ok(Self {
            api_key: ApiKey::new(ssm::secret("JAKESKY_API_KEY").await?)
                .context("JAKESKY_API_KEY is invalid")?,
            latitude: env::var("JAKESKY_LATITUDE")?.parse()?,
            longitude: env::var("JAKESKY_LONGITUDE")?.parse()?,
            summarizer: OnceCell::new(),
        })
    }
}

#[tokio::main]
async fn main() -> Result<(), lambda_runtime::Error> {
    // `lambda::run` would install it too, but the SSM read below is HTTPS and comes first.
    tls::install_default_provider();
    let state = State::from_env().await?;

    lambda::run(APP_NAME, module_path!(), false, |event| {
        function(&state, event)
    })
    .await
}

/// The deploy workflow's post-deploy probe (`smoke-test-payload` in ci.yml).
/// Getting this far proves the binary starts and its configuration loads;
/// answering it must not touch the weather API or Bedrock.
fn is_smoke_test(event: &Value) -> bool {
    event.get("smoke-test").and_then(Value::as_bool) == Some(true)
}

/// `fetch`'s report, or the spoken apology if it fails or overruns `timeout`.
///
/// The apology is a successful response — the person who asked has already
/// heard about it, which is the point of answering at all — so the errors alarm
/// never sees it. `jakesky.tf` alarms on these log lines instead: keep their
/// "Weather fetch" prefix and ERROR level.
async fn report_or_apology(
    timeout: Duration,
    fetch: impl Future<Output = Result<WeatherReport>>,
) -> Result<WeatherReport, Value> {
    match tokio::time::timeout(timeout, fetch).await {
        Ok(Ok(report)) => Ok(report),
        Ok(Err(e)) => {
            error!("Weather fetch failed: {e:#}");
            Err(alexa::speech(WEATHER_UNAVAILABLE))
        }
        Err(_) => {
            error!("Weather fetch timed out after {timeout:?}");
            Err(alexa::speech(WEATHER_UNAVAILABLE))
        }
    }
}

async fn function(
    state: &State,
    event: LambdaEvent<Value>,
) -> Result<Value, lambda_runtime::Error> {
    if is_smoke_test(&event.payload) {
        return Ok(json!({}));
    }

    let fetch = WeatherProvider::OpenWeather.get_weather(
        CacheMode::Disabled,
        &state.api_key,
        state.latitude,
        state.longitude,
    );

    let report = match report_or_apology(WEATHER_TIMEOUT, fetch).await {
        Ok(report) => report,
        Err(apology) => return Ok(apology),
    };

    let summarizer = ai::cached_summarizer_for(&state.summarizer, &report.alerts).await;

    Ok(alexa::forecast(report.weather, report.alerts, summarizer).await?)
}

#[cfg(test)]
mod test {
    use super::*;
    use anyhow::anyhow;

    fn empty_report() -> WeatherReport {
        WeatherReport {
            weather: Vec::new(),
            alerts: Vec::new(),
        }
    }

    fn spoken(response: &Value) -> &str {
        response["response"]["outputSpeech"]["text"]
            .as_str()
            .expect("speech text")
    }

    #[test]
    fn smoke_test_event_is_recognized() {
        assert!(is_smoke_test(&json!({ "smoke-test": true })));
    }

    #[test]
    fn alexa_requests_are_not_smoke_tests() {
        assert!(!is_smoke_test(&json!({ "version": "1.0", "request": {} })));
        assert!(!is_smoke_test(&json!({ "smoke-test": "true" })));
    }

    #[tokio::test]
    async fn report_or_apology_passes_a_report_through() {
        let result = report_or_apology(Duration::from_secs(5), async { Ok(empty_report()) }).await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn report_or_apology_apologizes_for_a_failed_fetch() {
        let result =
            report_or_apology(Duration::from_secs(5), async { Err(anyhow!("HTTP 503")) }).await;

        assert_eq!(
            spoken(&result.expect_err("should apologize")),
            WEATHER_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn report_or_apology_apologizes_for_a_slow_fetch() {
        let result = report_or_apology(Duration::from_millis(10), async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(empty_report())
        })
        .await;

        assert_eq!(
            spoken(&result.expect_err("should apologize")),
            WEATHER_UNAVAILABLE
        );
    }
}
