use gpui_kit::component::input::InputState;
use gpui_kit::{App, AppContext as _, Entity, Window};
use mera_agent_adapter::acp::{ElicitationForm, ElicitationKind, ElicitationResponse};
use serde_json::{Map, json};
use std::collections::{HashMap, HashSet};
use tokio::sync::oneshot;

pub(super) struct PendingElicitation {
    pub form: ElicitationForm,
    reply: Option<oneshot::Sender<ElicitationResponse>>,
    pub single: HashMap<String, String>,
    pub multi: HashMap<String, HashSet<String>>,
    pub inputs: HashMap<String, Entity<InputState>>,
}

impl PendingElicitation {
    pub fn new(form: ElicitationForm, reply: oneshot::Sender<ElicitationResponse>) -> Self {
        Self {
            form,
            reply: Some(reply),
            single: HashMap::new(),
            multi: HashMap::new(),
            inputs: HashMap::new(),
        }
    }

    pub fn ensure_inputs(&mut self, window: &mut Window, cx: &mut App) {
        for field in &self.form.fields {
            if matches!(field.kind, ElicitationKind::Text) && !self.inputs.contains_key(&field.key)
            {
                let placeholder = if field.key.ends_with("_custom") {
                    "Custom answer…"
                } else {
                    "Enter answer…"
                };
                let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
                self.inputs.insert(field.key.clone(), input);
            }
        }
    }

    pub fn set_single(&mut self, key: &str, value: String, window: &mut Window, cx: &mut App) {
        if self.single.get(key).is_some_and(|cur| cur == &value) {
            self.single.remove(key);
        } else {
            self.single.insert(key.to_owned(), value);
            let custom_key = format!("{key}_custom");
            if let Some(custom) = self.inputs.get(&custom_key) {
                custom.update(cx, |input, cx| input.set_value("", window, cx));
            }
        }
    }

    pub fn toggle_multi(&mut self, key: &str, value: String, max_items: usize) {
        let entry = self.multi.entry(key.to_owned()).or_default();
        if !entry.remove(&value) && entry.len() < max_items {
            entry.insert(value);
        }
    }

    pub fn build_response(&self, cx: &App) -> Option<ElicitationResponse> {
        let mut content = Map::new();
        for field in &self.form.fields {
            match &field.kind {
                ElicitationKind::SingleSelect(_) => {
                    if let Some(value) = self.single.get(&field.key) {
                        content.insert(field.key.clone(), json!(value));
                    } else if field.required {
                        return None;
                    }
                }
                ElicitationKind::MultiSelect {
                    options,
                    min_items,
                    max_items,
                } => {
                    let selected: Vec<&String> = self
                        .multi
                        .get(&field.key)
                        .map(|set| options.iter().filter(|o| set.contains(*o)).collect())
                        .unwrap_or_default();
                    if selected.len() < *min_items || selected.len() > *max_items {
                        return None;
                    }
                    if !selected.is_empty() || field.required {
                        content.insert(field.key.clone(), json!(selected));
                    }
                }
                ElicitationKind::Text => {
                    let text = self
                        .inputs
                        .get(&field.key)
                        .map(|input| input.read(cx).value().trim().to_owned())
                        .unwrap_or_default();
                    if !text.is_empty() {
                        content.insert(field.key.clone(), json!(text));
                    } else if field.required {
                        return None;
                    }
                }
            }
        }
        Some(ElicitationResponse::Accept(content))
    }

    pub fn send(&mut self, response: ElicitationResponse) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(response);
        }
    }
}
