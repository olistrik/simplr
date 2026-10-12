//! Config lives in `~/.config/simplr/`:
//! - `config.toml`: non-secret settings (`base_url`, `employee_id`, optional
//!   `model`, optional `week_hours` (default 32), optional `[plane]` and
//!   `[gitlab]` sections).
//! - `credentials`: `api_key=…` / `api_secret=…` (Simplicate) and optional
//!   `plane_api_key=…` / `gitlab_token=…` lines, kept out of the config so it can be mode 600 and
//!   never end up in a dotfiles repo.
//! - `rules.md`: your registration conventions. Claude reads it every session
//!   and appends to it when you correct it.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
struct FileConfig {
    base_url: String,
    /// Simplicate API keys are org-level, so there's no "who am I"; we have to
    /// say which employee we are.
    employee_id: String,
    /// Model alias or id passed to `claude --model`.
    #[serde(default = "default_model")]
    model: String,
    /// Hours to register each week; `/submit` warns below it.
    #[serde(default = "default_week_hours")]
    week_hours: f64,
    #[serde(default)]
    plane: FilePlane,
    #[serde(default)]
    gitlab: FileGitLab,
}

#[derive(Debug, Deserialize)]
struct FileGitLab {
    #[serde(default = "default_gitlab_url")]
    base_url: String,
}

impl Default for FileGitLab {
    fn default() -> Self {
        Self {
            base_url: default_gitlab_url(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct FilePlane {
    #[serde(default = "default_plane_url")]
    base_url: String,
    #[serde(default = "default_plane_workspace")]
    workspace: String,
}

impl Default for FilePlane {
    fn default() -> Self {
        Self {
            base_url: default_plane_url(),
            workspace: default_plane_workspace(),
        }
    }
}

fn default_model() -> String {
    "haiku".into()
}

fn default_week_hours() -> f64 {
    32.0
}

fn default_plane_url() -> String {
    "https://api.plane.so".into()
}

fn default_gitlab_url() -> String {
    "https://gitlab.com".into()
}

fn default_plane_workspace() -> String {
    "researchable".into()
}

#[derive(Debug, Clone)]
pub struct Config {
    pub base_url: String,
    pub employee_id: String,
    pub model: String,
    pub week_hours: f64,
    pub api_key: String,
    pub api_secret: String,
    /// Set when `plane_api_key` is in the credentials file.
    pub plane: Option<PlaneConfig>,
    /// Set when `gitlab_token` is in the credentials file.
    pub gitlab: Option<GitLabConfig>,
}

#[derive(Debug, Clone)]
pub struct GitLabConfig {
    pub base_url: String,
    pub token: String,
}

#[derive(Debug, Clone)]
pub struct PlaneConfig {
    pub base_url: String,
    pub workspace: String,
    pub api_key: String,
}

pub fn dir() -> Result<PathBuf> {
    Ok(dirs::config_dir().context("no config dir")?.join("simplr"))
}

pub fn rules_path() -> Result<PathBuf> {
    Ok(dir()?.join("rules.md"))
}

pub fn load() -> Result<Config> {
    let dir = dir()?;
    let cfg_path = dir.join("config.toml");
    let raw = std::fs::read_to_string(&cfg_path).with_context(|| format!("reading {}", cfg_path.display()))?;
    let file: FileConfig = toml::from_str(&raw).with_context(|| format!("parsing {}", cfg_path.display()))?;
    let creds = read_credentials(&dir.join("credentials"))?;
    Ok(Config {
        base_url: file.base_url.trim_end_matches('/').to_string(),
        employee_id: file.employee_id,
        model: file.model,
        week_hours: file.week_hours,
        api_key: creds.api_key,
        api_secret: creds.api_secret,
        plane: creds.plane_api_key.map(|api_key| PlaneConfig {
            base_url: file.plane.base_url.trim_end_matches('/').to_string(),
            workspace: file.plane.workspace,
            api_key,
        }),
        gitlab: creds.gitlab_token.map(|token| GitLabConfig {
            base_url: file.gitlab.base_url.trim_end_matches('/').to_string(),
            token,
        }),
    })
}

struct Credentials {
    api_key: String,
    api_secret: String,
    plane_api_key: Option<String>,
    gitlab_token: Option<String>,
}

fn read_credentials(path: &Path) -> Result<Credentials> {
    let raw = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let (mut key, mut secret, mut plane, mut gitlab) = (None, None, None, None);
    for line in raw.lines() {
        match line.split_once('=').map(|(k, v)| (k.trim(), v.trim())) {
            Some(("api_key", v)) if !v.is_empty() => key = Some(v.to_string()),
            Some(("api_secret", v)) if !v.is_empty() => secret = Some(v.to_string()),
            Some(("plane_api_key", v)) if !v.is_empty() => plane = Some(v.to_string()),
            Some(("gitlab_token", v)) if !v.is_empty() => gitlab = Some(v.to_string()),
            _ => {}
        }
    }
    match (key, secret) {
        (Some(api_key), Some(api_secret)) => Ok(Credentials {
            api_key,
            api_secret,
            plane_api_key: plane,
            gitlab_token: gitlab,
        }),
        _ => bail!("{} needs both api_key= and api_secret= lines", path.display()),
    }
}

/// Reads `rules.md`, seeding it with the default conventions on first run.
pub fn load_rules() -> Result<String> {
    let path = rules_path()?;
    if !path.exists() {
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, include_str!("default_rules.md"))?;
    }
    Ok(std::fs::read_to_string(path)?)
}

pub fn append_rule(rule: &str) -> Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(rules_path()?)?;
    writeln!(f, "- {}", rule.trim())?;
    Ok(())
}
