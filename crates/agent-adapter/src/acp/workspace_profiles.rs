//! Direct disk management for `<workspace_root>/.tars/workspace.toml` and unified
//! `<workspace_root>/.tars/agents/*.md` Agent Profiles.
//!
//! Keeps `.tars/.gitignore` defaulting to `*`, never writes model endpoints or
//! secrets into workspaces, rejects symlinks, and never touches `tars.db`.

use super::{Result, tars_config::valid_identifier};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use toml::Value;

const FORBIDDEN_WORKSPACE_KEYS: &[&str] = &[
    "provider",
    "endpoint",
    "base_url",
    "credential",
    "api_key",
    "api_key_env",
    "secret",
    "token",
    "model",
    "profiles",
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceProfileConfig {
    pub default_profile: Option<String>,
    pub include_workspace_skills: Option<bool>,
    pub include_workspace_agents: Option<bool>,
    pub auto_compact: Option<bool>,
    pub compact_threshold: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceAgentProfile {
    pub name: String,
    pub description: String,
    pub system_prompt_mode: String,
    pub tools: Vec<String>,
    pub mcp: Vec<String>,
    pub model_profile: Option<String>,
    pub body: String,
}

impl Default for WorkspaceAgentProfile {
    fn default() -> Self {
        Self {
            name: String::new(),
            description: String::new(),
            system_prompt_mode: "append".into(),
            tools: Vec::new(),
            mcp: Vec::new(),
            model_profile: None,
            body: String::new(),
        }
    }
}

fn reject_symlink(path: &Path, msg: &'static str) -> Result<()> {
    if path
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_symlink())
    {
        return Err(msg);
    }
    Ok(())
}

/// Ensure `<workspace_root>/.tars/.gitignore` exists and defaults to `*\n`.
pub fn ensure_dot_tars_gitignore(workspace_root: &Path) -> Result<PathBuf> {
    let dot_tars = workspace_root.join(".tars");
    reject_symlink(&dot_tars, ".tars must not be a symlink")?;
    if !dot_tars.exists() {
        fs::create_dir_all(&dot_tars).map_err(|_| "Cannot create .tars directory")?;
    }
    let gitignore = dot_tars.join(".gitignore");
    reject_symlink(&gitignore, ".tars/.gitignore must not be a symlink")?;
    if !gitignore.exists() {
        fs::write(&gitignore, "*\n").map_err(|_| "Cannot write .tars/.gitignore")?;
    }
    Ok(dot_tars)
}

fn atomic_write(dir: &Path, filename: &str, contents: &str) -> Result<()> {
    let target = dir.join(filename);
    reject_symlink(&target, "Target file must not be a symlink")?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".mera-tmp-")
        .tempfile_in(dir)
        .map_err(|_| "Cannot stage workspace file")?;
    tmp.write_all(contents.as_bytes())
        .and_then(|_| tmp.as_file().sync_all())
        .map_err(|_| "Cannot write workspace file")?;
    tmp.persist(&target)
        .map_err(|_| "Cannot save workspace file")?;
    Ok(())
}

pub fn read_workspace_config(workspace_root: &Path) -> Result<Option<WorkspaceProfileConfig>> {
    let dot_tars = workspace_root.join(".tars");
    reject_symlink(&dot_tars, ".tars must not be a symlink")?;
    let path = dot_tars.join("workspace.toml");
    reject_symlink(&path, ".tars/workspace.toml must not be a symlink")?;
    if !path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(&path).map_err(|_| "Cannot read .tars/workspace.toml")?;
    let doc: Value = toml::from_str(&text).map_err(|_| "Invalid TOML in .tars/workspace.toml")?;
    let table = doc
        .as_table()
        .ok_or(".tars/workspace.toml must be a TOML table")?;
    for key in table.keys() {
        if FORBIDDEN_WORKSPACE_KEYS.contains(&key.as_str()) {
            return Err("Workspace config must not contain provider, model, or secret fields");
        }
    }
    Ok(Some(WorkspaceProfileConfig {
        default_profile: table
            .get("default_profile")
            .and_then(Value::as_str)
            .map(str::to_owned),
        include_workspace_skills: table
            .get("include_workspace_skills")
            .and_then(Value::as_bool),
        include_workspace_agents: table
            .get("include_workspace_agents")
            .and_then(Value::as_bool),
        auto_compact: table.get("auto_compact").and_then(Value::as_bool),
        compact_threshold: table
            .get("compact_threshold")
            .and_then(Value::as_integer)
            .and_then(|n| u8::try_from(n).ok()),
    }))
}

pub fn write_workspace_config(workspace_root: &Path, cfg: &WorkspaceProfileConfig) -> Result<()> {
    if let Some(name) = cfg.default_profile.as_deref()
        && !valid_identifier(name)
    {
        return Err("default_profile must be a valid identifier");
    }
    if let Some(pct) = cfg.compact_threshold
        && !(10..=95).contains(&pct)
    {
        return Err("compact_threshold must be between 10 and 95");
    }
    let dot_tars = ensure_dot_tars_gitignore(workspace_root)?;
    let mut table = toml::map::Map::new();
    table.insert("schema_version".into(), Value::Integer(1));
    if let Some(name) = cfg.default_profile.as_deref().filter(|s| !s.is_empty()) {
        table.insert("default_profile".into(), Value::String(name.to_owned()));
    }
    if let Some(v) = cfg.include_workspace_skills {
        table.insert("include_workspace_skills".into(), Value::Boolean(v));
    }
    if let Some(v) = cfg.include_workspace_agents {
        table.insert("include_workspace_agents".into(), Value::Boolean(v));
    }
    if let Some(v) = cfg.auto_compact {
        table.insert("auto_compact".into(), Value::Boolean(v));
    }
    if let Some(v) = cfg.compact_threshold {
        table.insert("compact_threshold".into(), Value::Integer(i64::from(v)));
    }
    let text = toml::to_string_pretty(&Value::Table(table))
        .map_err(|_| "Cannot serialize .tars/workspace.toml")?;
    atomic_write(&dot_tars, "workspace.toml", &text)
}

pub fn list_workspace_agent_profiles(workspace_root: &Path) -> Result<Vec<WorkspaceAgentProfile>> {
    let dot_tars = workspace_root.join(".tars");
    reject_symlink(&dot_tars, ".tars must not be a symlink")?;
    let agents_dir = dot_tars.join("agents");
    reject_symlink(&agents_dir, ".tars/agents must not be a symlink")?;
    if !agents_dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(&agents_dir).map_err(|_| "Cannot read .tars/agents")? {
        let entry = entry.map_err(|_| "Cannot read .tars/agents entry")?;
        let name_os = entry.file_name();
        let Some(file_name) = name_os.to_str() else {
            continue;
        };
        if !file_name.ends_with(".md") {
            continue;
        }
        let path = entry.path();
        reject_symlink(&path, ".tars/agents/*.md must not be a symlink")?;
        let text = fs::read_to_string(&path).map_err(|_| "Cannot read workspace Agent Profile")?;
        if let Some(profile) = parse_agent_markdown(&text) {
            out.push(profile);
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

pub fn write_workspace_agent_profile(
    workspace_root: &Path,
    profile: &WorkspaceAgentProfile,
) -> Result<()> {
    if !valid_identifier(&profile.name) {
        return Err("Agent Profile name must be 1..=64 ASCII letters, digits, '_' or '-'");
    }
    if profile.description.trim().is_empty() || profile.description.contains(char::is_control) {
        return Err("Enter a one-line description");
    }
    if !matches!(
        profile.system_prompt_mode.as_str(),
        "append" | "replace_all"
    ) {
        return Err("system_prompt_mode must be append or replace_all");
    }
    if let Some(mp) = profile.model_profile.as_deref().filter(|s| !s.is_empty())
        && !valid_identifier(mp)
    {
        return Err("model.profile must be a valid Model Profile name");
    }
    let dot_tars = ensure_dot_tars_gitignore(workspace_root)?;
    let agents_dir = dot_tars.join("agents");
    reject_symlink(&agents_dir, ".tars/agents must not be a symlink")?;
    if !agents_dir.exists() {
        fs::create_dir_all(&agents_dir).map_err(|_| "Cannot create .tars/agents")?;
    }
    let mut header = format!(
        "---\nname: {}\ndescription: {}\n",
        profile.name,
        serde_json::Value::String(profile.description.trim().to_owned())
    );
    if profile.system_prompt_mode == "replace_all" {
        header.push_str("system_prompt_mode: replace_all\n");
    }
    if !profile.tools.is_empty() {
        header.push_str("tools:\n");
        for tool in &profile.tools {
            let trimmed = tool.trim();
            if !trimmed.is_empty() {
                header.push_str(&format!("  - {trimmed}\n"));
            }
        }
    }
    if !profile.mcp.is_empty() {
        header.push_str("mcp:\n");
        for id in &profile.mcp {
            let trimmed = id.trim();
            if !trimmed.is_empty() {
                header.push_str(&format!("  - {trimmed}\n"));
            }
        }
    }
    if let Some(mp) = profile.model_profile.as_deref().filter(|s| !s.is_empty()) {
        header.push_str(&format!("model:\n  profile: {mp}\n"));
    }
    header.push_str("---\n");
    header.push_str(profile.body.trim_end());
    header.push('\n');
    atomic_write(&agents_dir, &format!("{}.md", profile.name), &header)
}

pub fn remove_workspace_agent_profile(workspace_root: &Path, name: &str) -> Result<()> {
    if !valid_identifier(name) {
        return Err("Invalid Agent Profile name");
    }
    let path = workspace_root
        .join(".tars")
        .join("agents")
        .join(format!("{name}.md"));
    reject_symlink(&path, ".tars/agents/*.md must not be a symlink")?;
    if path.exists() {
        fs::remove_file(&path).map_err(|_| "Cannot remove workspace Agent Profile")?;
    }
    Ok(())
}

fn parse_agent_markdown(text: &str) -> Option<WorkspaceAgentProfile> {
    let rest = text.strip_prefix("---\n")?;
    let (frontmatter, body) = rest.split_once("\n---\n")?;
    let mut profile = WorkspaceAgentProfile {
        body: body.trim_end().to_owned(),
        ..Default::default()
    };
    let mut section = "";
    for line in frontmatter.lines() {
        if let Some(item) = line
            .strip_prefix("  - ")
            .or_else(|| line.strip_prefix("- "))
        {
            let val = item.trim().to_owned();
            if val.is_empty() {
                continue;
            }
            match section {
                "tools" => profile.tools.push(val),
                "mcp" => profile.mcp.push(val),
                _ => {}
            }
            continue;
        }
        if section == "model"
            && let Some(val) = line.trim().strip_prefix("profile:")
        {
            let trimmed = val.trim().trim_matches('"').trim_matches('\'');
            if !trimmed.is_empty() {
                profile.model_profile = Some(trimmed.to_owned());
            }
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        section = "";
        match key {
            "name" => profile.name = val.trim_matches('"').trim_matches('\'').to_owned(),
            "description" => {
                profile.description = serde_json::from_str::<String>(val)
                    .unwrap_or_else(|_| val.trim_matches('"').trim_matches('\'').to_owned());
            }
            "system_prompt_mode" => {
                profile.system_prompt_mode = val.trim_matches('"').trim_matches('\'').to_owned();
            }
            "tools" => section = "tools",
            "mcp" => section = "mcp",
            "model" => section = "model",
            _ => {}
        }
    }
    (!profile.name.is_empty()).then_some(profile)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_config_and_agent_profile_round_trip_with_default_gitignore() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = WorkspaceProfileConfig {
            default_profile: Some("reviewer".into()),
            auto_compact: Some(false),
            ..Default::default()
        };
        write_workspace_config(dir.path(), &cfg).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join(".tars/.gitignore")).unwrap(),
            "*\n"
        );
        assert_eq!(
            read_workspace_config(dir.path()).unwrap().as_ref(),
            Some(&cfg)
        );

        let profile = WorkspaceAgentProfile {
            name: "reviewer".into(),
            description: "Code reviewer".into(),
            system_prompt_mode: "replace_all".into(),
            tools: vec!["read_file".into()],
            mcp: vec!["mera".into()],
            model_profile: Some("primary".into()),
            body: "Review carefully.".into(),
        };
        write_workspace_agent_profile(dir.path(), &profile).unwrap();
        let listed = list_workspace_agent_profiles(dir.path()).unwrap();
        assert_eq!(listed, vec![profile]);

        fs::write(
            dir.path().join(".tars/workspace.toml"),
            "schema_version = 1\nprovider = \"openai-chat\"\n",
        )
        .unwrap();
        assert!(read_workspace_config(dir.path()).is_err());

        remove_workspace_agent_profile(dir.path(), "reviewer").unwrap();
        assert!(
            list_workspace_agent_profiles(dir.path())
                .unwrap()
                .is_empty()
        );
    }
}
