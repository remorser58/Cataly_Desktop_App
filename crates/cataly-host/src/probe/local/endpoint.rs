use cataly_protocol::Fault;
use serde_json::json;

pub(super) const MAX_TOKENS: u32 = 4096;

pub(super) struct Endpoint {
    pub(super) port: u16,
    pub(super) model: String,
    pub(super) hold: super::transport::Hold,
}

impl Endpoint {
    pub(super) fn new(port: &str, model: &str) -> Result<Self, Fault> {
        if !(4..=5).contains(&port.len())
            || port.starts_with('0')
            || !port.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err(Fault::InvalidPath);
        }

        let port = port.parse::<u16>().map_err(|_| Fault::InvalidPath)?;
        if !cataly_protocol::valid_provider_endpoint(port, model) {
            return Err(Fault::InvalidPath);
        }

        Ok(Self {
            port,
            model: model.to_owned(),
            hold: super::transport::Hold::default(),
        })
    }

    pub(super) fn profile(&self, relay_port: u16, nonce: &str, draft: bool) -> (Vec<u8>, String) {
        let base_url = format!("http://127.0.0.1:{relay_port}/{nonce}/v1");
        // Only this model speaks chat completions. Declaring the API on
        // the provider makes OMP fingerprint the relay with seven GETs.
        let profile = serde_json::to_vec(&json!({
            "providers": {
                "cataly-local": {
                    "auth": "none",
                    "baseUrl": base_url,
                    "models": [{
                        "api": "openai-completions",
                        "id": self.model,
                        "name": "Local",
                        "reasoning": false,
                        "supportsTools": draft,
                        "input": ["text"],
                        "contextWindow": 32768,
                        "maxTokens": MAX_TOKENS
                    }]
                }
            }
        }))
        .expect("local endpoint profile serializes to JSON");
        (profile, base_url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_ports() {
        for port in [
            "",
            "1023",
            "65536",
            "01024",
            "+1024",
            " 1024",
            "１２３４",
            "1024/v1",
            "1024@remote.example",
            "1024\r\nHost: remote.example",
            "http://127.0.0.1:1024",
        ] {
            assert!(matches!(
                Endpoint::new(port, "Local-1"),
                Err(Fault::InvalidPath)
            ));
        }
    }

    #[test]
    fn rejects_invalid_models() {
        let too_long = "a".repeat(97);
        for model in [
            "",
            &too_long,
            "-model",
            "a..b",
            "a/b",
            r"a\b",
            "a%2Fb",
            "https://remote.example/model",
            "user:password@remote.example",
            "a\r\nAuthorization: Bearer token",
            "a b",
            "aé",
        ] {
            assert!(matches!(
                Endpoint::new("1024", model),
                Err(Fault::InvalidPath)
            ));
        }
    }

    #[test]
    fn accepts_model_length_and_port_boundaries() {
        let longest = "a".repeat(96);
        for (port, expected_port, model) in [("1024", 1024, "A"), ("65535", 65535, &longest)] {
            let endpoint = Endpoint::new(port, model).expect("valid local endpoint");
            assert_eq!(endpoint.port, expected_port);
            assert_eq!(endpoint.model, model);
        }
    }

    #[test]
    fn profile_has_exact_fields_and_fixed_loopback() {
        let endpoint = Endpoint::new("11434", "Local-1.2_Q4:latest").expect("valid local endpoint");
        let profile: serde_json::Value =
            serde_json::from_slice(&endpoint.profile(32451, "nonce", false).0)
                .expect("valid JSON profile");

        assert_eq!(
            profile,
            json!({
                "providers": {
                    "cataly-local": {
                        "auth": "none",
                        "baseUrl": "http://127.0.0.1:32451/nonce/v1",
                        "models": [{
                            "api": "openai-completions",
                            "id": "Local-1.2_Q4:latest",
                            "name": "Local",
                            "reasoning": false,
                            "supportsTools": false,
                            "input": ["text"],
                            "contextWindow": 32768,
                            "maxTokens": 4096
                        }]
                    }
                }
            })
        );
    }
}
