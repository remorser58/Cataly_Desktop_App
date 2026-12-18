use super::Failure;
use cataly_protocol::{ProviderHold, TokenUsage};
use serde::Deserialize;
use serde_json::value::RawValue;

#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(rename = "role")]
    _role: Role,
    #[serde(default, borrow, deserialize_with = "present")]
    usage: Option<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Role {
    Assistant,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Usage {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    total_tokens: u64,
}

// Missing telemetry is not a zero-price assertion. An explicit cost must
// match the free local profile, even when token counters are unavailable.
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<&'de RawValue>, D::Error> {
    <&RawValue>::deserialize(d).map(Some)
}

pub(super) fn check_cost(raw: &RawValue) -> Result<(), ProviderHold> {
    use ProviderHold::{Payment, Unresolved};

    // RawValue has already validated JSON syntax. Check the significand
    // exactly, so even very small positive amounts cannot round to zero.
    fn zero(raw: &RawValue) -> Result<(), ProviderHold> {
        let value = raw.get();
        if !value.as_bytes()[0].is_ascii_digit() {
            return Err(Unresolved);
        }
        let significand = value.split(['e', 'E']).next().unwrap_or_default();
        if significand.bytes().any(|b| matches!(b, b'1'..=b'9')) {
            return Err(Payment);
        }
        Ok(())
    }

    if !raw.get().starts_with('{') {
        return zero(raw);
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Cost<'a> {
        #[serde(borrow)]
        total: &'a RawValue,
        #[serde(default, borrow, deserialize_with = "present")]
        input: Option<&'a RawValue>,
        #[serde(default, borrow, deserialize_with = "present")]
        output: Option<&'a RawValue>,
        #[serde(default, borrow, deserialize_with = "present")]
        cache_read: Option<&'a RawValue>,
        #[serde(default, borrow, deserialize_with = "present")]
        cache_write: Option<&'a RawValue>,
    }
    let cost: Cost = serde_json::from_str(raw.get()).map_err(|_| Unresolved)?;
    zero(cost.total)?;
    for value in [cost.input, cost.output, cost.cache_read, cost.cache_write]
        .into_iter()
        .flatten()
    {
        zero(value)?;
    }
    Ok(())
}

pub(super) fn parse(raw: &RawValue) -> Result<Option<TokenUsage>, Failure> {
    #[derive(Deserialize)]
    struct Meter<'a> {
        #[serde(default, borrow, deserialize_with = "present")]
        cost: Option<&'a RawValue>,
    }
    let unresolved = || Failure::ProviderHold(ProviderHold::Unresolved);
    let envelope: Envelope = serde_json::from_str(raw.get()).map_err(|_| unresolved())?;
    let Some(usage) = envelope.usage else {
        return Ok(None);
    };
    let raw = usage.get();
    if !raw.starts_with('{') {
        return Err(unresolved());
    }
    let meter: Meter = serde_json::from_str(raw).map_err(|_| unresolved())?;
    if let Some(cost) = meter.cost {
        check_cost(cost).map_err(Failure::ProviderHold)?;
    }
    Ok(counters(raw))
}

fn counters(raw: &str) -> Option<TokenUsage> {
    let Usage {
        input,
        output,
        cache_read,
        cache_write,
        total_tokens,
    } = serde_json::from_str(raw).ok()?;
    let tokens = TokenUsage {
        input,
        output,
        cache_read,
        cache_write,
    };
    (total_tokens != 0 && tokens.total()? == total_tokens).then_some(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(json: &str) -> Result<Option<TokenUsage>, Failure> {
        parse(serde_json::from_str(json).unwrap())
    }

    #[test]
    fn accepts_explicit_zero_and_ignores_extras() {
        let json = r#"{"role":"assistant","content":[],"usage":{"input":0,"output":2,"cacheRead":3,"cacheWrite":4,"totalTokens":9,"cost":{"total":0.0}}}"#;
        assert_eq!(
            read(json).unwrap(),
            Some(TokenUsage {
                input: 0,
                output: 2,
                cache_read: 3,
                cache_write: 4
            })
        );
    }

    #[test]
    fn rejects_invalid_counters() {
        for usage in [
            r#"{"input":1,"output":0,"cacheRead":0,"totalTokens":1}"#,
            r#"{"input":"1","output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":1}"#,
            r#"{"input":1,"input":1,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":1}"#,
            r#"{"input":18446744073709551616,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":1}"#,
            r#"{"input":18446744073709551615,"output":1,"cacheRead":0,"cacheWrite":0,"totalTokens":1}"#,
            r#"{"input":1,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":2}"#,
            r#"{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0}"#,
        ] {
            assert_eq!(
                read(&format!(r#"{{"role":"assistant","usage":{usage}}}"#)).unwrap(),
                None
            );
        }
    }

    #[test]
    fn rejects_invalid_envelopes() {
        let usage = r#"{"input":1,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":1}"#;
        assert_eq!(read(r#"{"role":"assistant"}"#), Ok(None));
        for invalid in [
            format!(r#"{{"role":"user","usage":{usage}}}"#),
            format!(r#"{{"role":"assistant","usage":{usage},"usage":{usage}}}"#),
            r#"{"role":"assistant","usage":[1,0,0,0,1]}"#.into(),
            r#"{"role":"assistant","usage":{"cost":1,"cost":0}}"#.into(),
        ] {
            assert_eq!(
                read(&invalid),
                Err(Failure::ProviderHold(ProviderHold::Unresolved))
            );
        }
    }

    #[test]
    fn charge_is_never_hidden_by_missing_counters_or_zero_total() {
        let cost = |value: &str| {
            read(&format!(
                r#"{{"role":"assistant","usage":{{"cost":{value}}}}}"#
            ))
        };
        for value in [
            "0.001",
            "1e-500",
            r#"{"total":1}"#,
            r#"{"total":0,"cacheWrite":1}"#,
        ] {
            assert_eq!(
                cost(value),
                Err(Failure::ProviderHold(ProviderHold::Payment))
            );
        }
        for value in ["null", "[]", r#""0""#, r#"{"total":1,"total":0}"#] {
            assert_eq!(
                cost(value),
                Err(Failure::ProviderHold(ProviderHold::Unresolved))
            );
        }
        assert_eq!(cost("0e+10"), Ok(None));
    }
}
