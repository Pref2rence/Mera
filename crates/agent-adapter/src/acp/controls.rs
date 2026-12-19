//! Only expose settings compatible with Mera's per-operation approval flow.
use super::Result;
use serde_json::Value;

#[derive(Clone, Debug, Default)]
pub struct SessionControls {
    pub id: String,
    pub options: Vec<SessionOption>,
    pub usage: Option<(u64, u64)>,
}

#[derive(Clone, Debug)]
pub struct SessionOption {
    pub key: &'static str,
    pub current: String,
    pub choices: Vec<String>,
}

impl SessionControls {
    pub(super) fn parse(id: &str, response: &Value) -> Result<Self> {
        let mut options = Vec::new();
        let rows = response["configOptions"]
            .as_array()
            .ok_or("Missing TARS session settings")?;
        for key in ["mode", "thought_level"] {
            let Some(row) = rows
                .iter()
                .find(|r| r["id"] == key && r["type"] == "select")
            else {
                continue;
            };
            let valid = |s: &str| match key {
                "mode" => matches!(s, "read-only" | "ask"),
                _ => {
                    !s.is_empty()
                        && s.len() <= 24
                        && s.bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
                }
            };
            let choices: Vec<_> = row["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c["value"].as_str())
                .filter(|s| valid(s))
                .take(16)
                .map(str::to_owned)
                .collect();
            let current = row["currentValue"].as_str().unwrap_or_default();
            if choices.iter().any(|v| v == current) {
                options.push(SessionOption {
                    key,
                    current: current.to_owned(),
                    choices,
                });
            }
        }
        if !options.iter().any(|o| o.key == "mode") {
            return Err("Unsupported TARS permissions. Start a new conversation.");
        }
        Ok(Self {
            id: id.to_owned(),
            options,
            usage: None,
        })
    }
    pub(super) fn allows(&self, key: &str, value: &str) -> bool {
        self.options
            .iter()
            .any(|o| o.key == key && o.choices.iter().any(|v| v == value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn approvals_cannot_be_disabled_by_session_options() {
        let mut response = json!({"configOptions":[{"type":"select","id":"mode","currentValue":"ask","options":[{"value":"ask"},{"value":"workspace-access"},{"value":"full-access"}]}]});
        let c = SessionControls::parse("one", &response).unwrap();
        assert!(c.allows("mode", "ask"));
        for value in ["workspace-access", "full-access", "read-only"] {
            assert!(!c.allows("mode", value))
        }
        assert!(!c.allows("model", "ask"));
        response["configOptions"][0]["currentValue"] = json!("full-access");
        assert!(SessionControls::parse("one", &response).is_err());
    }
}
