//! Validated flat form requests from ACP `elicitation/create`.
//! Untrusted labels and keys are bounded before reaching the UI or being echoed back.
use serde_json::{Map, Value, json};
use std::collections::HashSet;

const MAX_FIELDS: usize = 16;
const MAX_OPTIONS: usize = 32;
const MAX_TEXT_BYTES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ElicitationKind {
    SingleSelect(Vec<String>),
    MultiSelect {
        options: Vec<String>,
        min_items: usize,
        max_items: usize,
    },
    Text,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ElicitationField {
    pub key: String,
    pub title: String,
    pub description: Option<String>,
    pub required: bool,
    pub kind: ElicitationKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ElicitationForm {
    pub message: String,
    pub fields: Vec<ElicitationField>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ElicitationResponse {
    Accept(Map<String, Value>),
    Decline,
    Cancel,
}

fn safe_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn safe_label(text: &str) -> bool {
    !text.is_empty() && text.len() <= 512 && !text.contains(char::is_control)
}

fn clean_text(raw: &str, max_bytes: usize) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_control() && ch != '\n' {
            continue;
        }
        if out.len() + ch.len_utf8() > max_bytes {
            break;
        }
        out.push(ch);
    }
    out
}

impl ElicitationForm {
    pub(super) fn parse(params: &Value) -> Option<Self> {
        if params["mode"] != "form" {
            return None;
        }
        let message = params["message"]
            .as_str()
            .map(|s| clean_text(s, 1024))
            .unwrap_or_else(|| "Additional input required.".into());
        let schema = &params["requestedSchema"];
        if schema["type"] != "object" {
            return None;
        }
        let properties = schema["properties"].as_object()?;
        if properties.is_empty() || properties.len() > MAX_FIELDS {
            return None;
        }
        let required_keys: HashSet<&str> = schema["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();

        let mut fields = Vec::with_capacity(properties.len());
        for (key, spec) in properties {
            if !safe_key(key) {
                return None;
            }
            let title = spec["title"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(|s| clean_text(s, 256))
                .unwrap_or_else(|| key.clone());
            let description = spec["description"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(|s| clean_text(s, 1024));
            let kind = match spec["type"].as_str()? {
                "string" => {
                    if let Some(values) = spec.get("enum").and_then(Value::as_array) {
                        let options = parse_options(values)?;
                        ElicitationKind::SingleSelect(options)
                    } else {
                        ElicitationKind::Text
                    }
                }
                "array" => {
                    let values = spec["items"]["enum"].as_array()?;
                    let options = parse_options(values)?;
                    let min_items = spec["minItems"].as_u64().unwrap_or(0) as usize;
                    let max_items = spec["maxItems"]
                        .as_u64()
                        .map(|n| n as usize)
                        .unwrap_or(options.len())
                        .min(options.len());
                    if min_items > max_items {
                        return None;
                    }
                    ElicitationKind::MultiSelect {
                        options,
                        min_items,
                        max_items,
                    }
                }
                _ => return None,
            };
            fields.push(ElicitationField {
                key: key.clone(),
                title,
                description,
                required: required_keys.contains(key.as_str()),
                kind,
            });
        }
        Some(Self { message, fields })
    }

    pub(super) fn to_result(&self, response: ElicitationResponse) -> Value {
        match response {
            ElicitationResponse::Decline => json!({"action": "decline"}),
            ElicitationResponse::Cancel => json!({"action": "cancel"}),
            ElicitationResponse::Accept(content) => {
                if !self.validate_content(&content) {
                    return json!({"action": "cancel"});
                }
                json!({"action": "accept", "content": content})
            }
        }
    }

    fn validate_content(&self, content: &Map<String, Value>) -> bool {
        let mut remaining = content.len();
        for field in &self.fields {
            let Some(value) = content.get(&field.key) else {
                if field.required {
                    return false;
                }
                continue;
            };
            remaining -= 1;
            match &field.kind {
                ElicitationKind::SingleSelect(options) => {
                    let Some(selected) = value.as_str() else {
                        return false;
                    };
                    if !options.iter().any(|o| o == selected) {
                        return false;
                    }
                }
                ElicitationKind::MultiSelect {
                    options,
                    min_items,
                    max_items,
                } => {
                    let Some(values) = value.as_array() else {
                        return false;
                    };
                    if values.len() < *min_items || values.len() > *max_items {
                        return false;
                    }
                    let mut seen = HashSet::new();
                    for item in values {
                        let Some(label) = item.as_str() else {
                            return false;
                        };
                        if !options.iter().any(|o| o == label) || !seen.insert(label) {
                            return false;
                        }
                    }
                }
                ElicitationKind::Text => {
                    let Some(text) = value.as_str() else {
                        return false;
                    };
                    if text.len() > MAX_TEXT_BYTES || text.contains('\0') {
                        return false;
                    }
                }
            }
        }
        remaining == 0
    }
}

fn parse_options(values: &[Value]) -> Option<Vec<String>> {
    if values.is_empty() || values.len() > MAX_OPTIONS {
        return None;
    }
    let mut seen = HashSet::new();
    let mut options = Vec::with_capacity(values.len());
    for value in values {
        let label = value.as_str()?;
        if !safe_label(label) || !seen.insert(label) {
            return None;
        }
        options.push(label.to_owned());
    }
    Some(options)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_params() -> Value {
        json!({
            "mode": "form",
            "message": "Answer each question.",
            "requestedSchema": {
                "type": "object",
                "required": ["q1"],
                "properties": {
                    "q1": {
                        "type": "string",
                        "title": "Color?",
                        "description": "Warm or cool",
                        "enum": ["Red", "Blue"]
                    },
                    "q2": {
                        "type": "array",
                        "title": "Tags?",
                        "items": { "enum": ["A", "B"] },
                        "minItems": 0,
                        "maxItems": 2
                    },
                    "q2_custom": {
                        "type": "string",
                        "title": "Other answer for Tags?"
                    }
                }
            }
        })
    }

    #[test]
    fn parses_form_and_validates_responses() {
        let form = ElicitationForm::parse(&sample_params()).expect("valid form");
        assert_eq!(form.fields.len(), 3);

        let mut ok = Map::new();
        ok.insert("q1".into(), json!("Blue"));
        ok.insert("q2".into(), json!(["B", "A"]));
        ok.insert("q2_custom".into(), json!("C"));
        assert_eq!(
            form.to_result(ElicitationResponse::Accept(ok)),
            json!({"action": "accept", "content": {"q1": "Blue", "q2": ["B", "A"], "q2_custom": "C"}})
        );

        let mut extra = Map::new();
        extra.insert("q1".into(), json!("Red"));
        extra.insert("evil".into(), json!(true));
        assert_eq!(
            form.to_result(ElicitationResponse::Accept(extra)),
            json!({"action": "cancel"})
        );

        let mut dup = Map::new();
        dup.insert("q1".into(), json!("Red"));
        dup.insert("q2".into(), json!(["A", "A"]));
        assert_eq!(
            form.to_result(ElicitationResponse::Accept(dup)),
            json!({"action": "cancel"})
        );

        let mut missing_req = Map::new();
        missing_req.insert("q2".into(), json!(["A"]));
        assert_eq!(
            form.to_result(ElicitationResponse::Accept(missing_req)),
            json!({"action": "cancel"})
        );

        assert_eq!(
            form.to_result(ElicitationResponse::Decline),
            json!({"action": "decline"})
        );
        assert_eq!(
            form.to_result(ElicitationResponse::Cancel),
            json!({"action": "cancel"})
        );
    }

    #[test]
    fn rejects_invalid_or_unsupported_modes() {
        let mut url = sample_params();
        url["mode"] = json!("url");
        assert!(ElicitationForm::parse(&url).is_none());

        let mut bad_type = sample_params();
        bad_type["requestedSchema"]["properties"]["n"] = json!({"type": "integer"});
        assert!(ElicitationForm::parse(&bad_type).is_none());
    }
}
