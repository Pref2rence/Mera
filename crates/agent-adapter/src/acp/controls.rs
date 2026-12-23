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
    /// Agent-supplied display text aligned with `choices`; empty when the agent
    /// sent no label for that entry.
    pub labels: Vec<String>,
}

/// Readable display text for an ACP select value when the agent supplies no
/// label of its own. TARS model values are `<n>:<kind>:<name>`, so the trailing
/// segment is the readable name; permission and reasoning values are words.
pub fn choice_display(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed
        .rsplit(':')
        .map(str::trim)
        .find(|segment| !segment.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| trimmed.to_owned())
}

impl SessionOption {
    /// Agent-supplied label for `value`, when `value` is one of the choices.
    pub fn label_for(&self, value: &str) -> Option<&str> {
        let index = self.choices.iter().position(|c| c == value)?;
        self.labels
            .get(index)
            .map(String::as_str)
            .filter(|label| !label.is_empty())
    }

    /// Display text for `value`: the agent's label, else a readable derivation.
    /// A value outside `choices` still renders readably rather than raw.
    pub fn display(&self, value: &str) -> String {
        match self.label_for(value) {
            Some(label) => label.to_owned(),
            None => choice_display(value),
        }
    }

    /// Display text for the session's current value.
    pub fn current_display(&self) -> String {
        self.display(&self.current)
    }
}

impl SessionControls {
    pub(super) fn parse(id: &str, response: &Value) -> Result<Self> {
        let mut options = Vec::new();
        let rows = response["configOptions"]
            .as_array()
            .ok_or("Missing TARS session settings")?;
        for key in ["mode", "model", "thought_level"] {
            let Some(row) = rows
                .iter()
                .find(|r| r["id"] == key && r["type"] == "select")
            else {
                continue;
            };
            let valid = |s: &str| match key {
                "mode" => matches!(s, "read-only" | "ask"),
                "model" => !s.is_empty() && s.len() <= 128 && !s.contains(char::is_control),
                _ => {
                    !s.is_empty()
                        && s.len() <= 24
                        && s.bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
                }
            };
            let mut choices: Vec<String> = Vec::new();
            let mut labels: Vec<String> = Vec::new();
            for entry in row["options"].as_array().into_iter().flatten() {
                if choices.len() >= 64 {
                    break;
                }
                let Some(value) = entry["value"].as_str().filter(|s| valid(s)) else {
                    continue;
                };
                let label = ["label", "name", "title"]
                    .iter()
                    .find_map(|field| entry[*field].as_str())
                    .map(str::trim)
                    .filter(|l| !l.is_empty() && l.len() <= 128 && !l.contains(char::is_control));
                choices.push(value.to_owned());
                labels.push(label.unwrap_or_default().to_owned());
            }
            let current = row["currentValue"].as_str().unwrap_or_default();
            if choices.iter().any(|v| v == current) {
                options.push(SessionOption {
                    key,
                    current: current.to_owned(),
                    choices,
                    labels,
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
    fn approvals_cannot_be_disabled_by_session_options_and_model_is_orthogonal() {
        let mut response = json!({
            "configOptions": [
                {"type":"select","id":"mode","currentValue":"ask","options":[{"value":"ask"},{"value":"workspace-access"},{"value":"full-access"}]},
                {"type":"select","id":"model","currentValue":"7:primary:claude","options":[{"value":"7:primary:claude"},{"value":"9:secondary:gpt-5"}]}
            ]
        });
        let c = SessionControls::parse("one", &response).unwrap();
        assert!(c.allows("mode", "ask"));
        assert!(c.allows("model", "9:secondary:gpt-5"));
        for value in ["workspace-access", "full-access", "read-only"] {
            assert!(!c.allows("mode", value))
        }
        assert!(!c.allows("model", "ask"));
        response["configOptions"][0]["currentValue"] = json!("full-access");
        assert!(SessionControls::parse("one", &response).is_err());
    }

    #[test]
    fn option_labels_prefer_agent_text_and_strip_internal_value_prefixes() {
        let response = json!({
            "configOptions": [
                {"type":"select","id":"mode","currentValue":"ask","options":[{"value":"ask","label":"Ask before edits"},{"value":"read-only"}]},
                {"type":"select","id":"model","currentValue":"3:alt:fixture-alt","options":[{"value":"3:alt:fixture-alt"},{"value":"7:primary:claude","name":"Claude Sonnet"}]},
                {"type":"select","id":"thought_level","currentValue":"high","options":[{"value":"low"},{"value":"high","title":"High effort"}]}
            ]
        });
        let c = SessionControls::parse("one", &response).unwrap();
        let mode = c.options.iter().find(|o| o.key == "mode").unwrap();
        let model = c.options.iter().find(|o| o.key == "model").unwrap();
        let thought = c.options.iter().find(|o| o.key == "thought_level").unwrap();
        // Agent-supplied display text wins when present.
        assert_eq!(mode.display("ask"), "Ask before edits");
        assert_eq!(model.display("7:primary:claude"), "Claude Sonnet");
        assert_eq!(thought.display("high"), "High effort");
        // Raw values keep their ACP identity for `set_config_option`.
        assert_eq!(model.choices[0], "3:alt:fixture-alt");
        // Missing labels fall back to the trailing value segment, never `3:alt:`.
        assert_eq!(mode.display("read-only"), "read-only");
        assert_eq!(model.display("3:alt:fixture-alt"), "fixture-alt");
        assert_eq!(model.current_display(), "fixture-alt");
        assert_eq!(thought.display("low"), "low");
        // Unknown values still render readably instead of leaking internals.
        assert_eq!(model.display("9:secondary:gone"), "gone");
        assert_eq!(choice_display("  "), "");
        assert_eq!(choice_display("3:alt:"), "alt");
    }
}
