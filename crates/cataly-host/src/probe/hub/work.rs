use cataly_protocol::{Fault, WorkSummary};
use serde::{
    Deserialize, Deserializer,
    de::{self, SeqAccess, Visitor},
};
use serde_json::value::RawValue;
use std::{borrow::Cow, collections::HashSet, fmt};

#[derive(Deserialize)]
struct Row<'a> {
    #[serde(borrow)]
    key: Cow<'a, str>,
    state: &'a str,
    live: Option<bool>,
    approvals: Option<u32>,
    dialogs: Option<Dialogs>,
    #[serde(default, deserialize_with = "doubt")]
    delivery_doubt: Option<bool>,
    #[serde(default, deserialize_with = "error")]
    report_error: bool,
    #[serde(default, deserialize_with = "error")]
    queue_error: bool,
}

// Missing delivery metadata on a healthy lane is not evidence of no doubt.
fn doubt<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    super::present(d).map(Some)
}
fn error<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    if !super::present(d)? {
        return Err(de::Error::custom("expected error text"));
    }
    Ok(true)
}

/// Array of objects, counted only.
struct Dialogs(usize);

impl<'de> Deserialize<'de> for Dialogs {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = usize;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("array of objects")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<usize, A::Error> {
                let mut n = 0;
                while let Some(dialog) = a.next_element::<&RawValue>()? {
                    if n == 1024 || !dialog.get().starts_with('{') {
                        return Err(de::Error::custom("invalid dialog"));
                    }
                    n += 1;
                }
                Ok(n)
            }
        }
        d.deserialize_seq(V).map(Dialogs)
    }
}

pub(super) fn parse(bytes: &[u8]) -> Result<WorkSummary, Fault> {
    let rows = super::rows(bytes)?;
    let mut seen = HashSet::with_capacity(rows.len());
    let mut s = WorkSummary::default();
    for row in rows {
        let body: Row = serde_json::from_str(row.get()).map_err(|_| Fault::Protocol)?;
        if !super::key(&body.key) || !seen.insert(body.key) {
            return Err(Fault::Protocol);
        }
        s.total += 1;
        match body.state {
            "starting" => s.starting += 1,
            "running" => s.running += 1,
            "held" => s.held += 1,
            "claimed" => s.claimed += 1,
            "rejected" => s.rejected += 1,
            "closing" => s.closing += 1,
            "closed" => s.closed += 1,
            "damaged" => {
                s.damaged += 1;
                continue;
            }
            _ => return Err(Fault::Protocol),
        }
        let approvals = body.approvals.ok_or(Fault::Protocol)?;
        if approvals as usize != body.dialogs.ok_or(Fault::Protocol)?.0 {
            return Err(Fault::Protocol);
        }
        s.live += u32::from(body.live.ok_or(Fault::Protocol)?);
        s.approvals += approvals;
        s.delivery_doubts += u32::from(body.delivery_doubt.ok_or(Fault::Protocol)?);
        s.report_errors += u32::from(body.report_error);
        s.queue_errors += u32::from(body.queue_error);
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(json: &str) -> WorkSummary {
        match parse(json.as_bytes()) {
            Ok(s) => s,
            Err(_) => panic!("rejected: {json}"),
        }
    }

    #[test]
    fn valid() {
        let s = ok(r#"[
            {"key":"a","state":"running","live":true,"approvals":2,"dialogs":[{},{"x":[1]}],
             "delivery_doubt":"d","report_error":"r","secret":"private"},
            {"key":"b","state":"held","live":false,"approvals":0,"dialogs":[],
             "delivery_doubt":null,"queue_error":"q"},
            {"key":"c","state":"damaged"}
        ]"#);
        assert_eq!(
            s,
            WorkSummary {
                total: 3,
                running: 1,
                held: 1,
                damaged: 1,
                live: 1,
                approvals: 2,
                delivery_doubts: 1,
                report_errors: 1,
                queue_errors: 1,
                ..Default::default()
            }
        );
    }

    #[test]
    fn invalid() {
        for json in [
            r#"[{"key":"a","state":"damaged"},{"key":"\u0061","state":"damaged"}]"#,
            r#"[{"key":"","state":"damaged"}]"#,
            r#"[{"key":1,"state":"damaged"}]"#,
            r#"[{"state":"damaged"}]"#,
            r#"[{"key":"a"}]"#,
            r#"[{"key":"a","state":"Damaged"}]"#,
            r#"[{"key":"a","state":"paused"}]"#,
            r#"[{"key":"a","state":{"damaged":null}}]"#,
            r#"[{"key":"a","state":"damaged","state":"damaged"}]"#,
            r#"[{"key":"a","state":"damaged","live":1,"live":1}]"#,
            r#"[{"key":"a","state":"held","live":false,"approvals":0,"dialogs":[]}]"#,
            r#"[{"key":"a","state":"held","approvals":0,"dialogs":[],"delivery_doubt":null}]"#,
            r#"[{"key":"a","state":"held","live":false,"approvals":1,"dialogs":[],"delivery_doubt":null}]"#,
            r#"[{"key":"a","state":"held","live":false,"approvals":1,"dialogs":[1],"delivery_doubt":null}]"#,
            r#"[{"key":"a","state":"held","live":false,"approvals":0,"dialogs":{},"delivery_doubt":null}]"#,
            r#"[{"key":"a","state":"held","live":false,"live":false,"approvals":0,"dialogs":[],"delivery_doubt":null}]"#,
            r#"[{"key":"a","state":"held","live":false,"approvals":0,"dialogs":[],"delivery_doubt":1}]"#,
            r#"[{"key":"a","state":"held","live":false,"approvals":0,"dialogs":[],"delivery_doubt":null,"report_error":null}]"#,
            r#"[{"key":"a","state":"held","live":false,"approvals":0,"dialogs":[],"delivery_doubt":null,"queue_error":"x","queue_error":"y"}]"#,
        ] {
            assert!(
                matches!(parse(json.as_bytes()), Err(Fault::Protocol)),
                "{json}"
            );
        }
    }
}
