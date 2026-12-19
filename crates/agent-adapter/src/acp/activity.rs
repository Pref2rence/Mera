//! Ephemeral ACP diagnostics. Never derive current work from transcript replay.
use serde_json::Value;
use tokio::sync::watch;

pub(super) const KEY: &str = "tars.dev/sessionActivity";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Disconnected,
    Connecting,
    Running,
    Idle,
    Closing,
}

#[derive(Clone, Debug)]
pub struct ActiveTool {
    id: String,
    pub title: String,
    pub running: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Activity {
    pub phase: Phase,
    pub background: Option<u64>,
    pub tools: Vec<ActiveTool>,
    pub completed: usize,
    pub failed: usize,
    pub truncated: bool,
}

#[derive(Clone)]
pub(super) struct Reporter(watch::Sender<Activity>);

impl Default for Reporter {
    fn default() -> Self {
        Self(watch::channel(Activity::default()).0)
    }
}

impl Reporter {
    pub fn subscribe(&self) -> watch::Receiver<Activity> {
        self.0.subscribe()
    }

    pub fn phase(&self, phase: Phase) {
        self.0.send_replace(Activity {
            phase,
            ..Default::default()
        });
    }

    pub fn background(&self, count: u64) {
        self.0.send_modify(|a| a.background = Some(count));
    }

    pub fn tool(&self, update: &Value) {
        let Some(id) = update["toolCallId"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 512)
        else {
            return;
        };
        self.0.send_modify(|a| {
            let index = a.tools.iter().position(|t| t.id == id);
            if matches!(update["status"].as_str(), Some("completed" | "failed")) {
                if let Some(index) = index {
                    a.tools.remove(index);
                    if update["status"] == "completed" {
                        a.completed += 1
                    } else {
                        a.failed += 1
                    }
                }
                return;
            }
            let tool = if let Some(index) = index {
                &mut a.tools[index]
            } else if update["sessionUpdate"] == "tool_call" {
                if a.tools.len() >= 32 {
                    a.truncated = true;
                    return;
                }
                a.tools.push(ActiveTool {
                    id: id.to_owned(),
                    title: "Tool".into(),
                    running: false,
                });
                a.tools.last_mut().unwrap()
            } else {
                return;
            };
            if let Some(title) = update["title"].as_str().filter(|s| !s.is_empty()) {
                tool.title = title
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(100)
                    .collect();
            }
            if update["status"] == "in_progress" {
                tool.running = true;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn simultaneous_calls_stay_distinct_and_updates_do_not_reopen_finished_calls() {
        let r = Reporter::default();
        let rx = r.subscribe();
        r.phase(Phase::Running);
        r.background(2);
        for id in ["a", "b"] {
            r.tool(&json!({"sessionUpdate":"tool_call","toolCallId":id,"title":"read"}));
        }
        r.tool(&json!({"toolCallId":"b","status":"in_progress"}));
        r.tool(&json!({"toolCallId":"a","status":"failed"}));
        r.tool(&json!({"toolCallId":"a","status":"completed"}));
        assert_eq!(rx.borrow().tools.len(), 1);
        assert!(rx.borrow().tools[0].running);
        assert_eq!(rx.borrow().failed, 1);
        r.tool(&json!({"toolCallId":"b","status":"completed"}));
        assert_eq!(rx.borrow().completed, 1);
        assert!(rx.borrow().tools.is_empty());
        r.phase(Phase::Disconnected);
        assert_eq!(rx.borrow().background, None);
        assert_eq!(rx.borrow().completed, 0);
    }
}
