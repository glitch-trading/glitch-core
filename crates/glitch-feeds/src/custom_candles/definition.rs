use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use super::{Connector, RestSettings};
use crate::{Result, coverage::date, user_feeds::valid_identity};

const REST: &str = "rest_candles";
const REST_INTERVALS: &[i64] = &[60, 1440];
const REST_EARLIEST: &str = "2009-01-03";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RestDefinition {
    id: String,
    connector: String,
    instrument: String,
    interval_minutes: i64,
    start: String,
    endpoint: String,
    auth_ref: Option<String>,
    rest_settings: RestSettings,
}

impl Connector for RestDefinition {
    fn schema() -> Value {
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "title": "REST candle feed definition",
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "connector", "instrument", "interval_minutes", "start", "endpoint", "rest_settings"],
            "properties": {
                "id": {"type": "string", "pattern": "^user-[a-z0-9-]{1,75}$"},
                "connector": {"const": REST},
                "instrument": {"type": "string", "pattern": "^[A-Z0-9]{1,16}[-/][A-Z0-9]{1,16}$"},
                "interval_minutes": {"type": "integer", "enum": REST_INTERVALS},
                "start": {
                    "type": "string", "format": "date",
                    "description": format!("First UTC date to request. Earliest supported date is {REST_EARLIEST}.")
                },
                "endpoint": {
                    "type": "string", "format": "uri", "pattern": "^https://", "maxLength": 2048,
                    "description": "Use a public DNS name over HTTPS on port 443. User information, query strings and fragments are forbidden."
                },
                "auth_ref": {
                    "type": ["string", "null"], "pattern": "^GLITCH_[A-Z][A-Z0-9_]*$", "maxLength": 64,
                    "description": "Optional operator binding name for the authorized preview. Public collection requires this field to be absent or null."
                },
                "rest_settings": RestSettings::schema()
            },
            "examples": [{
                "id": "user-example", "connector": REST, "instrument": "BTC-USD",
                "interval_minutes": 60, "start": "2024-01-01",
                "endpoint": "https://example.net", "rest_settings": RestSettings::default()
            }]
        })
    }

    fn sample(&self, fetch: impl FnOnce(&Url, Option<&str>) -> Result<Vec<u8>>) -> Result<Value> {
        if !self.valid() {
            return Err("expected valid REST connector parameters".into());
        }
        self.rest_settings.public_sample(
            &self.endpoint,
            &self.instrument,
            self.interval_minutes,
            date(&self.start)?,
            |url| fetch(url, self.auth_ref.as_deref()),
        )
    }
}

impl RestDefinition {
    pub fn public_window(
        &self,
        candles: usize,
        fetch: impl FnMut(&Url) -> Result<Vec<u8>>,
    ) -> Result<Value> {
        if !self.valid() {
            return Err("expected valid REST connector parameters".into());
        }
        if self.auth_ref.is_some() {
            return Err("public mode refuses auth references".into());
        }
        self.rest_settings.public_window(
            &self.endpoint,
            &self.instrument,
            self.interval_minutes,
            date(&self.start)?,
            candles,
            fetch,
        )
    }

    fn valid(&self) -> bool {
        self.connector == REST
            && valid_identity(&self.id, &self.start)
            && valid_endpoint(&self.endpoint)
            && self.rest_settings.valid(&self.endpoint)
            && self.auth_ref.as_deref().is_none_or(valid_auth_ref)
            && valid_pair(&self.instrument)
            && REST_INTERVALS.contains(&self.interval_minutes)
            && self.start.as_str() >= REST_EARLIEST
    }
}

fn valid_pair(symbol: &str) -> bool {
    symbol.split_once(['-', '/']).is_some_and(|(base, quote)| {
        [base, quote].into_iter().all(|asset| {
            (1..=16).contains(&asset.len())
                && asset
                    .bytes()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        })
    })
}

pub(crate) fn valid_endpoint(value: &str) -> bool {
    let Some(address) = value.strip_prefix("https://") else {
        return false;
    };
    let authority = address.split('/').next().unwrap_or_default();
    !authority.is_empty()
        && !authority.contains('@')
        && value.len() <= 2048
        && value
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b'\\')
        && Url::parse(value).is_ok_and(|url| {
            let Some(url::Host::Domain(host)) = url.host() else {
                return false;
            };
            url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.port().is_none()
                && host.len() <= 253
                && host.split('.').all(|label| {
                    !label.is_empty()
                        && label.len() <= 63
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
                })
                && host.rsplit_once('.').is_some_and(|(_, suffix)| {
                    !matches!(
                        suffix,
                        "localhost" | "local" | "internal" | "home" | "lan" | "onion" | "arpa"
                    )
                })
        })
}

fn valid_auth_ref(value: &str) -> bool {
    let Some(name) = value.strip_prefix("GLITCH_") else {
        return false;
    };
    let mut bytes = name.bytes();
    value.len() <= 64
        && bytes.next().is_some_and(|c| c.is_ascii_uppercase())
        && bytes.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
}

#[cfg(test)]
mod public_sample_tests {
    use super::*;

    #[test]
    fn rest_sample_rejects_unsafe_endpoints_and_invalid_auth_references() -> Result<()> {
        let mut input: RestDefinition = serde_json::from_value(json!({
            "id": "user-eth-hourly",
            "connector": "rest_candles",
            "instrument": "ETH/USD",
            "interval_minutes": 60,
            "start": "2025-01-01",
            "endpoint": "https://provider.example",
            "auth_ref": "GLITCH_FEED_AUTH",
            "rest_settings": {
                "path_template": "/candles/{symbol}?interval={interval}&from={start_ms}&to={end_ms}",
                "rows": "", "time": "/0", "open": "/1", "high": "/2", "low": "/3",
                "close": "/4", "volume": "/5", "pagination": "none"
            }
        }))?;
        let reject = |input: &RestDefinition, expected: &str| {
            let result = input.sample(|_, _| Err("unexpected transport call".into()));
            assert!(matches!(result, Err(error) if error.to_string() == expected));
        };
        let invalid = "expected valid REST connector parameters";
        input.auth_ref = Some("ABCDEF0123456789".into());
        reject(&input, invalid);
        input.auth_ref = None;
        input.endpoint = "https://127.0.0.1".into();
        reject(&input, invalid);
        Ok(())
    }
}
