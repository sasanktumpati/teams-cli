use crate::paths;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

pub const SKILL_NAME: &str = "teams-cli";
pub const SKILL_DESCRIPTION: &str = "Reads, searches, exports, and acts on Microsoft Teams via `teams repl` (sandboxed QuickJS code mode) and `teams` CLI commands.";
const MANAGED_MARKER: &str = ".teams-cli-managed";

pub fn skill_text() -> &'static str {
    include_str!("SKILL.md")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SkillTarget {
    General,
    Codex,
    ClaudeCode,
    Cursor,
    OpenCode,
}

impl SkillTarget {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "general" | "agents" => Ok(Self::General),
            "codex" => Ok(Self::Codex),
            "claude" | "claude-code" => Ok(Self::ClaudeCode),
            "cursor" => Ok(Self::Cursor),
            "opencode" => Ok(Self::OpenCode),
            other => Err(format!(
                "Unknown skill target '{other}'. Use one of: general, codex, claude-code, cursor, opencode."
            )),
        }
    }

    pub fn dir(self, project: bool) -> PathBuf {
        let base = if project {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
        } else {
            paths::home_dir()
        };
        match self {
            Self::General | Self::Codex => base.join(".agents/skills").join(SKILL_NAME),
            Self::ClaudeCode => base.join(".claude/skills").join(SKILL_NAME),
            Self::Cursor => base.join(".cursor/skills").join(SKILL_NAME),
            Self::OpenCode => {
                if project {
                    base.join(".opencode/skills").join(SKILL_NAME)
                } else {
                    base.join(".config/opencode/skills").join(SKILL_NAME)
                }
            }
        }
    }

    fn detect_root(self) -> PathBuf {
        let home = paths::home_dir();
        match self {
            Self::General | Self::Codex => home.join(".agents"),
            Self::ClaudeCode => home.join(".claude"),
            Self::Cursor => home.join(".cursor"),
            Self::OpenCode => home.join(".config/opencode"),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SkillRegistry {
    #[serde(default)]
    installed: BTreeSet<String>,
}

fn registry_path() -> PathBuf {
    paths::home().join("skills.json")
}

fn load_registry() -> SkillRegistry {
    let Ok(bytes) = fs::read(registry_path()) else {
        return SkillRegistry::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn save_registry(reg: &SkillRegistry) -> Result<(), String> {
    let text = serde_json::to_string_pretty(reg).map_err(|e| e.to_string())? + "\n";
    paths::atomic_write_text(&registry_path(), &text).map_err(|e| format!("Failed saving skills registry: {e}"))
}

fn is_managed_dir(dir: &Path) -> bool {
    if dir.join(MANAGED_MARKER).is_file() {
        return true;
    }
    let skill_md = dir.join("SKILL.md");
    if let Ok(content) = fs::read_to_string(skill_md) {
        return content.contains("name: teams-cli") && content.contains("teams repl");
    }
    false
}

fn write_skill_dir(dir: &Path, replace: bool) -> Result<&'static str, String> {
    if dir.exists() && !replace && !is_managed_dir(dir) {
        return Ok("skipped_unmanaged");
    }
    fs::create_dir_all(dir).map_err(|e| format!("Failed creating {}: {e}", dir.display()))?;
    paths::atomic_write_bytes(&dir.join("SKILL.md"), skill_text().as_bytes(), 0o644)
        .map_err(|e| format!("Failed writing {}: {e}", dir.join("SKILL.md").display()))?;
    let refs_dir = dir.join("references");
    fs::create_dir_all(&refs_dir).map_err(|e| format!("Failed creating {}: {e}", refs_dir.display()))?;
    paths::atomic_write_bytes(
        &refs_dir.join("repl.d.ts"),
        crate::repl::repl_types_dts().as_bytes(),
        0o644,
    )
    .map_err(|e| format!("Failed writing {}: {e}", refs_dir.join("repl.d.ts").display()))?;
    let marker = format!("teams-cli {}\n", crate::VERSION);
    paths::atomic_write_bytes(&dir.join(MANAGED_MARKER), marker.as_bytes(), 0o644)
        .map_err(|e| format!("Failed writing marker in {}: {e}", dir.display()))?;
    Ok("installed")
}

pub fn install(targets: &[String], project: bool, auto: bool, replace: bool) -> Result<Value, String> {
    let mut dirs: BTreeSet<PathBuf> = BTreeSet::new();
    if auto && targets.is_empty() {
        for t in [
            SkillTarget::ClaudeCode,
            SkillTarget::Cursor,
            SkillTarget::OpenCode,
            SkillTarget::Codex,
        ] {
            if t.detect_root().is_dir() {
                dirs.insert(t.dir(project));
            }
        }
        if dirs.is_empty() {
            dirs.insert(SkillTarget::General.dir(project));
        }
    } else if targets.is_empty() {
        dirs.insert(SkillTarget::General.dir(project));
    } else {
        for raw in targets {
            let t = SkillTarget::parse(raw)?;
            dirs.insert(t.dir(project));
        }
    }

    let mut reg = load_registry();
    let mut results = Vec::new();
    for dir in dirs {
        let status = write_skill_dir(&dir, replace)?;
        let path_str = dir.display().to_string();
        if status == "installed" {
            reg.installed.insert(path_str.clone());
        }
        results.push(json!({
            "path": path_str,
            "skillFile": dir.join("SKILL.md").display().to_string(),
            "status": status,
        }));
    }
    save_registry(&reg)?;
    Ok(json!({
        "name": SKILL_NAME,
        "version": crate::VERSION,
        "results": results,
    }))
}

pub fn refresh() -> Result<Value, String> {
    let mut reg = load_registry();
    let mut results = Vec::new();
    let mut keep = BTreeSet::new();
    for path_str in &reg.installed {
        let dir = PathBuf::from(path_str);
        if !dir.is_dir() {
            results.push(json!({
                "path": path_str,
                "status": "removed_by_user",
            }));
            continue;
        }
        let status = write_skill_dir(&dir, false)?;
        keep.insert(path_str.clone());
        results.push(json!({
            "path": path_str,
            "skillFile": dir.join("SKILL.md").display().to_string(),
            "status": if status == "installed" { "refreshed" } else { status },
        }));
    }
    reg.installed = keep;
    save_registry(&reg)?;
    Ok(json!({
        "name": SKILL_NAME,
        "version": crate::VERSION,
        "results": results,
    }))
}

pub fn list() -> Value {
    let reg = load_registry();
    let installed: Vec<Value> = reg
        .installed
        .iter()
        .map(|p| {
            let dir = PathBuf::from(p);
            json!({
                "path": p,
                "exists": dir.join("SKILL.md").is_file(),
            })
        })
        .collect();
    json!({
        "name": SKILL_NAME,
        "version": crate::VERSION,
        "description": SKILL_DESCRIPTION,
        "installed": installed,
    })
}
