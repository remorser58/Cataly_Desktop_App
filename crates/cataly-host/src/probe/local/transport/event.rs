use std::{borrow::Cow, collections::HashSet};

use serde::{Deserialize, de};
use serde_json::value::RawValue;

use super::super::usage;
use super::{Failure, ProviderHold, status_reason};

pub(super) fn error(data: &str, named_error: bool) -> Result<Option<ProviderHold>, Failure> {
    let signal: Signal = serde_json::from_str(data).map_err(|_| Failure::Protocol)?;
    Ok((signal.explicit || named_error)
        .then_some(signal.reason.unwrap_or(ProviderHold::Unresolved)))
}

#[derive(Default)]
struct Signal {
    explicit: bool,
    reason: Option<ProviderHold>,
}

impl<'de> Deserialize<'de> for Signal {
    fn deserialize<D: de::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_map(Inspect::Envelope)
    }
}

// Validate the entire document, but only interpret direct control fields.
// Messages, choices, tool arguments and other nested data stay opaque.
#[derive(Clone, Copy)]
enum Inspect {
    Envelope,
    Error,
    Usage,
    Kind,
    Code,
    Ignore,
}

impl Inspect {
    fn signal(self, reason: Option<ProviderHold>) -> Signal {
        Signal {
            explicit: matches!(self, Self::Error),
            reason: match self {
                Self::Error | Self::Kind | Self::Code => reason,
                _ => None,
            },
        }
    }
}

impl<'de> de::DeserializeSeed<'de> for Inspect {
    type Value = Signal;

    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<Signal, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> de::Visitor<'de> for Inspect {
    type Value = Signal;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON object with unique keys")
    }

    fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Signal, A::Error> {
        #[derive(Deserialize)]
        struct Key<'a>(#[serde(borrow)] Cow<'a, str>);

        // Most token events have a small envelope plus even smaller nested
        // objects. Borrow their keys inline; only wide objects need a table.
        let mut keys = [const { Cow::Borrowed("") }; 8];
        let mut used = 0;
        let mut extra = HashSet::new();
        let mut signal = self.signal(None);
        while let Some(Key(key)) = map.next_key()? {
            if used + extra.len() == 256 {
                return Err(de::Error::custom("too many object fields"));
            }
            if keys[..used].contains(&key) {
                return Err(de::Error::custom("duplicate object field"));
            }
            let field = match (self, key.as_ref()) {
                (Self::Envelope, "error") => map.next_value_seed(Self::Error)?,
                (Self::Envelope, "usage") => map.next_value_seed(Self::Usage)?,
                (Self::Envelope, "type") => map.next_value_seed(Self::Kind)?,
                (Self::Error, "type")
                | (Self::Envelope | Self::Error, "code" | "status" | "status_code") => {
                    map.next_value_seed(Self::Code)?
                }
                (Self::Usage, "cost") => {
                    let reason = usage::check_cost(map.next_value::<&RawValue>()?).err();
                    Signal {
                        explicit: reason.is_some(),
                        reason,
                    }
                }
                _ => map.next_value_seed(Self::Ignore)?,
            };
            if used < keys.len() {
                keys[used] = key;
                used += 1;
            } else if !extra.insert(key) {
                return Err(de::Error::custom("duplicate object field"));
            }
            signal.explicit |= field.explicit;
            if let Some(hint) = field.reason {
                signal.reason = Some(match signal.reason {
                    Some(prior) if prior != hint => ProviderHold::Unresolved,
                    _ => hint,
                });
            }
        }
        Ok(signal)
    }

    fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Signal, A::Error> {
        while seq.next_element_seed(Self::Ignore)?.is_some() {}
        Ok(self.signal(None))
    }

    fn visit_str<E>(self, code: &str) -> Result<Signal, E> {
        if matches!(self, Self::Kind) && code == "error" {
            return Ok(Self::Error.signal(None));
        }
        if !matches!(self, Self::Error | Self::Kind | Self::Code) {
            return Ok(Signal::default());
        }
        Ok(self.signal(match code {
            "invalid_api_key"
            | "authentication_error"
            | "permission_denied"
            | "permission_error"
            | "unauthorized"
            | "forbidden" => Some(ProviderHold::Authentication),
            "billing_hard_limit_reached" | "payment_required" => Some(ProviderHold::Payment),
            "rate_limit" | "rate_limit_exceeded" | "rate_limit_error" | "insufficient_quota" => {
                Some(ProviderHold::RateLimit)
            }
            _ if code.len() == 3 => code.parse().ok().and_then(status_reason),
            _ => None,
        }))
    }

    fn visit_u64<E>(self, code: u64) -> Result<Signal, E> {
        Ok(self.signal(u16::try_from(code).ok().and_then(status_reason)))
    }

    fn visit_unit<E>(self) -> Result<Signal, E> {
        Ok(Signal::default())
    }

    fn visit_i64<E>(self, _: i64) -> Result<Signal, E> {
        Ok(self.signal(None))
    }

    fn visit_f64<E>(self, _: f64) -> Result<Signal, E> {
        Ok(self.signal(None))
    }

    fn visit_bool<E>(self, _: bool) -> Result<Signal, E> {
        Ok(self.signal(None))
    }
}
