use super::{Action, Client, Event, INVALID, Result, Value, json};
use crate::acp::{Conversation, History, SessionControls};
use std::{fs, io::Write, path::Path};

#[derive(Default)]
pub(super) struct Replay {
    text: String,
    last: Option<(bool, String)>,
}
impl Replay {
    pub(super) fn push(&mut self, update: &Value) {
        let kind = update["sessionUpdate"].as_str().unwrap_or_default();
        match kind {
            "user_message_chunk" | "agent_message_chunk" => {
                let user = kind == "user_message_chunk";
                let key = (
                    user,
                    update["messageId"].as_str().unwrap_or_default().to_string(),
                );
                if self.last.as_ref() != Some(&key) {
                    self.text
                        .push_str(if user { "\nYou   " } else { "\n\nTARS   " });
                    self.last = Some(key);
                }
                self.text
                    .push_str(update["content"]["text"].as_str().unwrap_or("[attachment]"));
            }
            "tool_call" | "tool_call_update" => {
                self.last = None;
                if let Some(label) = update["title"]
                    .as_str()
                    .or_else(|| update["status"].as_str())
                {
                    self.text.push_str(&format!("\n› {label}\n"));
                }
            }
            _ => return,
        }
        if self.text.len() > 65536 {
            let start = self.text.ceil_char_boundary(self.text.len() - 49152);
            self.text
                .replace_range(..start, "Earlier messages omitted…\n");
        }
    }
}

fn saved(path: &Path) -> Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Ok(meta) if meta.is_file() && meta.len() <= 256 => {
            let id = fs::read_to_string(path).map_err(|_| "Cannot read saved session ID")?;
            if id.is_empty() || id.len() > 256 {
                return Err("Invalid saved session ID");
            }
            Ok(Some(id))
        }
        _ => Err("Invalid saved session file"),
    }
}

fn save(path: &Path, id: &str) -> Result<()> {
    let error = "Cannot save TARS session ID";
    let mut tmp =
        tempfile::NamedTempFile::new_in(path.parent().ok_or(INVALID)?).map_err(|_| error)?;
    tmp.write_all(id.as_bytes())
        .and_then(|_| tmp.as_file().sync_all())
        .map_err(|_| error)?;
    tmp.persist(path).map_err(|_| error)?;
    Ok(())
}

fn session_id(msg: &Value) -> Result<String> {
    msg["sessionId"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 256)
        .map(str::to_owned)
        .ok_or(INVALID)
}

impl Client {
    pub(super) fn still_selected(&self) -> bool {
        self.session.is_some()
            && saved(&self.launch.store.join("mera-session")).is_ok_and(|id| id == self.session)
    }

    async fn conversations(&mut self) -> Result<Vec<Conversation>> {
        let list = self
            .rpc(4, "session/list", json!({"cwd":self.launch.cwd}))
            .await?;
        let mut rows = Vec::new();
        for item in list["sessions"].as_array().ok_or(INVALID)? {
            if item["cwd"] != json!(self.launch.cwd) {
                continue;
            }
            rows.push(Conversation {
                id: session_id(item)?,
                title: item["title"]
                    .as_str()
                    .filter(|v| !v.trim().is_empty())
                    .unwrap_or("Untitled")
                    .chars()
                    .take(96)
                    .collect(),
                updated: item["updatedAt"].as_str().unwrap_or("").into(),
            });
        }
        Ok(rows)
    }

    pub(super) async fn select_session(
        &mut self,
        mut params: Value,
        action: &Action,
    ) -> Result<()> {
        let path = self.launch.store.join("mera-session");
        if matches!(action, Action::List | Action::Inspect) {
            let sessions = self.conversations().await?;
            return self
                .tx
                .send(Event::Conversations(
                    sessions,
                    saved(&path).unwrap_or_default(),
                ))
                .await
                .map_err(|_| "Panel closed");
        }
        let previous = match action {
            Action::New | Action::History(Some(_)) => saved(&path).unwrap_or_default(),
            _ => saved(&path)?,
        };
        let mut controls = None;
        if matches!(action, Action::Prompt(_) | Action::Configure { .. }) {
            if let Action::Configure { session, .. } = action
                && previous.as_ref() != Some(session)
            {
                return Err("Conversation changed. Reload settings.");
            }
            let mut state = if let Some(id) = previous {
                params["sessionId"] = json!(id);
                self.session = Some(id.clone());
                SessionControls::parse(&id, &self.rpc(2, "session/resume", params).await?)?
            } else {
                let result = self.rpc(2, "session/new", params).await?;
                let id = session_id(&result)?;
                let state = SessionControls::parse(&id, &result)?;
                save(&path, &id)?;
                self.session = Some(id);
                state
            };
            if let Action::Configure {
                session,
                key,
                value,
            } = action
            {
                if !state.allows(key, value) {
                    return Err("Unsupported TARS session setting");
                }
                let response = self
                    .rpc(
                        6,
                        "session/set_config_option",
                        json!({"sessionId":session,"configId":key,"value":value}),
                    )
                    .await?;
                state = SessionControls::parse(session, &response)?;
                if !state
                    .options
                    .iter()
                    .any(|o| o.key == key && o.current == *value)
                {
                    return Err("TARS did not apply the requested setting");
                }
            }
            state.usage = self.usage;
            return self
                .tx
                .send(Event::Controls(state))
                .await
                .map_err(|_| "Panel closed");
        }

        let fresh = matches!(action, Action::New);
        if fresh {
            let result = self.rpc(2, "session/new", params.clone()).await?;
            let id = session_id(&result)?;
            controls = Some(SessionControls::parse(&id, &result)?);
            self.session = Some(id);
        }
        let sessions = self.conversations().await?;
        let chosen = match action {
            Action::New => self.session.clone(),
            Action::History(Some(id)) => Some(id.clone()),
            _ => previous
                .clone()
                .or_else(|| sessions.first().map(|row| row.id.clone())),
        };
        if let Some(id) = &chosen {
            if !sessions.iter().any(|row| row.id == *id) {
                return Err("Conversation unavailable. Choose History or New.");
            }
            if !fresh {
                self.session = Some(id.clone());
                params["sessionId"] = json!(id);
                let response = self.rpc(5, "session/load", params).await?;
                controls = Some(SessionControls::parse(id, &response)?);
                // TARS sends initial usage after the load response. Drain through
                // a read-only RPC before closing this short-lived connection.
                self.rpc(7, "session/list", json!({"cwd":self.launch.cwd}))
                    .await?;
            }
            if previous.as_ref() != Some(id) {
                save(&path, id)?;
            }
        }
        if let Some(mut state) = controls {
            state.usage = self.usage;
            self.tx
                .send(Event::Controls(state))
                .await
                .map_err(|_| "Panel closed")?;
        }
        self.tx
            .send(Event::History(History {
                sessions,
                current: chosen,
                transcript: std::mem::take(&mut self.replay.text),
            }))
            .await
            .map_err(|_| "Panel closed")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_bounds_utf8_and_hides_non_message_data() {
        let mut replay = Replay::default();
        replay.push(
            &json!({"sessionUpdate":"user_message_chunk","content":{"text":"你".repeat(30000)}}),
        );
        replay.push(&json!({"sessionUpdate":"agent_thought_chunk","content":{"text":"hidden"}}));
        replay.push(
            &json!({"sessionUpdate":"tool_call_update","status":"completed","rawOutput":"hidden"}),
        );
        for text in ["first", "second"] {
            replay.push(&json!({"sessionUpdate":"agent_message_chunk","messageId":"1","content":{"text":text}}));
        }
        assert!(replay.text.starts_with("Earlier messages omitted"));
        assert!(replay.text.ends_with("TARS   firstsecond"));
        assert!(replay.text.contains("completed"));
        assert!(!replay.text.contains("hidden"));
        assert!(replay.text.len() <= 65536);
    }
}
