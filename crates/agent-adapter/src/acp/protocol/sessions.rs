use super::timeline::{self, TimelineItem, bound_utf8};
use super::{Action, Client, Event, INVALID, Result, Value, json};
use crate::acp::{Conversation, History, SessionControls};
use std::{fs, io::Write, path::Path};

const REPLAY_MAX_BYTES: usize = 64 * 1024;
const REPLAY_TRIM_TO_BYTES: usize = 48 * 1024;

#[derive(Default)]
pub(super) struct Replay {
    items: Vec<TimelineItem>,
    bytes: usize,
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
                let chunk = update["content"]["text"].as_str().unwrap_or("[attachment]");
                let merged = if self.last.as_ref() == Some(&key) {
                    match self.items.last_mut() {
                        Some(TimelineItem::User { text }) if user => {
                            text.push_str(chunk);
                            self.bytes += chunk.len();
                            true
                        }
                        Some(TimelineItem::Assistant { text }) if !user => {
                            text.push_str(chunk);
                            self.bytes += chunk.len();
                            true
                        }
                        _ => false,
                    }
                } else {
                    false
                };
                if !merged {
                    let item = if user {
                        TimelineItem::User {
                            text: chunk.to_owned(),
                        }
                    } else {
                        TimelineItem::Assistant {
                            text: chunk.to_owned(),
                        }
                    };
                    self.bytes += item.byte_len();
                    self.items.push(item);
                    self.last = Some(key);
                }
            }
            "tool_call" | "tool_call_update" => {
                self.last = None;
                let Some(event) = timeline::parse_tool_event(update, false) else {
                    return;
                };
                if let Some(TimelineItem::Tool {
                    title,
                    kind: item_kind,
                    status,
                    path,
                    ..
                }) =
                    self.items.iter_mut().rev().find(
                        |item| matches!(item, TimelineItem::Tool { id, .. } if id == &event.id),
                    )
                {
                    if let Some(next_title) = event.title {
                        self.bytes = self.bytes.saturating_sub(title.len()) + next_title.len();
                        *title = next_title;
                    }
                    if let Some(next_kind) = event.kind {
                        self.bytes = self
                            .bytes
                            .saturating_sub(item_kind.as_deref().map_or(0, str::len))
                            + next_kind.len();
                        *item_kind = Some(next_kind);
                    }
                    if let Some(next_status) = event.status {
                        self.bytes = self
                            .bytes
                            .saturating_sub(status.as_deref().map_or(0, str::len))
                            + next_status.len();
                        *status = Some(next_status);
                    }
                    if let Some(next_path) = event.path {
                        self.bytes = self
                            .bytes
                            .saturating_sub(path.as_deref().map_or(0, str::len))
                            + next_path.len();
                        *path = Some(next_path);
                    }
                } else {
                    let item = TimelineItem::Tool {
                        id: event.id,
                        title: event.title.unwrap_or_else(|| "Tool".into()),
                        kind: event.kind,
                        status: event.status,
                        path: event.path,
                        detail: None,
                        diff: None,
                    };
                    self.bytes += item.byte_len();
                    self.items.push(item);
                }
            }
            _ => return,
        }
        self.trim();
    }

    fn trim(&mut self) {
        if self.bytes <= REPLAY_MAX_BYTES {
            return;
        }
        while self.bytes > REPLAY_TRIM_TO_BYTES && !self.items.is_empty() {
            let removed = self.items.remove(0);
            self.bytes = self.bytes.saturating_sub(removed.byte_len());
        }
        if self.bytes > REPLAY_TRIM_TO_BYTES
            && let Some(item) = self.items.first_mut()
        {
            match item {
                TimelineItem::User { text } | TimelineItem::Assistant { text } => {
                    let next = bound_utf8(text, REPLAY_TRIM_TO_BYTES);
                    self.bytes = next.len();
                    *text = next;
                }
                _ => {}
            }
        }
        if !matches!(
            self.items.first(),
            Some(TimelineItem::Notice { text, .. }) if text.starts_with("Earlier messages omitted")
        ) {
            let notice = TimelineItem::Notice {
                severity: timeline::NoticeSeverity::Info,
                text: "Earlier messages omitted…".into(),
            };
            self.bytes += notice.byte_len();
            self.items.insert(0, notice);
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
        if let Action::TrustWorkspaceArtifact { artifact, sha256 } = action {
            if !self.workspace_trust {
                return Err("TARS does not advertise workspace trust confirmation support");
            }
            let previous = saved(&path).unwrap_or_default();
            let sid = if let Some(id) = previous {
                params["sessionId"] = json!(id);
                self.session = Some(id.clone());
                let _ = self.rpc(2, "session/resume", params).await?;
                id
            } else {
                let result = self.rpc(2, "session/new", params).await?;
                let id = session_id(&result)?;
                save(&path, &id)?;
                self.session = Some(id.clone());
                id
            };
            let reply = self
                .rpc(
                    11,
                    crate::acp::runtime::WORKSPACE_TRUST_METHOD,
                    json!({
                        "sessionId": sid,
                        "artifact": artifact,
                        "sha256": sha256,
                    }),
                )
                .await?;
            let confirmed_artifact = reply["artifact"].as_str().unwrap_or(artifact).to_owned();
            let confirmed_sha = reply["sha256"].as_str().unwrap_or(sha256).to_owned();
            let requires_restart = reply["requiresRestart"].as_bool().unwrap_or(true);
            let _ = self.snapshot(12).await;
            return self
                .tx
                .send(Event::WorkspaceTrustConfirmed {
                    artifact: confirmed_artifact,
                    sha256: confirmed_sha,
                    requires_restart,
                })
                .await
                .map_err(|_| "Panel closed");
        }
        if matches!(action, Action::List | Action::Inspect) {
            let sessions = self.conversations().await?;
            if let Action::Inspect = action
                && self.workspace_trust
                && let Some(id) = saved(&path).unwrap_or_default()
            {
                params["sessionId"] = json!(id);
                self.session = Some(id.clone());
                if self.rpc(3, "session/resume", params).await.is_ok() {
                    let _ = self.snapshot(12).await;
                }
            }
            return self
                .tx
                .send(Event::Conversations(
                    sessions,
                    saved(&path).unwrap_or_default(),
                ))
                .await
                .map_err(|_| "Panel closed");
        }
        if let Action::Rename { session, title } = action {
            if !self.can_title {
                return Err("TARS does not support renaming conversations");
            }
            let title: String = title.trim().chars().take(96).collect();
            if title.is_empty() {
                return Err("Enter a non-empty conversation title");
            }
            self.rpc(
                8,
                "session/set_title",
                json!({"sessionId": session, "title": title}),
            )
            .await?;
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
        if let Action::Delete { session } = action {
            if !self.can_delete {
                return Err("TARS does not support deleting conversations");
            }
            self.rpc(9, "session/delete", json!({"sessionId": session}))
                .await?;
            if saved(&path).ok().flatten().as_deref() == Some(session.as_str()) {
                let _ = fs::remove_file(&path);
            }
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
        if matches!(
            action,
            Action::Prompt(_) | Action::PromptWithAttachments { .. } | Action::Configure { .. }
        ) {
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
                items: std::mem::take(&mut self.replay.items),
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
            &json!({"sessionUpdate":"tool_call","toolCallId":"t1","title":"read_file","status":"pending"}),
        );
        replay.push(
            &json!({"sessionUpdate":"tool_call_update","toolCallId":"t1","status":"completed","rawOutput":"hidden"}),
        );
        for text in ["first", "second"] {
            replay.push(&json!({"sessionUpdate":"agent_message_chunk","messageId":"1","content":{"text":text}}));
        }
        assert!(matches!(
            replay.items.first(),
            Some(TimelineItem::Notice { text, .. }) if text.starts_with("Earlier messages omitted")
        ));
        assert!(matches!(
            replay.items.last(),
            Some(TimelineItem::Assistant { text }) if text == "firstsecond"
        ));
        assert!(replay.items.iter().any(|item| matches!(
            item,
            TimelineItem::Tool { id, status: Some(status), detail: None, diff: None, .. }
                if id == "t1" && status == "completed"
        )));
        let serialized = format!("{:?}", replay.items);
        assert!(!serialized.contains("hidden"));
        assert!(replay.bytes <= REPLAY_MAX_BYTES + 64);
    }
}
