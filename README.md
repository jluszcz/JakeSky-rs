# JakeSky-rs

Returns the current weather, as well as a forecast for 8am, 12pm, and 6pm for the current date. Only upcoming forecast times are included (e.g. if it's already past noon, the 8am and 12pm entries are omitted).

## Status

[![Status Badge](https://github.com/jluszcz/JakeSky-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/jluszcz/JakeSky-rs/actions/workflows/ci.yml)

## Supported Weather Providers

- [AccuWeather](https://www.accuweather.com)
- [OpenWeather](https://openweathermap.org)

## Usage

### CLI

```sh
cargo run --bin main -- \
  --latitude <lat> \
  --longitude <lon> \
  --api-key <key> \
  --provider <accuweather|openweather>
```

Options can also be provided via environment variables:

| Flag | Environment Variable | Default |
|---|---|---|
| `--api-key` | `JAKESKY_API_KEY` | *(required)* |
| `--latitude` | `JAKESKY_LATITUDE` | *(required)* |
| `--longitude` | `JAKESKY_LONGITUDE` | *(required)* |
| `--provider` | — | `openweather` |

### AWS Lambda

The Lambda function uses OpenWeather and reads configuration from the following environment variables:

- `JAKESKY_API_KEY_PARAMETER`: the SSM SecureString parameter holding the API key, read once per container
- `JAKESKY_LATITUDE`
- `JAKESKY_LONGITUDE`

It answers `{"smoke-test": true}` with an empty response, which the deploy workflow uses to check that a new build starts.

#### Building for Lambda

```sh
cargo build --target aarch64-unknown-linux-musl
```
