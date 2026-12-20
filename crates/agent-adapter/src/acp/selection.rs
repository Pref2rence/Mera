//! Frozen board selection context for a hosted turn.
//!
//! The desktop builds one of these from its committed `BoardStore`
//! snapshot when a prompt attaches the current selection. The same typed
//! target is rendered as a prompt resource for the model and enforced on
//! approval for the four board write tools: the model must supply an explicit
//! `base_version` matching the frozen snapshot version, and the board must
//! still be at that version when approval is requested. The host applies its
//! own atomic version check when the write executes; this module never
//! rewrites model arguments.

use super::{PromptAttachment, Result};
use serde_json::Value;

pub const SELECTION_URI: &str = "mera://board/selection";
pub const BOARD_WRITE_TOOLS: [&str; 4] = [
    "board__add_notes",
    "board__update_notes",
    "board__arrange",
    "board__remove_items",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionItem {
    pub id: String,
    pub kind: String,
    pub asset_id: Option<String>,
    pub position: (i64, i64),
    pub size: (u64, u64),
    pub summary: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionTarget {
    pub project: String,
    pub board: String,
    pub version: u64,
    pub items: Vec<SelectionItem>,
}

impl SelectionTarget {
    pub fn new(project: impl Into<String>, version: u64, items: Vec<SelectionItem>) -> Self {
        let project = project.into();
        let board = format!("board-{project}");
        Self {
            project,
            board,
            version,
            items,
        }
    }

    pub fn is_board_write(tool: &str) -> bool {
        BOARD_WRITE_TOOLS.contains(&tool)
    }

    /// Concise target label shown next to the approval prompt.
    pub fn label(&self) -> String {
        let items = self
            .items
            .iter()
            .map(|item| match &item.asset_id {
                Some(asset) => format!("{} (asset {asset})", item.id),
                None => item.id.clone(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "Target · project={} · {} · v{} · items=[{}]",
            self.project, self.board, self.version, items
        )
    }

    /// Prompt resource text for the model. The header is also what the
    /// adapter parses back into a frozen target.
    pub fn text(&self) -> String {
        let mut lines = Vec::with_capacity(self.items.len() + 5);
        lines.push("Mera board selection (committed snapshot; unsaved drafts excluded)".to_owned());
        lines.push(format!("project={}", self.project));
        lines.push(format!("board={}", self.board));
        lines.push(format!("version={}", self.version));
        lines.push(format!(
            "For board writes (board__add_notes, board__update_notes, board__arrange, board__remove_items), pass base_version={} explicitly; it must match this frozen selection version.",
            self.version
        ));
        lines.push(format!("items={}", self.items.len()));
        for item in &self.items {
            let asset = item.asset_id.as_deref().unwrap_or("none");
            let summary = item.summary.replace(['\r', '\n'], " ");
            lines.push(format!(
                "- id={} kind={} pos={},{} size={}x{} asset={} summary={}",
                item.id,
                item.kind,
                item.position.0,
                item.position.1,
                item.size.0,
                item.size.1,
                asset,
                summary
            ));
        }
        lines.join("\n")
    }

    pub fn attachment(&self) -> PromptAttachment {
        PromptAttachment::TextResource {
            uri: SELECTION_URI.into(),
            text: self.text(),
            mime_type: Some("text/plain".into()),
        }
    }

    pub fn parse_text(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        let header = lines.next()?;
        if !header.starts_with("Mera board selection") {
            return None;
        }
        let mut project = None;
        let mut board = None;
        let mut version = None;
        let mut declared_items = None;
        let mut items = Vec::new();
        for line in lines {
            if let Some(value) = line.strip_prefix("project=") {
                project = Some(value.to_owned());
            } else if let Some(value) = line.strip_prefix("board=") {
                board = Some(value.to_owned());
            } else if let Some(value) = line.strip_prefix("version=") {
                version = value.parse::<u64>().ok();
            } else if let Some(value) = line.strip_prefix("items=") {
                declared_items = value.parse::<usize>().ok();
            } else if let Some(rest) = line.strip_prefix("- ") {
                let mut fields = rest.splitn(6, ' ');
                let id = fields.next()?.strip_prefix("id=")?;
                let kind = fields.next()?.strip_prefix("kind=")?;
                let position = fields.next()?.strip_prefix("pos=")?;
                let size = fields.next()?.strip_prefix("size=")?;
                let asset = fields.next()?.strip_prefix("asset=")?;
                let summary = fields.next()?.strip_prefix("summary=")?;
                let (px, py) = position.split_once(',')?;
                let (width, height) = size.split_once('x')?;
                items.push(SelectionItem {
                    id: id.to_owned(),
                    kind: kind.to_owned(),
                    asset_id: (asset != "none").then(|| asset.to_owned()),
                    position: (px.parse().ok()?, py.parse().ok()?),
                    size: (width.parse().ok()?, height.parse().ok()?),
                    summary: summary.to_owned(),
                });
            }
        }
        let project = project.filter(|p| !p.is_empty())?;
        let board = board.filter(|b| *b == format!("board-{project}"))?;
        let version = version?;
        match declared_items {
            Some(count) if count == items.len() => {}
            _ => return None,
        }
        Some(Self {
            project,
            board,
            version,
            items,
        })
    }

    /// Recover the frozen target from a prompt's selection resource. A
    /// malformed or duplicated selection resource is rejected rather than
    /// silently treated as "no selection".
    pub fn from_attachments(attachments: &[PromptAttachment]) -> Result<Option<Self>> {
        let mut selection = None;
        for attachment in attachments {
            let PromptAttachment::TextResource { uri, text, .. } = attachment else {
                continue;
            };
            if uri != SELECTION_URI {
                continue;
            }
            if selection.is_some() {
                return Err("Duplicate board selection attachment");
            }
            selection = Some(Self::parse_text(text).ok_or("Invalid board selection attachment")?);
        }
        Ok(selection)
    }
}

fn exact_u64(value: &Value) -> Option<u64> {
    if let Some(raw) = value.as_u64() {
        return Some(raw);
    }
    let raw = value.as_f64()?;
    (raw.is_finite() && raw.fract() == 0.0 && (0.0..u64::MAX as f64).contains(&raw))
        .then_some(raw as u64)
}

/// Check a model's board write arguments against the frozen selection and
/// the board's current version. The arguments are never adjusted: a missing,
/// mismatched or stale `base_version` is denied without showing approval.
pub fn validate_board_write(
    target: &SelectionTarget,
    tool: &str,
    args: &Value,
    current_version: u64,
) -> std::result::Result<(), &'static str> {
    if !SelectionTarget::is_board_write(tool) {
        return Ok(());
    }
    let Some(base_version) = args.get("base_version").and_then(exact_u64) else {
        return Err("board write requires an explicit base_version matching the frozen selection");
    };
    if base_version != target.version {
        return Err("board write base_version does not match the frozen selection version");
    }
    if current_version != target.version {
        return Err("board write is stale; the board changed after the selection was attached");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn target() -> SelectionTarget {
        SelectionTarget::new(
            "project-a",
            7,
            vec![
                SelectionItem {
                    id: "item-image".into(),
                    kind: "Asset".into(),
                    asset_id: Some("art/img-1".into()),
                    position: (10, 20),
                    size: (320, 180),
                    summary: "asset art/img-1".into(),
                },
                SelectionItem {
                    id: "item-note".into(),
                    kind: "Note".into(),
                    asset_id: None,
                    position: (0, 0),
                    size: (240, 120),
                    summary: "draft text is not here; committed note only".into(),
                },
            ],
        )
    }

    #[test]
    fn selection_resource_includes_project_board_version_items_and_assets() {
        let binding = target();
        let attachment = binding.attachment();
        let PromptAttachment::TextResource { uri, text, .. } = &attachment else {
            panic!("selection must be a text resource");
        };
        assert_eq!(uri, SELECTION_URI);
        assert!(text.contains("committed snapshot; unsaved drafts excluded"));
        assert!(text.contains("project=project-a"));
        assert!(text.contains("board=board-project-a"));
        assert!(text.contains("version=7"));
        assert!(text.contains("pass base_version=7 explicitly"));
        assert!(text.contains("board__add_notes"));
        assert!(text.contains("frozen selection version"));
        assert!(text.contains("items=2"));
        assert!(text.contains("id=item-image"));
        assert!(text.contains("asset=art/img-1"));
        assert!(text.contains("id=item-note"));
        assert_eq!(
            SelectionTarget::from_attachments(std::slice::from_ref(&attachment)).unwrap(),
            Some(binding.clone())
        );
        assert!(binding.label().contains("board-project-a"));
        assert!(binding.label().contains("asset art/img-1"));
        assert_eq!(
            SelectionTarget::from_attachments(&[binding.attachment(), binding.attachment()])
                .unwrap_err(),
            "Duplicate board selection attachment"
        );
        let malformed = PromptAttachment::TextResource {
            uri: SELECTION_URI.into(),
            text: "project=project-a".into(),
            mime_type: None,
        };
        assert!(SelectionTarget::from_attachments(&[malformed]).is_err());
        assert_eq!(SelectionTarget::from_attachments(&[]).unwrap(), None);
    }

    #[test]
    fn board_writes_require_explicit_matching_and_current_base_version() {
        let binding = target();
        for tool in BOARD_WRITE_TOOLS {
            assert!(SelectionTarget::is_board_write(tool));
            assert!(validate_board_write(&binding, tool, &json!({"base_version": 7}), 7).is_ok());
            assert_eq!(
                validate_board_write(&binding, tool, &json!({}), 7).unwrap_err(),
                "board write requires an explicit base_version matching the frozen selection"
            );
            assert_eq!(
                validate_board_write(&binding, tool, &json!({"base_version": 6}), 7).unwrap_err(),
                "board write base_version does not match the frozen selection version"
            );
            assert_eq!(
                validate_board_write(&binding, tool, &json!({"base_version": 7}), 8).unwrap_err(),
                "board write is stale; the board changed after the selection was attached"
            );
        }
        assert!(!SelectionTarget::is_board_write("board__read"));
        assert!(!SelectionTarget::is_board_write("board__preview"));
        assert!(validate_board_write(&binding, "board__read", &json!({}), 8).is_ok());
    }
}
