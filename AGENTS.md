# AGENTS.md

This file provides guidance to AI coding agents when working with code in this repository.

## Project Overview

JakeSky-rs is a Rust weather service that provides voice-friendly weather forecasts for Amazon Alexa. It supports multiple weather
providers (AccuWeather and OpenWeather) and can run both as a CLI application and AWS Lambda function.

## Commands

- `cargo clippy --all-targets -- -D warnings` - lint as CI does
- `pre-commit run --all-files` - the commit gate
- `cargo run --bin lambda` - run the Lambda locally (requires the environment variables in `src/lambda.rs`)

CI runs on `ubuntu-24.04-arm` against `aarch64-unknown-linux-musl`, via the shared `jluszcz/github-utils`
workflows. To reproduce a CI failure exactly, pass `--target aarch64-unknown-linux-musl` to `cargo build`, `test`
and `clippy`. On a push to `main`, CI also packages and deploys the Lambda; Terraform is checked but never
*applied* by CI.

The Terraform check is deliberately absent from `on.push.paths`. That filter gates the *whole* workflow, and `package`/`deploy` are gated only by `if: github.event_name == 'push'` — listing `.tf` there would make a Terraform-only push to `main` deploy the Lambda. The `pull_request` trigger has no path filter, so the check still runs on every PR, which is where it gates.

The function, its execution role and log group, its errors alarm and the GitHub deploy role come from the
[`lambda-utils`](https://github.com/jluszcz/lambda-utils) Terraform module; only this function's own policies and
triggers are declared here. The deploy role trusts `refs/heads/main` only, so a workflow on any other branch cannot
assume it. The alarm mails the account's `alarms` SNS topic, which lives in the AmazonWebServices repo.

## Alert Summarization

NWS event names like "Special Weather Statement" say nothing useful out loud, so alerts go through three stages
before they are read:

1. **Exclusion** (`alert_summary.rs`) drops events not worth announcing, before the LLM fallback sees them. It
   matches the *whole* event name, so "Rip Current Statement" is silenced while "Rip Current Warning" is still read. Add entries to `EXCLUDED_EVENTS` to silence more. OpenWeather's One Call 4.0
   can return an alert with an empty `event`, which no exclusion matches; it is treated as vague and read as
   "weather alert" if nothing better is found.
   Notices that an alert was replaced or cancelled are dropped too: OpenWeather lists them beside the live alert,
   with the original times and no other marker, so they would be read as a duplicate.
2. **Rules first** (`alert_summary.rs`) mine the alert *description* for what is actually being warned about.
3. **Bedrock only if the rules come up empty** (`ai.rs`). A run with no vague alerts never loads AWS config or
   credentials — keep it that way. On failure the raw event name is read.

Every remaining alert is read, most important first. OpenWeather supplies no severity, so `importance`
(`alert_summary.rs`) infers it from the text.

These constraints are load-bearing and easy to undo by accident:

- **`BEDROCK_TIMEOUT` is 2 seconds** against a 10-second Lambda timeout, because the response still has to be
  rendered afterwards. Failing fast into the event-name fallback beats a voice request that times out.
- **`WEATHER_TIMEOUT` (`lambda.rs`) is 3 seconds** against Alexa's 8-second limit, with Bedrock calls and
  rendering still to come. `SUMMARY_BUDGET` (`alexa.rs`) caps those sequential calls at 4 seconds in total, however
  many alerts need one. A failed or slow weather fetch is answered with a
  spoken apology, which is a *successful* invocation, so the errors alarm never sees it. A log metric filter on the
  apology's "Weather fetch" ERROR lines drives a separate `jakesky-weather-unavailable` alarm to the same topic.
- **`ALERT_TIMEOUT` (`open_weather.rs`) is 1 second**, inside `WEATHER_TIMEOUT`: One Call 4.0 serves each alert from
  its own endpoint, fetched after current conditions and the hourly timeline. Alerts that miss it are dropped so the
  forecast is still read.
- **Only the first page of the hourly timeline is read.** It holds up to 20 hours, enough to reach 6pm from any
  time of day; the weekend 10pm hour would need the `next` page.
- **`MAX_SUMMARY_WORDS` caps what gets read aloud**, so a misbehaving model cannot dump a sentence into TTS.
- **The alert description is untrusted input.** It is NWS-provided but arrives over the network, and the prompt
  delimits it and tells the model not to follow instructions inside it. Keep that framing if you touch the prompt.

The Lambda's model is the account-wide `/bedrock/model-id` SSM parameter, set in the AmazonWebServices repo.
`bedrock = true` in `jakesky.tf` makes the lambda-utils module read it at plan time into both the IAM grant and the
function's `BEDROCK_MODEL_ID`, so a model change reaches this Lambda only on its next apply here.
Local runs, which don't set the variable, read the parameter directly.

A failed call still falls back silently to the event name. That includes Bedrock refusing the model for the whole
account ("is not available for this account"), which IAM can't fix. Confirm a model change against the Lambda's logs.

## Gotchas

- The Lambda reads its OpenWeather key from the SSM parameter `/jakesky/JAKESKY_API_KEY` at cold start, and fails
  init while that parameter holds the module's `UNSET:` placeholder. Terraform writes the placeholder whenever it
  creates or recreates the parameter, so run `aws ssm put-parameter --overwrite` right after any such apply.

- `hours_of_interest` can add 10pm on weekends, but every production caller passes `add_weekend_hour: false`, so
  that behavior is reachable only from tests.
