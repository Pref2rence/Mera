//! Desktop-owned instruction files. TARS freezes skill roots per session,
//! whereas slash commands are rediscovered beside each launch config.
use super::{Result, Settings};
use std::{
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

const IO: &str = "Cannot access Mera's TARS library";
const INVALID: &str = "Invalid instruction file in the TARS library";

#[derive(Clone, PartialEq, Eq)]
pub struct Instruction {
    pub skill: bool,
    pub name: String,
    pub description: String,
    pub body: String,
    pub enabled: bool,
}
#[derive(PartialEq, Eq)]
pub struct Library {
    pub mcp: bool,
    pub items: Vec<Instruction>,
}

fn valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

fn directory(path: &Path, create: bool) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(m) if m.is_dir() => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if create {
                let mut builder = fs::DirBuilder::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                builder.create(path).map_err(|_| IO)?;
            }
            Ok(create)
        }
        _ => Err(IO),
    }
}

fn bucket(skill: bool, enabled: bool) -> &'static str {
    match (skill, enabled) {
        (true, true) => "skills",
        (true, false) => "paused-skills",
        (false, true) => "commands",
        (false, false) => "paused-commands",
    }
}

impl Instruction {
    pub fn trigger(&self) -> String {
        format!("{}{}", if self.skill { '$' } else { '/' }, self.name)
    }
    fn file(&self, root: &Path) -> PathBuf {
        let dir = root.join(bucket(self.skill, self.enabled));
        if self.skill {
            dir.join(&self.name).join("SKILL.md")
        } else {
            dir.join(format!("{}.md", self.name))
        }
    }
    fn markdown(&self) -> Result<String> {
        if !valid(&self.name) {
            return Err("Use lowercase letters, digits and single hyphens (1–64 characters)");
        }
        if self.description.trim().is_empty()
            || self.description.contains(char::is_control)
            || self.description.chars().count() > 512
        {
            return Err("Enter a one-line description up to 512 characters");
        }
        if self.body.trim().is_empty() || self.body.contains('\0') {
            return Err("Enter instructions");
        }
        let name = if self.skill {
            format!("name: {}\n", self.name)
        } else {
            String::new()
        };
        let text = format!(
            "---\n{name}description: {}\n---\n{}",
            serde_json::Value::String(self.description.clone()),
            self.body
        );
        if text.len() > 65536 {
            return Err("Keep the Markdown file under 64 KiB");
        }
        Ok(text)
    }
}

impl Settings {
    fn library_root(&self, create: bool) -> Result<PathBuf> {
        if !self.home.is_absolute() || self.home.starts_with(&self.app_data) {
            return Err(IO);
        }
        directory(&self.home, create)?;
        let root = self.home.join("library");
        directory(&root, create)?;
        Ok(root)
    }
    pub fn library(&self) -> Result<Library> {
        let root = self.library_root(false)?;
        let mcp = match root.join("mcp-off").symlink_metadata() {
            Err(e) if e.kind() == ErrorKind::NotFound => true,
            Ok(m) if m.is_file() => false,
            _ => return Err(IO),
        };
        let mut items = Vec::new();
        for (skill, enabled) in [(true, true), (true, false), (false, true), (false, false)] {
            let dir = root.join(bucket(skill, enabled));
            if !directory(&dir, false)? {
                continue;
            }
            for child in fs::read_dir(&dir).map_err(|_| IO)? {
                let child = child.map_err(|_| IO)?;
                let filename = child.file_name().into_string().map_err(|_| INVALID)?;
                if filename.starts_with('.') {
                    continue;
                }
                let name = if skill {
                    if !directory(&child.path(), false)? {
                        return Err(INVALID);
                    }
                    filename.as_str()
                } else {
                    filename.strip_suffix(".md").ok_or(INVALID)?
                };
                if !valid(name)
                    || items.len() >= 128
                    || items
                        .iter()
                        .any(|v: &Instruction| v.skill == skill && v.name == name)
                {
                    return Err(INVALID);
                }
                let mut item = Instruction {
                    skill,
                    enabled,
                    name: name.into(),
                    body: String::new(),
                    description: String::new(),
                };
                let file = item.file(&root);
                let meta = file.symlink_metadata().map_err(|_| INVALID)?;
                if !meta.is_file() || meta.len() > 65536 {
                    return Err(INVALID);
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if meta.nlink() != 1 {
                        return Err(INVALID);
                    }
                }
                let text = fs::read_to_string(file).map_err(|_| IO)?;
                let (header, body) = text.split_once("\n---\n").ok_or(INVALID)?;
                let desc = header
                    .lines()
                    .last()
                    .and_then(|l| l.strip_prefix("description: "))
                    .ok_or(INVALID)?;
                item.description = serde_json::from_str(desc).map_err(|_| INVALID)?;
                item.body = body.to_owned();
                if item.markdown()? != text {
                    return Err(INVALID);
                }
                items.push(item);
            }
        }
        items.sort_by_key(Instruction::trigger);
        Ok(Library { mcp, items })
    }
    pub fn set_mcp(&self, enabled: bool) -> Result<()> {
        if self.library()?.mcp == enabled {
            return Ok(());
        }
        let marker = self.library_root(true)?.join("mcp-off");
        if enabled {
            fs::remove_file(marker).map_err(|_| IO)
        } else {
            fs::File::create_new(marker).map(|_| ()).map_err(|_| IO)
        }
    }

    pub fn remove_instruction(&self, original: &Instruction) -> Result<()> {
        if !self.library()?.items.contains(original) {
            return Err("Instruction changed. Reopen the library.");
        }
        let root = self.library_root(false)?;
        let path = original.file(&root);
        if original.skill {
            // Remove only the single file we own. Never recursively remove user files.
            let dir = path.parent().ok_or(IO)?;
            if fs::read_dir(dir).map_err(|_| IO)?.count() != 1 {
                return Err("Skill folder contains additional files");
            }
            fs::remove_file(path.as_path()).map_err(|_| IO)?;
            fs::remove_dir(dir).map_err(|_| IO)
        } else {
            fs::remove_file(path).map_err(|_| IO)
        }
    }

    pub fn save_instruction(
        &self,
        item: &Instruction,
        previous: Option<&Instruction>,
    ) -> Result<()> {
        let text = item.markdown()?;
        let lib = self.library()?;
        let existing = lib
            .items
            .iter()
            .find(|i| i.skill == item.skill && i.name == item.name);
        if existing != previous {
            return Err("Name already in use or instruction changed. Reopen the library.");
        }
        if existing.is_none() && lib.items.len() >= 128 {
            return Err("Library limit reached (128)");
        }
        let root = self.library_root(true)?;
        let dir = root.join(bucket(item.skill, item.enabled));
        directory(&dir, true)?;
        let path = item.file(&root);
        if let Some(old) = previous
            && old.enabled != item.enabled
        {
            if old.body != item.body || old.description != item.description {
                return Err("Save edits before toggling");
            }
            let from = old.file(&root);
            return if item.skill {
                fs::rename(from.parent().unwrap(), path.parent().unwrap())
            } else {
                fs::rename(from, path)
            }
            .map_err(|_| IO);
        }
        let mut file = tempfile::NamedTempFile::new_in(&dir).map_err(|_| IO)?;
        file.write_all(text.as_bytes())
            .and_then(|_| file.as_file().sync_all())
            .map_err(|_| IO)?;
        if item.skill && existing.is_none() {
            let tmp = tempfile::tempdir_in(&dir).map_err(|_| IO)?;
            file.persist(tmp.path().join("SKILL.md")).map_err(|_| IO)?;
            fs::rename(tmp.path(), path.parent().unwrap()).map_err(|_| IO)?;
        } else {
            file.persist(path).map_err(|_| IO)?;
        }
        Ok(())
    }

    pub(super) fn project_library(&self, profile: &Path, lib: &Library) -> Result<PathBuf> {
        let skills = self.library_root(true)?.join("skills");
        directory(&skills, true)?;
        let skills = skills.canonicalize().map_err(|_| IO)?;
        let config = profile.join("config.toml");
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(config)
            .map_err(|_| IO)?;
        writeln!(
            file,
            "skill_dirs=[{}]\ninclude_workspace_skills=false",
            toml::Value::String(skills.to_str().ok_or(IO)?.into())
        )
        .map_err(|_| IO)?;
        let commands = profile.join("commands");
        directory(&commands, true)?;
        for item in lib.items.iter().filter(|i| i.enabled && !i.skill) {
            fs::write(commands.join(format!("{}.md", item.name)), item.markdown()?)
                .map_err(|_| IO)?;
        }
        Ok(skills)
    }
}

impl Library {
    pub(super) fn expand_skill(&self, prompt: String) -> String {
        if let Some(line) = prompt.strip_prefix('$') {
            let (name, args) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            if self
                .items
                .iter()
                .any(|i| i.enabled && i.skill && i.name == name)
            {
                return format!(
                    "Call load_skill with name `{name}` and follow its instructions.\n{args}"
                );
            }
        }
        prompt
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn settings(base: &Path) -> Settings {
        Settings {
            home: base.join("agent"),
            app_data: base.join("app"),
            folder: None,
            access: Default::default(),
            binary: base.join("bin"),
        }
    }
    #[test]
    fn desktop_instructions_are_opt_in_and_edits_require_current_content() {
        let tmp = tempfile::tempdir().unwrap();
        let s = settings(tmp.path());
        let mut item = Instruction {
            skill: true,
            name: "test".into(),
            description: "Design: \"items\"".into(),
            body: "test body".into(),
            enabled: true,
        };
        for name in ["..", "foo/bar", "Upper", "bad--name", "-bad"] {
            assert!(
                s.save_instruction(
                    &Instruction {
                        name: name.into(),
                        ..item.clone()
                    },
                    None
                )
                .is_err()
            );
        }
        s.save_instruction(&item, None).unwrap();
        assert!(s.save_instruction(&item, None).is_err());
        let lib = s.library().unwrap();
        assert!(lib.items == vec![item.clone()]);
        for text in ["test", "please $test", "$tester", "/test"] {
            assert_eq!(lib.expand_skill(text.into()), text)
        }
        assert!(lib.expand_skill("$test hello".into()).ends_with("\nhello"));
        let old = item.clone();
        item.body = "edited".into();
        s.save_instruction(&item, Some(&old)).unwrap();
        assert!(s.save_instruction(&old, Some(&old)).is_err());
        let paused = Instruction {
            enabled: false,
            ..item.clone()
        };
        s.save_instruction(&paused, Some(&item)).unwrap();
        assert_eq!(s.library().unwrap().expand_skill("$test".into()), "$test");
        s.save_instruction(&item, Some(&paused)).unwrap();
        assert!(s.remove_instruction(&old).is_err());
        s.remove_instruction(&item).unwrap();
        assert!(s.library().unwrap().items.is_empty());
        s.set_mcp(false).unwrap();
        assert!(!s.library().unwrap().mcp);
        s.set_mcp(true).unwrap();
        assert!(s.library().unwrap().mcp);
    }
    #[cfg(unix)]
    #[test]
    fn library_rejects_linked_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let s = settings(tmp.path());
        let root = s.library_root(true).unwrap();
        std::os::unix::fs::symlink(tmp.path(), root.join("commands")).unwrap();
        assert!(s.library().is_err());
    }
}
