use crate::paths;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Component, Path, PathBuf};

pub const SKILL_NAME: &str = "teams-cli";
const MANAGED_MARKER: &str = ".teams-cli-managed";

pub fn skill_text() -> &'static str {
    include_str!("../skills/teams-cli/SKILL.md")
}

pub fn skill_description() -> &'static str {
    for line in skill_text().lines() {
        if let Some(rest) = line.strip_prefix("description:") {
            let trimmed = rest.trim().trim_matches('"').trim_matches('\'');
            if !trimmed.is_empty() {
                return trimmed;
            }
        }
    }
    "Read, search, export, and act on Microsoft Teams chats, channels, files, meetings, calls, and presence on macOS."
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

    fn is_universal(self) -> bool {
        matches!(self, Self::General | Self::Codex | Self::Cursor | Self::OpenCode)
    }

    fn claude_root(project: bool) -> Result<PathBuf, String> {
        if project {
            let cwd = std::env::current_dir().map_err(|e| format!("Failed reading current directory: {e}"))?;
            return Ok(cwd.join(".claude"));
        }
        if let Some(custom) = std::env::var_os("CLAUDE_CONFIG_DIR")
            && !custom.is_empty()
        {
            return Ok(PathBuf::from(custom));
        }
        Ok(paths::home_dir().join(".claude"))
    }

    fn canonical_dir(project: bool) -> Result<PathBuf, String> {
        let base = if project {
            std::env::current_dir().map_err(|e| format!("Failed reading current directory: {e}"))?
        } else {
            paths::home_dir()
        };
        Ok(base.join(".agents/skills").join(SKILL_NAME))
    }

    pub fn dir(self, project: bool, copy_mode: bool) -> Result<PathBuf, String> {
        if self.is_universal() && !copy_mode {
            return Self::canonical_dir(project);
        }
        let base = if project {
            std::env::current_dir().map_err(|e| format!("Failed reading current directory: {e}"))?
        } else {
            paths::home_dir()
        };
        match self {
            Self::General | Self::Codex => Self::canonical_dir(project),
            Self::ClaudeCode => Ok(Self::claude_root(project)?.join("skills").join(SKILL_NAME)),
            Self::Cursor => Ok(base.join(".cursor/skills").join(SKILL_NAME)),
            Self::OpenCode => {
                if project {
                    Ok(base.join(".opencode/skills").join(SKILL_NAME))
                } else if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
                    && !xdg.is_empty()
                {
                    Ok(PathBuf::from(xdg).join("opencode/skills").join(SKILL_NAME))
                } else {
                    Ok(base.join(".config/opencode/skills").join(SKILL_NAME))
                }
            }
        }
    }

    fn claude_detected(project: bool) -> bool {
        Self::claude_root(project).map(|p| p.is_dir()).unwrap_or(false)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SkillRegistry {
    #[serde(default)]
    installed: BTreeSet<String>,
}

fn registry_path_rw() -> PathBuf {
    paths::home().join("skills.json")
}

fn registry_path_ro() -> PathBuf {
    paths::home_path().join("skills.json")
}

fn load_registry(strict: bool) -> Result<SkillRegistry, String> {
    let path = registry_path_ro();
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(SkillRegistry::default()),
        Err(e) => return Err(format!("Failed reading skills registry metadata: {e}")),
    };
    if !meta.is_file() {
        return Err(format!("Refusing non-regular skills registry at {}", path.display()));
    }
    let bytes = fs::read(&path).map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
    match serde_json::from_slice(&bytes) {
        Ok(reg) => Ok(reg),
        Err(e) if strict => Err(format!(
            "Corrupt skills registry at {} ({e}). Fix or remove it before installing/refreshing skills.",
            path.display()
        )),
        Err(_) => Ok(SkillRegistry::default()),
    }
}

fn save_registry(reg: &SkillRegistry) -> Result<(), String> {
    let text = serde_json::to_string_pretty(reg).map_err(|e| e.to_string())? + "\n";
    paths::atomic_write_text(&registry_path_rw(), &text).map_err(|e| format!("Failed saving skills registry: {e}"))
}

fn ensure_no_symlink_dir(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!("Refusing to follow symlink at {}", path.display())),
        Ok(meta) if !meta.is_dir() => Err(format!("Refusing non-directory at {}", path.display())),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Failed inspecting {}: {e}", path.display())),
    }
}

fn is_managed_dir(dir: &Path) -> bool {
    matches!(
        fs::symlink_metadata(dir.join(MANAGED_MARKER)),
        Ok(m) if m.is_file()
    )
}

fn write_skill_dir(dir: &Path, replace: bool) -> Result<&'static str, String> {
    if let Some(parent) = dir.parent() {
        ensure_no_symlink_dir(parent)?;
    }
    ensure_no_symlink_dir(dir)?;
    if dir.exists() && !replace && !is_managed_dir(dir) {
        return Ok("skipped_unmanaged");
    }
    fs::create_dir_all(dir).map_err(|e| format!("Failed creating {}: {e}", dir.display()))?;
    ensure_no_symlink_dir(dir)?;
    let refs_dir = dir.join("references");
    ensure_no_symlink_dir(&refs_dir)?;
    fs::create_dir_all(&refs_dir).map_err(|e| format!("Failed creating {}: {e}", refs_dir.display()))?;
    ensure_no_symlink_dir(&refs_dir)?;

    paths::atomic_write_bytes(&dir.join("SKILL.md"), skill_text().as_bytes(), 0o644)
        .map_err(|e| format!("Failed writing {}: {e}", dir.join("SKILL.md").display()))?;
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

fn relative_path(from_dir: &Path, to_path: &Path) -> PathBuf {
    let from_comps: Vec<Component<'_>> = from_dir.components().collect();
    let to_comps: Vec<Component<'_>> = to_path.components().collect();
    let mut common = 0;
    while common < from_comps.len() && common < to_comps.len() && from_comps[common] == to_comps[common] {
        common += 1;
    }
    let mut rel = PathBuf::new();
    for _ in common..from_comps.len() {
        rel.push("..");
    }
    for c in &to_comps[common..] {
        rel.push(c.as_os_str());
    }
    rel
}

fn link_to_canonical(link_path: &Path, canonical_dir: &Path, replace: bool) -> Result<&'static str, String> {
    let Some(parent) = link_path.parent() else {
        return Err(format!("Invalid skill path {}", link_path.display()));
    };
    fs::create_dir_all(parent).map_err(|e| format!("Failed creating {}: {e}", parent.display()))?;
    let real_parent = fs::canonicalize(parent).map_err(|e| format!("Failed resolving {}: {e}", parent.display()))?;
    let real_canonical =
        fs::canonicalize(canonical_dir).map_err(|e| format!("Failed resolving {}: {e}", canonical_dir.display()))?;
    if real_parent.join(SKILL_NAME) == real_canonical {
        return Ok("linked");
    }

    match fs::symlink_metadata(link_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let points_same = fs::canonicalize(link_path).ok().as_deref() == Some(real_canonical.as_path());
            if points_same {
                return Ok("linked");
            }
            if !replace {
                return Ok("skipped_unmanaged");
            }
            fs::remove_file(link_path).map_err(|e| format!("Failed replacing symlink {}: {e}", link_path.display()))?;
        }
        Ok(meta) if meta.is_dir() => {
            if !is_managed_dir(link_path) && !replace {
                return Ok("skipped_unmanaged");
            }
            fs::remove_dir_all(link_path)
                .map_err(|e| format!("Failed replacing directory {}: {e}", link_path.display()))?;
        }
        Ok(_) => {
            if !replace {
                return Ok("skipped_unmanaged");
            }
            fs::remove_file(link_path).map_err(|e| format!("Failed replacing file {}: {e}", link_path.display()))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("Failed inspecting {}: {e}", link_path.display())),
    }

    let rel = relative_path(&real_parent, &real_canonical);
    match symlink(&rel, link_path) {
        Ok(()) => Ok("linked"),
        Err(_) => write_skill_dir(link_path, replace),
    }
}

pub fn install(targets: &[String], project: bool, auto: bool, copy_mode: bool, replace: bool) -> Result<Value, String> {
    let mut parsed_targets: BTreeSet<SkillTarget> = BTreeSet::new();
    if auto && !targets.is_empty() {
        return Err("Specify either --auto or --target, not both.".into());
    }
    if auto {
        parsed_targets.insert(SkillTarget::General);
        if SkillTarget::claude_detected(project) {
            parsed_targets.insert(SkillTarget::ClaudeCode);
        }
    } else if targets.is_empty() {
        parsed_targets.insert(SkillTarget::General);
    } else {
        for raw in targets {
            parsed_targets.insert(SkillTarget::parse(raw)?);
        }
    }

    let mut reg = load_registry(true)?;
    let mut results = Vec::new();
    let canonical = SkillTarget::canonical_dir(project)?;

    let needs_canonical = !copy_mode
        || parsed_targets
            .iter()
            .any(|t| matches!(t, SkillTarget::General | SkillTarget::Codex));
    if needs_canonical {
        let status = write_skill_dir(&canonical, replace)?;
        let path_str = canonical.display().to_string();
        if status == "installed" {
            reg.installed.insert(path_str.clone());
            save_registry(&reg)?;
        }
        results.push(json!({
            "path": path_str,
            "skillFile": canonical.join("SKILL.md").display().to_string(),
            "status": status,
        }));
    }

    for t in parsed_targets {
        let dir = t.dir(project, copy_mode)?;
        if dir == canonical {
            continue;
        }
        let status = if copy_mode {
            write_skill_dir(&dir, replace)?
        } else {
            link_to_canonical(&dir, &canonical, replace)?
        };
        let path_str = dir.display().to_string();
        if status == "installed" {
            reg.installed.insert(path_str.clone());
            save_registry(&reg)?;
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

pub fn has_installed_skills() -> bool {
    load_registry(false).map(|r| !r.installed.is_empty()).unwrap_or(false)
}

pub fn refresh() -> Result<Value, String> {
    let mut reg = load_registry(true)?;
    let mut results = Vec::new();
    let mut keep = BTreeSet::new();
    let paths_snapshot: Vec<String> = reg.installed.iter().cloned().collect();
    for path_str in paths_snapshot {
        let dir = PathBuf::from(&path_str);
        match fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                results.push(json!({
                    "path": path_str,
                    "status": "removed_by_user",
                }));
                continue;
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                results.push(json!({
                    "path": path_str,
                    "status": "skipped_symlink",
                }));
                continue;
            }
            Ok(meta) if !meta.is_dir() => {
                results.push(json!({
                    "path": path_str,
                    "status": "skipped_non_directory",
                }));
                continue;
            }
            Err(e) => {
                reg.installed = keep;
                let _ = save_registry(&reg);
                return Err(format!("Failed inspecting {}: {e}", dir.display()));
            }
            Ok(_) => {}
        }
        let status = match write_skill_dir(&dir, false) {
            Ok(st) => st,
            Err(e) => {
                reg.installed = keep;
                let _ = save_registry(&reg);
                return Err(e);
            }
        };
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
    let reg = load_registry(false).unwrap_or_default();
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
        "description": skill_description(),
        "installed": installed,
    })
}
