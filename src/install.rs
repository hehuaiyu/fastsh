use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use serde_json::{json, Map, Value};

use crate::agents::{
    AgentHookKind, ConfigKindSpec, DetectMode, HomeBase, JsonServerShape, RuleFormat, RuleNaming,
    AGENTS,
};

pub(crate) fn env_flag_str_enabled(v: &str) -> bool {
    let t = v.trim().to_ascii_lowercase();
    !t.is_empty() && !matches!(t.as_str(), "0" | "false" | "no" | "off")
}

pub(crate) fn env_flag_enabled(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .is_some_and(|v| env_flag_str_enabled(&v))
}

fn atomic_write_text(path: &Path, content: &str) -> Result<(), String> {
    crate::atomic_fs::write_atomic_durable(path, content.as_bytes(), None, false)
        .map(|_| ())
        .map_err(|e| format!("write error: {e}"))
}

fn strip_bom(s: &str) -> &str {
    s.strip_prefix('\u{FEFF}').unwrap_or(s)
}

#[derive(Debug, Clone)]
pub struct HomePaths {
    pub user_profile: PathBuf,
    pub appdata: PathBuf,
    pub local_appdata: PathBuf,
    pub xdg_config: PathBuf,
    pub hermes_home: PathBuf,
    /// Codex CLI directory: `CODEX_HOME` (with `~` expansion), else `%USERPROFILE%\.codex`.
    pub codex_home: PathBuf,
    /// Directory holding Claude Code's `.claude.json`: `CLAUDE_CONFIG_DIR` (with `~` expansion), else `%USERPROFILE%`.
    pub claude_json_dir: PathBuf,
    /// Claude Code config directory for `rules\` and `settings.json`: `CLAUDE_CONFIG_DIR`, else `%USERPROFILE%\.claude`.
    pub claude_config_dir: PathBuf,
    /// Pi agent directory: `PI_CODING_AGENT_DIR` (with `~` expansion), else `%USERPROFILE%\.pi\agent`.
    pub pi_agent_home: PathBuf,
    /// Oh-My-Pi agent directory: `PI_CONFIG_DIR` (default `.omp`) + optional `OMP_PROFILE` -> `.../agent`.
    pub omp_agent_home: PathBuf,
    /// OpenClaw state directory: `OPENCLAW_STATE_DIR` (with `~` expansion), else
    /// `<OPENCLAW_HOME|%USERPROFILE%>\.openclaw-<OPENCLAW_PROFILE>` for a named profile, else `...\.openclaw`.
    pub openclaw_home: PathBuf,
    /// OpenClaw workspace (holds `AGENTS.md`): `OPENCLAW_WORKSPACE_DIR` (used verbatim, no `~` expansion,
    /// matching OpenClaw), else `<openclaw_home>\workspace`.
    pub openclaw_workspace: PathBuf,
    /// Explicit OpenClaw config file from `OPENCLAW_CONFIG_PATH` (with `~` expansion); `None` uses
    /// `<openclaw_home>\openclaw.json`.
    pub openclaw_config_path: Option<PathBuf>,
    /// MiniMax Code data directory: `MINIMAX_DATA_DIR` > `MAVIS_DATA_DIR` (with `~` expansion), else
    /// `%USERPROFILE%\.minimax-<MINIMAX_PROFILE>` for a named profile, else `%USERPROFILE%\.minimax`.
    pub minimax_home: PathBuf,
    /// Kimi Code directory: `KIMI_CODE_HOME` (with `~` expansion), else `%USERPROFILE%\.kimi-code`.
    pub kimi_code_home: PathBuf,
    /// Copilot CLI directory: `COPILOT_HOME` (with `~` expansion), else `%USERPROFILE%\.copilot`.
    pub copilot_home: PathBuf,
    /// CodeBuddy directory: `CODEBUDDY_CONFIG_DIR` (with `~` expansion), else `%USERPROFILE%\.codebuddy`.
    pub codebuddy_home: PathBuf,
    /// Qoder CLI directory: `QODER_CONFIG_DIR` (with `~` expansion), else `%USERPROFILE%\.qoder`.
    pub qoder_home: PathBuf,
    /// Strata home directory: `STRATA_HOME` (with `~` expansion), else `%USERPROFILE%\.strata`.
    /// Its embedded DSH harness home lives at `<strata_home>\data\agent\home`.
    pub strata_home: PathBuf,
    /// AtomCode home directory: `ATOMCODE_HOME` (with `~` expansion), else `%USERPROFILE%\.atomcode`.
    pub atomcode_home: PathBuf,
    /// T3 Code home directory: `T3CODE_HOME` (with `~` expansion), else `%USERPROFILE%\.t3`.
    pub t3code_home: PathBuf,
    /// Optional explicit DSH profile name (`DSH_PROFILE` or `--profile <name>`).
    pub dsh_profile: Option<String>,
}

fn validate_dsh_profile_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.ends_with('.')
        || trimmed.len() > 64
        || trimmed
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn dsh_profile_label(profile: &str) -> Cow<'static, str> {
    match profile.to_ascii_lowercase().as_str() {
        "web" => Cow::Borrowed("DSH"),
        "desktop" => Cow::Borrowed("DSH Desktop"),
        "tui" => Cow::Borrowed("DSH TUI"),
        "headless" => Cow::Borrowed("DSH Headless"),
        _ => Cow::Owned(format!("DSH ({profile})")),
    }
}

fn dsh_profile_rank(profile: &str) -> u8 {
    match profile.to_ascii_lowercase().as_str() {
        "desktop" => 0,
        "web" => 1,
        "tui" => 2,
        "headless" => 3,
        _ => 4,
    }
}

/// Discovers DSH profiles under `<user_profile>/.dsh/profiles/*`.
///
/// Precedence:
/// 1. Explicit `pinned_profile` (`--profile` or `DSH_PROFILE`) when `honor_pinned` is true.
/// 2. Every profile subdirectory containing `cordis.patch.yml` (sorted most-recently-modified first).
/// 3. Existing profile subdirectories without `cordis.patch.yml` yet (sorted most-recently-modified first).
/// 4. Fallback to `web` (`detected = dsh_dir.is_dir()`).
fn discover_dsh_profiles(
    dsh_profiles: &Path,
    dsh_dir: &Path,
    file_name: &str,
    pinned_profile: Option<&str>,
    honor_pinned: bool,
) -> Vec<(Cow<'static, str>, PathBuf, bool)> {
    if honor_pinned {
        if let Some(pinned) = pinned_profile.and_then(validate_dsh_profile_name) {
            let prof_dir = dsh_profiles.join(&pinned);
            let path = prof_dir.join(file_name);
            let detected = path.is_file() || prof_dir.is_dir() || dsh_dir.is_dir();
            return vec![(dsh_profile_label(&pinned), path, detected)];
        }
    }

    let mut with_cfg: Vec<(SystemTime, u8, String, PathBuf)> = Vec::new();
    let mut dirs_only: Vec<(SystemTime, u8, String, PathBuf)> = Vec::new();
    if let Ok(entries) = fs::read_dir(dsh_profiles) {
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            let Some(raw_name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Some(profile) = validate_dsh_profile_name(&raw_name) else {
                continue;
            };
            let prof_dir = entry.path();
            let cfg_path = prof_dir.join(file_name);
            let rank = dsh_profile_rank(&profile);
            if cfg_path.is_file() {
                let mtime = fs::metadata(&cfg_path)
                    .and_then(|m| m.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                with_cfg.push((mtime, rank, profile, cfg_path));
            } else {
                let mtime = fs::metadata(&prof_dir)
                    .and_then(|m| m.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                dirs_only.push((mtime, rank, profile, cfg_path));
            }
        }
    }

    let sort_profiles = |rows: &mut Vec<(SystemTime, u8, String, PathBuf)>| {
        rows.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.to_ascii_lowercase().cmp(&b.2.to_ascii_lowercase()))
        });
    };

    if !with_cfg.is_empty() {
        sort_profiles(&mut with_cfg);
        return with_cfg
            .into_iter()
            .map(|(_, _, profile, path)| (dsh_profile_label(&profile), path, true))
            .collect();
    }
    if !dirs_only.is_empty() {
        sort_profiles(&mut dirs_only);
        return dirs_only
            .into_iter()
            .map(|(_, _, profile, path)| (dsh_profile_label(&profile), path, true))
            .collect();
    }

    let default_path = dsh_profiles.join("web").join(file_name);
    vec![(Cow::Borrowed("DSH"), default_path, dsh_dir.is_dir())]
}

fn resolve_omp_agent_home(
    user_profile: &Path,
    pi_config_dir: Option<&str>,
    omp_profile: Option<&str>,
) -> PathBuf {
    let config_dir = pi_config_dir
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && *s != "."
                && *s != ".."
                && !s.contains('/')
                && !s.contains('\\')
        })
        .unwrap_or(".omp");

    let valid_profile = omp_profile.map(str::trim).filter(|p| {
        if p.is_empty()
            || *p == "default"
            || *p == "."
            || *p == ".."
            || p.ends_with('.')
            || p.len() > 64
        {
            return false;
        }
        let mut chars = p.bytes();
        let Some(first) = chars.next() else {
            return false;
        };
        if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
            return false;
        }
        chars.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
    });

    let base = user_profile.join(config_dir);
    match valid_profile {
        Some(profile) => base.join("profiles").join(profile).join("agent"),
        None => base.join("agent"),
    }
}

fn resolve_env_home(user_profile: &Path, env_val: Option<&str>, default_dir: &str) -> PathBuf {
    env_val
        .and_then(|v| expand_tilde_env(v, user_profile))
        .unwrap_or_else(|| user_profile.join(default_dir))
}

fn resolve_codex_home(user_profile: &Path, codex_home_env: Option<&str>) -> PathBuf {
    resolve_env_home(user_profile, codex_home_env, ".codex")
}

/// Validates a named profile used as a directory suffix (`.openclaw-<p>`, `.minimax-<p>`).
/// Returns `None` for empty, `default`, or path-unsafe names so the unsuffixed default is used.
fn named_profile_suffix(raw: Option<&str>) -> Option<String> {
    raw.and_then(validate_dsh_profile_name)
        .filter(|p| !p.eq_ignore_ascii_case("default"))
}

fn resolve_openclaw_home(
    user_profile: &Path,
    openclaw_home_env: Option<&str>,
    state_dir_env: Option<&str>,
    profile_env: Option<&str>,
) -> PathBuf {
    if let Some(p) = state_dir_env.and_then(|v| expand_tilde_env(v, user_profile)) {
        return p;
    }
    let home = openclaw_home_env
        .and_then(|v| expand_tilde_env(v, user_profile))
        .unwrap_or_else(|| user_profile.to_path_buf());
    match named_profile_suffix(profile_env) {
        Some(profile) => home.join(format!(".openclaw-{profile}")),
        None => home.join(".openclaw"),
    }
}

fn resolve_openclaw_workspace(state_dir: &Path, workspace_env: Option<&str>) -> PathBuf {
    workspace_env
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state_dir.join("workspace"))
}

fn resolve_minimax_home(
    user_profile: &Path,
    data_dir_env: Option<&str>,
    mavis_data_dir_env: Option<&str>,
    profile_env: Option<&str>,
) -> PathBuf {
    if let Some(p) = data_dir_env
        .and_then(|v| expand_tilde_env(v, user_profile))
        .or_else(|| mavis_data_dir_env.and_then(|v| expand_tilde_env(v, user_profile)))
    {
        return p;
    }
    match named_profile_suffix(profile_env) {
        Some(profile) => user_profile.join(format!(".minimax-{profile}")),
        None => user_profile.join(".minimax"),
    }
}

/// Returns `(claude_json_dir, claude_config_dir)`.
///
/// Claude Code keeps `.claude.json` in the user profile and `rules\` / `settings.json`
/// in `~\.claude` by default. When `CLAUDE_CONFIG_DIR` is set, all of them live in that directory.
fn resolve_claude_dirs(user_profile: &Path, claude_config_dir_env: Option<&str>) -> (PathBuf, PathBuf) {
    match claude_config_dir_env.and_then(|v| expand_tilde_env(v, user_profile)) {
        Some(dir) => (dir.clone(), dir),
        None => (user_profile.to_path_buf(), user_profile.join(".claude")),
    }
}

fn expand_tilde_env(raw: &str, user_profile: &Path) -> Option<PathBuf> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if t == "~" {
        return Some(user_profile.to_path_buf());
    }
    if let Some(rest) = t.strip_prefix("~/").or_else(|| t.strip_prefix("~\\")) {
        return Some(if rest.is_empty() {
            user_profile.to_path_buf()
        } else {
            user_profile.join(rest)
        });
    }
    Some(PathBuf::from(t))
}

impl HomePaths {
    pub fn from_env() -> Result<Self, String> {
        let user_profile = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
            .ok_or_else(|| "cannot determine USERPROFILE".to_string())?;
        let appdata = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| user_profile.join("AppData").join("Roaming"));
        let local_appdata = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| user_profile.join("AppData").join("Local"));
        let xdg_config = std::env::var("XDG_CONFIG_HOME")
            .ok()
            .and_then(|v| expand_tilde_env(&v, &user_profile))
            .unwrap_or_else(|| user_profile.join(".config"));
        let hermes_home = std::env::var("HERMES_HOME")
            .ok()
            .and_then(|v| expand_tilde_env(&v, &user_profile))
            .unwrap_or_else(|| {
                #[cfg(windows)]
                {
                    local_appdata.join("hermes")
                }
                #[cfg(not(windows))]
                {
                    user_profile.join(".hermes")
                }
            });
        let codex_home_env = std::env::var("CODEX_HOME").ok();
        let codex_home = resolve_codex_home(&user_profile, codex_home_env.as_deref());
        let claude_config_dir_env = std::env::var("CLAUDE_CONFIG_DIR").ok();
        let (claude_json_dir, claude_config_dir) =
            resolve_claude_dirs(&user_profile, claude_config_dir_env.as_deref());
        let pi_agent_home = std::env::var("PI_CODING_AGENT_DIR")
            .ok()
            .and_then(|v| expand_tilde_env(&v, &user_profile))
            .unwrap_or_else(|| user_profile.join(".pi").join("agent"));
        let pi_config_dir = std::env::var("PI_CONFIG_DIR").ok();
        let omp_profile = std::env::var("OMP_PROFILE").ok();
        let omp_agent_home = resolve_omp_agent_home(
            &user_profile,
            pi_config_dir.as_deref(),
            omp_profile.as_deref(),
        );
        let openclaw_home = resolve_openclaw_home(
            &user_profile,
            std::env::var("OPENCLAW_HOME").ok().as_deref(),
            std::env::var("OPENCLAW_STATE_DIR").ok().as_deref(),
            std::env::var("OPENCLAW_PROFILE").ok().as_deref(),
        );
        let openclaw_workspace = resolve_openclaw_workspace(
            &openclaw_home,
            std::env::var("OPENCLAW_WORKSPACE_DIR").ok().as_deref(),
        );
        let openclaw_config_path = std::env::var("OPENCLAW_CONFIG_PATH")
            .ok()
            .and_then(|v| expand_tilde_env(&v, &user_profile));
        let minimax_home = resolve_minimax_home(
            &user_profile,
            std::env::var("MINIMAX_DATA_DIR").ok().as_deref(),
            std::env::var("MAVIS_DATA_DIR").ok().as_deref(),
            std::env::var("MINIMAX_PROFILE").ok().as_deref(),
        );
        let kimi_code_home = resolve_env_home(
            &user_profile,
            std::env::var("KIMI_CODE_HOME").ok().as_deref(),
            ".kimi-code",
        );
        let copilot_home = resolve_env_home(
            &user_profile,
            std::env::var("COPILOT_HOME").ok().as_deref(),
            ".copilot",
        );
        let codebuddy_home = resolve_env_home(
            &user_profile,
            std::env::var("CODEBUDDY_CONFIG_DIR").ok().as_deref(),
            ".codebuddy",
        );
        let qoder_home = resolve_env_home(
            &user_profile,
            std::env::var("QODER_CONFIG_DIR").ok().as_deref(),
            ".qoder",
        );
        let strata_home = resolve_env_home(
            &user_profile,
            std::env::var("STRATA_HOME").ok().as_deref(),
            ".strata",
        );
        let atomcode_home = resolve_env_home(
            &user_profile,
            std::env::var("ATOMCODE_HOME").ok().as_deref(),
            ".atomcode",
        );
        let t3code_home = resolve_env_home(
            &user_profile,
            std::env::var("T3CODE_HOME").ok().as_deref(),
            ".t3",
        );
        let dsh_profile = std::env::var("DSH_PROFILE")
            .ok()
            .and_then(|v| validate_dsh_profile_name(&v));
        Ok(Self {
            user_profile,
            appdata,
            local_appdata,
            xdg_config,
            hermes_home,
            codex_home,
            claude_json_dir,
            claude_config_dir,
            pi_agent_home,
            omp_agent_home,
            openclaw_home,
            openclaw_workspace,
            openclaw_config_path,
            minimax_home,
            kimi_code_home,
            copilot_home,
            codebuddy_home,
            qoder_home,
            strata_home,
            atomcode_home,
            t3code_home,
            dsh_profile,
        })
    }

    fn resolve_base(&self, base: HomeBase) -> &Path {
        match base {
            HomeBase::UserProfile => &self.user_profile,
            HomeBase::AppData => &self.appdata,
            HomeBase::XdgConfig => &self.xdg_config,
            HomeBase::HermesHome => &self.hermes_home,
            HomeBase::CodexHome => &self.codex_home,
            HomeBase::ClaudeJsonDir => &self.claude_json_dir,
            HomeBase::ClaudeConfigDir => &self.claude_config_dir,
            HomeBase::PiAgentHome => &self.pi_agent_home,
            HomeBase::OmpAgentHome => &self.omp_agent_home,
            HomeBase::OpenClawHome => &self.openclaw_home,
            HomeBase::OpenClawWorkspace => &self.openclaw_workspace,
            HomeBase::MinimaxHome => &self.minimax_home,
            HomeBase::KimiCodeHome => &self.kimi_code_home,
            HomeBase::CopilotHome => &self.copilot_home,
            HomeBase::CodeBuddyHome => &self.codebuddy_home,
            HomeBase::QoderHome => &self.qoder_home,
            HomeBase::StrataHome => &self.strata_home,
            HomeBase::AtomCodeHome => &self.atomcode_home,
        }
    }

    /// Explicit config-file override for a home base (currently only `OPENCLAW_CONFIG_PATH`).
    fn config_file_override(&self, base: HomeBase) -> Option<&Path> {
        match base {
            HomeBase::OpenClawHome => self.openclaw_config_path.as_deref(),
            _ => None,
        }
    }

    fn join_rel(&self, base: HomeBase, segs: &[&str]) -> PathBuf {
        let mut p = self.resolve_base(base).to_path_buf();
        for seg in segs {
            p.push(seg);
        }
        p
    }
}

#[derive(Debug, Clone, Copy)]
enum TargetConfigKind {
    Spec(ConfigKindSpec),
    T3Stdio { path: &'static [&'static str] },
}

#[derive(Debug, Clone)]
struct AgentTarget {
    id: &'static str,
    canonical_name: &'static str,
    name: Cow<'static, str>,
    default_preset: Option<&'static str>,
    config_path: PathBuf,
    detected: bool,
    kind: TargetConfigKind,
}

/// Picks `preferred_alt` if it exists, else `file_name` if it exists, else `legacy` if it exists,
/// else `file_name` (new configs are always created under `file_name`).
fn resolve_config_file(
    dir: &Path,
    file_name: &str,
    preferred_alt: Option<&str>,
    legacy: Option<&str>,
) -> PathBuf {
    if let Some(alt) = preferred_alt {
        let alt_path = dir.join(alt);
        if alt_path.is_file() {
            return alt_path;
        }
    }
    let primary = dir.join(file_name);
    if primary.is_file() {
        return primary;
    }
    if let Some(legacy) = legacy {
        let legacy_path = dir.join(legacy);
        if legacy_path.is_file() {
            return legacy_path;
        }
    }
    primary
}

fn detect_targets(homes: &HomePaths) -> Vec<AgentTarget> {
    detect_targets_with_opts(homes, true)
}

fn detect_targets_with_opts(homes: &HomePaths, honor_pinned_profile: bool) -> Vec<AgentTarget> {
    let mut targets = Vec::new();

    for spec in AGENTS {
        let cfg = &spec.config;
        match cfg.detect_mode {
            DetectMode::AntigravityDual => {
                // Antigravity 2.0 shares one config (~/.gemini/config/mcp_config.json) across the
                // App (~/.gemini/antigravity), `agy` CLI (~/.gemini/antigravity-cli), and IDE
                // (~/.gemini/antigravity-ide). A plain Gemini CLI home (~/.gemini with only
                // settings.json) is not Antigravity. An existing legacy
                // ~/.gemini/antigravity/mcp_config.json stays updated as a second target.
                let gemini_dir = homes.user_profile.join(".gemini");
                let agy_cfg_dir = homes.join_rel(cfg.base, cfg.rel_dir);
                let agy_cfg_file = agy_cfg_dir.join(cfg.file_name);
                let agy_app_dir = gemini_dir.join("antigravity");
                let agy_legacy_file = agy_app_dir.join(cfg.file_name);
                let detected = agy_cfg_file.is_file()
                    || agy_cfg_dir.is_dir()
                    || agy_app_dir.is_dir()
                    || gemini_dir.join("antigravity-cli").is_dir()
                    || gemini_dir.join("antigravity-ide").is_dir();
                targets.push(AgentTarget {
                    id: spec.id,
                    canonical_name: spec.display_name,
                    name: Cow::Borrowed(cfg.label),
                    default_preset: spec.default_preset,
                    config_path: agy_cfg_file,
                    detected,
                    kind: TargetConfigKind::Spec(cfg.kind),
                });
                if agy_legacy_file.is_file() {
                    targets.push(AgentTarget {
                        id: spec.id,
                        canonical_name: spec.display_name,
                        name: Cow::Borrowed("Antigravity IDE"),
                        default_preset: spec.default_preset,
                        config_path: agy_legacy_file,
                        detected: true,
                        kind: TargetConfigKind::Spec(cfg.kind),
                    });
                }
            }
            DetectMode::DshProfiles => {
                let dsh_profiles = homes.join_rel(cfg.base, cfg.rel_dir);
                let dsh_dir = dsh_profiles.parent().unwrap_or(&homes.user_profile);
                for (name, path, detected) in discover_dsh_profiles(
                    &dsh_profiles,
                    dsh_dir,
                    cfg.file_name,
                    homes.dsh_profile.as_deref(),
                    honor_pinned_profile,
                ) {
                    targets.push(AgentTarget {
                        id: spec.id,
                        canonical_name: spec.display_name,
                        name,
                        default_preset: spec.default_preset,
                        config_path: path,
                        detected,
                        kind: TargetConfigKind::Spec(cfg.kind),
                    });
                }
            }
            DetectMode::FileOnly => {
                let cfg_dir = homes.join_rel(cfg.base, cfg.rel_dir);
                let cfg_path = resolve_config_file(
                    &cfg_dir,
                    cfg.file_name,
                    cfg.preferred_alt_file_name,
                    cfg.legacy_file_name,
                );
                targets.push(AgentTarget {
                    id: spec.id,
                    canonical_name: spec.display_name,
                    name: Cow::Borrowed(cfg.label),
                    default_preset: spec.default_preset,
                    detected: cfg_path.is_file(),
                    config_path: cfg_path,
                    kind: TargetConfigKind::Spec(cfg.kind),
                });
            }
            DetectMode::FileOrDir => {
                let cfg_dir = homes.join_rel(cfg.base, cfg.rel_dir);
                let detect_dir = cfg
                    .detect_rel_dir
                    .map(|segs| homes.join_rel(cfg.base, segs))
                    .unwrap_or_else(|| cfg_dir.clone());
                let cfg_path = match homes.config_file_override(cfg.base) {
                    Some(p) => p.to_path_buf(),
                    None => resolve_config_file(
                        &cfg_dir,
                        cfg.file_name,
                        cfg.preferred_alt_file_name,
                        cfg.legacy_file_name,
                    ),
                };
                targets.push(AgentTarget {
                    id: spec.id,
                    canonical_name: spec.display_name,
                    name: Cow::Borrowed(cfg.label),
                    default_preset: spec.default_preset,
                    detected: cfg_path.is_file() || detect_dir.is_dir(),
                    config_path: cfg_path,
                    kind: TargetConfigKind::Spec(cfg.kind),
                });
            }
        }
    }

    if !targets.iter().any(|t| t.id == "t3-code") {
        let t3_cfg_dir = homes.t3code_home.join("userdata");
        let t3_cfg_path = t3_cfg_dir.join("settings.json");
        let detected = t3_cfg_path.is_file() || t3_cfg_dir.is_dir();
        targets.push(AgentTarget {
            id: "t3-code",
            canonical_name: "T3 Code",
            name: Cow::Borrowed("T3 Code"),
            default_preset: None,
            config_path: t3_cfg_path,
            detected,
            kind: TargetConfigKind::T3Stdio {
                path: &["mcpServers"],
            },
        });
    }

    targets
}

/// CLI fallback guidance shared by Antigravity rules, skill, and hook denials. It never names a
/// fixed install directory: `--no-copy` / `--binary` / Scoop / winget installs live elsewhere.
const FASTSH_CLI_FALLBACK: &str = "run `fastsh run \"<cmd>\"` or `fastsh batch --cwd \"<dir>\" \"<cmd1>\" \"<cmd2>\"` (supports `--stdin`). If fastsh is off PATH, use the executable path in the fastsh MCP configuration";

/// Antigravity tool guidance that works whether or not the host honors `tools.*.eager`:
/// eager hosts list `mcp_fastsh_*`, others (and MCP-enabled subagents) reach the same tools
/// through `call_mcp_tool`, so neither form points at a nonexistent tool name.
const ANTIGRAVITY_TOOL_ROUTE: &str = "call `mcp_fastsh_run`, `mcp_fastsh_run_batch`, or `mcp_fastsh_session` when they are listed; otherwise use `call_mcp_tool` with `ServerName: \"fastsh\"` and `ToolName: \"run\" | \"run_batch\" | \"session\"`";

/// Header of the content Antigravity rules/workflows were rendered with; used to recognize the
/// legacy `~/.gemini/antigravity/global_workflows/fastsh.md` as fastsh-owned before removing it.
const RULE_CONTENT_HEADING: &str = "# fastsh Usage (Windows)";
const MCP_TIMEOUT_RULE: &str = "- Commands default to a 60s timeout. For long commands, set `timeout_ms` explicitly or use `session`.\n";
const ANTIGRAVITY_FILE_RULE: &str = "- Prefer native `read_file`/`edit_file` for single files.\n";

fn render_antigravity_always_on_rule(always_on_frontmatter: bool, include_allow_shell: bool) -> String {
    let mut out = String::new();
    if always_on_frontmatter {
        out.push_str(
            "---\ntrigger: always_on\ndescription: \"Route Windows shell, search, and web doc tasks to fastsh MCP.\"\n---\n\n",
        );
    }
    out.push_str(RULE_CONTENT_HEADING);
    out.push('\n');
    out.push_str(&format!(
        "- Use fastsh MCP instead of `run_command` for local searches, file/log inspection, git/build/test runs, and web doc fetches: {ANTIGRAVITY_TOOL_ROUTE}.\n"
    ));
    out.push_str(MCP_TIMEOUT_RULE);
    out.push_str(ANTIGRAVITY_FILE_RULE);
    out.push_str(
        "- Batch independent lookups in 1 `run_batch` call; pass `compact: true` or `max_output_bytes`, narrow reads with `outline`/`slice`/`rg --counts`, and bound broad `fd` scans with `-d 4` / `--max-results`.\n",
    );
    out.push_str(
        "- Prefer built-in `which` over `where`, and `fetch` over `curl`/`Invoke-WebRequest` for plain HTTP GETs only (POST, custom headers, auth, and binary downloads still use `curl`).\n",
    );
    out.push_str(&format!(
        "- Subagents & `/swarm` workers: set `EnableMCPTools: true` (or `TypeName: \"self\"`) and use `call_mcp_tool` (`ServerName: \"fastsh\"`); without MCP tools, {FASTSH_CLI_FALLBACK}.\n"
    ));
    let allow_shell_note = if include_allow_shell {
        " with `# allow-shell`"
    } else {
        ""
    };
    out.push_str(&format!(
        "- Subset POSIX parser (no loops or PowerShell cmdlets like `Get-ChildItem`; built-in `ls` omits `total` header lines): on `shell parse error` or `unsupported flag`, fall back to `run_command`{allow_shell_note} or `FASTSH_NO_BUILTIN=<tool>`.\n"
    ));
    if include_allow_shell {
        out.push_str(
            "- Also add `# allow-shell` for interactive TTYs, >30s tasks, or host-only shell env while enforcement hooks are active.\n",
        );
    }
    out.push_str(
        "- Use the `/fastsh` skill (`skills/fastsh/SKILL.md`) for built-ins, `run_batch` DAG jobs, 2-step `fetch` cache queries, and `session` workflows.\n",
    );
    out
}

/// `(run, run_batch, session)` tool names as a host surfaces them.
fn rule_tool_names(naming: RuleNaming) -> (&'static str, &'static str, &'static str) {
    match naming {
        RuleNaming::Antigravity => ("mcp_fastsh_run", "mcp_fastsh_run_batch", "mcp_fastsh_session"),
        RuleNaming::DoubleUnderscore => (
            "mcp__fastsh__run",
            "mcp__fastsh__run_batch",
            "mcp__fastsh__session",
        ),
        RuleNaming::Omp => ("mcp__fastsh_run", "mcp__fastsh_run_batch", "mcp__fastsh_session"),
        RuleNaming::Plain => ("run", "run_batch", "session"),
    }
}

fn render_skill_content(naming: RuleNaming, include_allow_shell: bool) -> String {
    let (run_tool, batch_tool, session_tool) = rule_tool_names(naming);
    let antigravity = naming == RuleNaming::Antigravity;
    let mut out = String::new();
    out.push_str(
        "---\nname: fastsh\ndescription: Windows command execution, built-in code/file search, DAG batching, 2-step web doc cache queries, and background sessions via fastsh MCP. Use for `/fastsh` or multi-step shell, search, and doc tasks.\n---\n\n",
    );
    out.push_str("# fastsh Skill (Windows)\n\n");
    out.push_str("## MCP Tools\n");
    if antigravity {
        out.push_str(&format!("- Route: {ANTIGRAVITY_TOOL_ROUTE}. Arguments are identical either way.\n"));
        out.push_str(ANTIGRAVITY_FILE_RULE);
    }
    out.push_str(MCP_TIMEOUT_RULE);
    out.push_str(&format!(
        "- `{run_tool}`: single command (`cmd`, optional `cwd`, `timeout_ms`, `compact`, `max_output_bytes`).\n"
    ));
    out.push_str(&format!(
        "- `{batch_tool}`: parallel lookups via `cwd` + `cmds: [...]`, or DAG chains via `jobs: [{{\"id\": \"a\", \"cmd\": \"...\"}}, {{\"id\": \"b\", \"cmd\": \"...\", \"after\": [\"a\"]}}]` (`$OUT_a` / `$FILE_a`).\n"
    ));
    out.push_str(&format!(
        "- `{session_tool}`: background servers/REPLs — `action: \"start\"` with `wait_for: \"READY\"` or `\"port:3000\"`, then `read`, `write`, `kill`.\n\n"
    ));
    out.push_str("## Built-ins (0ms spawn, 64 MB cached)\n");
    out.push_str(
        "- Code & files: `rg --counts -F -e pat1 -e pat2`, `fd -e py .`, `outline <file> --match <sym>`, `slice a:1-80 b:20-90`, `diff`.\n",
    );
    out.push_str(
        "- Pipes & filters: `awk`, `jq`, `cut`, `tr`, `wc`, `sort`, `head`, `tail` (built-in `ls` omits `total` header lines).\n\n",
    );
    out.push_str("## 2-Step Web Docs (`fetch`)\n");
    out.push_str("- Step 1: `fetch <url>` caches clean markdown/text for 1 hour.\n");
    out.push_str(
        "- Step 2: drill into cached pages without re-fetching via `--query`, `--find`, `--section`, or `--lines A-B`.\n\n",
    );
    out.push_str("## Output Budgets\n");
    out.push_str(
        "- Pass `compact: true` for builds, tests, logs, and diffs; set `max_output_bytes` (e.g. `4000`–`8000`) on large reads.\n",
    );
    out.push_str(
        "- Narrow reads with `outline --match`, `slice file:a-b`, or `rg --counts` before reading full files.\n\n",
    );
    out.push_str("## Parser Limits & Fallback\n");
    if antigravity {
        out.push_str(&format!(
            "- Subagents & `/swarm` workers: enable MCP via `define_subagent(..., EnableMCPTools: true)` or `TypeName: \"self\"`, and invoke `call_mcp_tool` (`ServerName: \"fastsh\"`). Without MCP tools, {FASTSH_CLI_FALLBACK}.\n"
        ));
    }
    let native = if antigravity { "`run_command`" } else { "the native shell" };
    out.push_str(&format!(
        "- Subset POSIX parser (no `if`/`for`/`while`/`case` loops, shell functions, or PowerShell cmdlets like `Get-ChildItem`): use `{batch_tool}` (`cmds`) instead of loops. On `shell parse error` or `unsupported flag`, fall back to {native} or bypass a shadowed built-in with `FASTSH_NO_BUILTIN=<tool>`.\n"
    ));
    if include_allow_shell {
        out.push_str(
            "- Include `# allow-shell` when shell loops/PowerShell cmdlets, interactive TTYs, host-only shell environment variables, long-running (>30s) tasks, or immediate fallback after `shell parse error` are needed while enforcement hooks are active.\n",
        );
    }
    out
}

fn render_rule_content(
    always_on_frontmatter: bool,
    naming: RuleNaming,
    include_allow_shell: bool,
) -> String {
    if naming == RuleNaming::Antigravity {
        return render_antigravity_always_on_rule(always_on_frontmatter, include_allow_shell);
    }
    let mut out = String::new();
    if always_on_frontmatter {
        out.push_str(
            "---\ntrigger: always_on\ndescription: \"Task-based Windows command, search, and web doc routing via fastsh MCP.\"\n---\n\n",
        );
    }
    let (tools_list, batch_name, session_name, native_list) = match naming {
        RuleNaming::Antigravity => unreachable!("rendered by render_antigravity_always_on_rule"),
        RuleNaming::DoubleUnderscore => (
            "`mcp__fastsh__run`, `mcp__fastsh__run_batch`, `mcp__fastsh__session`",
            "`mcp__fastsh__run_batch`",
            "`mcp__fastsh__session(action=\"start\", wait_for=\"READY\"|\"port:3000\")`",
            "built-in `bash`/`powershell`/`pwsh`",
        ),
        RuleNaming::Omp => (
            "`mcp__fastsh_run`, `mcp__fastsh_run_batch`, `mcp__fastsh_session`",
            "`mcp__fastsh_run_batch`",
            "`mcp__fastsh_session(action=\"start\", wait_for=\"READY\"|\"port:3000\")`",
            "the built-in `bash` tool",
        ),
        RuleNaming::Plain => (
            "`run`, `run_batch`, `session`",
            "`fastsh/run_batch`",
            "`session(action=\"start\", wait_for=\"READY\"|\"port:3000\")`",
            "PowerShell or Bash",
        ),
    };
    out.push_str(RULE_CONTENT_HEADING);
    out.push('\n');
    out.push_str(&format!(
        "- Use `fastsh` MCP ({tools_list}) instead of {native_list} for local code/file searches, log/JSON inspection, multi-step checks, git/build/test runs, and web fetches.\n"
    ));
    out.push_str(MCP_TIMEOUT_RULE);
    out.push_str(&format!(
        "- Batch independent lookups in 1 call with {batch_name} (`cwd` + `cmds: [...]`), or chain dependent steps via `jobs: [{{id, cmd, after: [\"prev\"]}}]` (`$OUT_prev` / `$FILE_prev`).\n"
    ));
    out.push_str(
        "- Built-ins (0ms spawn, 64 MB cached): `rg --counts -F -e pat1 -e pat2`, `fd -d 4 -e py .` (bound broad `fd` scans with `-d 4` / `--max-results`), `awk`, `jq`, `cut`, `tr`, `outline`, `slice a:1-80 b:20-90`, `diff`.\n",
    );
    out.push_str(
        "- Web docs: `fetch <url>` then drill from 1h cache via `--query`, `--find`, `--section`, or `--lines A-B`.\n",
    );
    out.push_str(
        "- Prefer built-in `which` over `where`, and `fetch` over `curl`/`Invoke-WebRequest` for plain HTTP GETs only (POST, custom headers, auth, and binary downloads still use `curl`).\n",
    );
    out.push_str(
        "- Keep payloads under context budgets: pass `compact: true` for builds/tests/logs/diffs, set explicit `max_output_bytes` (e.g. `4000`–`8000`) on large reads, and narrow reads with `outline --match`, `slice file:a-b`, or `rg --counts`.\n",
    );
    out.push_str(&format!(
        "- Background servers/REPLs: {session_name}, then `read`, `write`, `kill`.\n"
    ));
    out.push_str(&format!(
        "- Subset POSIX parser (no `if`/`for`/`while`/`case` loops, shell functions, or PowerShell cmdlets like `Get-ChildItem`; built-in `ls` omits `total` header lines): use {batch_name} (`cmds`) instead of loops. If `fastsh` reports `shell parse error` or `unsupported flag`, fall back immediately to the native shell or bypass a shadowed built-in with `FASTSH_NO_BUILTIN=<tool>`.\n"
    ));
    if include_allow_shell {
        out.push_str(
            "- Include `# allow-shell` when shell loops/PowerShell cmdlets, interactive TTYs, host-only shell environment variables, long-running (>30s) tasks, or immediate native-shell fallback after `shell parse error` are required while enforcement hooks are active.\n",
        );
    }
    out
}

const RULE_BLOCK_START: &str = "<!-- fastsh:start -->";
const RULE_BLOCK_END: &str = "<!-- fastsh:end -->";
const DSH_MCP_START: &str = "# fastsh:start";
const DSH_MCP_END: &str = "# fastsh:end";
const DSH_HOOK_START: &str = "# fastsh-hook:start";
const DSH_HOOK_END: &str = "# fastsh-hook:end";

const MANAGED_JS_MARKER: &str = "// Managed by fastsh";

const DSH_GUARD_JS: &str = r#"// Managed by fastsh (`fastsh install --with-rules`). Remove with `fastsh uninstall`.
export const name = 'fastsh-guard';
export const inject = ['tools'];

function envFlagEnabled(name) {
  const v = (process.env[name] ?? '').trim().toLowerCase();
  return Boolean(v && v !== '0' && v !== 'false' && v !== 'no' && v !== 'off');
}

export function apply(ctx) {
  ctx.tools.guard((exec) => {
    if (envFlagEnabled('FASTSH_DISABLE_HOOK')) return undefined;
    const toolName = exec?.name;
    if (toolName !== 'bash' && toolName !== 'powershell' && toolName !== 'pwsh') return undefined;
    if (!ctx.tools.get('mcp__fastsh__run', exec?.agent)) return undefined;
    const args = exec?.arguments && typeof exec.arguments === 'object' ? exec.arguments : {};
    if (args.run_in_background || args.runInBackground) return undefined;
    const cmd = String(args.command ?? args.cmd ?? '').trim();
    if (!cmd) return undefined;
    const low = cmd.toLowerCase();
    if (
      low.includes('# allow-shell') ||
      low.includes('fastsh_allow_shell') ||
      low.includes('fastsh.exe') ||
      low.includes('fastsh-windows') ||
      low.includes('fastsh install') ||
      low.includes('fastsh uninstall')
    ) {
      return undefined;
    }
    return 'Blocked by fastsh guard: use fastsh MCP (`mcp__fastsh__run`, `mcp__fastsh__run_batch`, or `mcp__fastsh__session`) instead of built-in `bash`/`powershell`/`pwsh`. Include `# allow-shell` (or set `run_in_background: true`) for shell loops/PowerShell cmdlets, long-running (>30s) tasks, interactive TTYs, host-only shell env, or fallback after `shell parse error`.';
  });
}
"#;

const PI_GUARD_TS: &str = r##"// Managed by fastsh (`fastsh install --with-rules`). Remove with `fastsh uninstall`.
type PiApi = {
  on(event: "tool_call", handler: (event: { toolName?: string; input?: Record<string, unknown> }) => unknown): void;
  getActiveTools?: () => string[];
  getAllTools?: () => Array<{ name: string }>;
};

const SHELL_TOOLS = ["bash", "powershell", "pwsh"];
const ALLOW_TOKENS = [
  "# allow-shell",
  "fastsh_allow_shell",
  "fastsh.exe",
  "fastsh-windows",
  "fastsh install",
  "fastsh uninstall",
];

function envFlagEnabled(name: string): boolean {
  const v = (process.env[name] ?? "").trim().toLowerCase();
  return Boolean(v && v !== "0" && v !== "false" && v !== "no" && v !== "off");
}

const CODEMODE_TOOL_RE = /(?:^|[_:/-])codemode(?:$|[_:/-])/i;

function fastshActive(pi: PiApi): boolean {
  const registered =
    typeof pi.getAllTools === "function"
    && (() => {
      try {
        return pi.getAllTools().some((tool) => tool?.name === "mcp__fastsh__run");
      } catch {
        return false;
      }
    })();
  if (typeof pi.getActiveTools === "function") {
    try {
      const active = pi.getActiveTools();
      if (Array.isArray(active)) {
        if (active.includes("mcp__fastsh__run")) return true;
        return registered && active.some((name) => typeof name === "string" && CODEMODE_TOOL_RE.test(name));
      }
    } catch {
      return registered;
    }
  }
  return registered;
}

export default function fastshGuard(pi: PiApi) {
  pi.on("tool_call", (event) => {
    if (!event.toolName || !SHELL_TOOLS.includes(event.toolName)) return;
    if (envFlagEnabled("FASTSH_DISABLE_HOOK")) return;
    if (!fastshActive(pi)) return;
    const input = event.input ?? {};
    if (input.run_in_background || input.runInBackground) return;
    const cmd = String(input.command ?? input.cmd ?? "").trim();
    if (!cmd) return;
    const low = cmd.toLowerCase();
    if (ALLOW_TOKENS.some((token) => low.includes(token))) return;
    return {
      block: true,
      reason:
        "Blocked by fastsh guard: use fastsh MCP (`mcp__fastsh__run`, `mcp__fastsh__run_batch`, or `mcp__fastsh__session`) instead of built-in `bash`/`powershell`/`pwsh`. Include `# allow-shell` (or set `run_in_background: true`) for shell loops/PowerShell cmdlets, long-running (>30s) tasks, interactive TTYs, host-only shell env, or fallback after `shell parse error`.",
    };
  });
}
"##;

const OMP_GUARD_TS: &str = r##"// Managed by fastsh (`fastsh install --with-rules`). Remove with `fastsh uninstall`.
// Oh-My-Pi variant: OMP's MCP bridge names tools `mcp__fastsh_run` (single underscore), and its
// built-in `bash` tool owns capabilities fastsh cannot express (pty sessions, managed services,
// notify subscriptions, internal `scheme://` paths) that must stay reachable.
type OmpApi = {
  on(event: "tool_call", handler: (event: { toolName?: string; input?: Record<string, unknown> }) => unknown): void;
  getActiveTools?: () => string[];
  getAllTools?: () => Array<{ name: string }>;
};

const SHELL_TOOLS = ["bash", "powershell", "pwsh"];
// OMP mints MCP tool names as `mcp__<server>_<tool>`; accept any underscore run so both the OMP
// form (`mcp__fastsh_run`) and the Pi-style legacy form (`mcp__fastsh__run`) match.
const FASTSH_RUN_RE = /^mcp_+fastsh_+run$/;
const ALLOW_TOKENS = [
  "# allow-shell",
  "fastsh_allow_shell",
  "fastsh.exe",
  "fastsh-windows",
  "fastsh install",
  "fastsh uninstall",
  // OMP internal URL schemes resolved by the embedded shell; fastsh cannot serve these.
  "local://",
  "proc://",
  "skill://",
  "attachment://",
];

function envFlagEnabled(name: string): boolean {
  const v = (process.env[name] ?? "").trim().toLowerCase();
  return Boolean(v && v !== "0" && v !== "false" && v !== "no" && v !== "off");
}

const CODEMODE_TOOL_RE = /(?:^|[_:/-])codemode(?:$|[_:/-])/i;

function fastshActive(omp: OmpApi): boolean {
  const registered =
    typeof omp.getAllTools === "function"
    && (() => {
      try {
        return omp.getAllTools().some((tool) => typeof tool?.name === "string" && FASTSH_RUN_RE.test(tool.name));
      } catch {
        return false;
      }
    })();
  if (typeof omp.getActiveTools === "function") {
    try {
      const active = omp.getActiveTools();
      if (Array.isArray(active)) {
        if (active.some((name) => typeof name === "string" && FASTSH_RUN_RE.test(name))) return true;
        return registered && active.some((name) => typeof name === "string" && CODEMODE_TOOL_RE.test(name));
      }
    } catch {
      return registered;
    }
  }
  return registered;
}

export default function fastshGuard(omp: OmpApi) {
  omp.on("tool_call", (event) => {
    if (!event.toolName || !SHELL_TOOLS.includes(event.toolName)) return;
    if (envFlagEnabled("FASTSH_DISABLE_HOOK")) return;
    if (!fastshActive(omp)) return;
    const input = event.input ?? {};
    if (input.run_in_background || input.runInBackground) return;
    if (input.pty === true) return;
    if (typeof input.notify === "string" && input.notify.trim()) return;
    if (
      input.launch
      && typeof input.launch === "object"
      && (input.launch as { enabled?: unknown }).enabled
    ) {
      return;
    }
    if (typeof input.name === "string" && input.name.trim()) return;
    const cmd = String(input.command ?? input.cmd ?? "").trim();
    if (!cmd) return;
    const low = cmd.toLowerCase();
    if (ALLOW_TOKENS.some((token) => low.includes(token))) return;
    return {
      block: true,
      reason:
        "Blocked by fastsh guard: use fastsh MCP (`mcp__fastsh_run`, `mcp__fastsh_run_batch`, or `mcp__fastsh_session`) instead of the built-in `bash` tool. Include `# allow-shell` for shell loops/PowerShell cmdlets, interactive TTY sessions, long-running (>30s) tasks, fallback after `shell parse error`, or internal `scheme://` paths fastsh cannot handle.",
    };
  });
}
"##;

const NATIVE_SHELL_ALLOW_TOKENS: &[&str] = &[
    "# allow-shell",
    "fastsh_allow_shell",
    "fastsh.exe",
    "fastsh-windows",
    "fastsh install",
    "fastsh uninstall",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookHost {
    Antigravity,
    ClaudeCode,
    Zcode,
    AtomCode,
}

impl HookHost {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "antigravity" | "agy" => Ok(Self::Antigravity),
            "claude-code" | "claude" => Ok(Self::ClaudeCode),
            "zcode" | "zcode-cli" => Ok(Self::Zcode),
            "atomcode" | "atom-code" => Ok(Self::AtomCode),
            other => Err(format!(
                "unsupported hook host '{other}' (expected antigravity, claude-code, zcode, or atomcode)"
            )),
        }
    }
}

fn allow_json(host: HookHost) -> String {
    match host {
        HookHost::Antigravity => r#"{"decision":"ask"}"#.to_string(),
        HookHost::ClaudeCode | HookHost::Zcode => "{}".to_string(),
        HookHost::AtomCode => r#"{"action":"allow"}"#.to_string(),
    }
}

fn deny_json(host: HookHost) -> String {
    match host {
        HookHost::Antigravity => serde_json::to_string(&json!({
            "decision": "deny",
            "reason": format!(
                "Blocked by fastsh hook: use fastsh MCP instead of built-in `run_command`: {ANTIGRAVITY_TOOL_ROUTE}. In subagents or /swarm workers without MCP tools, {FASTSH_CLI_FALLBACK}. Include `# allow-shell` for shell loops/PowerShell cmdlets, long-running (>30s) tasks, interactive TTYs, host-only shell env, or fallback after `shell parse error`."
            )
        }))
        .unwrap_or_else(|_| r#"{"decision":"deny","reason":"Use fastsh MCP instead of run_command."}"#.to_string()),
        HookHost::ClaudeCode => serde_json::to_string(&json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": "Blocked by fastsh hook: use fastsh MCP (`mcp__fastsh__run`, `mcp__fastsh__run_batch`, or `mcp__fastsh__session`) instead of built-in Bash/PowerShell. Include `# allow-shell` (or `run_in_background: true`) for shell loops/PowerShell cmdlets, long-running (>30s) tasks, interactive TTYs, or fallback after `shell parse error`."
            }
        }))
        .unwrap_or_else(|_| "{}".to_string()),
        HookHost::Zcode => serde_json::to_string(&json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": "Blocked by fastsh hook: use fastsh MCP (run, run_batch, or session) instead of built-in Bash. Include `# allow-shell` (or `run_in_background: true`) for shell loops/PowerShell cmdlets, long-running (>30s) tasks, interactive TTYs, or fallback after `shell parse error`."
            }
        }))
        .unwrap_or_else(|_| "{}".to_string()),
        HookHost::AtomCode => serde_json::to_string(&json!({
            "action": "block",
            "reason": "Blocked by fastsh hook: use fastsh MCP (`mcp__fastsh__run`, `mcp__fastsh__run_batch`, or `mcp__fastsh__session`) instead of built-in bash. Include `# allow-shell` for shell loops/PowerShell cmdlets, long-running (>30s) tasks, interactive TTYs, or fallback after `shell parse error`."
        }))
        .unwrap_or_else(|_| r#"{"action":"block","reason":"Use fastsh MCP instead of bash."}"#.to_string()),
    }
}

#[cfg(test)]
fn is_hook_disabled_str(v: &str) -> bool {
    env_flag_str_enabled(v)
}

fn is_hook_disabled() -> bool {
    env_flag_enabled("FASTSH_DISABLE_HOOK")
}

fn is_hook_host_configured(host: HookHost, homes: &HomePaths) -> bool {
    let target_id = match host {
        HookHost::Antigravity => "antigravity",
        HookHost::ClaudeCode => "claude-code",
        HookHost::Zcode => "zcode",
        HookHost::AtomCode => "atomcode",
    };
    detect_targets(homes)
        .into_iter()
        .any(|t| t.id == target_id && t.detected && is_target_configured(&t))
}

/// PowerShell 5.1 treats Unicode curly quotes (`\u{2018}..=\u{201F}`) as string delimiters
/// and Unicode dashes (`\u{2013}..=\u{2015}`) as `-` option/stop-parsing (`--%`) prefixes.
fn is_ps_ambiguous_unicode(c: char) -> bool {
    matches!(c, '\u{2018}'..='\u{201F}' | '\u{2013}'..='\u{2015}')
}

/// Strips a single leading PowerShell single-quoted literal (`'...'` with `''` escaping,
/// or `@'[ \t]*\r?\n...` terminated by the first column-0 `'@` after `\n` or bare `\r`)
/// and returns the remaining slice immediately after the closing delimiter.
/// Fail-closed: rejects double-quoted literals (`"..."` / `@"..."@`), Unicode smart quotes
/// (`\u{2018}`..=`\u{201F}`), non-whitespace after `@'` before newline, and unclosed literals.
fn strip_ps_single_quoted_literal(s: &str) -> Option<&str> {
    if let Some(after_open) = s.strip_prefix("@'") {
        let ws_end = after_open
            .bytes()
            .position(|b| !matches!(b, b' ' | b'\t'))?;
        let after_ws = &after_open[ws_end..];
        let body = after_ws
            .strip_prefix("\r\n")
            .or_else(|| after_ws.strip_prefix('\n'))?;
        let bytes = body.as_bytes();
        let mut at_line_start = true;
        let mut i = 0;
        while i < bytes.len() {
            if at_line_start && bytes[i..].starts_with(b"'@") {
                if body[..i].chars().any(|c| matches!(c, '\u{2018}'..='\u{201F}')) {
                    return None;
                }
                return Some(&body[i + 2..]);
            }
            match bytes[i] {
                b'\n' | b'\r' => at_line_start = true,
                _ => at_line_start = false,
            }
            i += 1;
        }
        return None;
    }

    if let Some(after_open) = s.strip_prefix('\'') {
        let bytes = after_open.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                if after_open[..i]
                    .chars()
                    .any(|c| matches!(c, '\u{2018}'..='\u{201F}'))
                {
                    return None;
                }
                return Some(&after_open[i + 1..]);
            }
            i += 1;
        }
        return None;
    }

    None
}

/// Verifies that `rhs` is a single clean direct `fastsh` CLI invocation with no chained commands,
/// pipelines, redirections, subexpressions, stop-parsing tokens (`--%`), backticks, or PowerShell
/// ambiguous Unicode quotes/dashes.
fn is_clean_fastsh_cli_rhs(rhs: &str) -> bool {
    if rhs.chars().any(is_ps_ambiguous_unicode) {
        return false;
    }
    let body = match rhs.strip_prefix('&') {
        Some(after_amp) => {
            let trimmed = after_amp.trim_start_matches([' ', '\t']);
            if trimmed.starts_with('&') {
                return false;
            }
            trimmed
        }
        None => rhs,
    };
    let after_bin = body
        .strip_prefix("fastsh")
        .or_else(|| body.strip_prefix("\"fastsh\""))
        .or_else(|| body.strip_prefix("'fastsh'"));
    if !matches!(
        after_bin.and_then(|r| r.as_bytes().first()),
        Some(b' ' | b'\t')
    ) {
        return false;
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Quote {
        None,
        Single,
        Double,
    }

    let bytes = body.as_bytes();
    let mut quote = Quote::None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'\r' | b'\n' | 0) {
            return false;
        }
        // The same command may reach Bash (`\` escapes) or PowerShell (`\` is literal, `` ` ``
        // escapes). Only accept backslash sequences that leave both parsers in the same quote
        // state: `\\` is a literal backslash for both, while `\"` / `\'` toggle quoting in one
        // shell but not the other (e.g. `fastsh run \" ; whoami # "` runs `whoami` in Bash).
        if b == b'\\' && quote != Quote::Single {
            match bytes.get(i + 1) {
                Some(b'\\') => {
                    i += 2;
                    continue;
                }
                Some(b'"') => return false,
                Some(b'\'') if quote == Quote::None => return false,
                // Any other byte is processed normally next (never skipped), so `\;` still
                // fails closed below: PowerShell would treat it as a separator.
                _ => {
                    i += 1;
                    continue;
                }
            }
        }
        match quote {
            Quote::None => match b {
                b'\'' => quote = Quote::Single,
                b'"' => quote = Quote::Double,
                // Reject PowerShell `--%` stop-parsing token (disables `'` quoting while still honoring `|`).
                b'-' if bytes[i..].starts_with(b"--%") => return false,
                b';' | b'|' | b'&' | b'>' | b'<' | b'(' | b')' | b'{' | b'}' | b'`' | b'$' => {
                    return false;
                }
                _ => {}
            },
            Quote::Single => {
                if b == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    quote = Quote::None;
                }
            }
            Quote::Double => match b {
                b'`' => return false,
                b'$' if bytes.get(i + 1) == Some(&b'(') => return false,
                b'"' => {
                    // `""` is an escaped quote in PowerShell and close+reopen in Bash: both
                    // stay inside the string. (`\"` was rejected above.)
                    if bytes.get(i + 1) == Some(&b'"') {
                        i += 2;
                        continue;
                    }
                    quote = Quote::None;
                }
                _ => {}
            },
        }
        i += 1;
    }
    quote == Quote::None
}

/// Validates a direct `fastsh ... <<'DELIM'\n...\nDELIM` single-quoted Bash heredoc invocation
/// with no extra commands on the header line or after the closing delimiter.
fn is_clean_fastsh_quoted_heredoc(low: &str) -> bool {
    let Some(nl_pos) = low.find('\n') else {
        return false;
    };
    let header = low[..nl_pos].strip_suffix('\r').unwrap_or(&low[..nl_pos]);
    let Some(heredoc_pos) = header.rfind("<<") else {
        return false;
    };
    let cmd_part = header[..heredoc_pos].trim_end_matches([' ', '\t']);
    if !is_clean_fastsh_cli_rhs(cmd_part) {
        return false;
    }
    let delim_raw = header[heredoc_pos + 2..].trim_start_matches([' ', '\t']);
    let Some(delim) = delim_raw
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    else {
        return false;
    };
    if delim.is_empty()
        || !delim
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return false;
    }
    let body = &low[nl_pos + 1..];
    let mut found_end = false;
    for line in body.split('\n') {
        let clean = line.strip_suffix('\r').unwrap_or(line);
        if found_end {
            // Only empty trailing newline allowed after closing delimiter.
            if !clean.is_empty() {
                return false;
            }
        } else if clean == delim {
            found_end = true;
        }
    }
    found_end
}

fn is_direct_fastsh_cli_invocation(low: &str) -> bool {
    is_clean_fastsh_cli_rhs(low) || is_clean_fastsh_quoted_heredoc(low)
}

fn is_literal_pipe_to_fastsh_cli(low: &str) -> bool {
    let Some(after_lhs) = strip_ps_single_quoted_literal(low) else {
        return false;
    };
    let after_ws = after_lhs.trim_start_matches([' ', '\t']);
    let Some(after_pipe) = after_ws.strip_prefix('|') else {
        return false;
    };
    if after_pipe.starts_with('|') {
        return false;
    }
    let rhs = after_pipe.trim_start_matches([' ', '\t']);
    is_clean_fastsh_cli_rhs(rhs)
}

fn should_allow_native_shell_for_host(host: HookHost, cmd: &str, is_daemon: bool) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty() || is_daemon {
        return true;
    }
    let low = trimmed.to_ascii_lowercase();
    is_direct_fastsh_cli_invocation(&low)
        || (host == HookHost::Antigravity
            && (is_literal_pipe_to_fastsh_cli(&low) || low.contains("antigravity_")))
        || NATIVE_SHELL_ALLOW_TOKENS.iter().any(|tok| low.contains(tok))
}

fn evaluate_pre_tool_use_hook_with_homes(
    host: HookHost,
    stdin_json: &str,
    homes: Option<&HomePaths>,
) -> String {
    if is_hook_disabled() {
        return allow_json(host);
    }
    if !homes.is_some_and(|h| is_hook_host_configured(host, h)) {
        return allow_json(host);
    }
    let trimmed = stdin_json.trim();
    if trimmed.is_empty() {
        return allow_json(host);
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        return allow_json(host);
    };

    let (tool_name, cmd, is_daemon) = match host {
        HookHost::Antigravity => {
            let name = val
                .get("toolCall")
                .and_then(|t| t.get("name"))
                .and_then(|v| v.as_str());
            if let Some(n) = name {
                if n != "run_command" {
                    return allow_json(host);
                }
            }
            let args = val.get("toolCall").and_then(|t| t.get("args"));
            let cmd = args
                .and_then(|a| a.get("CommandLine").or_else(|| a.get("command")))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let daemon = args
                .and_then(|a| a.get("IsDaemon"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            (name, cmd, daemon)
        }
        HookHost::ClaudeCode | HookHost::Zcode => {
            let name = val
                .get("tool_name")
                .or_else(|| val.get("toolName"))
                .and_then(|v| v.as_str());
            if let Some(n) = name {
                let is_shell_tool = match host {
                    HookHost::ClaudeCode => matches!(n, "Bash" | "PowerShell"),
                    HookHost::Zcode => n == "Bash",
                    HookHost::Antigravity | HookHost::AtomCode => unreachable!(),
                };
                if !is_shell_tool {
                    return allow_json(host);
                }
            }
            let args = val.get("tool_input").or_else(|| val.get("toolInput"));
            let cmd = args
                .and_then(|a| a.get("command").or_else(|| a.get("CommandLine")))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let daemon = args
                .and_then(|a| {
                    a.get("run_in_background")
                        .or_else(|| a.get("runInBackground"))
                })
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            (name, cmd, daemon)
        }
        HookHost::AtomCode => {
            let name = val
                .get("tool_name")
                .or_else(|| val.get("toolName"))
                .or_else(|| val.get("tool"))
                .and_then(|v| v.as_str());
            if let Some(n) = name {
                if !n.eq_ignore_ascii_case("bash") {
                    return allow_json(host);
                }
            }
            let args = val
                .get("tool_input")
                .or_else(|| val.get("toolInput"))
                .or_else(|| val.get("toolArgs"))
                .or_else(|| val.get("input"));
            let cmd = args
                .and_then(|a| {
                    a.get("command")
                        .or_else(|| a.get("cmd"))
                        .or_else(|| a.get("CommandLine"))
                })
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let daemon = args
                .and_then(|a| {
                    a.get("run_in_background")
                        .or_else(|| a.get("runInBackground"))
                        .or_else(|| a.get("background"))
                })
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            (name, cmd, daemon)
        }
    };

    if tool_name.is_none() && cmd.is_empty() {
        return allow_json(host);
    }
    if should_allow_native_shell_for_host(host, cmd, is_daemon) {
        return allow_json(host);
    }
    deny_json(host)
}

pub fn evaluate_pre_tool_use_hook(host: HookHost, stdin_json: &str) -> String {
    let homes = HomePaths::from_env().ok();
    evaluate_pre_tool_use_hook_with_homes(host, stdin_json, homes.as_ref())
}

pub fn hook_fallback_json(host_raw: &str) -> String {
    match HookHost::parse(host_raw) {
        Ok(HookHost::Antigravity) => allow_json(HookHost::Antigravity),
        Ok(HookHost::AtomCode) => allow_json(HookHost::AtomCode),
        _ => "{}".to_string(),
    }
}

fn run_hook_from_reader(
    host_raw: &str,
    reader: &mut dyn std::io::Read,
) -> Result<String, String> {
    let host = HookHost::parse(host_raw)?;
    let mut input = String::new();
    let _ = reader.read_to_string(&mut input);
    Ok(evaluate_pre_tool_use_hook(host, &input))
}

pub fn run_hook(host_raw: &str) -> Result<String, String> {
    let mut stdin = std::io::stdin();
    if std::io::IsTerminal::is_terminal(&stdin) {
        run_hook_from_reader(host_raw, &mut std::io::empty())
    } else {
        run_hook_from_reader(host_raw, &mut stdin)
    }
}

fn run_hook_infallible_with<F>(host_raw: &str, f: F) -> String
where
    F: FnOnce() -> Result<String, String>,
{
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(Ok(out)) => out,
        Ok(Err(_)) | Err(_) => hook_fallback_json(host_raw),
    }
}

pub fn run_hook_infallible(host_raw: &str) -> String {
    run_hook_infallible_with(host_raw, || run_hook(host_raw))
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AgentStatus {
    pub id: &'static str,
    pub name: &'static str,
    pub detected: bool,
    pub configured: bool,
    pub default_preset: Option<&'static str>,
}

// A disabled entry is still present for uninstall, but must not turn on rules
// or enforcement. Read the flag before install as well, including dry runs.
fn atomcode_mcp_disabled(t: &AgentTarget) -> bool {
    let TargetConfigKind::Spec(ConfigKindSpec::JsonServers {
        path,
        shape: JsonServerShape::AtomCode,
        ..
    }) = t.kind
    else {
        return false;
    };
    let Ok(root) = read_json_object_or_empty(&t.config_path) else {
        return false;
    };
    json_get_path(&root, path)
        .and_then(|servers| servers.get("fastsh"))
        .is_some_and(|entry| entry.get("disabled") == Some(&Value::Bool(true)))
}

fn is_target_configured(t: &AgentTarget) -> bool {
    if !t.config_path.is_file() {
        return false;
    }
    let Ok(raw) = fs::read_to_string(&t.config_path) else {
        return false;
    };
    match t.kind {
        TargetConfigKind::Spec(ConfigKindSpec::JsonServers { path, shape, .. }) => {
            json_servers_has_fastsh(&raw, path, shape)
        }
        TargetConfigKind::Spec(ConfigKindSpec::TomlServers) => has_codex_fastsh_section(&raw),
        TargetConfigKind::Spec(ConfigKindSpec::DshCordisYaml) => dsh_cordis_has_fastsh(&raw),
        TargetConfigKind::Spec(ConfigKindSpec::YamlMapServers { section }) => {
            has_yaml_map_entry(&raw, section, "fastsh")
        }
        TargetConfigKind::T3Stdio { path } => json_t3_stdio_has_fastsh(&raw, path),
    }
}

/// Inspects detected AI hosts and whether `fastsh` is configured in their MCP config (zero PII paths).
pub fn inspect_agent_status() -> Vec<AgentStatus> {
    let Ok(homes) = HomePaths::from_env() else {
        return Vec::new();
    };
    let mut out: Vec<AgentStatus> = Vec::new();
    for t in detect_targets(&homes) {
        let configured = is_target_configured(&t);
        if let Some(existing) = out.iter_mut().find(|a| a.id == t.id) {
            existing.detected |= t.detected;
            existing.configured |= configured;
        } else {
            out.push(AgentStatus {
                id: t.id,
                name: t.canonical_name,
                detected: t.detected,
                configured,
                default_preset: t.default_preset,
            });
        }
    }
    out
}

enum RuleTarget {
    Standalone {
        agent: &'static str,
        path: PathBuf,
        content: String,
        marker: Option<&'static str>,
        detected: bool,
    },
    MarkedBlock {
        agent: &'static str,
        path: PathBuf,
        content: String,
        detected: bool,
    },
}

impl RuleTarget {
    fn agent(&self) -> &'static str {
        match self {
            RuleTarget::Standalone { agent, .. } | RuleTarget::MarkedBlock { agent, .. } => agent,
        }
    }
}

fn is_mcp_ready(targets: &[AgentTarget], id: &str, dry_run: bool) -> bool {
    targets
        .iter()
        .any(|t| t.id == id && t.detected && (dry_run || is_target_configured(t)))
}

fn detect_rule_targets(
    homes: &HomePaths,
    targets: &[AgentTarget],
    dry_run: bool,
    no_hooks: bool,
) -> Vec<RuleTarget> {
    let mut rules = Vec::new();
    for spec in AGENTS {
        if spec.rules.is_empty() {
            continue;
        }
        let ready = is_mcp_ready(targets, spec.id, dry_run);
        let include_allow_shell = !no_hooks && spec.hook.is_some();
        for r in spec.rules {
            let path = homes.join_rel(r.base, r.rel_path);
            let dir_ok = r
                .requires_dir
                .is_none_or(|(base, segs)| homes.join_rel(base, segs).is_dir());
            let detected = ready && dir_ok;
            match r.format {
                RuleFormat::OwnedFile {
                    always_on_frontmatter,
                    naming,
                } => {
                    let content = render_rule_content(
                        always_on_frontmatter,
                        naming,
                        include_allow_shell,
                    );
                    rules.push(RuleTarget::Standalone {
                        agent: spec.id,
                        path,
                        content,
                        marker: None,
                        detected,
                    });
                }
                RuleFormat::MarkedBlock { naming } => {
                    let content = render_rule_content(false, naming, include_allow_shell);
                    rules.push(RuleTarget::MarkedBlock {
                        agent: spec.id,
                        path,
                        content,
                        detected,
                    });
                }
                RuleFormat::SkillFile { naming } => {
                    rules.push(RuleTarget::Standalone {
                        agent: spec.id,
                        path,
                        content: render_skill_content(naming, include_allow_shell),
                        marker: None,
                        detected,
                    });
                }
            }
        }
    }
    rules
}

enum HookTarget {
    Json {
        agent: &'static str,
        path: PathBuf,
        kind: JsonHookKind,
        detected: bool,
    },
    Standalone {
        agent: &'static str,
        path: PathBuf,
        marker: Option<&'static str>,
        content: &'static str,
        cordis_patch: Option<PathBuf>,
        detected: bool,
    },
}

impl HookTarget {
    fn agent(&self) -> &'static str {
        match self {
            HookTarget::Json { agent, .. } | HookTarget::Standalone { agent, .. } => agent,
        }
    }
}

fn detect_hook_targets(homes: &HomePaths, targets: &[AgentTarget], dry_run: bool) -> Vec<HookTarget> {
    let mut hooks = Vec::new();
    for spec in AGENTS {
        let Some(hook) = spec.hook else {
            continue;
        };
        match hook.kind {
            AgentHookKind::JsonAntigravity
            | AgentHookKind::JsonClaudeCode
            | AgentHookKind::JsonZcode
            | AgentHookKind::JsonAtomCode => {
                let kind = match hook.kind {
                    AgentHookKind::JsonAntigravity => JsonHookKind::Antigravity,
                    AgentHookKind::JsonClaudeCode => JsonHookKind::ClaudeCode,
                    AgentHookKind::JsonZcode => JsonHookKind::Zcode,
                    AgentHookKind::JsonAtomCode => JsonHookKind::AtomCode,
                    _ => unreachable!(),
                };
                hooks.push(HookTarget::Json {
                    agent: spec.id,
                    path: homes.join_rel(hook.base, hook.rel_path),
                    kind,
                    detected: is_mcp_ready(targets, spec.id, dry_run),
                });
            }
            AgentHookKind::DshGuard => {
                for target in targets.iter().filter(|t| t.id == spec.id) {
                    let cordis_path = target.config_path.clone();
                    let detected = target.detected && (dry_run || is_target_configured(target));
                    hooks.push(HookTarget::Standalone {
                        agent: spec.id,
                        path: dsh_guard_path(&cordis_path),
                        marker: Some(MANAGED_JS_MARKER),
                        content: DSH_GUARD_JS,
                        cordis_patch: Some(cordis_path),
                        detected,
                    });
                }
            }
            AgentHookKind::PiGuardTs | AgentHookKind::OmpGuardTs => {
                let content = if hook.kind == AgentHookKind::OmpGuardTs {
                    OMP_GUARD_TS
                } else {
                    PI_GUARD_TS
                };
                hooks.push(HookTarget::Standalone {
                    agent: spec.id,
                    path: homes.join_rel(hook.base, hook.rel_path),
                    marker: Some(MANAGED_JS_MARKER),
                    content,
                    cordis_patch: None,
                    detected: is_mcp_ready(targets, spec.id, dry_run),
                });
            }
        }
    }
    hooks
}

/// Where the configured `fastsh` executable comes from (Issue #121).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum InstallBinaryMode {
    /// Copy to `%LOCALAPPDATA%\fastsh\fastsh.exe` and create a Start Menu shortcut, unless the
    /// source is a `fastsh*.exe` inside a Scoop / winget / MSIX layout: that binary is used in
    /// place without copying or creating a shortcut.
    #[default]
    Default,
    /// `--no-copy`: use the running executable in place (no copy, no Start Menu shortcut).
    InPlace,
    /// `--binary <PATH>`: configure agents to invoke this existing executable (no copy, no shortcut).
    Explicit(PathBuf),
}

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(rest) = raw
        .strip_prefix(r"\\?\")
        .filter(|s| Path::new(s).is_absolute())
    {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

/// Resolves an in-place binary lexically. On Windows `std::path::absolute` uses
/// `GetFullPathNameW`: it cleans `.`/`..` and drive-relative paths without following
/// junctions, so Scoop's `apps\fastsh\current` junction stays in the configured path.
fn resolve_in_place_binary(path: &Path, flag: &str) -> Result<PathBuf, String> {
    let cleaned = std::path::absolute(strip_verbatim_prefix(path))
        .map_err(|e| format!("{flag} cannot resolve '{}': {e}", path.display()))?;
    if !cleaned.is_absolute() || !cleaned.is_file() {
        return Err(format!(
            "{flag} '{}' does not point to an existing file",
            cleaned.display()
        ));
    }
    validate_in_place_exe_name(&cleaned, flag)?;
    Ok(cleaned)
}

fn resolve_explicit_binary_path(raw: &str, user_profile: &Path, cwd: &Path) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("--binary path cannot be empty".to_string());
    }
    let expanded = if trimmed == "~" {
        user_profile.to_path_buf()
    } else if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix(r"~\"))
    {
        user_profile.join(rest)
    } else {
        crate::shell::normalize_windows_path(trimmed)
    };
    resolve_in_place_binary(&cwd.join(expanded), "--binary")
}

/// `fastsh*.exe` (case-insensitive): keeps a custom binary recognizable as fastsh's own on
/// reinstall and uninstall, independently of its directory.
fn is_fastsh_exe_name(path: &Path) -> bool {
    path.file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .is_some_and(|n| n.ends_with(".exe") && n.contains("fastsh"))
}

fn validate_in_place_exe_name(path: &Path, flag: &str) -> Result<(), String> {
    if is_fastsh_exe_name(path) {
        return Ok(());
    }
    Err(format!(
        "{flag} '{}' must be an .exe whose file name contains \"fastsh\" (e.g. fastsh.exe): \
         PreToolUse hooks and `fastsh uninstall` identify fastsh entries by that name",
        path.display()
    ))
}

fn same_file_path(a: &Path, b: &Path) -> bool {
    match (
        crate::shell::canonicalize_clean(a),
        crate::shell::canonicalize_clean(b),
    ) {
        (Ok(a), Ok(b)) => a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy()),
        _ => false,
    }
}

#[allow(dead_code)]
pub fn run_install(dry_run: bool, root: Option<&str>) -> Result<String, String> {
    run_install_opts(dry_run, root, false, false, None, None, false, None)
}

/// CLI entry point for `fastsh install`. `no_copy` (`--no-copy`) and `binary` (`--binary <PATH>`)
/// are mutually exclusive.
#[allow(clippy::too_many_arguments)]
pub fn run_install_opts(
    dry_run: bool,
    root: Option<&str>,
    with_rules: bool,
    no_hooks: bool,
    only: Option<&[String]>,
    profile: Option<&str>,
    no_copy: bool,
    binary: Option<&str>,
) -> Result<String, String> {
    if no_copy && binary.is_some() {
        return Err("--no-copy and --binary cannot be used together".to_string());
    }
    let mut homes = HomePaths::from_env()?;
    if let Some(raw_profile) = profile {
        let valid = validate_dsh_profile_name(raw_profile)
            .ok_or_else(|| format!("invalid --profile '{raw_profile}'"))?;
        homes.dsh_profile = Some(valid);
    }
    let current_exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
    let binary_mode = if let Some(raw_bin) = binary {
        let cwd = std::env::current_dir().map_err(|e| format!("current_dir failed: {e}"))?;
        InstallBinaryMode::Explicit(resolve_explicit_binary_path(raw_bin, &homes.user_profile, &cwd)?)
    } else if no_copy {
        InstallBinaryMode::InPlace
    } else {
        InstallBinaryMode::Default
    };
    let resolved_root = match root {
        Some(r) => Some(
            crate::shell::resolve_root_dir(r)
                .map_err(|e| format!("invalid --root '{r}': {e}"))?
                .to_string_lossy()
                .into_owned(),
        ),
        None => None,
    };
    run_install_with_mode(
        &homes,
        &current_exe,
        dry_run,
        resolved_root.as_deref(),
        with_rules,
        no_hooks,
        only,
        &binary_mode,
    )
}

pub fn run_uninstall(dry_run: bool) -> Result<String, String> {
    let homes = HomePaths::from_env()?;
    run_uninstall_with_paths(&homes, dry_run)
}

#[allow(dead_code)]
pub fn run_install_with_paths(
    homes: &HomePaths,
    source_exe: &Path,
    dry_run: bool,
    root: Option<&str>,
) -> Result<String, String> {
    run_install_filtered(homes, source_exe, dry_run, root, false, false, None)
}

#[allow(dead_code)]
pub fn run_install_with_opts(
    homes: &HomePaths,
    source_exe: &Path,
    dry_run: bool,
    root: Option<&str>,
    with_rules: bool,
    no_hooks: bool,
) -> Result<String, String> {
    run_install_filtered(homes, source_exe, dry_run, root, with_rules, no_hooks, None)
}

/// Agent ids accepted by `fastsh install --only` (the [`AGENTS`] registry ids + T3 Code).
pub fn agent_ids() -> Vec<&'static str> {
    let mut ids: Vec<&'static str> = AGENTS.iter().map(|a| a.id).collect();
    if !ids.contains(&"t3-code") {
        ids.push("t3-code");
    }
    ids
}

/// [`run_install_with_opts`] limited to the agent ids in `only` (all agents when `None`):
/// MCP configs, usage rules, and enforcement hooks of other agents are left untouched.
pub fn run_install_filtered(
    homes: &HomePaths,
    source_exe: &Path,
    dry_run: bool,
    root: Option<&str>,
    with_rules: bool,
    no_hooks: bool,
    only: Option<&[String]>,
) -> Result<String, String> {
    run_install_with_mode(
        homes,
        source_exe,
        dry_run,
        root,
        with_rules,
        no_hooks,
        only,
        &InstallBinaryMode::Default,
    )
}

/// [`run_install_filtered`] with an explicit [`InstallBinaryMode`] (`--no-copy` / `--binary`).
#[allow(clippy::too_many_arguments)]
pub fn run_install_with_mode(
    homes: &HomePaths,
    source_exe: &Path,
    dry_run: bool,
    root: Option<&str>,
    with_rules: bool,
    no_hooks: bool,
    only: Option<&[String]>,
    binary_mode: &InstallBinaryMode,
) -> Result<String, String> {
    if let Some(ids) = only {
        let valid = agent_ids();
        if let Some(bad) = ids.iter().find(|id| !valid.contains(&id.as_str())) {
            return Err(format!(
                "unknown agent '{bad}' in --only (valid: {})",
                valid.join(", ")
            ));
        }
    }
    let allowed = |id: &str| only.is_none_or(|ids| ids.iter().any(|x| x == id));
    let start = Instant::now();
    let appdata_exe = homes.local_appdata.join("fastsh").join("fastsh.exe");

    let mut out = String::new();
    if dry_run {
        out.push_str("fastsh install (dry-run — no files modified)\n");
    } else {
        out.push_str("fastsh install\n");
    }
    out.push_str("==============\n");

    let verb = if dry_run { "would use" } else { "using" };
    let (effective_exe, in_place_reason): (PathBuf, Option<String>) = match binary_mode {
        InstallBinaryMode::Explicit(explicit_path) => {
            let cleaned = resolve_in_place_binary(explicit_path, "--binary")?;
            out.push_str(&format!("Binary: {verb} --binary -> {}\n", cleaned.display()));
            (cleaned, Some("--binary".to_string()))
        }
        InstallBinaryMode::InPlace => {
            let cleaned = resolve_in_place_binary(source_exe, "--no-copy")?;
            out.push_str(&format!(
                "Binary: {verb} in place -> {} (--no-copy)\n",
                cleaned.display()
            ));
            (cleaned, Some("--no-copy".to_string()))
        }
        InstallBinaryMode::Default => {
            // A renamed managed binary falls back to the standard copy (named fastsh.exe).
            let managed = crate::update::detect_managed_install_kind(source_exe)
                .filter(|_| is_fastsh_exe_name(source_exe));
            if let Some(managed) = managed {
                let label = managed.label();
                let cleaned = resolve_in_place_binary(source_exe, label)?;
                let note = if dry_run { "no copy" } else { "skipped %LOCALAPPDATA% copy" };
                out.push_str(&format!(
                    "Binary: {verb} managed binary in place -> {} ({label}; {note})\n",
                    cleaned.display()
                ));
                (cleaned, Some(format!("managed by {label}")))
            } else {
                if same_file_path(source_exe, &appdata_exe) {
                    out.push_str(&format!(
                        "Binary: {} (already installed here)\n",
                        appdata_exe.display()
                    ));
                } else if dry_run {
                    out.push_str(&format!(
                        "Binary: would copy {} -> {}\n",
                        source_exe.display(),
                        appdata_exe.display()
                    ));
                } else {
                    let retained_old = install_binary(source_exe, &appdata_exe)?;
                    out.push_str(&format!("Binary: installed -> {}\n", appdata_exe.display()));
                    if let Some(old_path) = retained_old {
                        out.push_str(&format!(
                            "Note: locked previous binary retained as {} (reload MCP servers; the next install/update cleans it up)\n",
                            old_path.display()
                        ));
                    }
                }
                (appdata_exe.clone(), None)
            }
        }
    };

    // An in-place binary leaves any earlier %LOCALAPPDATA% copy behind: say so once.
    // A hard link to that copy is the same file, not an "older copy".
    if in_place_reason.is_some()
        && appdata_exe.is_file()
        && !same_file_path(&effective_exe, &appdata_exe)
        && !matches!(
            (file_identity(&effective_exe), file_identity(&appdata_exe)),
            (Some(a), Some(b)) if a == b
        )
    {
        out.push_str(&format!(
            "Note: an older copy still exists at {} (updated configs will no longer use it)\n",
            appdata_exe.display()
        ));
    }

    // Path written into agent configs, hooks, and the shortcut: the physical file when an MSIX
    // package (e.g. Claude Desktop) virtualized the install, so agents outside it can start it.
    let config_exe =
        msix_physical_path(homes, &effective_exe).unwrap_or_else(|| effective_exe.clone());
    if config_exe != effective_exe {
        out.push_str(&format!(
            "Packaged app: {} is virtualized; agents will use {}\n",
            effective_exe.display(),
            config_exe.display()
        ));
    }

    if let Some(reason) = in_place_reason {
        out.push_str(&format!("Start Menu: skipped ({reason})\n\n"));
    } else {
        let shortcut_path = start_menu_shortcut_path(homes);
        if dry_run {
            out.push_str(&format!(
                "Start Menu: would create {}\n\n",
                shortcut_path.display()
            ));
        } else {
            match create_start_menu_shortcut(&shortcut_path, &config_exe) {
                Ok(()) => out.push_str(&format!(
                    "Start Menu: created -> {} (searchable in Windows Start)\n\n",
                    shortcut_path.display()
                )),
                Err(e) => out.push_str(&format!(
                    "Start Menu: warning ({}): {e}\n\n",
                    shortcut_path.display()
                )),
            }
        }
    }

    let mut args = vec!["mcp".to_string()];
    if let Some(r) = root {
        args.push("--root".to_string());
        args.push(r.to_string());
    }

    let mut targets = detect_targets(homes);
    let mut detected_count = 0usize;
    let mut updated_or_planned = 0usize;
    let mut failed_count = 0usize;
    out.push_str("Agents:\n");

    for t in &mut targets {
        if !allowed(t.id) {
            out.push_str(&format!("  - {:<15} skipped (not in --only)\n", t.name));
            continue;
        }
        if !t.detected {
            out.push_str(&format!("  - {:<15} not detected ({})\n", t.name, t.config_path.display()));
            continue;
        }
        detected_count += 1;
        if atomcode_mcp_disabled(t) {
            // Also exclude this target from install's dry-run rule/hook previews.
            t.detected = false;
            out.push_str(&format!("  - {:<15} skipped (fastsh MCP disabled)\n", t.name));
            continue;
        }
        if dry_run {
            updated_or_planned += 1;
            out.push_str(&format!(
                "  ✔ {:<15} would update {}\n",
                t.name,
                t.config_path.display()
            ));
            if t.id == "t3-code" {
                out.push_str(
                    "    Note: running T3 Code may overwrite settings.json while open; close T3 Code first or re-run after closing.\n",
                );
            }
            continue;
        }

        let res = match t.kind {
            TargetConfigKind::Spec(ConfigKindSpec::JsonServers {
                path,
                shape,
                ensure_schema_version,
            }) => upsert_json_servers(
                &t.config_path,
                path,
                shape,
                ensure_schema_version,
                &config_exe,
                &args,
            ),
            TargetConfigKind::T3Stdio { path } => {
                upsert_json_t3_stdio(&t.config_path, path, &config_exe, &args)
            }
            TargetConfigKind::Spec(ConfigKindSpec::TomlServers) => {
                upsert_codex_toml_config(&t.config_path, &config_exe, &args)
            }
            TargetConfigKind::Spec(ConfigKindSpec::DshCordisYaml) => {
                upsert_dsh_cordis_yaml(&t.config_path, &config_exe, &args)
            }
            TargetConfigKind::Spec(ConfigKindSpec::YamlMapServers { section }) => {
                upsert_yaml_map_entry(&t.config_path, section, "fastsh", &config_exe, &args)
            }
        };
        match res {
            Ok(backed_up) => {
                updated_or_planned += 1;
                let bak_note = if backed_up { " (backup saved)" } else { "" };
                out.push_str(&format!(
                    "  ✔ {:<15} updated {}{}\n",
                    t.name,
                    t.config_path.display(),
                    bak_note
                ));
                if t.id == "t3-code" {
                    out.push_str(
                        "    Note: running T3 Code may overwrite settings.json while open; close T3 Code first or re-run after closing.\n",
                    );
                }
            }
            Err(e) => {
                failed_count += 1;
                out.push_str(&format!(
                    "  ✗ {:<15} failed {}: {}\n",
                    t.name,
                    t.config_path.display(),
                    e
                ));
            }
        }
    }

    if detected_count == 0 {
        out.push_str("\nNo supported AI agent config directories detected.\n");
    } else if updated_or_planned > 0 {
        out.push_str("\nRestart your AI agent (or reload MCP servers) to activate `fastsh`.\n");
        if !with_rules {
            out.push_str(
                "Tip: Repeat this install command with `--with-rules` so supported agents (including Codex CLI) prefer `fastsh` over their built-in shell and their hooks use the same executable.\n",
            );
        }
    }
    if with_rules {
        let mut rules = detect_rule_targets(homes, &targets, dry_run, no_hooks);
        rules.retain(|r| allowed(r.agent()));
        if rules.iter().any(|r| match r {
            RuleTarget::Standalone { detected, .. } | RuleTarget::MarkedBlock { detected, .. } => {
                *detected
            }
        }) {
            out.push_str("\nAgent Rules:\n");
            for r in &rules {
                match r {
                    RuleTarget::Standalone {
                        path,
                        content,
                        marker,
                        detected: true,
                        ..
                    } => {
                        if dry_run {
                            if path.is_file() && !is_standalone_file_managed(path, *marker) {
                                out.push_str(&format!(
                                    "  - would skip {} (user-owned file)\n",
                                    path.display()
                                ));
                            } else {
                                out.push_str(&format!("  ✔ would write {}\n", path.display()));
                            }
                        } else {
                            match upsert_standalone_file(
                                path,
                                content,
                                StandaloneFileSpec {
                                    marker: *marker,
                                    save_backup: false,
                                },
                            ) {
                                Ok(StandaloneWriteOutcome::Written { .. }) => {
                                    out.push_str(&format!("  ✔ wrote {}\n", path.display()))
                                }
                                Ok(StandaloneWriteOutcome::SkippedUserOwned) => out.push_str(&format!(
                                    "  - skipped {} (user-owned file)\n",
                                    path.display()
                                )),
                                Err(e) => out.push_str(&format!("  ✗ failed {}: {e}\n", path.display())),
                            }
                        }
                    }
                    RuleTarget::MarkedBlock { path, content, detected: true, .. } => {
                        if dry_run {
                            out.push_str(&format!("  ✔ would update {}\n", path.display()));
                        } else {
                            match upsert_marked_block(
                                path,
                                RULE_BLOCK_START,
                                RULE_BLOCK_END,
                                content,
                                EmptyFilePolicy::DeleteFile,
                            ) {
                                Ok(bak) => {
                                    let note = if bak { " (backup saved)" } else { "" };
                                    out.push_str(&format!("  ✔ updated {}{}\n", path.display(), note));
                                }
                                Err(e) => out.push_str(&format!("  ✗ failed {}: {e}\n", path.display())),
                            }
                        }
                    }
                    _ => {}
                }
            }
            // The `/fastsh` skill replaces the pre-2.0 IDE workflow: drop the stale copy on
            // upgrade so Antigravity does not load two diverging instruction sets.
            let agy_rules_written = rules.iter().any(|r| {
                matches!(r, RuleTarget::Standalone { agent: "antigravity", detected: true, .. })
            });
            let legacy = legacy_antigravity_workflow_path(homes);
            if agy_rules_written && is_fastsh_legacy_workflow(&legacy) {
                if dry_run {
                    out.push_str(&format!("  ✔ would remove legacy {}\n", legacy.display()));
                } else {
                    match fs::remove_file(&legacy) {
                        Ok(()) => {
                            out.push_str(&format!("  ✔ removed legacy {}\n", legacy.display()))
                        }
                        Err(e) => out.push_str(&format!(
                            "  ✗ failed to remove legacy {}: {e}\n",
                            legacy.display()
                        )),
                    }
                }
            }
        }

        let mut hook_targets = detect_hook_targets(homes, &targets, dry_run);
        hook_targets.retain(|h| allowed(h.agent()));
        if !no_hooks
            && hook_targets.iter().any(|h| match h {
                HookTarget::Json { detected, .. } | HookTarget::Standalone { detected, .. } => {
                    *detected
                }
            })
        {
            out.push_str("\nEnforcement Hooks:\n");
            for h in &hook_targets {
                match h {
                    HookTarget::Json { path, kind, detected: true, .. } => {
                        if dry_run {
                            if *kind == JsonHookKind::AtomCode {
                                let check = read_json_object_or_empty(path).and_then(|mut root| {
                                    atomcode_hooks_for_update(&mut root).map(|_| ())
                                });
                                if let Err(e) = check {
                                    out.push_str(&format!("  - would skip {}: {e}\n", path.display()));
                                    continue;
                                }
                            }
                            out.push_str(&format!("  ✔ would update {}\n", path.display()));
                        } else {
                            match upsert_json_hook(path, *kind, &config_exe) {
                                Ok(bak) => {
                                    let note = if bak { " (backup saved)" } else { "" };
                                    out.push_str(&format!("  ✔ updated {}{}\n", path.display(), note));
                                }
                                Err(e) => out.push_str(&format!("  ✗ failed {}: {e}\n", path.display())),
                            }
                        }
                    }
                    HookTarget::Standalone {
                        path,
                        marker,
                        content,
                        cordis_patch,
                        detected: true,
                        ..
                    } => {
                        if dry_run {
                            if path.is_file() && !is_standalone_file_managed(path, *marker) {
                                out.push_str(&format!(
                                    "  - would skip {} (user-owned file)\n",
                                    path.display()
                                ));
                            } else if let Some(cordis) = cordis_patch {
                                out.push_str(&format!(
                                    "  ✔ would write {} and update {}\n",
                                    path.display(),
                                    cordis.display()
                                ));
                            } else {
                                out.push_str(&format!("  ✔ would write {}\n", path.display()));
                            }
                        } else {
                            match upsert_standalone_hook(path, *marker, content, cordis_patch.as_deref()) {
                                Ok(StandaloneWriteOutcome::Written { backed_up }) => {
                                    let note = if backed_up { " (backup saved)" } else { "" };
                                    if let Some(cordis) = cordis_patch {
                                        out.push_str(&format!(
                                            "  ✔ wrote {} and updated {}{}\n",
                                            path.display(),
                                            cordis.display(),
                                            note
                                        ));
                                    } else {
                                        out.push_str(&format!("  ✔ wrote {}{}\n", path.display(), note));
                                    }
                                }
                                Ok(StandaloneWriteOutcome::SkippedUserOwned) => {
                                    out.push_str(&format!(
                                        "  - skipped {} (user-owned file)\n",
                                        path.display()
                                    ));
                                }
                                Err(e) => {
                                    let target = cordis_patch.as_deref().unwrap_or(path);
                                    out.push_str(&format!("  ✗ failed {}: {e}\n", target.display()));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    let ms = start.elapsed().as_millis();
    out.push_str(&format!("[{ms}ms · install]"));
    if !dry_run && failed_count > 0 && updated_or_planned == 0 {
        return Err(format!(
            "{out}\ninstall failed: all {failed_count} detected target(s) failed to update"
        ));
    }
    Ok(out)
}

/// Identity of the file `path` opens to: (volume serial, file index) on Windows, (dev, ino) elsewhere.
#[cfg(windows)]
fn file_identity(path: &Path) -> Option<(u32, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };

    let file = fs::File::open(path).ok()?;
    // SAFETY: BY_HANDLE_FILE_INFORMATION is plain data; zeroed bytes are overwritten on success.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `file` keeps the handle open for the call and `info` is a valid out-pointer.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) };
    (ok != 0).then(|| {
        (
            info.dwVolumeSerialNumber,
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        )
    })
}

#[cfg(not(windows))]
fn file_identity(path: &Path) -> Option<(u32, u64)> {
    use std::os::unix::fs::MetadataExt;
    let md = fs::metadata(path).ok()?;
    Some((md.dev() as u32, md.ino()))
}

/// Pre-2.0 Antigravity IDE workflow written by older fastsh releases; replaced by the
/// `~/.gemini/config/skills/fastsh/SKILL.md` skill.
fn legacy_antigravity_workflow_path(homes: &HomePaths) -> PathBuf {
    homes
        .user_profile
        .join(".gemini")
        .join("antigravity")
        .join("global_workflows")
        .join("fastsh.md")
}

fn antigravity_skill_dir(homes: &HomePaths) -> PathBuf {
    homes
        .user_profile
        .join(".gemini")
        .join("config")
        .join("skills")
        .join("fastsh")
}

/// True only for a workflow fastsh generated (it starts with the rendered rule heading), so a
/// user's own `global_workflows/fastsh.md` is never deleted.
fn is_fastsh_legacy_workflow(path: &Path) -> bool {
    fs::read_to_string(path)
        .is_ok_and(|raw| strip_bom(&raw).trim_start().starts_with(RULE_CONTENT_HEADING))
}

/// Physical location of `path` when this process runs inside an MSIX app's file-system
/// virtualization (e.g. the Claude Desktop Store package).
fn msix_physical_path(homes: &HomePaths, path: &Path) -> Option<PathBuf> {
    let packages = homes.local_appdata.join("Packages");
    if path.starts_with(&packages) {
        return None;
    }
    let (area, rest) = if let Ok(rest) = path.strip_prefix(&homes.local_appdata) {
        ("Local", rest)
    } else if let Ok(rest) = path.strip_prefix(&homes.appdata) {
        ("Roaming", rest)
    } else {
        return None;
    };
    let id = file_identity(path)?;
    fs::read_dir(&packages)
        .ok()?
        .flatten()
        .map(|pkg| pkg.path().join("LocalCache").join(area).join(rest))
        .find(|candidate| candidate.is_file() && file_identity(candidate) == Some(id))
}

pub fn run_uninstall_with_paths(homes: &HomePaths, dry_run: bool) -> Result<String, String> {
    let start = Instant::now();
    let mut out = String::new();
    let mut warnings: Vec<String> = Vec::new();
    if dry_run {
        out.push_str("fastsh uninstall (dry-run — no files modified)\n");
    } else {
        out.push_str("fastsh uninstall\n");
    }
    out.push_str("================\n\nAgents:\n");

    let targets = detect_targets_with_opts(homes, false);
    for t in &targets {
        if !t.config_path.is_file() {
            out.push_str(&format!("  - {:<15} not found ({})\n", t.name, t.config_path.display()));
            continue;
        }
        if dry_run {
            if matches!(
                t.kind,
                TargetConfigKind::Spec(ConfigKindSpec::DshCordisYaml)
            ) {
                match check_marked_block(&t.config_path, DSH_MCP_START, DSH_MCP_END) {
                    Ok(true) => out.push_str(&format!(
                        "  ✔ {:<15} would remove fastsh from {}\n",
                        t.name,
                        t.config_path.display()
                    )),
                    Ok(false) => out.push_str(&format!(
                        "  - {:<15} fastsh not present ({})\n",
                        t.name,
                        t.config_path.display()
                    )),
                    Err(e) => {
                        let warn = format!("{}: {e}", t.config_path.display());
                        out.push_str(&format!("  ⚠ {:<15} {warn}\n", t.name));
                        warnings.push(warn);
                    }
                }
            } else {
                let has_entry = is_target_configured(t) || atomcode_mcp_disabled(t);
                if has_entry {
                    out.push_str(&format!(
                        "  ✔ {:<15} would remove fastsh from {}\n",
                        t.name,
                        t.config_path.display()
                    ));
                } else {
                    out.push_str(&format!(
                        "  - {:<15} fastsh not present ({})\n",
                        t.name,
                        t.config_path.display()
                    ));
                }
            }
            continue;
        }

        let res = match t.kind {
            TargetConfigKind::Spec(ConfigKindSpec::JsonServers { path, .. })
            | TargetConfigKind::T3Stdio { path } => remove_json_servers(&t.config_path, path),
            TargetConfigKind::Spec(ConfigKindSpec::TomlServers) => {
                remove_codex_toml_config(&t.config_path)
            }
            TargetConfigKind::Spec(ConfigKindSpec::DshCordisYaml) => {
                remove_dsh_cordis_yaml(&t.config_path)
            }
            TargetConfigKind::Spec(ConfigKindSpec::YamlMapServers { section }) => {
                remove_yaml_map_entry(&t.config_path, section, "fastsh")
            }
        };
        match res {
            Ok(true) => out.push_str(&format!(
                "  ✔ {:<15} removed fastsh from {}\n",
                t.name,
                t.config_path.display()
            )),
            Ok(false) => out.push_str(&format!(
                "  - {:<15} fastsh not present ({})\n",
                t.name,
                t.config_path.display()
            )),
            Err(e) => {
                let warn = format!("{}: {e}", t.config_path.display());
                out.push_str(&format!("  ⚠ {:<15} {warn}\n", t.name));
                warnings.push(warn);
            }
        }
    }

    let mut active_rules: Vec<RuleTarget> = detect_rule_targets(homes, &targets, true, true)
        .into_iter()
        .filter(|r| match r {
            RuleTarget::Standalone { path, marker, .. } => {
                is_standalone_file_managed(path, *marker)
            }
            RuleTarget::MarkedBlock { path, .. } => has_marked_block(path, RULE_BLOCK_START),
        })
        .collect();
    let legacy_agy_workflow = legacy_antigravity_workflow_path(homes);
    if is_fastsh_legacy_workflow(&legacy_agy_workflow) {
        active_rules.push(RuleTarget::Standalone {
            agent: "antigravity",
            path: legacy_agy_workflow,
            content: String::new(),
            marker: None,
            detected: true,
        });
    }
    let agy_skill_dir = antigravity_skill_dir(homes);
    if !active_rules.is_empty() {
        out.push_str("\nAgent Rules:\n");
        for rule in active_rules {
            match rule {
                RuleTarget::Standalone { path, marker, .. } => {
                    if dry_run {
                        out.push_str(&format!("  ✔ would remove {}\n", path.display()));
                    } else {
                        match remove_standalone_file(&path, marker) {
                            Ok(true) => {
                                out.push_str(&format!("  ✔ removed {}\n", path.display()));
                                // Drop `skills/fastsh/` only when empty (user files stay).
                                if path.parent() == Some(agy_skill_dir.as_path()) {
                                    let _ = fs::remove_dir(&agy_skill_dir);
                                }
                            }
                            Ok(false) => {}
                            Err(e) => {
                                let warn = format!("{}: {e}", path.display());
                                out.push_str(&format!("  ⚠ {warn}\n"));
                                warnings.push(warn);
                            }
                        }
                    }
                }
                RuleTarget::MarkedBlock { path, .. } => {
                    if dry_run {
                        match check_marked_block(&path, RULE_BLOCK_START, RULE_BLOCK_END) {
                            Ok(true) => out.push_str(&format!(
                                "  ✔ would remove fastsh rules from {}\n",
                                path.display()
                            )),
                            Ok(false) => {}
                            Err(e) => {
                                let warn = format!("{}: {e}", path.display());
                                out.push_str(&format!("  ⚠ {warn}\n"));
                                warnings.push(warn);
                            }
                        }
                    } else {
                        match remove_marked_block(
                            &path,
                            RULE_BLOCK_START,
                            RULE_BLOCK_END,
                            EmptyFilePolicy::DeleteFile,
                        ) {
                            Ok(true) => out.push_str(&format!(
                                "  ✔ removed fastsh rules from {}\n",
                                path.display()
                            )),
                            Ok(false) => {}
                            Err(e) => {
                                let warn = format!("{}: {e}", path.display());
                                out.push_str(&format!("  ⚠ {warn}\n"));
                                warnings.push(warn);
                            }
                        }
                    }
                }
            }
        }
    }

    let active_hooks: Vec<HookTarget> = detect_hook_targets(homes, &targets, true)
        .into_iter()
        .filter(|h| match h {
            HookTarget::Json { path, kind, .. } => json_hook_has_fastsh(path, *kind),
            HookTarget::Standalone {
                path,
                marker,
                cordis_patch,
                ..
            } => {
                is_standalone_file_managed(path, *marker)
                    || cordis_patch
                        .as_ref()
                        .is_some_and(|c| has_marked_block(c, DSH_HOOK_START))
            }
        })
        .collect();
    if !active_hooks.is_empty() {
        out.push_str("\nEnforcement Hooks:\n");
        for h in active_hooks {
            match h {
                HookTarget::Json { path, kind, .. } => {
                    if dry_run {
                        out.push_str(&format!("  ✔ would remove fastsh hook from {}\n", path.display()));
                    } else {
                        match remove_json_hook(&path, kind) {
                            Ok(true) => out.push_str(&format!(
                                "  ✔ removed fastsh hook from {}\n",
                                path.display()
                            )),
                            Ok(false) => {}
                            Err(e) => {
                                let warn = format!("{}: {e}", path.display());
                                out.push_str(&format!("  ⚠ {warn}\n"));
                                warnings.push(warn);
                            }
                        }
                    }
                }
                HookTarget::Standalone {
                    path,
                    marker,
                    cordis_patch,
                    ..
                } => {
                    if dry_run {
                        if let Some(cordis) = cordis_patch {
                            match check_marked_block(&cordis, DSH_HOOK_START, DSH_HOOK_END) {
                                Ok(_) => out.push_str(&format!(
                                    "  ✔ would remove fastsh guard from {} and {}\n",
                                    cordis.display(),
                                    path.display()
                                )),
                                Err(e) => {
                                    let enriched = format_cordis_hook_error(&cordis, &path, e);
                                    let warn = format!("{}: {enriched}", cordis.display());
                                    out.push_str(&format!("  ⚠ {warn}\n"));
                                    warnings.push(warn);
                                }
                            }
                        } else {
                            out.push_str(&format!("  ✔ would remove {}\n", path.display()));
                        }
                    } else {
                        match remove_standalone_hook(&path, marker, cordis_patch.as_deref()) {
                            Ok(true) => {
                                if let Some(cordis) = cordis_patch {
                                    out.push_str(&format!(
                                        "  ✔ removed fastsh guard from {} and {}\n",
                                        cordis.display(),
                                        path.display()
                                    ));
                                } else {
                                    out.push_str(&format!("  ✔ removed {}\n", path.display()));
                                }
                            }
                            Ok(false) => {}
                            Err(e) => {
                                let target = cordis_patch.as_deref().unwrap_or(&path);
                                let warn = format!("{}: {e}", target.display());
                                out.push_str(&format!("  ⚠ {warn}\n"));
                                warnings.push(warn);
                            }
                        }
                    }
                }
            }
        }
    }

    let shortcut_path = start_menu_shortcut_path(homes);
    if shortcut_path.is_file() {
        out.push_str("\nStart Menu:\n");
        if dry_run {
            out.push_str(&format!("  ✔ would remove {}\n", shortcut_path.display()));
        } else {
            match remove_start_menu_shortcut(&shortcut_path) {
                Ok(true) => out.push_str(&format!("  ✔ removed {}\n", shortcut_path.display())),
                Ok(false) => {}
                Err(e) => {
                    let warn = format!("{}: {e}", shortcut_path.display());
                    out.push_str(&format!("  ⚠ {warn}\n"));
                    warnings.push(warn);
                }
            }
        }
    }

    if !warnings.is_empty() {
        out.push_str("\nWarnings:\n");
        for w in &warnings {
            out.push_str(&format!("  ⚠ {w}\n"));
        }
    }

    let ms = start.elapsed().as_millis();
    out.push_str(&format!("\n[{ms}ms · uninstall]"));
    Ok(out)
}

/// Copies `source_exe` over `target_exe` via a rotate-and-rename swap. Returns the path of the
/// previous binary when it is still locked (e.g. a running MCP server) and had to be kept as
/// `fastsh.exe.old.<pid>`.
fn install_binary(source_exe: &Path, target_exe: &Path) -> Result<Option<PathBuf>, String> {
    if let Some(parent) = target_exe.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let pid = std::process::id();
    let tmp_exe = target_exe.with_extension(format!("exe.tmp.{pid}"));
    let old_exe = target_exe.with_extension(format!("exe.old.{pid}"));
    let _ = fs::remove_file(&tmp_exe);
    let _ = fs::remove_file(&old_exe);

    fs::copy(source_exe, &tmp_exe)
        .map_err(|e| format!("failed to copy to {}: {e}", tmp_exe.display()))?;

    let moved_old = if target_exe.exists() {
        if let Err(e) = fs::rename(target_exe, &old_exe) {
            let _ = fs::remove_file(&tmp_exe);
            return Err(format!("failed to rotate existing binary {}: {e}", target_exe.display()));
        }
        true
    } else {
        false
    };

    if let Err(e) = fs::rename(&tmp_exe, target_exe) {
        if moved_old {
            let _ = fs::rename(&old_exe, target_exe);
        }
        let _ = fs::remove_file(&tmp_exe);
        return Err(format!("failed to install {}: {e}", target_exe.display()));
    }

    if moved_old {
        let _ = fs::remove_file(&old_exe);
    }
    crate::update::cleanup_stale_exe_artifacts(target_exe);
    Ok((moved_old && old_exe.exists()).then_some(old_exe))
}

fn start_menu_shortcut_path(homes: &HomePaths) -> PathBuf {
    homes
        .appdata
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join("fastsh.lnk")
}

#[cfg(windows)]
fn to_wide_z(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(windows)]
fn create_start_menu_shortcut(shortcut_path: &Path, target_exe: &Path) -> Result<(), String> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> i32;
        fn CoUninitialize();
        fn CoCreateInstance(
            rclsid: *const Guid,
            p_unk_outer: *mut c_void,
            dw_cls_context: u32,
            riid: *const Guid,
            ppv: *mut *mut c_void,
        ) -> i32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn SHChangeNotify(
            w_event_id: i32,
            u_flags: u32,
            dw_item1: *const c_void,
            dw_item2: *const c_void,
        );
    }

    const CLSID_SHELL_LINK: Guid = Guid {
        data1: 0x0002_1401,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };
    const IID_ISHELL_LINK_W: Guid = Guid {
        data1: 0x0002_14F9,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };
    const IID_IPERSIST_FILE: Guid = Guid {
        data1: 0x0000_010b,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };

    struct ComInitGuard(bool);
    impl Drop for ComInitGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    struct ComPtr(*mut c_void);
    impl Drop for ComPtr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let vtbl = *(self.0 as *const *const *const c_void);
                    let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                        std::mem::transmute(*vtbl.add(2));
                    release(self.0);
                }
            }
        }
    }

    fn check_hr(step: &str, hr: i32) -> Result<(), String> {
        if hr < 0 {
            Err(format!("{step} failed (HRESULT 0x{:08X})", hr as u32))
        } else {
            Ok(())
        }
    }

    fn path_wide_z(p: &Path) -> Vec<u16> {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    if let Some(parent) = shortcut_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }

    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const RPC_E_CHANGED_MODE: i32 = 0x8001_0106u32 as i32;
    const CLSCTX_INPROC_SERVER: u32 = 0x1;
    const SW_SHOWMINNOACTIVE: i32 = 7;

    let co_hr = unsafe { CoInitializeEx(null_mut(), COINIT_APARTMENTTHREADED) };
    let need_uninit = if co_hr == 0 || co_hr == 1 {
        true
    } else if co_hr == RPC_E_CHANGED_MODE {
        false
    } else {
        return Err(format!("CoInitializeEx failed (HRESULT 0x{:08X})", co_hr as u32));
    };
    let _com_guard = ComInitGuard(need_uninit);

    let mut raw_link: *mut c_void = null_mut();
    check_hr(
        "CoCreateInstance(ShellLink)",
        unsafe {
            CoCreateInstance(
                &CLSID_SHELL_LINK,
                null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_ISHELL_LINK_W,
                &mut raw_link,
            )
        },
    )?;
    let shell_link = ComPtr(raw_link);
    let sl_vtbl = unsafe { *(shell_link.0 as *const *const *const c_void) };

    let set_str_slot = |slot: usize, label: &str, w: &[u16]| -> Result<(), String> {
        let f: unsafe extern "system" fn(*mut c_void, *const u16) -> i32 =
            unsafe { std::mem::transmute(*sl_vtbl.add(slot)) };
        check_hr(label, unsafe { f(shell_link.0, w.as_ptr()) })
    };

    let target_w = path_wide_z(target_exe);
    set_str_slot(20, "IShellLinkW::SetPath", &target_w)?;

    if let Some(work_dir) = target_exe.parent() {
        let dir_w = path_wide_z(work_dir);
        set_str_slot(9, "IShellLinkW::SetWorkingDirectory", &dir_w)?;
    }

    let empty_w = to_wide_z("");
    set_str_slot(11, "IShellLinkW::SetArguments", &empty_w)?;

    let desc_w = to_wide_z("fastsh — Local AI agent savings dashboard");
    set_str_slot(7, "IShellLinkW::SetDescription", &desc_w)?;

    let set_icon: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> i32 =
        unsafe { std::mem::transmute(*sl_vtbl.add(17)) };
    check_hr("IShellLinkW::SetIconLocation", unsafe {
        set_icon(shell_link.0, target_w.as_ptr(), 0)
    })?;

    let set_show: unsafe extern "system" fn(*mut c_void, i32) -> i32 =
        unsafe { std::mem::transmute(*sl_vtbl.add(15)) };
    check_hr("IShellLinkW::SetShowCmd", unsafe {
        set_show(shell_link.0, SW_SHOWMINNOACTIVE)
    })?;

    let query_iface: unsafe extern "system" fn(
        *mut c_void,
        *const Guid,
        *mut *mut c_void,
    ) -> i32 = unsafe { std::mem::transmute(*sl_vtbl) };
    let mut raw_pf: *mut c_void = null_mut();
    check_hr("QueryInterface(IPersistFile)", unsafe {
        query_iface(shell_link.0, &IID_IPERSIST_FILE, &mut raw_pf)
    })?;
    let persist_file = ComPtr(raw_pf);
    let pf_vtbl = unsafe { *(persist_file.0 as *const *const *const c_void) };

    let save_fn: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> i32 =
        unsafe { std::mem::transmute(*pf_vtbl.add(6)) };
    let lnk_w = path_wide_z(shortcut_path);
    check_hr("IPersistFile::Save", unsafe {
        save_fn(persist_file.0, lnk_w.as_ptr(), 1)
    })?;

    if let Some(parent) = shortcut_path.parent() {
        const SHCNE_UPDATEDIR: i32 = 0x0000_1000;
        const SHCNF_PATHW: u32 = 0x0005;
        let parent_w = path_wide_z(parent);
        unsafe {
            SHChangeNotify(
                SHCNE_UPDATEDIR,
                SHCNF_PATHW,
                parent_w.as_ptr() as *const c_void,
                null(),
            );
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn create_start_menu_shortcut(_shortcut_path: &Path, _target_exe: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(windows)]
fn remove_start_menu_shortcut(shortcut_path: &Path) -> Result<bool, String> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null;

    #[link(name = "shell32")]
    extern "system" {
        fn SHChangeNotify(
            w_event_id: i32,
            u_flags: u32,
            dw_item1: *const c_void,
            dw_item2: *const c_void,
        );
    }

    if !shortcut_path.is_file() {
        return Ok(false);
    }
    fs::remove_file(shortcut_path)
        .map_err(|e| format!("failed to remove {}: {e}", shortcut_path.display()))?;
    if let Some(parent) = shortcut_path.parent() {
        const SHCNE_UPDATEDIR: i32 = 0x0000_1000;
        const SHCNF_PATHW: u32 = 0x0005;
        let parent_w: Vec<u16> = parent
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            SHChangeNotify(
                SHCNE_UPDATEDIR,
                SHCNF_PATHW,
                parent_w.as_ptr() as *const c_void,
                null(),
            );
        }
    }
    Ok(true)
}

#[cfg(not(windows))]
fn remove_start_menu_shortcut(_shortcut_path: &Path) -> Result<bool, String> {
    Ok(false)
}

fn ensure_backup(path: &Path) -> Result<bool, String> {
    if !path.is_file() {
        return Ok(false);
    }
    let mut bak = path.as_os_str().to_os_string();
    bak.push(".fastsh.bak");
    let bak_path = PathBuf::from(bak);
    if bak_path.exists() {
        return Ok(false);
    }
    fs::copy(path, &bak_path)
        .map_err(|e| format!("backup failed ({}): {e}", bak_path.display()))?;
    Ok(true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsonHookKind {
    Antigravity,
    ClaudeCode,
    Zcode,
    AtomCode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmptyFilePolicy {
    DeleteFile,
    YamlEmptyArray,
}

fn json_get_path<'a>(mut cur: &'a Value, path: &[&str]) -> Option<&'a Value> {
    for seg in path {
        cur = cur.get(*seg)?;
    }
    Some(cur)
}

fn json_ensure_obj_path<'a>(
    root: &'a mut Value,
    path: &[&str],
) -> Result<&'a mut Map<String, Value>, String> {
    let mut cur = root;
    for seg in path {
        let obj = cur
            .as_object_mut()
            .ok_or_else(|| format!("expected JSON object before `{seg}`"))?;
        cur = obj.entry((*seg).to_string()).or_insert_with(|| Value::Object(Map::new()));
    }
    cur.as_object_mut()
        .ok_or_else(|| format!("`{}` must be a JSON object", path.join(".")))
}

fn json_get_obj_path_mut<'a>(
    mut cur: &'a mut Value,
    path: &[&str],
) -> Option<&'a mut Map<String, Value>> {
    for seg in path {
        cur = cur.as_object_mut()?.get_mut(*seg)?;
    }
    cur.as_object_mut()
}

fn strip_jsonc(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut no_comments = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut in_str = false;
    let mut esc = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            no_comments.push(b);
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            i += 1;
        } else if b == b'"' {
            in_str = true;
            no_comments.push(b);
            i += 1;
        } else if bytes[i..].starts_with(b"//") {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if bytes[i..].starts_with(b"/*") {
            i += 2;
            while i < bytes.len() {
                if bytes[i..].starts_with(b"*/") {
                    i += 2;
                    break;
                }
                i += 1;
            }
        } else {
            no_comments.push(b);
            i += 1;
        }
    }

    let mut clean = Vec::with_capacity(no_comments.len());
    let mut j = 0;
    in_str = false;
    esc = false;
    while j < no_comments.len() {
        let b = no_comments[j];
        if in_str {
            clean.push(b);
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
        } else if b == b'"' {
            in_str = true;
            clean.push(b);
        } else if b == b',' {
            let mut k = j + 1;
            while k < no_comments.len() && no_comments[k].is_ascii_whitespace() {
                k += 1;
            }
            if !matches!(no_comments.get(k), Some(&b'}') | Some(&b']')) {
                clean.push(b);
            }
        } else {
            clean.push(b);
        }
        j += 1;
    }

    String::from_utf8(clean).unwrap_or_else(|_| raw.to_string())
}

fn has_jsonc_comments(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let mut i = 0;
    let mut in_str = false;
    let mut esc = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            i += 1;
        } else if b == b'"' {
            in_str = true;
            i += 1;
        } else if bytes[i..].starts_with(b"//") || bytes[i..].starts_with(b"/*") {
            return true;
        } else {
            i += 1;
        }
    }
    false
}

struct JsoncNode {
    start: usize,
    end: usize,
    kind: JsoncKind,
}

enum JsoncKind {
    Object {
        open_brace: usize,
        close_brace: usize,
        members: Vec<JsoncMember>,
    },
    Other,
}

struct JsoncMember {
    key: String,
    key_start: usize,
    value: JsoncNode,
    trailing_comma: Option<usize>,
}

fn skip_jsonc_ws_comments(bytes: &[u8], pos: &mut usize) -> bool {
    while *pos < bytes.len() {
        if bytes[*pos].is_ascii_whitespace() {
            *pos += 1;
        } else if bytes[*pos..].starts_with(b"//") {
            *pos += 2;
            while *pos < bytes.len() && bytes[*pos] != b'\n' {
                *pos += 1;
            }
        } else if bytes[*pos..].starts_with(b"/*") {
            *pos += 2;
            let mut closed = false;
            while *pos + 1 < bytes.len() {
                if bytes[*pos..].starts_with(b"*/") {
                    *pos += 2;
                    closed = true;
                    break;
                }
                *pos += 1;
            }
            if !closed {
                return false;
            }
        } else {
            break;
        }
    }
    true
}

fn parse_jsonc_string(src: &str, pos: &mut usize) -> Option<(usize, usize, String)> {
    let bytes = src.as_bytes();
    if bytes.get(*pos) != Some(&b'"') {
        return None;
    }
    let start = *pos;
    *pos += 1;
    let mut esc = false;
    while *pos < bytes.len() {
        let b = bytes[*pos];
        if esc {
            esc = false;
        } else if b == b'\\' {
            esc = true;
        } else if b == b'"' {
            *pos += 1;
            let end = *pos;
            let decoded: String = serde_json::from_str(&src[start..end]).ok()?;
            return Some((start, end, decoded));
        }
        *pos += 1;
    }
    None
}

fn parse_jsonc_value(src: &str, pos: &mut usize, depth: usize) -> Option<JsoncNode> {
    if depth > 64 {
        return None;
    }
    let bytes = src.as_bytes();
    if !skip_jsonc_ws_comments(bytes, pos) {
        return None;
    }
    let &b = bytes.get(*pos)?;
    let start = *pos;
    match b {
        b'{' => {
            let open_brace = *pos;
            *pos += 1;
            let mut members = Vec::new();
            loop {
                if !skip_jsonc_ws_comments(bytes, pos) {
                    return None;
                }
                if bytes.get(*pos) == Some(&b'}') {
                    let close_brace = *pos;
                    *pos += 1;
                    return Some(JsoncNode {
                        start,
                        end: *pos,
                        kind: JsoncKind::Object {
                            open_brace,
                            close_brace,
                            members,
                        },
                    });
                }
                let (key_start, _, key) = parse_jsonc_string(src, pos)?;
                if !skip_jsonc_ws_comments(bytes, pos) || bytes.get(*pos) != Some(&b':') {
                    return None;
                }
                *pos += 1;
                let value = parse_jsonc_value(src, pos, depth + 1)?;
                if !skip_jsonc_ws_comments(bytes, pos) {
                    return None;
                }
                if bytes.get(*pos) == Some(&b',') {
                    let trailing_comma = Some(*pos);
                    *pos += 1;
                    members.push(JsoncMember {
                        key,
                        key_start,
                        value,
                        trailing_comma,
                    });
                } else if bytes.get(*pos) == Some(&b'}') {
                    let close_brace = *pos;
                    *pos += 1;
                    members.push(JsoncMember {
                        key,
                        key_start,
                        value,
                        trailing_comma: None,
                    });
                    return Some(JsoncNode {
                        start,
                        end: *pos,
                        kind: JsoncKind::Object {
                            open_brace,
                            close_brace,
                            members,
                        },
                    });
                } else {
                    return None;
                }
            }
        }
        b'[' => {
            *pos += 1;
            loop {
                if !skip_jsonc_ws_comments(bytes, pos) {
                    return None;
                }
                if bytes.get(*pos) == Some(&b']') {
                    *pos += 1;
                    return Some(JsoncNode {
                        start,
                        end: *pos,
                        kind: JsoncKind::Other,
                    });
                }
                let _ = parse_jsonc_value(src, pos, depth + 1)?;
                if !skip_jsonc_ws_comments(bytes, pos) {
                    return None;
                }
                if bytes.get(*pos) == Some(&b',') {
                    *pos += 1;
                } else if bytes.get(*pos) == Some(&b']') {
                    *pos += 1;
                    return Some(JsoncNode {
                        start,
                        end: *pos,
                        kind: JsoncKind::Other,
                    });
                } else {
                    return None;
                }
            }
        }
        b'"' => {
            let (s_start, end, _) = parse_jsonc_string(src, pos)?;
            Some(JsoncNode {
                start: s_start,
                end,
                kind: JsoncKind::Other,
            })
        }
        _ => {
            while *pos < bytes.len()
                && !bytes[*pos].is_ascii_whitespace()
                && !matches!(bytes[*pos], b',' | b'}' | b']' | b'/')
            {
                *pos += 1;
            }
            if *pos == start {
                return None;
            }
            Some(JsoncNode {
                start,
                end: *pos,
                kind: JsoncKind::Other,
            })
        }
    }
}

fn parse_jsonc_root(src: &str) -> Option<JsoncNode> {
    let mut pos = 0;
    let node = parse_jsonc_value(src, &mut pos, 0)?;
    if !skip_jsonc_ws_comments(src.as_bytes(), &mut pos) || pos != src.len() {
        return None;
    }
    Some(node)
}

fn jsonc_indent_of(src: &str, offset: usize) -> &str {
    let line_start = src[..offset].rfind('\n').map_or(0, |p| p + 1);
    let len = src[line_start..offset]
        .bytes()
        .take_while(|b| matches!(b, b' ' | b'\t'))
        .count();
    &src[line_start..line_start + len]
}

fn format_json_indented(val: &Value, base_indent: &str, nl: &str) -> Option<String> {
    let pretty = serde_json::to_string_pretty(val).ok()?;
    Some(pretty.replace('\n', &format!("{nl}{base_indent}")))
}

fn insert_jsonc_member(
    src: &str,
    open_brace: usize,
    close_brace: usize,
    members: &[JsoncMember],
    key: &str,
    val: &Value,
) -> Option<String> {
    let nl = if src.contains("\r\n") { "\r\n" } else { "\n" };
    let key_json = serde_json::to_string(key).ok()?;
    let close_line_start = src[..close_brace].rfind('\n').map_or(0, |p| p + 1);
    let close_on_own_line = src[close_line_start..close_brace]
        .bytes()
        .all(|b| matches!(b, b' ' | b'\t'));

    if let Some(last) = members.last() {
        let member_indent = jsonc_indent_of(src, last.key_start);
        let formatted_val = format_json_indented(val, member_indent, nl)?;
        if close_on_own_line {
            let trailing = if last.trailing_comma.is_some() { "," } else { "" };
            let entry_line = format!("{member_indent}{key_json}: {formatted_val}{trailing}{nl}");
            if last.trailing_comma.is_some() {
                Some(format!(
                    "{}{}{}",
                    &src[..close_line_start],
                    entry_line,
                    &src[close_line_start..]
                ))
            } else {
                Some(format!(
                    "{},{}{}{}",
                    &src[..last.value.end],
                    &src[last.value.end..close_line_start],
                    entry_line,
                    &src[close_line_start..]
                ))
            }
        } else if last.trailing_comma.is_some() {
            Some(format!(
                "{} {key_json}: {formatted_val}{}",
                &src[..close_brace],
                &src[close_brace..]
            ))
        } else {
            Some(format!(
                "{},{} {key_json}: {formatted_val}{}",
                &src[..last.value.end],
                &src[last.value.end..close_brace],
                &src[close_brace..]
            ))
        }
    } else {
        let parent_indent = jsonc_indent_of(src, open_brace);
        let child_indent = format!("{parent_indent}  ");
        let formatted_val = format_json_indented(val, &child_indent, nl)?;
        if close_on_own_line {
            Some(format!(
                "{}{child_indent}{key_json}: {formatted_val}{nl}{}",
                &src[..close_line_start],
                &src[close_line_start..]
            ))
        } else {
            Some(format!(
                "{}{nl}{child_indent}{key_json}: {formatted_val}{nl}{parent_indent}{}",
                &src[..open_brace + 1],
                &src[close_brace..]
            ))
        }
    }
}

fn patch_jsonc_upsert(
    raw: &str,
    json_path: &[&str],
    fastsh_val: &Value,
    ensure_schema_version: Option<u64>,
) -> Option<String> {
    let mut cur = raw.to_string();
    if let Some(sv) = ensure_schema_version {
        let root = parse_jsonc_root(&cur)?;
        let JsoncKind::Object {
            open_brace,
            close_brace,
            members,
        } = root.kind
        else {
            return None;
        };
        if !members.iter().any(|m| m.key == "schema_version") {
            cur = insert_jsonc_member(&cur, open_brace, close_brace, &members, "schema_version", &json!(sv))?;
        }
    }

    let root = parse_jsonc_root(&cur)?;
    let nl = if cur.contains("\r\n") { "\r\n" } else { "\n" };
    let mut node = &root;
    for (depth, &seg) in json_path.iter().enumerate() {
        let JsoncKind::Object {
            open_brace,
            close_brace,
            members,
        } = &node.kind
        else {
            return None;
        };
        if let Some(member) = members.iter().find(|m| m.key == seg) {
            node = &member.value;
        } else {
            let mut nested = json!({ "fastsh": fastsh_val });
            for &inner in json_path[depth + 1..].iter().rev() {
                nested = json!({ inner: nested });
            }
            return insert_jsonc_member(&cur, *open_brace, *close_brace, members, seg, &nested);
        }
    }

    let JsoncKind::Object {
        open_brace,
        close_brace,
        members,
    } = &node.kind
    else {
        return None;
    };
    if let Some(existing) = members.iter().find(|m| m.key == "fastsh") {
        let indent = jsonc_indent_of(&cur, existing.key_start);
        let formatted_val = format_json_indented(fastsh_val, indent, nl)?;
        Some(format!(
            "{}{formatted_val}{}",
            &cur[..existing.value.start],
            &cur[existing.value.end..]
        ))
    } else {
        insert_jsonc_member(&cur, *open_brace, *close_brace, members, "fastsh", fastsh_val)
    }
}

fn remove_jsonc_member(src: &str, members: &[JsoncMember], idx: usize) -> String {
    let m = &members[idx];
    let key_line_start = src[..m.key_start].rfind('\n').map_or(0, |p| p + 1);
    let only_ws_before = src[key_line_start..m.key_start]
        .bytes()
        .all(|b| matches!(b, b' ' | b'\t'));
    let del_start = if only_ws_before {
        key_line_start
    } else {
        m.key_start
    };
    let after_val = m.trailing_comma.map_or(m.value.end, |c| c + 1);
    let mut del_end = after_val;
    if only_ws_before {
        let bytes = src.as_bytes();
        let mut scan = after_val;
        while scan < bytes.len() && matches!(bytes[scan], b' ' | b'\t') {
            scan += 1;
        }
        if bytes.get(scan) == Some(&b'\r') && bytes.get(scan + 1) == Some(&b'\n') {
            del_end = scan + 2;
        } else if bytes.get(scan) == Some(&b'\n') {
            del_end = scan + 1;
        }
    }

    // If removing the final member leaves a preceding sibling with a comma, strip that comma
    // so the file stays valid in both strict JSON and JSONC.
    if idx + 1 == members.len() && idx > 0 {
        if let Some(prev_comma) = members[idx - 1].trailing_comma {
            if prev_comma < del_start {
                return format!(
                    "{}{}{}",
                    &src[..prev_comma],
                    &src[prev_comma + 1..del_start],
                    &src[del_end..]
                );
            }
        }
    }
    format!("{}{}", &src[..del_start], &src[del_end..])
}

fn patch_jsonc_remove(raw: &str, json_path: &[&str]) -> Option<String> {
    let root = parse_jsonc_root(raw)?;
    let mut node = &root;
    for &seg in json_path {
        let JsoncKind::Object { members, .. } = &node.kind else {
            return None;
        };
        node = &members.iter().find(|m| m.key == seg)?.value;
    }
    let JsoncKind::Object { members, .. } = &node.kind else {
        return None;
    };
    let idx = members.iter().position(|m| m.key == "fastsh")?;
    let mut cur = remove_jsonc_member(raw, members, idx);

    // Prune empty nested parent containers (e.g. `mcp.servers` -> `mcp`) unless they contain user comments.
    if json_path.len() > 1 {
        for depth in (0..json_path.len()).rev() {
            let Some(tree) = parse_jsonc_root(&cur) else {
                break;
            };
            let mut parent = &tree;
            let mut ok = true;
            for &seg in &json_path[..depth] {
                if let JsoncKind::Object { members, .. } = &parent.kind {
                    if let Some(m) = members.iter().find(|m| m.key == seg) {
                        parent = &m.value;
                    } else {
                        ok = false;
                        break;
                    }
                } else {
                    ok = false;
                    break;
                }
            }
            if !ok {
                break;
            }
            let JsoncKind::Object { members, .. } = &parent.kind else {
                break;
            };
            let Some(target_idx) = members.iter().position(|m| m.key == json_path[depth]) else {
                break;
            };
            let JsoncKind::Object {
                open_brace,
                close_brace,
                members: child_members,
            } = &members[target_idx].value.kind
            else {
                break;
            };
            if child_members.is_empty() && !has_jsonc_comments(&cur[open_brace + 1..*close_brace]) {
                cur = remove_jsonc_member(&cur, members, target_idx);
            } else {
                break;
            }
        }
    }

    Some(cur)
}

fn should_preserve_jsonc(file_path: &Path, raw_no_bom: &str) -> bool {
    has_jsonc_comments(raw_no_bom)
        || file_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("jsonc"))
}

fn prune_empty_nested_json_path(root: &mut Value, json_path: &[&str]) {
    if json_path.len() <= 1 {
        return;
    }
    for depth in (0..json_path.len()).rev() {
        let Some(parent_obj) = json_get_obj_path_mut(root, &json_path[..depth]) else {
            break;
        };
        let key = json_path[depth];
        let is_empty_obj = parent_obj
            .get(key)
            .and_then(|v| v.as_object())
            .is_some_and(|o| o.is_empty());
        if is_empty_obj {
            parent_obj.remove(key);
        } else {
            break;
        }
    }
}

fn parse_json_str(raw: &str) -> Result<Value, String> {
    let clean = strip_jsonc(strip_bom(raw));
    serde_json::from_str::<Value>(&clean).map_err(|e| format!("invalid JSON: {e}"))
}

fn json_servers_has_fastsh(raw: &str, path: &[&str], shape: JsonServerShape) -> bool {
    let Ok(val) = parse_json_str(raw) else {
        return false;
    };
    let Some(entry) = json_get_path(&val, path).and_then(|s| s.get("fastsh")) else {
        return false;
    };
    match shape {
        JsonServerShape::Standard | JsonServerShape::CopilotLocal => true,
        JsonServerShape::AtomCode => {
            matches!(entry.get("disabled"), None | Some(Value::Bool(false)))
                && entry
                    .get("command")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
                && entry.get("args").is_none_or(|v| {
                    v.as_array().is_some_and(|args| args.iter().all(Value::is_string))
                })
        }
        JsonServerShape::TypedStdio | JsonServerShape::StandardEnabled => {
            entry.get("enabled").and_then(|b| b.as_bool()) != Some(false)
        }
        JsonServerShape::LocalArgv | JsonServerShape::AntigravityEager => {
            entry.get("disabled").and_then(|b| b.as_bool()) != Some(true)
        }
    }
}

/// Validates T3 Code's nested stdio MCP shape (`{ "enabled": true, "transport": { "type": "stdio",
/// "command": "<exe>", "args": [...], "env": [...] } }`).
pub(crate) fn json_t3_stdio_has_fastsh(raw: &str, path: &[&str]) -> bool {
    let Ok(val) = parse_json_str(raw) else {
        return false;
    };
    let Some(entry) = json_get_path(&val, path).and_then(|s| s.get("fastsh")) else {
        return false;
    };
    if entry.get("enabled").and_then(Value::as_bool) == Some(false) {
        return false;
    }
    let Some(transport) = entry.get("transport").and_then(Value::as_object) else {
        return false;
    };
    let type_ok = transport.get("type").and_then(Value::as_str) == Some("stdio");
    let cmd_ok = transport
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let args_ok = transport.get("args").is_none_or(|v| {
        v.as_array()
            .is_some_and(|args| args.iter().all(Value::is_string))
    });
    let env_ok = transport.get("env").is_none_or(|v| {
        v.is_object()
            || v.as_array().is_some_and(|arr| {
                arr.iter().all(|item| {
                    item.as_object().is_some_and(|o| {
                        o.get("name").is_some_and(Value::is_string)
                            && o.get("value").is_some_and(Value::is_string)
                    })
                })
            })
    });
    type_ok && cmd_ok && args_ok && env_ok
}

pub(crate) fn upsert_json_t3_stdio(
    file_path: &Path,
    json_path: &[&str],
    command: &Path,
    args: &[String],
) -> Result<bool, String> {
    let existing_raw = if file_path.is_file() {
        Some(fs::read_to_string(file_path).map_err(|e| format!("read error: {e}"))?)
    } else {
        None
    };
    let mut root_val = match existing_raw.as_deref() {
        Some(raw) if !strip_bom(raw).trim().is_empty() => parse_json_str(strip_bom(raw).trim())?,
        _ => Value::Object(Map::new()),
    };
    let _ = root_val
        .as_object_mut()
        .ok_or_else(|| "top-level JSON value must be an object".to_string())?;
    let servers_obj = json_ensure_obj_path(&mut root_val, json_path)?;
    let mut entry = servers_obj
        .get("fastsh")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut transport = entry
        .get("transport")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    transport.insert("type".to_string(), Value::String("stdio".to_string()));
    transport.insert(
        "command".to_string(),
        Value::String(command.to_string_lossy().into_owned()),
    );
    transport.insert(
        "args".to_string(),
        Value::Array(args.iter().cloned().map(Value::String).collect()),
    );
    let valid_existing_env = transport.get("env").is_some_and(|v| {
        v.is_object()
            || v.as_array().is_some_and(|arr| {
                arr.iter().all(|item| {
                    item.as_object().is_some_and(|o| {
                        o.get("name").is_some_and(Value::is_string)
                            && o.get("value").is_some_and(Value::is_string)
                    })
                })
            })
    });
    if !valid_existing_env {
        transport.insert("env".to_string(), json!([]));
    }
    entry.insert("transport".to_string(), Value::Object(transport));
    entry.insert("enabled".to_string(), Value::Bool(true));
    entry.remove("command");
    entry.remove("args");
    entry.remove("type");
    if entry.get("disabled").and_then(Value::as_bool) == Some(true) {
        entry.remove("disabled");
    }

    let fastsh_val = Value::Object(entry);
    servers_obj.insert("fastsh".to_string(), fastsh_val.clone());

    if let Some(raw) = existing_raw.as_deref() {
        let body = strip_bom(raw);
        if !body.trim().is_empty() && should_preserve_jsonc(file_path, body) {
            if let Some(patched) = patch_jsonc_upsert(body, json_path, &fastsh_val, None) {
                if parse_json_str(&patched).ok().as_ref() == Some(&root_val) {
                    let backed_up = ensure_backup(file_path)?;
                    atomic_write_text(file_path, &patched)?;
                    return Ok(backed_up);
                }
            }
        }
    }

    write_json_pretty(file_path, &root_val)
}

fn upsert_json_servers(
    file_path: &Path,
    json_path: &[&str],
    shape: JsonServerShape,
    ensure_schema_version: Option<u64>,
    command: &Path,
    args: &[String],
) -> Result<bool, String> {
    let existing_raw = if file_path.is_file() {
        Some(fs::read_to_string(file_path).map_err(|e| format!("read error: {e}"))?)
    } else {
        None
    };
    let mut root_val = match existing_raw.as_deref() {
        Some(raw) if !strip_bom(raw).trim().is_empty() => parse_json_str(strip_bom(raw).trim())?,
        _ => Value::Object(Map::new()),
    };
    let root_obj = root_val
        .as_object_mut()
        .ok_or_else(|| "top-level JSON value must be an object".to_string())?;
    if let Some(sv) = ensure_schema_version {
        root_obj
            .entry("schema_version".to_string())
            .or_insert_with(|| json!(sv));
    }
    let servers_obj = json_ensure_obj_path(&mut root_val, json_path)?;
    let mut entry = servers_obj
        .get("fastsh")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    match shape {
        JsonServerShape::Standard | JsonServerShape::AtomCode => {
            entry.insert(
                "command".to_string(),
                Value::String(command.to_string_lossy().into_owned()),
            );
            entry.insert(
                "args".to_string(),
                Value::Array(args.iter().cloned().map(Value::String).collect()),
            );
        }
        JsonServerShape::StandardEnabled => {
            entry.insert(
                "command".to_string(),
                Value::String(command.to_string_lossy().into_owned()),
            );
            entry.insert(
                "args".to_string(),
                Value::Array(args.iter().cloned().map(Value::String).collect()),
            );
            if entry.get("enabled").and_then(|b| b.as_bool()) == Some(false) {
                entry.remove("enabled");
            }
        }
        JsonServerShape::TypedStdio => {
            entry.insert("type".to_string(), Value::String("stdio".to_string()));
            entry.insert(
                "command".to_string(),
                Value::String(command.to_string_lossy().into_owned()),
            );
            entry.insert(
                "args".to_string(),
                Value::Array(args.iter().cloned().map(Value::String).collect()),
            );
            entry.insert("enabled".to_string(), Value::Bool(true));
        }
        JsonServerShape::LocalArgv => {
            let mut full = vec![command.to_string_lossy().into_owned()];
            full.extend(args.iter().cloned());
            entry.insert("type".to_string(), Value::String("local".to_string()));
            entry.insert(
                "command".to_string(),
                Value::Array(full.into_iter().map(Value::String).collect()),
            );
            entry.remove("args");
            entry.remove("enabled");
            if entry.get("disabled").and_then(|b| b.as_bool()) == Some(true) {
                entry.remove("disabled");
            }
        }
        JsonServerShape::CopilotLocal => {
            entry.insert("type".to_string(), Value::String("local".to_string()));
            entry.insert(
                "command".to_string(),
                Value::String(command.to_string_lossy().into_owned()),
            );
            entry.insert(
                "args".to_string(),
                Value::Array(args.iter().cloned().map(Value::String).collect()),
            );
            // Preserve a user-narrowed `tools` allowlist; only default to all tools when absent/invalid.
            if !entry.get("tools").is_some_and(Value::is_array) {
                entry.insert("tools".to_string(), json!(["*"]));
            }
        }
        JsonServerShape::AntigravityEager => {
            entry.insert(
                "command".to_string(),
                Value::String(command.to_string_lossy().into_owned()),
            );
            entry.insert(
                "args".to_string(),
                Value::Array(args.iter().cloned().map(Value::String).collect()),
            );
            if entry.get("disabled").and_then(|b| b.as_bool()) == Some(true) {
                entry.remove("disabled");
            }
            // Add `eager` defaults only for tools the user has not configured; keep every
            // existing per-tool setting (including `"eager": false`) and unrelated tools.
            let mut tools = entry
                .get("tools")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for tool_name in ["run", "run_batch", "session"] {
                tools
                    .entry(tool_name.to_string())
                    .or_insert_with(|| json!({ "eager": true }));
            }
            entry.insert("tools".to_string(), Value::Object(tools));
        }
    }
    let fastsh_val = Value::Object(entry);
    servers_obj.insert("fastsh".to_string(), fastsh_val.clone());

    if let Some(raw) = existing_raw.as_deref() {
        let body = strip_bom(raw);
        if !body.trim().is_empty() && should_preserve_jsonc(file_path, body) {
            if let Some(patched) =
                patch_jsonc_upsert(body, json_path, &fastsh_val, ensure_schema_version)
            {
                if parse_json_str(&patched).ok().as_ref() == Some(&root_val) {
                    let backed_up = ensure_backup(file_path)?;
                    atomic_write_text(file_path, &patched)?;
                    return Ok(backed_up);
                }
            }
        }
    }

    write_json_pretty(file_path, &root_val)
}

fn remove_json_servers(file_path: &Path, json_path: &[&str]) -> Result<bool, String> {
    let raw = fs::read_to_string(file_path).map_err(|e| format!("read error: {e}"))?;
    let body = strip_bom(&raw);
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }
    let mut root_val = parse_json_str(trimmed)?;
    let Some(servers_obj) = json_get_obj_path_mut(&mut root_val, json_path) else {
        return Ok(false);
    };
    if servers_obj.remove("fastsh").is_none() {
        return Ok(false);
    }
    prune_empty_nested_json_path(&mut root_val, json_path);

    if should_preserve_jsonc(file_path, body) {
        if let Some(patched) = patch_jsonc_remove(body, json_path) {
            if let Ok(parsed) = parse_json_str(&patched) {
                if !json_servers_has_fastsh(&patched, json_path, JsonServerShape::Standard)
                    && (parsed == root_val
                        || json_get_path(&parsed, json_path)
                            .and_then(|v| v.as_object())
                            .is_some_and(|o| o.is_empty()))
                {
                    let _ = ensure_backup(file_path)?;
                    atomic_write_text(file_path, &patched)?;
                    return Ok(true);
                }
            }
        }
    }

    let _ = write_json_pretty(file_path, &root_val)?;
    Ok(true)
}

fn read_json_object_or_empty(path: &Path) -> Result<Value, String> {
    if !path.is_file() {
        return Ok(Value::Object(Map::new()));
    }
    let raw = fs::read_to_string(path).map_err(|e| format!("read error: {e}"))?;
    let trimmed = strip_bom(&raw).trim();
    if trimmed.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    parse_json_str(trimmed)
}

fn write_json_pretty(path: &Path, val: &Value) -> Result<bool, String> {
    let backed_up = ensure_backup(path)?;
    let formatted =
        serde_json::to_string_pretty(val).map_err(|e| format!("JSON serialize error: {e}"))?;
    atomic_write_text(path, &format!("{formatted}\n"))?;
    Ok(backed_up)
}

fn antigravity_hook_command(target_exe: &Path) -> String {
    let exe = target_exe.to_string_lossy();
    format!("\"{exe}\" hook antigravity")
}

fn claude_code_hook_command(target_exe: &Path) -> String {
    // Claude Code passes the command through a shell. Double quotes still expand
    // dollar expressions and backticks, both legal in Windows file names.
    let fwd = target_exe
        .to_string_lossy()
        .replace('\\', "/")
        .replace('$', "\\$")
        .replace('`', "\\`");
    format!("\"{fwd}\" hook claude-code")
}

/// Final component of a hook's executable spelling, splitting on both separators so a
/// native Windows path is read the same way on every host.
fn hook_exe_basename(exe: &str) -> &str {
    exe.rsplit(['/', '\\']).next().unwrap_or(exe)
}

/// `fastsh` (bare, PATH lookup) or a `*fastsh*.exe` file name ([`is_fastsh_exe_name`]).
fn is_fastsh_hook_binary(exe: &str) -> bool {
    let name = hook_exe_basename(exe);
    name.eq_ignore_ascii_case("fastsh") || is_fastsh_exe_name(Path::new(name))
}

// AtomCode 5.2.10 passes the whole command to cmd.exe with literal backslash-
// escaped double quotes. Use a direct invocation when possible. For other paths
// keep the resolved (possibly MSIX) location and pass no path metacharacters to
// cmd or PowerShell. Only the path is constructed, never evaluated as code.
const ATOMCODE_PS_PREFIX: &str = r"%systemroot%\system32\windowspowershell\v1.0\powershell.exe -noprofile -noninteractive -command . ('";

fn atomcode_plain_path_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, ':' | '/' | '_' | '-' | '.')
}

fn atomcode_hook_command(target_exe: &Path) -> String {
    let path = target_exe.to_string_lossy().replace('\\', "/");
    if path.chars().all(atomcode_plain_path_char) {
        return format!("{path} hook atomcode");
    }
    let mut command = ATOMCODE_PS_PREFIX.to_owned();
    for c in path.chars() {
        if atomcode_plain_path_char(c) || c == ' ' {
            command.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                command.push_str(&format!("'+[char]{unit}+'"));
            }
        }
    }
    command.push_str("') hook atomcode");
    command
}

// Match the whole invocation, including the old quoted form and manual aliases.
// A hook ID or a mention of fastsh in another program's arguments is not ownership.
fn is_atomcode_hook_command(cmd: &str) -> bool {
    let cmd = cmd.trim();
    if cmd.contains(['\r', '\n']) {
        return false;
    }
    if let Some(path) = cmd.strip_prefix(ATOMCODE_PS_PREFIX) {
        // Custom `--binary` / `--no-copy` names (`FastSH-x64.exe`) are ours too (Issue #121).
        return path
            .strip_suffix("') hook atomcode")
            .and_then(decode_atomcode_ps_path)
            .is_some_and(|p| is_fastsh_hook_binary(&p));
    }
    let (exe, args) = match cmd.chars().next() {
        Some(q @ ('"' | '\'')) => {
            let Some((exe, rest)) = cmd[1..].split_once(q) else {
                return false;
            };
            if !rest.starts_with([' ', '\t']) {
                return false;
            }
            (exe, rest)
        }
        _ => {
            let Some((exe, rest)) = cmd.split_once([' ', '\t']) else {
                return false;
            };
            if exe.contains(['&', '|', '<', '>', '^', ';', '"', '\'', '(', ')']) {
                return false;
            }
            (exe, rest)
        }
    };
    if !is_fastsh_hook_binary(exe) {
        return false;
    }
    let mut args = args.split_ascii_whitespace();
    args.next() == Some("hook")
        && matches!(args.next(), Some("atomcode" | "atom-code"))
        && args.next().is_none()
}

/// Decodes the path literal of [`atomcode_hook_command`]'s PowerShell form: plain path
/// characters interleaved with `'+[char]<utf16 unit>+'` escapes. Anything else is not ours.
fn decode_atomcode_ps_path(encoded: &str) -> Option<String> {
    let literal = |s: &str| s.chars().all(|c| atomcode_plain_path_char(c) || c == ' ');
    let mut parts = encoded.split("'+[char]");
    let first = parts.next().filter(|s| literal(s))?;
    let mut units: Vec<u16> = first.encode_utf16().collect();
    for part in parts {
        let (unit, tail) = part.split_once("+'")?;
        if unit.is_empty() || !unit.bytes().all(|b| b.is_ascii_digit()) || !literal(tail) {
            return None;
        }
        units.push(unit.parse::<u16>().ok()?);
        units.extend(tail.encode_utf16());
    }
    String::from_utf16(&units).ok()
}

fn is_fastsh_json_hook_item(kind: JsonHookKind, h: &Value) -> bool {
    let Some(cmd) = h.get("command").and_then(Value::as_str) else {
        return false;
    };
    // Match the executable and the complete hook invocation, never just a parent
    // directory named fastsh or a mention in another tool's arguments.
    let suffix = match kind {
        // Identified by its `fastsh-enforce` key, never by command text.
        JsonHookKind::Antigravity => return false,
        JsonHookKind::AtomCode => {
            return h.get("event").is_none_or(|event| {
                event.as_str().is_some_and(|s| {
                    s.eq_ignore_ascii_case("pre_tool_use") || s.eq_ignore_ascii_case("PreToolUse")
                })
            }) && h.get("matcher").is_none_or(|matcher| {
                matcher.as_str().is_some_and(|s| s.eq_ignore_ascii_case("bash"))
            }) && is_atomcode_hook_command(&cmd.to_ascii_lowercase());
        }
        JsonHookKind::ClaudeCode => " hook claude-code",
        JsonHookKind::Zcode if h.get("args").is_some() => {
            return h["args"] == json!(["hook", "zcode"]) && is_fastsh_hook_binary(cmd.trim());
        }
        JsonHookKind::Zcode => " hook zcode",
    };
    let lower = cmd.trim().to_ascii_lowercase();
    let Some(exe) = lower.strip_suffix(suffix).map(str::trim_end) else {
        return false;
    };
    if let Some(quoted) = exe.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        if quoted.contains('"') {
            return false;
        }
        // Only our forward-slash shell commands use backslashes as escapes.
        // In native paths a backslash before '$' can be a directory boundary.
        if kind == JsonHookKind::ClaudeCode && quoted.contains('/') {
            is_fastsh_hook_binary(&quoted.replace("\\$", "$").replace("\\`", "`"))
        } else {
            is_fastsh_hook_binary(quoted)
        }
    } else {
        !exe.contains(char::is_whitespace) && is_fastsh_hook_binary(exe)
    }
}

fn is_fastsh_json_hook_entry(kind: JsonHookKind, entry: &Value) -> bool {
    entry
        .get("hooks")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| arr.iter().any(|h| is_fastsh_json_hook_item(kind, h)))
}

fn json_hook_has_fastsh(path: &Path, kind: JsonHookKind) -> bool {
    let Ok(val) = read_json_object_or_empty(path) else {
        return false;
    };
    let arr_path: &[&str] = match kind {
        JsonHookKind::Antigravity => return val.get("fastsh-enforce").is_some(),
        JsonHookKind::AtomCode => {
            return json_get_path(&val, &["hooks"])
                .and_then(|v| v.as_object())
                .is_some_and(|map| map.values().any(|v| is_fastsh_json_hook_item(kind, v)));
        }
        JsonHookKind::ClaudeCode => &["hooks", "PreToolUse"],
        JsonHookKind::Zcode => &["hooks", "events", "PreToolUse"],
    };
    json_get_path(&val, arr_path)
        .and_then(|p| p.as_array())
        .is_some_and(|arr| arr.iter().any(|e| is_fastsh_json_hook_entry(kind, e)))
}

fn atomcode_hooks_for_update(root: &mut Value) -> Result<&mut Map<String, Value>, String> {
    let hooks = json_ensure_obj_path(root, &["hooks"])?;
    if hooks
        .get("fastsh-enforce")
        .is_some_and(|v| !is_fastsh_json_hook_item(JsonHookKind::AtomCode, v))
    {
        return Err("preserved user-owned hooks.fastsh-enforce in hooks.json".into());
    }
    Ok(hooks)
}

fn upsert_json_hook(path: &Path, kind: JsonHookKind, target_exe: &Path) -> Result<bool, String> {
    let mut root_val = read_json_object_or_empty(path)?;
    let root_obj = root_val
        .as_object_mut()
        .ok_or_else(|| "top-level hooks JSON value must be an object".to_string())?;
    if kind == JsonHookKind::Antigravity {
        root_obj.insert(
            "fastsh-enforce".to_string(),
            json!({
                "PreToolUse": [{
                    "matcher": "run_command",
                    "hooks": [{
                        "type": "command",
                        "command": antigravity_hook_command(target_exe),
                        "timeout": 5
                    }]
                }]
            }),
        );
        return write_json_pretty(path, &root_val);
    }
    if kind == JsonHookKind::AtomCode {
        let hooks_obj = atomcode_hooks_for_update(&mut root_val)?;
        hooks_obj.retain(|_, v| !is_fastsh_json_hook_item(kind, v));
        hooks_obj.insert(
            "fastsh-enforce".to_string(),
            json!({
                "event": "pre_tool_use",
                "matcher": "bash",
                "command": atomcode_hook_command(target_exe),
                "timeout_ms": 5000
            }),
        );
        return write_json_pretty(path, &root_val);
    }

    let (parent_path, hook_item) = match kind {
        JsonHookKind::ClaudeCode => (
            &["hooks"][..],
            json!({
                "type": "command",
                "command": claude_code_hook_command(target_exe),
                "timeout": 5
            }),
        ),
        JsonHookKind::Zcode => {
            let hooks_obj = json_ensure_obj_path(&mut root_val, &["hooks"])?;
            hooks_obj.insert("enabled".to_string(), Value::Bool(true));
            (
                &["hooks", "events"][..],
                json!({
                    "type": "process",
                    "command": target_exe.to_string_lossy(),
                    "args": ["hook", "zcode"],
                    "timeoutMs": 5000,
                    "onError": "allow"
                }),
            )
        }
        JsonHookKind::Antigravity | JsonHookKind::AtomCode => unreachable!(),
    };

    let parent_obj = json_ensure_obj_path(&mut root_val, parent_path)?;
    let pre_arr = parent_obj
        .entry("PreToolUse")
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| "`PreToolUse` must be a JSON array".to_string())?;

    let default_matcher = match kind {
        JsonHookKind::ClaudeCode => "Bash|PowerShell",
        JsonHookKind::Zcode => "Bash",
        JsonHookKind::Antigravity | JsonHookKind::AtomCode => unreachable!(),
    };

    // Older installs (or a path change) can leave several fastsh PreToolUse groups. Keep a single
    // fastsh command per matcher while preserving other hooks and custom matcher scopes.
    let mut seen: std::collections::HashSet<Option<String>> = std::collections::HashSet::new();
    pre_arr.retain_mut(|existing| {
        if !is_fastsh_json_hook_entry(kind, existing) {
            return true;
        }
        let sole_fastsh = existing["hooks"]
            .as_array()
            .is_some_and(|hooks| hooks.iter().all(|item| is_fastsh_json_hook_item(kind, item)));
        // Upgrade a fastsh-only Claude Code `"Bash"` entry to `"Bash|PowerShell"` without altering
        // any shared user hook's matcher.
        if kind == JsonHookKind::ClaudeCode
            && sole_fastsh
            && existing.get("matcher").and_then(|v| v.as_str()) == Some("Bash")
        {
            if let Some(obj) = existing.as_object_mut() {
                obj.insert("matcher".to_string(), json!(default_matcher));
            }
        }
        let matcher = existing.get("matcher").and_then(Value::as_str).map(str::to_owned);
        let mut keep = seen.insert(matcher);
        let Some(hooks) = existing.get_mut("hooks").and_then(Value::as_array_mut) else {
            return true;
        };
        hooks.retain_mut(|item| {
            if !is_fastsh_json_hook_item(kind, item) {
                return true;
            }
            if !keep {
                return false;
            }
            *item = hook_item.clone();
            keep = false;
            true
        });
        !hooks.is_empty()
    });
    if seen.is_empty() {
        pre_arr.push(json!({
            "matcher": default_matcher,
            "hooks": [hook_item]
        }));
    }
    write_json_pretty(path, &root_val)
}

fn remove_json_hook(path: &Path, kind: JsonHookKind) -> Result<bool, String> {
    if !path.is_file() {
        return Ok(false);
    }
    let mut root_val = read_json_object_or_empty(path)?;
    let Some(root_obj) = root_val.as_object_mut() else {
        return Ok(false);
    };
    if kind == JsonHookKind::Antigravity {
        if root_obj.remove("fastsh-enforce").is_none() {
            return Ok(false);
        }
        let _ = write_json_pretty(path, &root_val)?;
        return Ok(true);
    }
    if kind == JsonHookKind::AtomCode {
        let Some(hooks_obj) = json_get_obj_path_mut(&mut root_val, &["hooks"]) else {
            return Ok(false);
        };
        let before = hooks_obj.len();
        hooks_obj.retain(|_, v| !is_fastsh_json_hook_item(kind, v));
        if hooks_obj.len() == before {
            return Ok(false);
        }
        if hooks_obj.is_empty() {
            if let Some(obj) = root_val.as_object_mut() {
                obj.remove("hooks");
            }
        }
        let _ = write_json_pretty(path, &root_val)?;
        return Ok(true);
    }

    let parent_path: &[&str] = match kind {
        JsonHookKind::ClaudeCode => &["hooks"],
        JsonHookKind::Zcode => &["hooks", "events"],
        JsonHookKind::Antigravity | JsonHookKind::AtomCode => unreachable!(),
    };
    let Some(parent_obj) = json_get_obj_path_mut(&mut root_val, parent_path) else {
        return Ok(false);
    };
    let Some(pre_arr) = parent_obj.get_mut("PreToolUse").and_then(|v| v.as_array_mut()) else {
        return Ok(false);
    };
    let mut changed = false;
    pre_arr.retain_mut(|entry| {
        let Some(hooks) = entry.get_mut("hooks").and_then(|v| v.as_array_mut()) else {
            return true;
        };
        let before = hooks.len();
        hooks.retain(|h| !is_fastsh_json_hook_item(kind, h));
        if hooks.len() == before {
            true
        } else {
            changed = true;
            !hooks.is_empty()
        }
    });
    if !changed {
        return Ok(false);
    }
    if kind == JsonHookKind::Zcode {
        if pre_arr.is_empty() {
            parent_obj.remove("PreToolUse");
        }
        if parent_obj.is_empty() {
            if let Some(hooks_obj) = json_get_obj_path_mut(&mut root_val, &["hooks"]) {
                if hooks_obj.keys().all(|k| k == "enabled" || k == "events") {
                    if let Some(obj) = root_val.as_object_mut() {
                        obj.remove("hooks");
                    }
                }
            }
        }
    }
    let _ = write_json_pretty(path, &root_val)?;
    Ok(true)
}

fn yaml_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn strip_marked_lines(
    content: &str,
    start_marker: &str,
    end_marker: &str,
) -> Result<(String, bool), String> {
    let mut out: Vec<&str> = Vec::new();
    let mut inside = false;
    let mut removed = false;
    let mut start_line: Option<usize> = None;
    let mut total_lines: usize = 0;
    for (idx, line) in strip_bom(content).lines().enumerate() {
        let line_no = idx + 1;
        total_lines = line_no;
        let trimmed = line.trim();
        if !inside && trimmed == start_marker {
            inside = true;
            removed = true;
            start_line = Some(line_no);
            continue;
        }
        if inside {
            if trimmed == end_marker {
                inside = false;
                start_line = None;
            }
            continue;
        }
        out.push(line);
    }
    if inside {
        let start_line = start_line.unwrap_or(1);
        return Err(format!(
            "unclosed marker block `{start_marker}` at line {start_line} without matching `{end_marker}` (lines {start_line}..={total_lines}) — file left untouched; remove fastsh lines starting at line {start_line} manually"
        ));
    }
    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    let mut joined = out.join("\n");
    if !joined.is_empty() {
        joined.push('\n');
    }
    Ok((joined, removed))
}

fn check_marked_block(
    path: &Path,
    start_marker: &str,
    end_marker: &str,
) -> Result<bool, String> {
    if !path.is_file() {
        return Ok(false);
    }
    let existing = fs::read_to_string(path).map_err(|e| format!("read error: {e}"))?;
    let (_, removed) = strip_marked_lines(&existing, start_marker, end_marker)?;
    Ok(removed)
}

fn has_marked_block(path: &Path, start_marker: &str) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    strip_bom(&raw).lines().any(|l| l.trim() == start_marker)
}

fn strip_standalone_empty_yaml_array(content: &str) -> String {
    let non_comment: Vec<&str> = strip_bom(content)
        .lines()
        .map(str::trim)
        .filter(|t| !t.is_empty() && !t.starts_with('#'))
        .collect();
    if non_comment == ["[]"] {
        let mut kept: Vec<&str> = strip_bom(content)
            .lines()
            .filter(|line| line.trim() != "[]")
            .collect();
        while kept.last().is_some_and(|l| l.trim().is_empty()) {
            kept.pop();
        }
        let mut joined = kept.join("\n");
        if !joined.is_empty() {
            joined.push('\n');
        }
        joined
    } else {
        content.to_string()
    }
}

fn upsert_marked_block(
    path: &Path,
    start_marker: &str,
    end_marker: &str,
    inner_block: &str,
    policy: EmptyFilePolicy,
) -> Result<bool, String> {
    let existing = if path.is_file() {
        fs::read_to_string(path).map_err(|e| format!("read error: {e}"))?
    } else {
        String::new()
    };
    let (mut base, _) = strip_marked_lines(&existing, start_marker, end_marker)?;
    let backed_up = ensure_backup(path)?;
    if policy == EmptyFilePolicy::YamlEmptyArray {
        base = strip_standalone_empty_yaml_array(&base);
    }
    if !base.is_empty() && !base.ends_with('\n') {
        base.push('\n');
    }
    if policy == EmptyFilePolicy::DeleteFile && !base.is_empty() {
        base.push('\n');
    }
    base.push_str(start_marker);
    base.push('\n');
    base.push_str(inner_block.trim_end_matches(&['\r', '\n'][..]));
    base.push('\n');
    base.push_str(end_marker);
    base.push('\n');
    atomic_write_text(path, &base)?;
    Ok(backed_up)
}

fn remove_marked_block(
    path: &Path,
    start_marker: &str,
    end_marker: &str,
    policy: EmptyFilePolicy,
) -> Result<bool, String> {
    if !path.is_file() {
        return Ok(false);
    }
    let existing = fs::read_to_string(path).map_err(|e| format!("read error: {e}"))?;
    let (mut cleaned, removed) = strip_marked_lines(&existing, start_marker, end_marker)?;
    if !removed {
        return Ok(false);
    }
    let has_content = cleaned.lines().any(|line| {
        let t = line.trim();
        !t.is_empty() && (policy != EmptyFilePolicy::YamlEmptyArray || !t.starts_with('#'))
    });
    if policy == EmptyFilePolicy::DeleteFile && !has_content {
        fs::remove_file(path)
            .map_err(|e| format!("failed to remove {}: {e}", path.display()))?;
        return Ok(true);
    }
    if policy == EmptyFilePolicy::YamlEmptyArray && !has_content {
        cleaned.push_str("[]\n");
    }
    let _ = ensure_backup(path)?;
    atomic_write_text(path, &cleaned)?;
    Ok(true)
}

fn dsh_cordis_has_fastsh(raw: &str) -> bool {
    let clean = strip_bom(raw);
    clean.lines().any(|l| {
        let t = l.trim();
        t == DSH_MCP_START || t == "- id: mcp-fastsh" || t == "id: mcp-fastsh"
    })
}

fn dsh_guard_path(cordis_patch_path: &Path) -> PathBuf {
    cordis_patch_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("fastsh-guard.mjs")
}

fn upsert_dsh_cordis_yaml(path: &Path, command: &Path, args: &[String]) -> Result<bool, String> {
    let mut inner = format!(
        "- insert:\n    - id: mcp-fastsh\n      name: '@deepseek-ai/dsh-mcp-client'\n      config:\n        serverName: fastsh\n        transport: stdio\n        command: {}\n        args:\n",
        yaml_single_quote(&command.to_string_lossy())
    );
    for arg in args {
        inner.push_str(&format!("          - {}\n", yaml_single_quote(arg)));
    }
    upsert_marked_block(
        path,
        DSH_MCP_START,
        DSH_MCP_END,
        &inner,
        EmptyFilePolicy::YamlEmptyArray,
    )
}

fn remove_dsh_cordis_yaml(path: &Path) -> Result<bool, String> {
    remove_marked_block(path, DSH_MCP_START, DSH_MCP_END, EmptyFilePolicy::YamlEmptyArray)
}

#[derive(Debug, Clone, Copy)]
struct StandaloneFileSpec {
    marker: Option<&'static str>,
    save_backup: bool,
}

enum StandaloneWriteOutcome {
    Written { backed_up: bool },
    SkippedUserOwned,
}

fn is_standalone_file_managed(path: &Path, marker: Option<&str>) -> bool {
    match marker {
        Some(m) => fs::read_to_string(path)
            .map(|raw| strip_bom(&raw).starts_with(m))
            .unwrap_or(false),
        None => path.is_file(),
    }
}

#[cfg(test)]
fn is_managed_file(path: &Path, marker: &str) -> bool {
    is_standalone_file_managed(path, Some(marker))
}

fn upsert_standalone_file(
    path: &Path,
    content: &str,
    spec: StandaloneFileSpec,
) -> Result<StandaloneWriteOutcome, String> {
    if path.is_file() && !is_standalone_file_managed(path, spec.marker) {
        return Ok(StandaloneWriteOutcome::SkippedUserOwned);
    }
    let backed_up = if spec.save_backup {
        ensure_backup(path)?
    } else {
        false
    };
    atomic_write_text(path, content)
        .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    Ok(StandaloneWriteOutcome::Written { backed_up })
}

fn remove_standalone_file(path: &Path, marker: Option<&str>) -> Result<bool, String> {
    if !path.is_file() || !is_standalone_file_managed(path, marker) {
        return Ok(false);
    }
    fs::remove_file(path).map_err(|e| format!("failed to remove {}: {e}", path.display()))?;
    Ok(true)
}

fn upsert_standalone_hook(
    path: &Path,
    marker: Option<&'static str>,
    content: &str,
    cordis_patch: Option<&Path>,
) -> Result<StandaloneWriteOutcome, String> {
    let outcome = upsert_standalone_file(
        path,
        content,
        StandaloneFileSpec {
            marker,
            save_backup: false,
        },
    )?;
    if matches!(outcome, StandaloneWriteOutcome::SkippedUserOwned) {
        return Ok(StandaloneWriteOutcome::SkippedUserOwned);
    }
    if let Some(cordis_path) = cordis_patch {
        let backed_up = upsert_marked_block(
            cordis_path,
            DSH_HOOK_START,
            DSH_HOOK_END,
            "- insert:\n    - id: fastsh-guard\n      name: './fastsh-guard.mjs'",
            EmptyFilePolicy::YamlEmptyArray,
        )?;
        return Ok(StandaloneWriteOutcome::Written { backed_up });
    }
    Ok(StandaloneWriteOutcome::Written { backed_up: false })
}

fn format_cordis_hook_error(cordis_path: &Path, guard_path: &Path, err: String) -> String {
    if err.contains("unclosed marker block") {
        let cordis_name = cordis_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("cordis.patch.yml");
        let guard_name = guard_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("fastsh-guard.mjs");
        format!(
            "{err}; {guard_name} was preserved to avoid breaking DSH's YAML import in {cordis_name} until those lines are removed manually"
        )
    } else {
        err
    }
}

fn remove_standalone_hook(
    path: &Path,
    marker: Option<&'static str>,
    cordis_patch: Option<&Path>,
) -> Result<bool, String> {
    let removed_yaml = if let Some(cordis_path) = cordis_patch {
        remove_marked_block(
            cordis_path,
            DSH_HOOK_START,
            DSH_HOOK_END,
            EmptyFilePolicy::YamlEmptyArray,
        )
        .map_err(|e| format_cordis_hook_error(cordis_path, path, e))?
    } else {
        false
    };
    let removed_file = remove_standalone_file(path, marker)?;
    Ok(removed_yaml || removed_file)
}

fn yaml_indent(line: &str) -> usize {
    line.bytes().take_while(|b| *b == b' ' || *b == b'\t').count()
}

fn is_yaml_content_line(line: &str) -> bool {
    let t = line.trim();
    !t.is_empty() && !t.starts_with('#')
}

fn split_yaml_unquoted_comment(val: &str) -> (&str, Option<&str>) {
    let bytes = val.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut esc = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else if in_double {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else {
            match b {
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => {
                    return (val[..i].trim_end(), Some(val[i..].trim_end()));
                }
                _ => {}
            }
        }
        i += 1;
    }
    (val.trim_end(), None)
}

fn split_yaml_key_val(trimmed: &str) -> Option<(&str, &str)> {
    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed == "---"
        || trimmed == "..."
        || trimmed == "-"
        || trimmed.starts_with("- ")
    {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let (key, rest) = if bytes[0] == b'\'' {
        let mut i = 1;
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                break;
            }
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        let after_q = trimmed[i + 1..].trim_start();
        let after_c = after_q.strip_prefix(':')?;
        (&trimmed[1..i], after_c)
    } else if bytes[0] == b'"' {
        let mut i = 1;
        let mut esc = false;
        while i < bytes.len() {
            if esc {
                esc = false;
            } else if bytes[i] == b'\\' {
                esc = true;
            } else if bytes[i] == b'"' {
                break;
            }
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        let after_q = trimmed[i + 1..].trim_start();
        let after_c = after_q.strip_prefix(':')?;
        (&trimmed[1..i], after_c)
    } else {
        let colon = trimmed.find(':')?;
        let k = trimmed[..colon].trim_end();
        if k.is_empty() {
            return None;
        }
        (k, &trimmed[colon + 1..])
    };

    if !rest.is_empty() && !rest.as_bytes()[0].is_ascii_whitespace() {
        return None;
    }
    Some((key, rest.trim()))
}

struct YamlMapSection {
    header_idx: usize,
    header_comment: Option<String>,
    inline_flow_nonempty: bool,
    child_indent: usize,
    insert_at: usize,
    entry_span: Option<std::ops::Range<usize>>,
    has_other_entries: bool,
}

fn inspect_yaml_map_section(lines: &[String], section: &str, entry: &str) -> Option<YamlMapSection> {
    let mut header_idx = None;
    let mut header_comment = None;
    let mut inline_flow_nonempty = false;

    for (idx, line) in lines.iter().enumerate() {
        if !is_yaml_content_line(line) || yaml_indent(line) > 0 {
            continue;
        }
        if let Some((key, val)) = split_yaml_key_val(line.trim()) {
            if key == section {
                let (core, comment) = split_yaml_unquoted_comment(val);
                let core_trim = core.trim();
                let convertible_empty = core_trim.is_empty()
                    || core_trim == "{}"
                    || core_trim == "null"
                    || core_trim == "~";
                header_idx = Some(idx);
                header_comment = comment.map(str::to_string);
                inline_flow_nonempty = !convertible_empty;
                break;
            }
        }
    }

    let h_idx = header_idx?;
    let mut child_indent: Option<usize> = None;
    let mut last_section_content = h_idx;
    let mut entry_start: Option<usize> = None;
    let mut entry_last_content = 0usize;
    let mut in_target_entry = false;
    let mut has_other_entries = false;

    for (idx, line) in lines.iter().enumerate().skip(h_idx + 1) {
        if !is_yaml_content_line(line) {
            continue;
        }
        let ind = yaml_indent(line);
        if ind == 0 {
            break;
        }
        let ci = *child_indent.get_or_insert(ind);
        if in_target_entry {
            if ind > ci {
                entry_last_content = idx;
                last_section_content = idx;
                continue;
            }
            in_target_entry = false;
        }
        if ind <= ci {
            if let Some((k, _)) = split_yaml_key_val(line.trim()) {
                if k == entry && entry_start.is_none() {
                    entry_start = Some(idx);
                    entry_last_content = idx;
                    in_target_entry = true;
                } else {
                    has_other_entries = true;
                }
            }
        }
        last_section_content = idx;
    }

    Some(YamlMapSection {
        header_idx: h_idx,
        header_comment,
        inline_flow_nonempty,
        child_indent: child_indent.unwrap_or(2),
        insert_at: last_section_content + 1,
        entry_span: entry_start.map(|s| s..entry_last_content + 1),
        has_other_entries,
    })
}

fn has_yaml_map_entry(raw: &str, section: &str, entry: &str) -> bool {
    let lines: Vec<String> = strip_bom(raw).lines().map(str::to_string).collect();
    inspect_yaml_map_section(&lines, section, entry).is_some_and(|s| s.entry_span.is_some())
}

fn format_yaml_block(child_indent: usize, entry: &str, command: &Path, args: &[String]) -> [String; 3] {
    let pad = " ".repeat(child_indent);
    let sub_pad = " ".repeat(child_indent + 2);
    let args_str = args
        .iter()
        .map(|a| yaml_single_quote(a))
        .collect::<Vec<_>>()
        .join(", ");
    [
        format!("{pad}{entry}:"),
        format!("{sub_pad}command: {}", yaml_single_quote(&command.to_string_lossy())),
        format!("{sub_pad}args: [{args_str}]"),
    ]
}

fn write_yaml_lines(path: &Path, lines: &[String]) -> Result<(), String> {
    let mut final_txt = lines.join("\n");
    if !final_txt.is_empty() {
        final_txt.push('\n');
    }
    atomic_write_text(path, &final_txt)
}

fn upsert_yaml_map_entry(
    path: &Path,
    section: &str,
    entry: &str,
    command: &Path,
    args: &[String],
) -> Result<bool, String> {
    let existing = if path.is_file() {
        fs::read_to_string(path).map_err(|e| format!("read error: {e}"))?
    } else {
        String::new()
    };
    let mut lines: Vec<String> = strip_bom(&existing).lines().map(str::to_string).collect();
    let inspected = inspect_yaml_map_section(&lines, section, entry);

    if let Some(sec) = inspected {
        if sec.inline_flow_nonempty {
            return Err(format!(
                "unsupported non-empty inline YAML mapping under `{section}:` (expand to block YAML first)"
            ));
        }
        let block = format_yaml_block(sec.child_indent, entry, command, args);
        let comment_suffix = sec
            .header_comment
            .as_deref()
            .map(|c| format!(" {c}"))
            .unwrap_or_default();
        lines[sec.header_idx] = format!("{section}:{comment_suffix}");
        if let Some(span) = sec.entry_span {
            lines.splice(span, block);
        } else {
            lines.splice(sec.insert_at..sec.insert_at, block);
        }
    } else {
        while lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.pop();
        }
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.push(format!("{section}:"));
        lines.extend(format_yaml_block(2, entry, command, args));
    }

    let backed_up = ensure_backup(path)?;
    write_yaml_lines(path, &lines)?;
    Ok(backed_up)
}

fn remove_yaml_map_entry(path: &Path, section: &str, entry: &str) -> Result<bool, String> {
    if !path.is_file() {
        return Ok(false);
    }
    let raw = fs::read_to_string(path).map_err(|e| format!("read error: {e}"))?;
    let mut lines: Vec<String> = strip_bom(&raw).lines().map(str::to_string).collect();
    let Some(sec) = inspect_yaml_map_section(&lines, section, entry) else {
        return Ok(false);
    };
    let Some(span) = sec.entry_span else {
        return Ok(false);
    };
    lines.drain(span);
    if !sec.has_other_entries {
        let comment_suffix = sec
            .header_comment
            .as_deref()
            .map(|c| format!(" {c}"))
            .unwrap_or_default();
        lines[sec.header_idx] = format!("{section}: {{}}{comment_suffix}");
    }
    let _ = ensure_backup(path)?;
    write_yaml_lines(path, &lines)?;
    Ok(true)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CodexSection {
    Root,
    Other,
    McpServers,
    FastshMain,
    FastshSubtable,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum MultilineDelim {
    #[default]
    None,
    BasicTriple,
    LiteralTriple,
}

#[derive(Default)]
struct TomlScanState {
    multiline: MultilineDelim,
    bracket_depth: i32,
}

fn update_toml_scan_state(line: &str, state: &mut TomlScanState) {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut esc = false;

    while i < bytes.len() {
        match state.multiline {
            MultilineDelim::BasicTriple => {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i..].starts_with(b"\"\"\"") {
                    state.multiline = MultilineDelim::None;
                    i += 3;
                    continue;
                }
                i += 1;
                continue;
            }
            MultilineDelim::LiteralTriple => {
                if bytes[i..].starts_with(b"'''") {
                    state.multiline = MultilineDelim::None;
                    i += 3;
                    continue;
                }
                i += 1;
                continue;
            }
            MultilineDelim::None => {}
        }

        if in_double {
            if esc {
                esc = false;
            } else if bytes[i] == b'\\' {
                esc = true;
            } else if bytes[i] == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if in_single {
            if bytes[i] == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }

        if bytes[i] == b'#' {
            break;
        } else if bytes[i..].starts_with(b"\"\"\"") {
            state.multiline = MultilineDelim::BasicTriple;
            i += 3;
        } else if bytes[i..].starts_with(b"'''") {
            state.multiline = MultilineDelim::LiteralTriple;
            i += 3;
        } else if bytes[i] == b'"' {
            in_double = true;
            i += 1;
        } else if bytes[i] == b'\'' {
            in_single = true;
            i += 1;
        } else {
            match bytes[i] {
                b'[' | b'{' => state.bracket_depth += 1,
                b']' | b'}' => state.bracket_depth = (state.bracket_depth - 1).max(0),
                _ => {}
            }
            i += 1;
        }
    }
}

fn parse_toml_header_segments(header: &str) -> Vec<String> {
    let mut segs = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut esc = false;
    for ch in header.chars() {
        if let Some(q) = quote {
            if q == '"' && esc {
                cur.push(ch);
                esc = false;
            } else if q == '"' && ch == '\\' {
                esc = true;
            } else if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if ch == '.' {
            segs.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    let last = cur.trim().to_string();
    if !last.is_empty() {
        segs.push(last);
    }
    segs
}

fn parse_toml_section_header(line: &str) -> Option<CodexSection> {
    let trimmed = line.trim();
    if !trimmed.starts_with('[') {
        return None;
    }
    let (is_array, rest) = if let Some(r) = trimmed.strip_prefix("[[") {
        (true, r)
    } else {
        (false, &trimmed[1..])
    };
    let mut quote: Option<char> = None;
    let mut esc = false;
    let mut close_idx = None;
    let bytes = rest.as_bytes();
    for (idx, ch) in rest.char_indices() {
        if let Some(q) = quote {
            if q == '"' && esc {
                esc = false;
            } else if q == '"' && ch == '\\' {
                esc = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if ch == ']' {
            if is_array {
                if bytes.get(idx + 1) == Some(&b']') {
                    close_idx = Some(idx);
                    break;
                }
            } else {
                close_idx = Some(idx);
                break;
            }
        }
    }
    let end = close_idx?;
    let segs = parse_toml_header_segments(&rest[..end]);
    if segs.len() == 1 && segs[0] == "mcp_servers" && !is_array {
        Some(CodexSection::McpServers)
    } else if segs.len() == 2 && segs[0] == "mcp_servers" && segs[1] == "fastsh" && !is_array {
        Some(CodexSection::FastshMain)
    } else if segs.len() > 2 && segs[0] == "mcp_servers" && segs[1] == "fastsh" {
        Some(CodexSection::FastshSubtable)
    } else {
        Some(CodexSection::Other)
    }
}

fn split_toml_key_val_rhs(line: &str) -> Option<(Vec<String>, &str)> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('[') {
        return None;
    }
    let mut quote: Option<char> = None;
    let mut esc = false;
    let mut eq_idx = None;
    for (idx, ch) in trimmed.char_indices() {
        if let Some(q) = quote {
            if q == '"' && esc {
                esc = false;
            } else if q == '"' && ch == '\\' {
                esc = true;
            } else if ch == q {
                quote = None;
            }
        } else if ch == '=' {
            eq_idx = Some(idx);
            break;
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if ch == '#' {
            return None;
        }
    }
    let eq = eq_idx?;
    let lhs = trimmed[..eq].trim();
    if lhs.is_empty() {
        return None;
    }
    let segs = parse_toml_header_segments(lhs);
    (!segs.is_empty()).then_some((segs, trimmed[eq + 1..].trim_start()))
}

fn toml_key_segments(line: &str) -> Option<Vec<String>> {
    split_toml_key_val_rhs(line).map(|(segs, _)| segs)
}

enum TomlInlineTable<'a> {
    Empty { comment: Option<&'a str> },
    NonEmpty,
}

fn inspect_toml_inline_table(rhs: &str) -> Option<TomlInlineTable<'_>> {
    let r = rhs.trim_start();
    if !r.starts_with('{') {
        return None;
    }
    let bytes = r.as_bytes();
    let mut i = 1usize;
    let mut depth = 1i32;
    let mut quote: Option<u8> = None;
    let mut esc = false;
    let mut close_idx = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if q == b'"' && esc {
                esc = false;
            } else if q == b'"' && b == b'\\' {
                esc = true;
            } else if b == q {
                quote = None;
            }
        } else {
            match b {
                b'"' | b'\'' => quote = Some(b),
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        close_idx = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    let Some(end) = close_idx else {
        return Some(TomlInlineTable::NonEmpty);
    };
    let inside = r[1..end].trim();
    if inside.is_empty() {
        let rest = r[end + 1..].trim();
        let comment = if rest.is_empty() {
            None
        } else if rest.starts_with('#') {
            Some(rest)
        } else {
            return Some(TomlInlineTable::NonEmpty);
        };
        Some(TomlInlineTable::Empty { comment })
    } else {
        Some(TomlInlineTable::NonEmpty)
    }
}

fn toml_inline_table_has_key(rhs: &str, target: &str) -> bool {
    let r = rhs.trim_start();
    let Some(inner) = r.strip_prefix('{') else {
        return false;
    };
    // Scan top-level comma-separated entries inside `{ ... }`
    let bytes = inner.as_bytes();
    let mut i = 0usize;
    let mut depth = 0i32;
    let mut quote: Option<u8> = None;
    let mut esc = false;
    let mut entry_start = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if q == b'"' && esc {
                esc = false;
            } else if q == b'"' && b == b'\\' {
                esc = true;
            } else if b == q {
                quote = None;
            }
        } else {
            match b {
                b'"' | b'\'' => quote = Some(b),
                b'{' | b'[' => depth += 1,
                b']' => depth = (depth - 1).max(0),
                b'}' => {
                    if depth == 0 {
                        if let Some((segs, _)) = split_toml_key_val_rhs(&inner[entry_start..i]) {
                            if segs.first().map(String::as_str) == Some(target) {
                                return true;
                            }
                        }
                        return false;
                    }
                    depth -= 1;
                }
                b',' if depth == 0 => {
                    if let Some((segs, _)) = split_toml_key_val_rhs(&inner[entry_start..i]) {
                        if segs.first().map(String::as_str) == Some(target) {
                            return true;
                        }
                    }
                    entry_start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    if let Some((segs, _)) = split_toml_key_val_rhs(&inner[entry_start..]) {
        return segs.first().map(String::as_str) == Some(target);
    }
    false
}

fn is_codex_fastsh_key(section: CodexSection, segs: &[String]) -> bool {
    match section {
        CodexSection::McpServers => segs.first().map(String::as_str) == Some("fastsh"),
        CodexSection::Root => segs.len() >= 2 && segs[0] == "mcp_servers" && segs[1] == "fastsh",
        _ => false,
    }
}

fn has_codex_fastsh_section(toml: &str) -> bool {
    let clean = strip_bom(toml);
    let mut scan = TomlScanState::default();
    let mut section = CodexSection::Root;
    for line in clean.lines() {
        if scan.multiline == MultilineDelim::None && scan.bracket_depth == 0 {
            if let Some(sec) = parse_toml_section_header(line) {
                section = sec;
                if matches!(sec, CodexSection::FastshMain | CodexSection::FastshSubtable) {
                    return true;
                }
            } else if let Some((segs, rhs)) = split_toml_key_val_rhs(line) {
                if is_codex_fastsh_key(section, &segs) {
                    return true;
                }
                if section == CodexSection::Root
                    && segs.len() == 1
                    && segs[0] == "mcp_servers"
                    && toml_inline_table_has_key(rhs, "fastsh")
                {
                    return true;
                }
            }
        }
        update_toml_scan_state(line, &mut scan);
    }
    false
}

fn strip_codex_fastsh_section(toml: &str) -> (String, bool) {
    let clean = strip_bom(toml);
    let mut kept = Vec::new();
    let mut section = CodexSection::Root;
    let mut scan = TomlScanState::default();
    let mut skipping_stmt = false;
    let mut removed = false;

    for line in clean.lines() {
        if skipping_stmt {
            update_toml_scan_state(line, &mut scan);
            if scan.multiline == MultilineDelim::None && scan.bracket_depth == 0 {
                skipping_stmt = false;
            }
            continue;
        }
        if scan.multiline == MultilineDelim::None && scan.bracket_depth == 0 {
            if let Some(sec) = parse_toml_section_header(line) {
                section = sec;
                if matches!(sec, CodexSection::FastshMain | CodexSection::FastshSubtable) {
                    removed = true;
                    continue;
                }
            } else if toml_key_segments(line).is_some_and(|segs| is_codex_fastsh_key(section, &segs)) {
                removed = true;
                update_toml_scan_state(line, &mut scan);
                if scan.multiline != MultilineDelim::None || scan.bracket_depth > 0 {
                    skipping_stmt = true;
                }
                continue;
            }
        }
        if !matches!(section, CodexSection::FastshMain | CodexSection::FastshSubtable) {
            kept.push(line);
        }
        update_toml_scan_state(line, &mut scan);
    }

    while kept.last().is_some_and(|l| l.trim().is_empty()) {
        kept.pop();
    }
    let mut res = kept.join("\n");
    if !res.is_empty() {
        res.push('\n');
    }
    (res, removed)
}

fn toml_string(s: &str) -> String {
    if !s.contains('\'') && !s.chars().any(|c| c < ' ') {
        format!("'{s}'")
    } else {
        let mut out = String::with_capacity(s.len() + 4);
        out.push('"');
        for ch in s.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04X}", c as u32)),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }
}

fn upsert_codex_toml_config(path: &Path, command: &Path, args: &[String]) -> Result<bool, String> {
    let existing = if path.is_file() {
        fs::read_to_string(path).map_err(|e| format!("read error: {e}"))?
    } else {
        String::new()
    };
    let clean = strip_bom(&existing);

    let cmd_str = toml_string(&command.to_string_lossy());
    let args_str = args
        .iter()
        .map(|a| toml_string(a))
        .collect::<Vec<_>>()
        .join(", ");
    let cmd_line = format!("command = {cmd_str}");
    let args_line = format!("args = [{args_str}]");

    let mut out_lines: Vec<String> = Vec::new();
    let mut section = CodexSection::Root;
    let mut scan = TomlScanState::default();
    let mut skipping_stmt = false;
    let mut found_main = false;
    let mut emitted_main_keys = false;

    for line in clean.lines() {
        if skipping_stmt {
            update_toml_scan_state(line, &mut scan);
            if scan.multiline == MultilineDelim::None && scan.bracket_depth == 0 {
                skipping_stmt = false;
            }
            continue;
        }
        if scan.multiline == MultilineDelim::None && scan.bracket_depth == 0 {
            if let Some(sec) = parse_toml_section_header(line) {
                section = sec;
                out_lines.push(line.to_string());
                if sec == CodexSection::FastshMain {
                    found_main = true;
                    emitted_main_keys = true;
                    out_lines.push(cmd_line.clone());
                    out_lines.push(args_line.clone());
                }
                update_toml_scan_state(line, &mut scan);
                continue;
            }
            if let Some((segs, rhs)) = split_toml_key_val_rhs(line) {
                if section == CodexSection::Root && segs.len() == 1 && segs[0] == "mcp_servers" {
                    match inspect_toml_inline_table(rhs) {
                        Some(TomlInlineTable::Empty { comment }) => {
                            if let Some(c) = comment {
                                out_lines.push(c.to_string());
                            }
                            update_toml_scan_state(line, &mut scan);
                            continue;
                        }
                        Some(TomlInlineTable::NonEmpty) => {
                            return Err("unsupported non-empty inline TOML table `mcp_servers = {...}` (expand to `[mcp_servers.<name>]` table first)".to_string());
                        }
                        None => {}
                    }
                }
                if is_codex_fastsh_key(section, &segs) {
                    update_toml_scan_state(line, &mut scan);
                    if scan.multiline != MultilineDelim::None || scan.bracket_depth > 0 {
                        skipping_stmt = true;
                    }
                    continue;
                }
                if section == CodexSection::FastshMain
                    && segs.len() == 1
                    && matches!(segs[0].as_str(), "command" | "args")
                {
                    update_toml_scan_state(line, &mut scan);
                    if scan.multiline != MultilineDelim::None || scan.bracket_depth > 0 {
                        skipping_stmt = true;
                    }
                    continue;
                }
            }
        }
        out_lines.push(line.to_string());
        update_toml_scan_state(line, &mut scan);
    }

    if !found_main || !emitted_main_keys {
        while out_lines.last().is_some_and(|l| l.trim().is_empty()) {
            out_lines.pop();
        }
        if !out_lines.is_empty() {
            out_lines.push(String::new());
        }
        out_lines.push("[mcp_servers.fastsh]".to_string());
        out_lines.push(cmd_line);
        out_lines.push(args_line);
    }

    let mut final_txt = out_lines.join("\n");
    if !final_txt.is_empty() {
        final_txt.push('\n');
    }

    let backed_up = ensure_backup(path)?;
    atomic_write_text(path, &final_txt)?;
    Ok(backed_up)
}

fn remove_codex_toml_config(path: &Path) -> Result<bool, String> {
    let existing = fs::read_to_string(path).map_err(|e| format!("read error: {e}"))?;
    let (cleaned, removed) = strip_codex_fastsh_section(&existing);
    if !removed {
        if has_codex_fastsh_section(&existing) {
            return Err("unsupported non-empty inline TOML table `mcp_servers = {...}` (remove `fastsh` manually)".to_string());
        }
        return Ok(false);
    }
    let _ = ensure_backup(path)?;
    atomic_write_text(path, &cleaned)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_homes(tag: &str) -> (PathBuf, HomePaths) {
        let base = std::env::temp_dir().join(format!(
            "fastsh_install_test_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let up = base.join("profile");
        let app = base.join("roaming");
        let loc = base.join("local");
        fs::create_dir_all(&up).unwrap();
        fs::create_dir_all(&app).unwrap();
        fs::create_dir_all(&loc).unwrap();
        (
            base,
            HomePaths {
                xdg_config: up.join(".config"),
                codex_home: up.join(".codex"),
                claude_json_dir: up.clone(),
                claude_config_dir: up.join(".claude"),
                user_profile: up.clone(),
                appdata: app,
                local_appdata: loc.clone(),
                hermes_home: loc.join("hermes"),
                pi_agent_home: loc.join("pi").join("agent"),
                omp_agent_home: loc.join("omp").join("agent"),
                openclaw_home: up.join(".openclaw"),
                openclaw_workspace: up.join(".openclaw").join("workspace"),
                openclaw_config_path: None,
                minimax_home: up.join(".minimax"),
                kimi_code_home: up.join(".kimi-code"),
                copilot_home: up.join(".copilot"),
                codebuddy_home: up.join(".codebuddy"),
                qoder_home: up.join(".qoder"),
                strata_home: up.join(".strata"),
                atomcode_home: up.join(".atomcode"),
                t3code_home: up.join(".t3"),
                dsh_profile: None,
            },
        )
    }

    #[test]
    fn install_dry_run_makes_zero_modifications() {
        let (base, homes) = temp_homes("dry");
        let agy_dir = homes.user_profile.join(".gemini").join("antigravity");
        fs::create_dir_all(&agy_dir).unwrap();
        let agy_cfg = agy_dir.join("mcp_config.json");
        let orig = r#"{"mcpServers":{"Roblox_Studio":{"command":"cmd.exe"}}}"#;
        fs::write(&agy_cfg, orig).unwrap();

        let src_exe = std::env::current_exe().unwrap();
        let out = run_install_with_paths(&homes, &src_exe, true, None).unwrap();
        assert!(out.contains("dry-run"));
        assert!(out.contains("Antigravity"));
        assert!(!homes.local_appdata.join("fastsh").join("fastsh.exe").exists());
        assert_eq!(fs::read_to_string(&agy_cfg).unwrap(), orig);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn install_and_uninstall_roundtrip_preserves_other_servers_and_comments() {
        let (base, homes) = temp_homes("roundtrip");

        // Setup Antigravity (.gemini/config/mcp_config.json), Claude Code, Cursor, Codex
        let agy_dir = homes.user_profile.join(".gemini").join("config");
        fs::create_dir_all(&agy_dir).unwrap();
        let agy_cfg = agy_dir.join("mcp_config.json");
        fs::write(
            &agy_cfg,
            r#"{"mcpServers":{"Roblox_Studio":{"command":"cmd.exe","args":["/c","mcp.bat"]}}}"#,
        )
        .unwrap();

        let claude_cfg = homes.user_profile.join(".claude.json");
        fs::write(&claude_cfg, r#"{"numStartups":5}"#).unwrap();

        let cursor_dir = homes.user_profile.join(".cursor");
        fs::create_dir_all(&cursor_dir).unwrap();

        let codex_dir = homes.user_profile.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        let codex_cfg = codex_dir.join("config.toml");
        fs::write(
            &codex_cfg,
            "# User comment\nmodel = \"gpt-5\"\n\n[mcp_servers.other]\ncommand = 'other.exe'\n",
        )
        .unwrap();

        let fake_root = base.join("allowed_root");
        fs::create_dir_all(&fake_root).unwrap();
        let root_str = fake_root.to_string_lossy().into_owned();
        let src_exe = std::env::current_exe().unwrap();

        let out = run_install_with_paths(&homes, &src_exe, false, Some(&root_str)).unwrap();
        assert!(out.contains("Antigravity"));
        assert!(out.contains("Claude Code"));
        assert!(out.contains("Cursor"));
        assert!(out.contains("Codex CLI"));
        assert!(homes.local_appdata.join("fastsh").join("fastsh.exe").is_file());

        // Check backup created and Roblox_Studio preserved
        assert!(agy_dir.join("mcp_config.json.fastsh.bak").is_file());
        let agy_json: Value = serde_json::from_str(&fs::read_to_string(&agy_cfg).unwrap()).unwrap();
        assert!(agy_json["mcpServers"]["Roblox_Studio"].is_object());
        assert_eq!(agy_json["mcpServers"]["fastsh"]["args"][0], "mcp");
        assert_eq!(agy_json["mcpServers"]["fastsh"]["args"][1], "--root");
        assert_eq!(agy_json["mcpServers"]["fastsh"]["args"][2], root_str);

        // Check Claude Code kept numStartups
        let claude_json: Value = serde_json::from_str(&fs::read_to_string(&claude_cfg).unwrap()).unwrap();
        assert_eq!(claude_json["numStartups"], 5);
        assert!(claude_json["mcpServers"]["fastsh"].is_object());

        // Check Codex preserved comment + other server
        let codex_txt = fs::read_to_string(&codex_cfg).unwrap();
        assert!(codex_txt.contains("# User comment"));
        assert!(codex_txt.contains("[mcp_servers.other]"));
        assert!(codex_txt.contains("[mcp_servers.fastsh]"));

        // Uninstall removes ONLY fastsh
        let uout = run_uninstall_with_paths(&homes, false).unwrap();
        assert!(uout.contains("removed fastsh"));

        let agy_after: Value = serde_json::from_str(&fs::read_to_string(&agy_cfg).unwrap()).unwrap();
        assert!(agy_after["mcpServers"]["Roblox_Studio"].is_object());
        assert!(agy_after["mcpServers"].get("fastsh").is_none());

        let codex_after = fs::read_to_string(&codex_cfg).unwrap();
        assert!(codex_after.contains("# User comment"));
        assert!(codex_after.contains("[mcp_servers.other]"));
        assert!(!codex_after.contains("[mcp_servers.fastsh]"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn handles_utf8_bom_subkeys_codex_multiline_and_rule_cleanup() {
        let (base, homes) = temp_homes("bom_subkeys");

        let claude_cfg = homes.user_profile.join(".claude.json");
        fs::write(
            &claude_cfg,
            "\u{FEFF}{\"mcpServers\":{\"fastsh\":{\"command\":\"old.exe\",\"args\":[\"mcp\"],\"env\":{\"CUSTOM\":\"1\"}}}}",
        )
        .unwrap();

        let codex_dir = homes.user_profile.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        let codex_cfg = codex_dir.join("config.toml");
        fs::write(
            &codex_cfg,
            "\u{FEFF}desc = \"\"\"\n[mcp_servers.fastsh]\n\"\"\"\n\n[mcp_servers.fastsh]\ncommand = 'old'\nargs = [\n  'mcp',\n]\ntool_timeout_sec = 90\n\n[mcp_servers.fastsh.env]\nFOO = 'bar'\n",
        )
        .unwrap();

        let agy_dir = homes.user_profile.join(".gemini").join("config");
        let agy_ide_dir = homes.user_profile.join(".gemini").join("antigravity");
        fs::create_dir_all(&agy_dir).unwrap();
        fs::create_dir_all(&agy_ide_dir).unwrap();
        fs::write(agy_dir.join("mcp_config.json"), "{}").unwrap();

        let src_exe = std::env::current_exe().unwrap();
        let out = run_install_with_opts(&homes, &src_exe, false, None, true, false).unwrap();
        assert!(out.contains("fastsh.md"));

        // Subkey `env` in JSON fastsh entry must be preserved
        let cj: Value = serde_json::from_str(strip_bom(&fs::read_to_string(&claude_cfg).unwrap())).unwrap();
        assert_eq!(cj["mcpServers"]["fastsh"]["env"]["CUSTOM"], "1");

        // Codex multiline desc kept, tool_timeout_sec kept, and [mcp_servers.fastsh.env] kept
        let codex_txt = fs::read_to_string(&codex_cfg).unwrap();
        assert!(codex_txt.contains("tool_timeout_sec = 90"));
        assert!(codex_txt.contains("[mcp_servers.fastsh.env]"));
        assert!(codex_txt.contains("FOO = 'bar'"));
        assert!(codex_txt.contains("desc = \"\"\""));

        let claude_rule = homes.user_profile.join(".claude").join("rules").join("fastsh.md");
        let agy_config_rule = agy_dir.join("rules").join("fastsh.md");
        let agy_skill_dir = agy_dir.join("skills").join("fastsh");
        let agy_skill = agy_skill_dir.join("SKILL.md");
        assert!(claude_rule.is_file());
        assert!(agy_config_rule.is_file());
        assert!(agy_skill.is_file());
        assert!(!agy_ide_dir.join("global_workflows").join("fastsh.md").exists());

        let uout = run_uninstall_with_paths(&homes, false).unwrap();
        assert!(uout.contains("removed"));
        assert!(!claude_rule.exists());
        assert!(!agy_config_rule.exists());
        assert!(!agy_skill.exists());
        assert!(!agy_skill_dir.exists());
        let codex_after = fs::read_to_string(&codex_cfg).unwrap();
        assert!(codex_after.contains("desc = \"\"\""));
        assert!(!codex_after.contains("[mcp_servers.fastsh.env]"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn pre_tool_use_hook_blocks_normal_cmds_and_allows_escape_hatches() {
        let (base, homes) = temp_homes("hook_eval");
        let agy_cfg_dir = homes.user_profile.join(".gemini").join("config");
        fs::create_dir_all(&agy_cfg_dir).unwrap();
        let exe = std::env::current_exe().unwrap();
        upsert_json_servers(
            &agy_cfg_dir.join("mcp_config.json"),
            &["mcpServers"],
            JsonServerShape::Standard,
            None,
            &exe,
            &["mcp".into()],
        )
        .unwrap();
        upsert_json_servers(
            &homes.user_profile.join(".claude.json"),
            &["mcpServers"],
            JsonServerShape::Standard,
            None,
            &exe,
            &["mcp".into()],
        )
        .unwrap();

        let agy_deny = evaluate_pre_tool_use_hook_with_homes(
            HookHost::Antigravity,
            r#"{"toolCall":{"name":"run_command","args":{"CommandLine":"git status"}}}"#,
            Some(&homes),
        );
        let agy_deny_v: Value = serde_json::from_str(&agy_deny).unwrap();
        assert_eq!(agy_deny_v["decision"], "deny");

        let agy_allow_shell = evaluate_pre_tool_use_hook_with_homes(
            HookHost::Antigravity,
            r#"{"toolCall":{"name":"run_command","args":{"CommandLine":"git push # allow-shell"}}}"#,
            Some(&homes),
        );
        assert_eq!(agy_allow_shell, r#"{"decision":"ask"}"#);

        let agy_daemon = evaluate_pre_tool_use_hook_with_homes(
            HookHost::Antigravity,
            r#"{"toolCall":{"name":"run_command","args":{"CommandLine":"npm run dev","IsDaemon":true}}}"#,
            Some(&homes),
        );
        assert_eq!(agy_daemon, r#"{"decision":"ask"}"#);

        let agy_env = evaluate_pre_tool_use_hook_with_homes(
            HookHost::Antigravity,
            r#"{"toolCall":{"name":"run_command","args":{"CommandLine":"echo $ANTIGRAVITY_FOO"}}}"#,
            Some(&homes),
        );
        assert_eq!(agy_env, r#"{"decision":"ask"}"#);

        let agy_self = evaluate_pre_tool_use_hook_with_homes(
            HookHost::Antigravity,
            r#"{"toolCall":{"name":"run_command","args":{"CommandLine":".\\fastsh.exe install --with-rules"}}}"#,
            Some(&homes),
        );
        assert_eq!(agy_self, r#"{"decision":"ask"}"#);

        let agy_other = evaluate_pre_tool_use_hook_with_homes(
            HookHost::Antigravity,
            r#"{"toolCall":{"name":"view_file","args":{"AbsolutePath":"C:\\foo"}}}"#,
            Some(&homes),
        );
        assert_eq!(agy_other, r#"{"decision":"ask"}"#);

        assert_eq!(
            evaluate_pre_tool_use_hook_with_homes(
                HookHost::Antigravity,
                "not valid json",
                Some(&homes),
            ),
            r#"{"decision":"ask"}"#
        );

        let cc_deny = evaluate_pre_tool_use_hook_with_homes(
            HookHost::ClaudeCode,
            r#"{"tool_name":"Bash","tool_input":{"command":"ls -la"}}"#,
            Some(&homes),
        );
        let cc_deny_v: Value = serde_json::from_str(&cc_deny).unwrap();
        assert_eq!(cc_deny_v["hookSpecificOutput"]["permissionDecision"], "deny");

        let cc_allow = evaluate_pre_tool_use_hook_with_homes(
            HookHost::ClaudeCode,
            r#"{"tool_name":"Bash","tool_input":{"command":"fastsh install --with-rules"}}"#,
            Some(&homes),
        );
        assert_eq!(cc_allow, "{}");
        assert_eq!(
            evaluate_pre_tool_use_hook_with_homes(HookHost::ClaudeCode, "", Some(&homes)),
            "{}"
        );

        // Fail open when MCP is NOT configured (or homes missing)
        let (empty_base, empty_homes) = temp_homes("hook_unconfigured");
        assert_eq!(
            evaluate_pre_tool_use_hook_with_homes(
                HookHost::Antigravity,
                r#"{"toolCall":{"name":"run_command","args":{"CommandLine":"git status"}}}"#,
                Some(&empty_homes),
            ),
            r#"{"decision":"ask"}"#
        );
        assert_eq!(
            evaluate_pre_tool_use_hook_with_homes(
                HookHost::ClaudeCode,
                r#"{"tool_name":"Bash","tool_input":{"command":"ls -la"}}"#,
                Some(&empty_homes),
            ),
            "{}"
        );
        assert_eq!(
            evaluate_pre_tool_use_hook_with_homes(
                HookHost::Zcode,
                r#"{"toolName":"Bash","toolInput":{"command":"dir"}}"#,
                None,
            ),
            "{}"
        );

        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&empty_base);
    }

    #[test]
    fn install_with_rules_writes_always_on_rules_and_hooks_and_uninstall_cleans_only_fastsh() {
        let (base, homes) = temp_homes("hooks_roundtrip");
        let agy_cfg_dir = homes.user_profile.join(".gemini").join("config");
        let claude_dir = homes.user_profile.join(".claude");
        fs::create_dir_all(&agy_cfg_dir).unwrap();
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(agy_cfg_dir.join("mcp_config.json"), "{}").unwrap();
        fs::write(homes.user_profile.join(".claude.json"), "{}").unwrap();

        let agy_hooks_path = agy_cfg_dir.join("hooks.json");
        fs::write(
            &agy_hooks_path,
            r#"{"user-lint":{"PostToolUse":[{"matcher":"run_command","hooks":[{"type":"command","command":"echo ok"}]}]}}"#,
        )
        .unwrap();

        let cc_settings_path = claude_dir.join("settings.json");
        fs::write(
            &cc_settings_path,
            r#"{"model":"sonnet","hooks":{"PreToolUse":[{"matcher":"Edit","hooks":[{"type":"command","command":"user-check.sh"}]}]}}"#,
        )
        .unwrap();

        let src_exe = std::env::current_exe().unwrap();

        // --no-hooks skips hook files cleanly
        let no_hooks_out =
            run_install_with_opts(&homes, &src_exe, false, None, true, true).unwrap();
        assert!(!no_hooks_out.contains("Enforcement Hooks:"));
        let agy_hooks_before: Value =
            serde_json::from_str(&fs::read_to_string(&agy_hooks_path).unwrap()).unwrap();
        assert!(agy_hooks_before.get("fastsh-enforce").is_none());

        // Full --with-rules writes always_on rules and hooks while preserving existing hooks
        let out = run_install_with_opts(&homes, &src_exe, false, None, true, false).unwrap();
        assert!(out.contains("Enforcement Hooks:"));

        let agy_rule = fs::read_to_string(agy_cfg_dir.join("rules").join("fastsh.md")).unwrap();
        assert!(agy_rule.contains("trigger: always_on"));

        let agy_hooks: Value =
            serde_json::from_str(&fs::read_to_string(&agy_hooks_path).unwrap()).unwrap();
        assert!(agy_hooks.get("user-lint").is_some());
        assert_eq!(
            agy_hooks["fastsh-enforce"]["PreToolUse"][0]["matcher"],
            "run_command"
        );
        let agy_cmd = agy_hooks["fastsh-enforce"]["PreToolUse"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        assert!(agy_cmd.contains("hook antigravity"));
        assert!(!agy_cmd.to_ascii_lowercase().contains("if exist"), "{agy_cmd}");

        let cc_settings: Value =
            serde_json::from_str(&fs::read_to_string(&cc_settings_path).unwrap()).unwrap();
        assert_eq!(cc_settings["model"], "sonnet");
        let pre_arr = cc_settings["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre_arr.len(), 2);

        // Uninstall strips ONLY fastsh rules & hooks
        let uout = run_uninstall_with_paths(&homes, false).unwrap();
        assert!(uout.contains("Enforcement Hooks:"));

        let agy_after: Value =
            serde_json::from_str(&fs::read_to_string(&agy_hooks_path).unwrap()).unwrap();
        assert!(agy_after.get("user-lint").is_some());
        assert!(agy_after.get("fastsh-enforce").is_none());

        let cc_after: Value =
            serde_json::from_str(&fs::read_to_string(&cc_settings_path).unwrap()).unwrap();
        assert_eq!(cc_after["model"], "sonnet");
        let cc_pre_after = cc_after["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(cc_pre_after.len(), 1);
        assert_eq!(cc_pre_after[0]["matcher"], "Edit");

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn install_and_uninstall_manages_start_menu_shortcut() {
        let (base, homes) = temp_homes("shortcut");
        let src_exe = std::env::current_exe().unwrap();
        let lnk = start_menu_shortcut_path(&homes);

        let dry = run_install_with_paths(&homes, &src_exe, true, None).unwrap();
        assert!(dry.contains("Start Menu: would create"));
        assert!(!lnk.exists());

        let inst = run_install_with_paths(&homes, &src_exe, false, None).unwrap();
        assert!(inst.contains("Start Menu: created ->"));
        assert!(lnk.is_file());
        let bytes = fs::read(&lnk).unwrap();
        assert!(bytes.len() > 100);
        assert_eq!(&bytes[0..4], &[0x4C, 0x00, 0x00, 0x00]);

        let un_dry = run_uninstall_with_paths(&homes, true).unwrap();
        assert!(un_dry.contains("Start Menu:"));
        assert!(un_dry.contains("would remove"));
        assert!(lnk.is_file());

        let un = run_uninstall_with_paths(&homes, false).unwrap();
        assert!(un.contains("Start Menu:"));
        assert!(un.contains("removed"));
        assert!(!lnk.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn codex_dotted_keys_claude_shared_matcher_and_agy_unified_config() {
        let (base, homes) = temp_homes("dotted_and_hooks");
        let codex_dir = homes.user_profile.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        let codex_cfg = codex_dir.join("config.toml");
        fs::write(
            &codex_cfg,
            "mcp_servers.fastsh.command = 'root-old.exe'\n\n[mcp_servers]\nfastsh.command = 'table-old.exe'\nfastsh.args = ['mcp']\nother = { command = 'keep' }\n",
        )
        .unwrap();

        let claude_dir = homes.user_profile.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(homes.user_profile.join(".claude.json"), "{}").unwrap();
        let cc_settings = claude_dir.join("settings.json");
        fs::write(
            &cc_settings,
            r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"my-custom-guard.sh"},{"type":"command","command":"\"C:/old/fastsh.exe\" hook claude-code"}]}]}}"#,
        )
        .unwrap();

        // A legacy ~/.gemini/antigravity/mcp_config.json keeps being updated alongside the
        // Antigravity 2.0 unified ~/.gemini/config/mcp_config.json.
        let agy_ide_dir = homes.user_profile.join(".gemini").join("antigravity");
        fs::create_dir_all(&agy_ide_dir).unwrap();
        let agy_ide_cfg = agy_ide_dir.join("mcp_config.json");
        fs::write(&agy_ide_cfg, "{}").unwrap();

        let src_exe = std::env::current_exe().unwrap();
        run_install_with_opts(&homes, &src_exe, false, None, true, false).unwrap();
        run_install_with_opts(&homes, &src_exe, false, None, true, false).unwrap();

        let agy_cfg = homes.user_profile.join(".gemini").join("config").join("mcp_config.json");
        assert!(agy_cfg.is_file(), "Antigravity 2.0 must use ~/.gemini/config/mcp_config.json");
        for cfg in [&agy_cfg, &agy_ide_cfg] {
            let v: Value = serde_json::from_str(&fs::read_to_string(cfg).unwrap()).unwrap();
            assert_eq!(v["mcpServers"]["fastsh"]["tools"]["run"]["eager"], true, "{v}");
        }

        let codex_after_inst = fs::read_to_string(&codex_cfg).unwrap();
        assert!(!codex_after_inst.contains("root-old.exe"));
        assert!(!codex_after_inst.contains("table-old.exe"));
        assert!(codex_after_inst.contains("other = { command = 'keep' }"));
        assert_eq!(codex_after_inst.matches("[mcp_servers.fastsh]").count(), 1);

        let cc_val: Value = serde_json::from_str(&fs::read_to_string(&cc_settings).unwrap()).unwrap();
        let hooks_arr = cc_val["hooks"]["PreToolUse"][0]["hooks"].as_array().unwrap();
        assert_eq!(hooks_arr.len(), 2, "custom sibling hook must stay preserved");
        assert!(hooks_arr.iter().any(|h| h["command"] == "my-custom-guard.sh"));
        assert!(hooks_arr.iter().any(|h| h["command"].as_str().unwrap_or("").contains("hook claude-code")));

        run_uninstall_with_paths(&homes, false).unwrap();
        let codex_after_un = fs::read_to_string(&codex_cfg).unwrap();
        assert!(!codex_after_un.contains("fastsh"));
        assert!(codex_after_un.contains("other = { command = 'keep' }"));

        let cc_after_un: Value = serde_json::from_str(&fs::read_to_string(&cc_settings).unwrap()).unwrap();
        let pre_after_un = cc_after_un["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre_after_un.len(), 1);
        assert_eq!(pre_after_un[0]["hooks"].as_array().unwrap().len(), 1);
        assert_eq!(pre_after_un[0]["hooks"][0]["command"], "my-custom-guard.sh");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn zcode_and_dsh_install_uninstall_roundtrip() {
        let (base, homes) = temp_homes("zcode_dsh_roundtrip");

        // Setup ZCode with sibling server, custom env, sibling hook, and user rules.
        let zcode_dir = homes.user_profile.join(".zcode");
        let zcode_cli = zcode_dir.join("cli");
        fs::create_dir_all(&zcode_cli).unwrap();
        let zcode_cfg = zcode_cli.join("config.json");
        fs::write(
            &zcode_cfg,
            r#"{"theme":"dark","mcp":{"servers":{"other":{"type":"stdio","command":"node","enabled":true},"fastsh":{"env":{"FOO":"bar"}}}},"hooks":{"PreToolUse":[],"events":{"PreToolUse":[{"matcher":"Edit","hooks":[{"type":"process","command":"user-check"}]}]}}}"#,
        )
        .unwrap();
        let zcode_rules = zcode_dir.join("AGENTS.md");
        fs::write(&zcode_rules, "# User ZCode Rules\nKeep clean.\n").unwrap();

        // Setup DSH with web ([]), tui (comments + !!js), and headless profiles.
        let dsh_dir = homes.user_profile.join(".dsh");
        let dsh_profiles = dsh_dir.join("profiles");
        for p in ["web", "tui", "headless"] {
            fs::create_dir_all(dsh_profiles.join(p)).unwrap();
        }
        let dsh_web = dsh_profiles.join("web").join("cordis.patch.yml");
        fs::write(&dsh_web, "# header comment\n[]\n").unwrap();
        let dsh_tui = dsh_profiles.join("tui").join("cordis.patch.yml");
        fs::write(
            &dsh_tui,
            "# DSH TUI patches\n- set:\n    timeout: !!js/function '() => 5000'\n",
        )
        .unwrap();
        let dsh_headless = dsh_profiles.join("headless").join("cordis.patch.yml");
        fs::write(&dsh_headless, "[]\n").unwrap();

        let src_exe = std::env::current_exe().unwrap();

        // --no-hooks skips ZCode hook & DSH fastsh-guard.mjs.
        let no_hooks = run_install_with_opts(&homes, &src_exe, false, None, true, true).unwrap();
        assert!(!no_hooks.contains("Enforcement Hooks:"));
        assert!(!dsh_guard_path(&dsh_web).exists());

        // Full --with-rules install.
        let inst = run_install_with_opts(&homes, &src_exe, false, None, true, false).unwrap();
        assert!(inst.contains("ZCode"));
        assert!(inst.contains("DSH"));
        assert!(inst.contains("Enforcement Hooks:"));

        // Verify ZCode config, backup, rules, and hook.
        assert!(zcode_cfg.with_file_name("config.json.fastsh.bak").is_file());
        let zc: Value = serde_json::from_str(&fs::read_to_string(&zcode_cfg).unwrap()).unwrap();
        assert_eq!(zc["theme"], "dark");
        assert_eq!(zc["mcp"]["servers"]["other"]["command"], "node");
        assert_eq!(zc["mcp"]["servers"]["fastsh"]["type"], "stdio");
        assert_eq!(zc["mcp"]["servers"]["fastsh"]["enabled"], true);
        assert_eq!(zc["mcp"]["servers"]["fastsh"]["env"]["FOO"], "bar");
        assert_eq!(zc["hooks"]["enabled"], true);
        let zc_pre = zc["hooks"]["events"]["PreToolUse"].as_array().unwrap();
        assert_eq!(zc_pre.len(), 2);
        assert_eq!(zc_pre[1]["hooks"][0]["type"], "process");
        assert_eq!(zc_pre[1]["hooks"][0]["onError"], "allow");

        let zr_text = fs::read_to_string(&zcode_rules).unwrap();
        assert!(zr_text.contains("# User ZCode Rules"));
        assert!(zr_text.contains(RULE_BLOCK_START));

        // Verify ZCode hook evaluation supports snake_case and camelCase payloads.
        let zc_deny = evaluate_pre_tool_use_hook_with_homes(
            HookHost::Zcode,
            r#"{"toolName":"Bash","toolInput":{"command":"dir"}}"#,
            Some(&homes),
        );
        let zc_deny_v: Value = serde_json::from_str(&zc_deny).unwrap();
        assert_eq!(zc_deny_v["hookSpecificOutput"]["permissionDecision"], "deny");
        assert_eq!(
            evaluate_pre_tool_use_hook_with_homes(
                HookHost::Zcode,
                r#"{"toolName":"Bash","toolInput":{"command":"npm start","runInBackground":true}}"#,
                Some(&homes),
            ),
            "{}"
        );
        assert_eq!(
            evaluate_pre_tool_use_hook_with_homes(
                HookHost::Zcode,
                r#"{"tool_name":"Bash","tool_input":{"command":"git status # allow-shell"}}"#,
                Some(&homes),
            ),
            "{}"
        );

        // Verify DSH MCP blocks, guards, AGENTS.md, and !!js preservation.
        for p in [&dsh_web, &dsh_tui, &dsh_headless] {
            let txt = fs::read_to_string(p).unwrap();
            assert!(txt.contains(DSH_MCP_START), "{txt}");
            assert!(txt.contains("id: mcp-fastsh"), "{txt}");
            assert!(txt.contains(DSH_HOOK_START), "{txt}");
            assert!(txt.contains("name: './fastsh-guard.mjs'"), "{txt}");
            assert!(dsh_guard_path(p).is_file());
        }
        let tui_txt = fs::read_to_string(&dsh_tui).unwrap();
        assert!(tui_txt.contains("!!js/function '() => 5000'"));
        let web_txt = fs::read_to_string(&dsh_web).unwrap();
        assert!(web_txt.contains("# header comment"));
        assert!(!web_txt.lines().any(|l| l.trim() == "[]"));

        let dsh_rules = dsh_dir.join("AGENTS.md");
        assert!(fs::read_to_string(&dsh_rules).unwrap().contains("mcp__fastsh__run"));

        // Verify uninstall restores clean state.
        let un = run_uninstall_with_paths(&homes, false).unwrap();
        assert!(un.contains("Enforcement Hooks:"));

        // Once uninstalled, ZCode hook must fail open
        assert_eq!(
            evaluate_pre_tool_use_hook_with_homes(
                HookHost::Zcode,
                r#"{"toolName":"Bash","toolInput":{"command":"dir"}}"#,
                Some(&homes),
            ),
            "{}"
        );

        let zc_after: Value = serde_json::from_str(&fs::read_to_string(&zcode_cfg).unwrap()).unwrap();
        assert!(zc_after["mcp"]["servers"].get("fastsh").is_none());
        assert_eq!(zc_after["mcp"]["servers"]["other"]["command"], "node");
        assert_eq!(zc_after["hooks"]["events"]["PreToolUse"].as_array().unwrap().len(), 1);
        assert_eq!(fs::read_to_string(&zcode_rules).unwrap(), "# User ZCode Rules\nKeep clean.\n");

        // DSH AGENTS.md had no user text -> deleted cleanly.
        assert!(!dsh_rules.exists());
        for p in [&dsh_web, &dsh_tui, &dsh_headless] {
            assert!(!dsh_guard_path(p).exists());
            let after = fs::read_to_string(p).unwrap();
            assert!(!after.contains("mcp-fastsh"), "{after}");
            assert!(!after.contains("fastsh-guard"), "{after}");
        }
        let web_after = fs::read_to_string(&dsh_web).unwrap();
        assert!(web_after.contains("# header comment"));
        assert!(web_after.contains("[]"));
        let tui_after = fs::read_to_string(&dsh_tui).unwrap();
        assert!(tui_after.contains("!!js/function '() => 5000'"));
        assert!(!tui_after.contains("[]"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn dsh_guard_js_matches_rust_allow_tokens_and_disable_hook_semantics() {
        for tok in NATIVE_SHELL_ALLOW_TOKENS {
            if *tok == "antigravity_" {
                continue;
            }
            assert!(
                DSH_GUARD_JS.contains(tok),
                "DSH_GUARD_JS missing Rust escape token '{tok}'"
            );
            assert!(
                PI_GUARD_TS.contains(tok),
                "PI_GUARD_TS missing Rust escape token '{tok}'"
            );
        }
        assert!(PI_GUARD_TS.contains("getActiveTools"));
        assert!(PI_GUARD_TS.starts_with(MANAGED_JS_MARKER));
        assert!(DSH_GUARD_JS.contains("'powershell'"));
        assert!(DSH_GUARD_JS.contains("runInBackground"));
        assert!(DSH_GUARD_JS.contains("!== 'false'"));
        assert!(PI_GUARD_TS.contains("!== \"false\""));
        assert!(!is_hook_disabled_str(""));
        assert!(!is_hook_disabled_str("   "));
        assert!(!is_hook_disabled_str("0"));
        assert!(!is_hook_disabled_str(" 0 "));
        assert!(!is_hook_disabled_str("false"));
        assert!(!is_hook_disabled_str("FALSE"));
        assert!(!is_hook_disabled_str("no"));
        assert!(!is_hook_disabled_str("off"));
        assert!(is_hook_disabled_str("1"));
        assert!(is_hook_disabled_str("true"));
    }

    #[test]
    fn grok_and_hermes_install_uninstall_preserves_siblings_and_edge_cases() {
        let (base, homes) = temp_homes("grok_hermes_edge");
        let exe = std::env::current_exe().unwrap();

        // 1. Grok (~/.grok/config.toml + ~/.grok/AGENTS.md)
        let grok_dir = homes.user_profile.join(".grok");
        fs::create_dir_all(&grok_dir).unwrap();
        let grok_cfg = grok_dir.join("config.toml");
        let orig_grok = "# grok user comment\n[mcp_servers.other]\ncommand = \"o.exe\"\n";
        fs::write(&grok_cfg, orig_grok).unwrap();
        let grok_rules = grok_dir.join("AGENTS.md");
        let orig_grok_rules = "# My Grok Global Rules\nKeep concise.\n";
        fs::write(&grok_rules, orig_grok_rules).unwrap();

        // 2. Hermes with siblings before & after `fastsh:`, comment above sibling,
        // nested `env:` + blank line inside `fastsh:`, another `tools:\n  fastsh:` section,
        // and trailing `model:` section below `mcp_servers:`.
        fs::create_dir_all(&homes.hermes_home).unwrap();
        let hermes_cfg = homes.hermes_home.join("config.yaml");
        let initial_hermes = "\
# hermes top comment
mcp_servers: # keep header comment
  github:
    command: npx
  fastsh:
    command: old_fastsh.exe
    args:
      - mcp

    env:
      KEEP_SCOPE_CHECK: '1'
  # local fs server
  filesystem:
    command: npx
    args: ['-y', '@modelcontextprotocol/server-filesystem']

tools:
  fastsh:
    enabled: true

model:
  default: x
";
        fs::write(&hermes_cfg, initial_hermes).unwrap();
        let hermes_soul = homes.hermes_home.join("SOUL.md");
        let orig_soul = "Be direct and technical.\n";
        fs::write(&hermes_soul, orig_soul).unwrap();

        let out1 = run_install_with_opts(&homes, &exe, false, None, true, false).unwrap();
        assert!(out1.contains("Grok") && out1.contains("Hermes"), "out1: {out1}");
        assert!(out1.contains("AGENTS.md") && out1.contains("SOUL.md"), "out1: {out1}");

        let grok_after_install = fs::read_to_string(&grok_cfg).unwrap();
        assert!(grok_after_install.contains("[mcp_servers.fastsh]"));
        assert!(grok_after_install.contains("[mcp_servers.other]"));
        assert!(grok_after_install.contains("# grok user comment"));
        assert!(fs::read_to_string(&grok_rules).unwrap().contains(RULE_BLOCK_START));
        assert!(fs::read_to_string(&hermes_soul).unwrap().contains(RULE_BLOCK_START));

        let hermes_after_install = fs::read_to_string(&hermes_cfg).unwrap();
        assert!(has_yaml_map_entry(&hermes_after_install, "mcp_servers", "fastsh"));
        assert!(hermes_after_install.contains("mcp_servers: # keep header comment"));
        assert!(hermes_after_install.contains("github:\n    command: npx"));
        assert!(hermes_after_install.contains("# local fs server\n  filesystem:"));
        assert!(hermes_after_install.contains("tools:\n  fastsh:\n    enabled: true"));
        assert!(hermes_after_install.contains("model:\n  default: x"));
        assert!(!hermes_after_install.contains("old_fastsh.exe"));
        assert!(!hermes_after_install.contains("KEEP_SCOPE_CHECK"));

        // Reinstall twice is byte-for-byte idempotent on Hermes YAML
        run_install_with_opts(&homes, &exe, false, None, true, false).unwrap();
        assert_eq!(fs::read_to_string(&hermes_cfg).unwrap(), hermes_after_install);

        // Uninstall removes ONLY `fastsh` + marked rule blocks; siblings, comments, tools.fastsh, and model survive
        run_uninstall_with_paths(&homes, false).unwrap();
        let grok_after_uninstall = fs::read_to_string(&grok_cfg).unwrap();
        assert!(!grok_after_uninstall.contains("[mcp_servers.fastsh]"));
        assert!(grok_after_uninstall.contains("[mcp_servers.other]"));
        assert_eq!(fs::read_to_string(&grok_rules).unwrap(), orig_grok_rules);
        assert_eq!(fs::read_to_string(&hermes_soul).unwrap(), orig_soul);

        let hermes_after_uninstall = fs::read_to_string(&hermes_cfg).unwrap();
        assert!(!has_yaml_map_entry(&hermes_after_uninstall, "mcp_servers", "fastsh"));
        assert!(hermes_after_uninstall.contains("github:\n    command: npx"));
        assert!(hermes_after_uninstall.contains("# local fs server\n  filesystem:"));
        assert!(hermes_after_uninstall.contains("tools:\n  fastsh:\n    enabled: true"));
        assert!(hermes_after_uninstall.contains("model:\n  default: x"));

        // 3. Empty `mcp_servers: {} # keep` + trailing section -> expand -> remove restores `{}`
        let empty_map_cfg = homes.hermes_home.join("empty_map.yaml");
        let empty_src = "mcp_servers: {} # keep\n\nmodel:\n  default: x\n";
        fs::write(&empty_map_cfg, empty_src).unwrap();
        upsert_yaml_map_entry(&empty_map_cfg, "mcp_servers", "fastsh", &exe, &["mcp".into()]).unwrap();
        let empty_installed = fs::read_to_string(&empty_map_cfg).unwrap();
        assert!(empty_installed.contains("mcp_servers: # keep\n  fastsh:\n"));
        assert!(empty_installed.contains("model:\n  default: x"));
        assert!(remove_yaml_map_entry(&empty_map_cfg, "mcp_servers", "fastsh").unwrap());
        assert_eq!(fs::read_to_string(&empty_map_cfg).unwrap(), empty_src);

        // 4. 4-space child indentation matches existing siblings cleanly
        let four_space_cfg = homes.hermes_home.join("four_space.yaml");
        fs::write(&four_space_cfg, "mcp_servers:\n    github:\n        command: npx\n\nmodel:\n    default: x\n").unwrap();
        upsert_yaml_map_entry(&four_space_cfg, "mcp_servers", "fastsh", &exe, &["mcp".into()]).unwrap();
        let four_txt = fs::read_to_string(&four_space_cfg).unwrap();
        assert!(four_txt.contains("    github:\n        command: npx\n    fastsh:\n      command:"), "four_txt:\n{four_txt}");
        assert!(four_txt.contains("model:\n    default: x"));

        // 5. Non-empty inline flow mapping fails loudly without modifying or backing up file
        let flow_cfg = homes.hermes_home.join("flow.yaml");
        let flow_src = "mcp_servers: { github: { command: npx } }\n";
        fs::write(&flow_cfg, flow_src).unwrap();
        let flow_res = upsert_yaml_map_entry(&flow_cfg, "mcp_servers", "fastsh", &exe, &["mcp".into()]);
        assert!(flow_res.is_err());
        assert_eq!(fs::read_to_string(&flow_cfg).unwrap(), flow_src);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn opencode_and_muse_install_uninstall_handle_jsonc_and_schema() {
        // 1. OpenCode with existing opencode.jsonc (comments + URL string + trailing commas) + AGENTS.md
        let (base, homes) = temp_homes("opencode_muse");
        let exe = std::env::current_exe().unwrap();
        let oc_dir = homes.xdg_config.join("opencode");
        fs::create_dir_all(&oc_dir).unwrap();
        let oc_jsonc = oc_dir.join("opencode.jsonc");
        fs::write(
            &oc_jsonc,
            r#"{
  // Global OpenCode config
  "$schema": "https://opencode.ai/config.json",
  /* existing servers */
  "mcp": {
    "servers": {
      "github": {
        "type": "local",
        "command": ["npx", "-y", "@modelcontextprotocol/server-github"],
      },
    },
  },
}
"#,
        )
        .unwrap();
        let oc_rules = oc_dir.join("AGENTS.md");
        let orig_oc_rules = "# OpenCode rules\nStay concise.\n";
        fs::write(&oc_rules, orig_oc_rules).unwrap();

        // 2. Muse fresh `{}` -> adds schema_version: 1 + TypedStdio fastsh
        let muse_dir = homes.xdg_config.join("muse");
        fs::create_dir_all(&muse_dir).unwrap();
        let muse_cfg = muse_dir.join("settings.json");
        fs::write(&muse_cfg, "{}").unwrap();

        let out = run_install_with_opts(&homes, &exe, false, None, true, false).unwrap();
        assert!(out.contains("OpenCode") && out.contains("Muse"), "out: {out}");
        assert!(out.contains("AGENTS.md"), "out: {out}");
        assert!(!oc_dir.join("opencode.json").exists(), "should update existing opencode.jsonc");
        assert!(oc_dir.join("opencode.jsonc.fastsh.bak").is_file());

        let oc_raw = fs::read_to_string(&oc_jsonc).unwrap();
        assert!(
            oc_raw.contains("// Global OpenCode config"),
            "line comment must survive install:\n{oc_raw}"
        );
        assert!(
            oc_raw.contains("/* existing servers */"),
            "block comment must survive install:\n{oc_raw}"
        );
        let oc_val = parse_json_str(&oc_raw).unwrap();
        assert_eq!(oc_val["$schema"], "https://opencode.ai/config.json");
        assert_eq!(oc_val["mcp"]["servers"]["github"]["type"], "local");
        let oc_fastsh = oc_val["mcp"]["servers"]["fastsh"].as_object().unwrap();
        assert_eq!(oc_fastsh["type"], "local");
        let cmd_arr = oc_fastsh["command"].as_array().unwrap();
        assert_eq!(cmd_arr.last().unwrap(), "mcp");
        assert!(!oc_fastsh.contains_key("args"));
        assert!(!oc_fastsh.contains_key("enabled"));
        assert!(fs::read_to_string(&oc_rules).unwrap().contains(RULE_BLOCK_START));

        // OpenCode `disabled: true` is treated as unconfigured, and reinstall clears it while preserving comments
        let fastsh_pos = oc_raw.rfind("\"fastsh\"").unwrap();
        let disabled_raw = format!(
            "{}{}",
            &oc_raw[..fastsh_pos],
            oc_raw[fastsh_pos..].replacen(
                "\"type\": \"local\"",
                "\"disabled\": true,\n        \"type\": \"local\"",
                1
            )
        );
        fs::write(&oc_jsonc, &disabled_raw).unwrap();
        assert!(!json_servers_has_fastsh(
            &fs::read_to_string(&oc_jsonc).unwrap(),
            &["mcp", "servers"],
            JsonServerShape::LocalArgv
        ));
        run_install_with_opts(&homes, &exe, false, None, false, false).unwrap();
        let re_enabled_raw = fs::read_to_string(&oc_jsonc).unwrap();
        assert!(re_enabled_raw.contains("// Global OpenCode config"));
        assert!(re_enabled_raw.contains("/* existing servers */"));
        let re_enabled_oc = parse_json_str(&re_enabled_raw).unwrap();
        assert!(re_enabled_oc["mcp"]["servers"]["fastsh"].get("disabled").is_none());

        let muse_val: Value = serde_json::from_str(&fs::read_to_string(&muse_cfg).unwrap()).unwrap();
        assert_eq!(muse_val["schema_version"], 1);
        assert_eq!(muse_val["mcpServers"]["fastsh"]["type"], "stdio");
        assert_eq!(muse_val["mcpServers"]["fastsh"]["enabled"], true);

        // Existing Muse schema_version: 2 + sibling server survive install/uninstall; JSONC comments survive uninstall
        run_uninstall_with_paths(&homes, false).unwrap();
        let oc_after_raw = fs::read_to_string(&oc_jsonc).unwrap();
        assert!(
            oc_after_raw.contains("// Global OpenCode config"),
            "line comment must survive uninstall:\n{oc_after_raw}"
        );
        assert!(
            oc_after_raw.contains("/* existing servers */"),
            "block comment must survive uninstall:\n{oc_after_raw}"
        );
        let oc_after = parse_json_str(&oc_after_raw).unwrap();
        assert!(oc_after["mcp"]["servers"].get("fastsh").is_none());
        assert_eq!(oc_after["mcp"]["servers"]["github"]["type"], "local");
        assert_eq!(fs::read_to_string(&oc_rules).unwrap(), orig_oc_rules);

        let muse_v2 = r#"{"schema_version":2,"mcpServers":{"other":{"type":"stdio","command":"o.exe","args":[]}}}"#;
        fs::write(&muse_cfg, muse_v2).unwrap();
        run_install_with_opts(&homes, &exe, false, None, false, false).unwrap();
        let muse_v2_installed: Value = serde_json::from_str(&fs::read_to_string(&muse_cfg).unwrap()).unwrap();
        assert_eq!(muse_v2_installed["schema_version"], 2);
        assert!(muse_v2_installed["mcpServers"]["fastsh"].is_object());
        run_uninstall_with_paths(&homes, false).unwrap();
        let muse_v2_after: Value = serde_json::from_str(&fs::read_to_string(&muse_cfg).unwrap()).unwrap();
        assert_eq!(muse_v2_after["schema_version"], 2);
        assert!(muse_v2_after["mcpServers"].get("fastsh").is_none());
        assert!(muse_v2_after["mcpServers"].get("other").is_some());

        // 3. OpenCode with existing `opencode.json` updates in place without creating `.jsonc`
        let (base2, homes2) = temp_homes("opencode_json_only");
        let oc_dir2 = homes2.xdg_config.join("opencode");
        fs::create_dir_all(&oc_dir2).unwrap();
        let oc_json2 = oc_dir2.join("opencode.json");
        fs::write(&oc_json2, "{}").unwrap();
        run_install_with_opts(&homes2, &exe, false, None, false, false).unwrap();
        assert!(!oc_dir2.join("opencode.jsonc").exists());
        let oc2_val: Value = serde_json::from_str(&fs::read_to_string(&oc_json2).unwrap()).unwrap();
        assert_eq!(oc2_val["mcp"]["servers"]["fastsh"]["type"], "local");

        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&base2);
    }

    #[test]
    fn pi_install_uninstall_tilde_and_user_owned_guard_safety() {
        let up = Path::new("C:\\Users\\demo");
        assert_eq!(expand_tilde_env("~", up), Some(up.to_path_buf()));
        assert_eq!(
            expand_tilde_env("~/.pi/agent", up),
            Some(up.join(".pi/agent"))
        );
        assert_eq!(
            expand_tilde_env("~\\.pi\\agent", up),
            Some(up.join(".pi\\agent"))
        );
        assert_eq!(expand_tilde_env("   ", up), None);
        assert_eq!(
            expand_tilde_env("D:\\custom\\pi", up),
            Some(PathBuf::from("D:\\custom\\pi"))
        );

        // 1. Dry-run makes zero modifications
        let (dry_base, dry_homes) = temp_homes("pi_dry");
        let dry_pi = dry_homes.pi_agent_home.clone();
        fs::create_dir_all(&dry_pi).unwrap();
        let dry_cfg = dry_pi.join("mcp.json");
        let orig_dry = r#"{"mcpServers":{"other":{"command":"o.exe"}}}"#;
        fs::write(&dry_cfg, orig_dry).unwrap();
        let exe = std::env::current_exe().unwrap();
        let dry_out = run_install_with_opts(&dry_homes, &exe, true, None, true, false).unwrap();
        assert!(dry_out.contains("dry-run") && dry_out.contains("Pi "), "{dry_out}");
        assert!(dry_out.contains("fastsh-guard.ts"), "{dry_out}");
        assert_eq!(fs::read_to_string(&dry_cfg).unwrap(), orig_dry);
        assert!(!dry_pi.join("AGENTS.md").exists());
        assert!(!dry_pi.join("extensions").join("fastsh-guard.ts").exists());

        // 2. Live install preserves sibling + writes rules & managed guard; uninstall removes only fastsh artifacts
        let (base, homes) = temp_homes("pi_roundtrip");
        let pi_dir = homes.pi_agent_home.clone();
        fs::create_dir_all(&pi_dir).unwrap();
        let pi_cfg = pi_dir.join("mcp.json");
        fs::write(
            &pi_cfg,
            r#"{"mcpServers":{"magpie-artifacts":{"command":"magpie.exe","args":["mcp","artifacts"]}}}"#,
        )
        .unwrap();

        let out = run_install_with_opts(&homes, &exe, false, None, true, false).unwrap();
        assert!(out.contains("Pi "), "out: {out}");
        let val: Value = serde_json::from_str(&fs::read_to_string(&pi_cfg).unwrap()).unwrap();
        assert!(val["mcpServers"]["magpie-artifacts"].is_object());
        assert_eq!(val["mcpServers"]["fastsh"]["args"][0], "mcp");
        assert!(pi_dir.join("mcp.json.fastsh.bak").is_file());
        let rules_body = fs::read_to_string(pi_dir.join("AGENTS.md")).unwrap();
        assert!(rules_body.contains(RULE_BLOCK_START) && rules_body.contains("mcp__fastsh__run"));
        let guard = pi_dir.join("extensions").join("fastsh-guard.ts");
        assert!(is_managed_file(&guard, MANAGED_JS_MARKER));

        // Idempotent reinstall
        run_install_with_opts(&homes, &exe, false, None, true, false).unwrap();
        let again: Value = serde_json::from_str(&fs::read_to_string(&pi_cfg).unwrap()).unwrap();
        assert_eq!(again["mcpServers"]["fastsh"], val["mcpServers"]["fastsh"]);

        let uout = run_uninstall_with_paths(&homes, false).unwrap();
        assert!(uout.contains("Pi "), "uout: {uout}");
        let after: Value = serde_json::from_str(&fs::read_to_string(&pi_cfg).unwrap()).unwrap();
        assert!(after["mcpServers"].get("fastsh").is_none());
        assert!(after["mcpServers"]["magpie-artifacts"].is_object());
        assert!(!guard.exists());
        assert!(!has_marked_block(&pi_dir.join("AGENTS.md"), RULE_BLOCK_START));

        // 3. Existing user-owned extension is never overwritten on install and never deleted on uninstall
        let (user_base, user_homes) = temp_homes("pi_user_ext");
        let user_guard = user_homes.pi_agent_home.join("extensions").join("fastsh-guard.ts");
        fs::create_dir_all(user_guard.parent().unwrap()).unwrap();
        let custom_src = "export default function mine() { return 'keep'; }\n";
        fs::write(&user_guard, custom_src).unwrap();

        let udry = run_install_with_opts(&user_homes, &exe, true, None, true, false).unwrap();
        assert!(udry.contains("would skip") && udry.contains("user-owned file"), "{udry}");
        let ulive = run_install_with_opts(&user_homes, &exe, false, None, true, false).unwrap();
        assert!(ulive.contains("skipped") && ulive.contains("user-owned file"), "{ulive}");
        assert_eq!(fs::read_to_string(&user_guard).unwrap(), custom_src);
        assert!(!user_guard.with_extension("ts.fastsh.bak").exists());

        run_uninstall_with_paths(&user_homes, false).unwrap();
        assert_eq!(fs::read_to_string(&user_guard).unwrap(), custom_src);

        let _ = fs::remove_dir_all(&dry_base);
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&user_base);
    }

    #[test]
    fn gates_rules_and_hooks_on_mcp_configured_preventing_claude_deadlock_and_gemini_bootstrap() {
        let (base, homes) = temp_homes("mcp_gating");
        let exe = std::env::current_exe().unwrap();

        // 1. Machine has `~/.claude/` dir (no `~/.claude.json`) + `~/.gemini/` dir (Gemini CLI only, no Antigravity MCP config)
        let claude_dir = homes.user_profile.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        let gemini_dir = homes.user_profile.join(".gemini");
        fs::create_dir_all(&gemini_dir).unwrap();
        fs::write(gemini_dir.join("settings.json"), r#"{"theme":"Default"}"#).unwrap();

        let out = run_install_with_opts(&homes, &exe, false, None, true, false).unwrap();
        assert!(!out.contains("Enforcement Hooks:"), "should not emit hooks without MCP: {out}");
        assert!(
            !claude_dir.join("settings.json").exists(),
            "must not write Claude Code Bash hook when .claude.json is absent"
        );
        assert!(
            !claude_dir.join("rules").join("fastsh.md").exists(),
            "must not write Claude Code rules when .claude.json is absent"
        );
        assert!(
            !gemini_dir.join("config").exists(),
            "must not bootstrap phantom ~/.gemini/config/ from Gemini CLI ~/.gemini/"
        );

        // Repeat install still must not create phantom ~/.gemini/config/
        run_install_with_opts(&homes, &exe, false, None, true, false).unwrap();
        assert!(!gemini_dir.join("config").exists());

        // 2. Corrupt `.claude.json` as the sole detected target -> install returns Err and does NOT write Bash hook
        let claude_json = homes.user_profile.join(".claude.json");
        fs::write(&claude_json, "{corrupt json").unwrap();
        let err = run_install_with_opts(&homes, &exe, false, None, true, false)
            .expect_err("all detected targets failing must return Err");
        assert!(err.contains("all 1 detected target(s) failed"), "{err}");
        assert!(
            !claude_dir.join("settings.json").exists(),
            "must not write Bash hook when Claude Code MCP config failed"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn unclosed_marked_block_refuses_to_wipe_to_eof() {
        let (base, homes) = temp_homes("unclosed_block");
        let path = homes.user_profile.join("AGENTS.md");
        let orig = format!(
            "# Header\n{RULE_BLOCK_START}\n# old\nImportant user rules below unclosed marker!\n"
        );
        fs::write(&path, &orig).unwrap();

        let err_up = upsert_marked_block(
            &path,
            RULE_BLOCK_START,
            RULE_BLOCK_END,
            "# new",
            EmptyFilePolicy::DeleteFile,
        )
        .expect_err("unclosed start marker must error on upsert");
        assert!(err_up.contains("unclosed marker block"), "{err_up}");
        assert_eq!(fs::read_to_string(&path).unwrap(), orig);

        let err_rm = remove_marked_block(
            &path,
            RULE_BLOCK_START,
            RULE_BLOCK_END,
            EmptyFilePolicy::DeleteFile,
        )
        .expect_err("unclosed start marker must error on remove");
        assert!(err_rm.contains("unclosed marker block"), "{err_rm}");
        assert_eq!(fs::read_to_string(&path).unwrap(), orig);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn toml_inline_mcp_servers_table_handled_and_non_empty_rejected_cleanly() {
        let (base, homes) = temp_homes("toml_inline");
        let exe = std::env::current_exe().unwrap();

        // 1. Empty `mcp_servers = {} # keep` -> expands cleanly without duplicate key
        let empty_toml = homes.user_profile.join("empty.toml");
        fs::write(&empty_toml, "model = 'gpt-5'\nmcp_servers = {} # keep note\n").unwrap();
        upsert_codex_toml_config(&empty_toml, &exe, &["mcp".into()]).unwrap();
        let after = fs::read_to_string(&empty_toml).unwrap();
        assert!(!after.contains("mcp_servers = {}"), "{after}");
        assert!(after.contains("# keep note"), "{after}");
        assert!(after.contains("[mcp_servers.fastsh]"), "{after}");

        // 2. Non-empty inline `mcp_servers = { ... }` -> rejected cleanly without backup or edit
        let non_empty = homes.user_profile.join("non_empty.toml");
        let orig = "mcp_servers = { other = { command = 'o.exe' } }\n";
        fs::write(&non_empty, orig).unwrap();
        let err = upsert_codex_toml_config(&non_empty, &exe, &["mcp".into()])
            .expect_err("non-empty inline TOML table must be rejected");
        assert!(err.contains("non-empty inline TOML table"), "{err}");
        assert_eq!(fs::read_to_string(&non_empty).unwrap(), orig);
        assert!(!non_empty.with_extension("toml.fastsh.bak").exists());

        // 3. Non-empty inline `mcp_servers = { fastsh = { command = 'o.exe' } }` -> detected & rejected on remove
        let has_f = homes.user_profile.join("inline_fastsh.toml");
        let orig_f = "mcp_servers = { fastsh = { command = 'o.exe' } }\n";
        fs::write(&has_f, orig_f).unwrap();
        assert!(has_codex_fastsh_section(orig_f));
        assert!(remove_codex_toml_config(&has_f).is_err());
        assert_eq!(fs::read_to_string(&has_f).unwrap(), orig_f);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn dsh_user_owned_guard_is_preserved_and_atomic_write_rejects_dir() {
        let (base, homes) = temp_homes("dsh_user_guard");
        let exe = std::env::current_exe().unwrap();

        let dsh_web_dir = homes.user_profile.join(".dsh").join("profiles").join("web");
        fs::create_dir_all(&dsh_web_dir).unwrap();
        let cordis = dsh_web_dir.join("cordis.patch.yml");
        fs::write(&cordis, "[]\n").unwrap();
        let user_guard = dsh_web_dir.join("fastsh-guard.mjs");
        let custom_js = "export const name = 'my-custom-guard';\n";
        fs::write(&user_guard, custom_js).unwrap();

        let out = run_install_with_opts(&homes, &exe, false, None, true, false).unwrap();
        assert!(out.contains("skipped") && out.contains("user-owned file"), "{out}");
        assert_eq!(fs::read_to_string(&user_guard).unwrap(), custom_js);
        assert!(!fs::read_to_string(&cordis).unwrap().contains("fastsh-guard"));

        run_uninstall_with_paths(&homes, false).unwrap();
        assert_eq!(fs::read_to_string(&user_guard).unwrap(), custom_js);

        // P0-8: atomic_write_text delegates to atomic_fs and rejects directory without temp files
        let err = atomic_write_text(&dsh_web_dir, "bad").expect_err("directory must fail");
        assert!(err.contains("write error"), "{err}");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn docs_cover_every_agent_display_name() {
        let readme = include_str!("../README.md");
        let setup = include_str!("../docs/AGENT_SETUP.md");
        for agent in AGENTS {
            assert!(
                readme.contains(agent.display_name),
                "README.md missing agent display_name `{}` (id: `{}`)",
                agent.display_name,
                agent.id
            );
            assert!(
                setup.contains(agent.display_name),
                "docs/AGENT_SETUP.md missing agent display_name `{}` (id: `{}`)",
                agent.display_name,
                agent.id
            );
        }
    }

    #[test]
    fn registry_driven_detect_targets_and_presets_match_13_agents() {
        let (base, homes) = temp_homes("registry_detect");
        // Verify ZCode detect_rel_dir (.zcode dir detects even before .zcode/cli exists)
        fs::create_dir_all(homes.user_profile.join(".zcode")).unwrap();
        // Verify OpenCode preferred_alt_file_name precedence when both opencode.json and opencode.jsonc exist
        let oc_dir = homes.xdg_config.join("opencode");
        fs::create_dir_all(&oc_dir).unwrap();
        fs::write(oc_dir.join("opencode.json"), "{}").unwrap();
        fs::write(oc_dir.join("opencode.jsonc"), "{}").unwrap();

        let targets = detect_targets(&homes);
        for spec in AGENTS {
            assert!(
                targets.iter().any(|t| t.id == spec.id),
                "detect_targets missing AgentSpec `{}`",
                spec.id
            );
        }
        let zcode = targets.iter().find(|t| t.id == "zcode").unwrap();
        assert!(zcode.detected, "zcode must detect from .zcode dir via detect_rel_dir");
        assert!(zcode.config_path.ends_with("config.json"));
        let oc = targets.iter().find(|t| t.id == "opencode").unwrap();
        assert!(
            oc.config_path.ends_with("opencode.jsonc"),
            "opencode.jsonc must take precedence over opencode.json, got {}",
            oc.config_path.display()
        );
        assert_eq!(
            targets.iter().find(|t| t.id == "antigravity").unwrap().default_preset,
            Some("gemini")
        );
        assert_eq!(
            targets.iter().find(|t| t.id == "claude-code").unwrap().default_preset,
            Some("claude")
        );
        assert_eq!(
            targets.iter().find(|t| t.id == "codex").unwrap().default_preset,
            Some("chatgpt")
        );
        assert!(DSH_GUARD_JS.contains("function envFlagEnabled("));
        assert!(PI_GUARD_TS.contains("function envFlagEnabled("));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn task_based_rules_omit_aggressive_always_route_and_gate_allow_shell_on_hooks() {
        let (base, homes) = temp_homes("rules_hook_gating");
        let exe = std::env::current_exe().unwrap();

        // Setup Antigravity (hooked), Claude Code (hooked), Grok (no hook), Hermes (no hook)
        let agy_cfg_dir = homes.user_profile.join(".gemini").join("config");
        fs::create_dir_all(&agy_cfg_dir).unwrap();
        fs::write(agy_cfg_dir.join("mcp_config.json"), "{}").unwrap();
        fs::write(homes.user_profile.join(".claude.json"), "{}").unwrap();
        let grok_dir = homes.user_profile.join(".grok");
        fs::create_dir_all(&grok_dir).unwrap();
        fs::write(grok_dir.join("config.toml"), "").unwrap();
        fs::create_dir_all(&homes.hermes_home).unwrap();
        fs::write(homes.hermes_home.join("config.yaml"), "mcp_servers: {}\n").unwrap();

        // 1. With --no-hooks: rules must NOT mention `# allow-shell`
        run_install_with_opts(&homes, &exe, false, None, true, true).unwrap();
        let agy_no_hooks = fs::read_to_string(agy_cfg_dir.join("rules").join("fastsh.md")).unwrap();
        let cc_no_hooks =
            fs::read_to_string(homes.user_profile.join(".claude").join("rules").join("fastsh.md"))
                .unwrap();
        let grok_no_hooks = fs::read_to_string(grok_dir.join("AGENTS.md")).unwrap();
        let hermes_no_hooks = fs::read_to_string(homes.hermes_home.join("SOUL.md")).unwrap();
        for rule in [&agy_no_hooks, &cc_no_hooks, &grok_no_hooks, &hermes_no_hooks] {
            assert!(!rule.to_ascii_lowercase().contains("always route"), "{rule}");
            assert!(!rule.contains("# allow-shell"), "{rule}");
            assert!(rule.contains("shell parse error"), "{rule}");
            assert!(rule.contains("Subset POSIX parser"), "{rule}");
            assert!(rule.contains("Get-ChildItem"), "{rule}");
            assert!(rule.contains("omits `total` header lines"), "{rule}");
            assert!(rule.contains("unsupported flag"), "{rule}");
            assert!(!rule.contains("$(("), "{rule}");
            assert!(rule.contains("FASTSH_NO_BUILTIN"), "{rule}");
            assert!(rule.contains("compact: true"), "{rule}");
            assert!(rule.contains("max_output_bytes"), "{rule}");
        }
        assert!(agy_no_hooks.contains("trigger: always_on"));

        // 2. With hooks enabled (no_hooks = false): hooked hosts get `# allow-shell`, hookless hosts do NOT
        run_install_with_opts(&homes, &exe, false, None, true, false).unwrap();
        let agy_with_hooks = fs::read_to_string(agy_cfg_dir.join("rules").join("fastsh.md")).unwrap();
        let cc_with_hooks =
            fs::read_to_string(homes.user_profile.join(".claude").join("rules").join("fastsh.md"))
                .unwrap();
        let grok_with_hooks = fs::read_to_string(grok_dir.join("AGENTS.md")).unwrap();
        let hermes_with_hooks = fs::read_to_string(homes.hermes_home.join("SOUL.md")).unwrap();

        assert!(agy_with_hooks.contains("# allow-shell"));
        assert!(cc_with_hooks.contains("# allow-shell"));
        assert!(!grok_with_hooks.contains("# allow-shell"));
        assert!(!hermes_with_hooks.contains("# allow-shell"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_omp_agent_home_handles_profiles_and_rejects_traversal() {
        let up = Path::new(r"C:\Users\alice");
        assert_eq!(
            resolve_omp_agent_home(up, None, None),
            up.join(".omp").join("agent")
        );
        assert_eq!(
            resolve_omp_agent_home(up, None, Some("work")),
            up.join(".omp").join("profiles").join("work").join("agent")
        );
        assert_eq!(
            resolve_omp_agent_home(up, None, Some("default")),
            up.join(".omp").join("agent")
        );
        assert_eq!(
            resolve_omp_agent_home(up, Some(".custom-omp"), Some("team_1.dev")),
            up.join(".custom-omp").join("profiles").join("team_1.dev").join("agent")
        );
        // Rejects path traversal / invalid profile syntax cleanly
        assert_eq!(
            resolve_omp_agent_home(up, Some("../evil"), Some("../evil")),
            up.join(".omp").join("agent")
        );
        assert_eq!(
            resolve_omp_agent_home(up, Some(r"a\b"), Some("bad.")),
            up.join(".omp").join("agent")
        );
    }

    #[test]
    fn install_supports_oh_my_pi_alongside_pi_cleanly() {
        let (base, homes) = temp_homes("omp_pi_coexist");
        fs::create_dir_all(&homes.pi_agent_home).unwrap();
        fs::create_dir_all(&homes.omp_agent_home).unwrap();

        let pi_cfg = homes.pi_agent_home.join("mcp.json");
        let omp_cfg = homes.omp_agent_home.join("mcp.json");
        fs::write(&pi_cfg, r#"{"mcpServers":{"pi-tool":{"command":"pi-tool.exe"}}}"#).unwrap();
        fs::write(&omp_cfg, r#"{"mcpServers":{"omp-tool":{"command":"omp-tool.exe"}}}"#).unwrap();

        let exe = std::env::current_exe().unwrap();

        // Dry-run makes zero changes
        let dry_out = run_install_with_opts(&homes, &exe, true, None, true, false).unwrap();
        assert!(dry_out.contains("Oh-My-Pi"), "{dry_out}");
        assert!(dry_out.contains("Pi"), "{dry_out}");
        assert!(!homes.omp_agent_home.join("AGENTS.md").exists());
        assert!(!homes.omp_agent_home.join("extensions").join("fastsh-guard.ts").exists());

        // Live install wires both Pi and Oh-My-Pi independently
        run_install_with_opts(&homes, &exe, false, None, true, false).unwrap();

        // OMP requires the typed stdio server shape; Pi uses the plain command/args shape.
        let omp_v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(homes.omp_agent_home.join("mcp.json")).unwrap()).unwrap();
        assert_eq!(omp_v["mcpServers"]["fastsh"]["type"], "stdio");
        assert_eq!(omp_v["mcpServers"]["fastsh"]["enabled"], true);
        assert!(omp_v["mcpServers"]["omp-tool"].is_object());
        let pi_v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(homes.pi_agent_home.join("mcp.json")).unwrap()).unwrap();
        assert!(pi_v["mcpServers"]["fastsh"].get("type").is_none());
        assert!(pi_v["mcpServers"]["pi-tool"].is_object());
        assert!(pi_v["mcpServers"]["fastsh"].is_object());

        // OMP rules reference the single-underscore bridge names; Pi keeps the double-underscore ones.
        let omp_rules = fs::read_to_string(homes.omp_agent_home.join("AGENTS.md")).unwrap();
        assert!(omp_rules.contains("mcp__fastsh_run"));
        assert!(!omp_rules.contains("mcp__fastsh__run"));
        let pi_rules = fs::read_to_string(homes.pi_agent_home.join("AGENTS.md")).unwrap();
        assert!(pi_rules.contains("mcp__fastsh__run"));

        for (dir, guard_marker) in [
            (&homes.pi_agent_home, "type PiApi"),
            (&homes.omp_agent_home, "type OmpApi"),
        ] {
            assert!(has_marked_block(&dir.join("AGENTS.md"), RULE_BLOCK_START));
            let guard_txt = fs::read_to_string(dir.join("extensions").join("fastsh-guard.ts")).unwrap();
            assert!(guard_txt.contains(MANAGED_JS_MARKER));
            assert!(guard_txt.contains(guard_marker));
        }

        // Uninstall removes fastsh entries and guards while preserving sibling configs
        run_uninstall_with_paths(&homes, false).unwrap();
        for (dir, sibling_key) in [
            (&homes.pi_agent_home, "pi-tool"),
            (&homes.omp_agent_home, "omp-tool"),
        ] {
            let cfg_txt = fs::read_to_string(dir.join("mcp.json")).unwrap();
            let v: serde_json::Value = serde_json::from_str(&cfg_txt).unwrap();
            assert!(v["mcpServers"][sibling_key].is_object());
            assert!(v["mcpServers"].get("fastsh").is_none());
            assert!(!has_marked_block(&dir.join("AGENTS.md"), RULE_BLOCK_START));
            assert!(!dir.join("extensions").join("fastsh-guard.ts").exists());
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn run_hook_infallible_emits_single_line_json_and_antigravity_cmd_has_no_if_exist_hazard() {
        for (host, expected) in [
            ("antigravity", r#"{"decision":"ask"}"#),
            ("agy", r#"{"decision":"ask"}"#),
            ("claude-code", "{}"),
            ("zcode", "{}"),
            ("atomcode", r#"{"action":"allow"}"#),
            ("atom-code", r#"{"action":"allow"}"#),
        ] {
            let out = run_hook_infallible_with(host, || {
                run_hook_from_reader(host, &mut std::io::empty())
            });
            assert_eq!(out, expected, "host={host}");
            assert!(!out.contains('\n') && !out.contains('\r'), "host={host}: {out}");
            assert!(serde_json::from_str::<Value>(&out).is_ok(), "host={host}: {out}");
        }

        // Unknown/empty host fails HookHost::parse before reading stdin -> safe to call directly.
        for bad_host in ["unknown-host", ""] {
            let out = run_hook_infallible(bad_host);
            assert_eq!(out, "{}", "bad_host={bad_host}");
            assert!(!out.contains('\n') && !out.contains('\r'));
            assert!(serde_json::from_str::<Value>(&out).is_ok());
        }

        // Fallback helper + Err/panic recovery
        assert_eq!(hook_fallback_json("antigravity"), r#"{"decision":"ask"}"#);
        assert_eq!(hook_fallback_json("claude-code"), "{}");
        assert_eq!(hook_fallback_json("atom-code"), r#"{"action":"allow"}"#);
        assert_eq!(hook_fallback_json("unknown-host"), "{}");
        assert_eq!(
            run_hook_infallible_with("atomcode", || -> Result<String, String> {
                panic!("simulated hook panic")
            }),
            r#"{"action":"allow"}"#
        );

        assert_eq!(
            run_hook_infallible_with("antigravity", || Err("simulated hook error".into())),
            r#"{"decision":"ask"}"#
        );
        assert_eq!(
            run_hook_infallible_with("claude-code", || Err("simulated hook error".into())),
            "{}"
        );
        assert_eq!(
            run_hook_infallible_with("antigravity", || -> Result<String, String> {
                panic!("simulated hook panic")
            }),
            r#"{"decision":"ask"}"#
        );
        assert_eq!(
            run_hook_infallible_with("zcode", || -> Result<String, String> {
                panic!("simulated hook panic")
            }),
            "{}"
        );

        // Simplified Antigravity hook command avoids cmd.exe `if exist (...)` parenthesis hazard.
        let paren_exe = Path::new(r"C:\Users\Alice (Work)\AppData\Local\fastsh\fastsh.exe");
        let cmd = antigravity_hook_command(paren_exe);
        assert_eq!(
            cmd,
            r#""C:\Users\Alice (Work)\AppData\Local\fastsh\fastsh.exe" hook antigravity"#
        );
        assert!(!cmd.to_ascii_lowercase().contains("if exist"), "{cmd}");
        assert!(!cmd.contains("else ("), "{cmd}");
    }

    #[test]
    fn uninstall_warns_with_line_range_on_unclosed_markers_and_cleans_other_targets() {
        let (base, homes) = temp_homes("uninstall_unclosed_resilient");

        // 1. Valid Claude Code MCP target (must be cleaned cleanly despite warnings elsewhere)
        let claude_cfg = homes.user_profile.join(".claude.json");
        fs::write(
            &claude_cfg,
            r#"{"mcpServers":{"fastsh":{"command":"fastsh.exe","args":["mcp"]},"other":{"command":"other.exe"}}}"#,
        )
        .unwrap();

        // 2. Valid Antigravity MCP + legacy `if exist` hook (must still be cleanly removed!)
        let agy_dir = homes.user_profile.join(".gemini").join("config");
        fs::create_dir_all(&agy_dir).unwrap();
        let agy_mcp = agy_dir.join("mcp_config.json");
        fs::write(
            &agy_mcp,
            r#"{"mcpServers":{"fastsh":{"command":"fastsh.exe","args":["mcp"]}}}"#,
        )
        .unwrap();
        let agy_hooks = agy_dir.join("hooks.json");
        let legacy_agy_hooks = serde_json::to_string_pretty(&json!({
            "user-lint": { "PreToolUse": [] },
            "fastsh-enforce": {
                "PreToolUse": [{
                    "matcher": "run_command",
                    "hooks": [{
                        "type": "command",
                        "command": "if exist \"C:\\Users\\Alice (Work)\\fastsh.exe\" (\"C:\\Users\\Alice (Work)\\fastsh.exe\" hook antigravity) else (echo {\"decision\":\"ask\"})",
                        "timeout": 5
                    }]
                }]
            }
        }))
        .unwrap();
        fs::write(&agy_hooks, &legacy_agy_hooks).unwrap();

        // 3. Unclosed marked-block rule in Grok AGENTS.md (lines 2..=4)
        let grok_dir = homes.user_profile.join(".grok");
        fs::create_dir_all(&grok_dir).unwrap();
        let agents_md = grok_dir.join("AGENTS.md");
        let agents_orig = format!(
            "# Header\n{RULE_BLOCK_START}\n# fastsh rule\nImportant user notes below\n"
        );
        fs::write(&agents_md, &agents_orig).unwrap();

        // 4. Unclosed DSH MCP marker in web/cordis.patch.yml (lines 2..=4)
        let dsh_web = homes.user_profile.join(".dsh").join("profiles").join("web");
        fs::create_dir_all(&dsh_web).unwrap();
        let web_cordis = dsh_web.join("cordis.patch.yml");
        let web_cordis_orig = format!(
            "# User DSH web config\n{DSH_MCP_START}\n- insert:\n    - id: mcp-fastsh\n"
        );
        fs::write(&web_cordis, &web_cordis_orig).unwrap();

        // 5. Unclosed DSH guard hook marker in tui/cordis.patch.yml (lines 3..=6) + managed guard file
        let dsh_tui = homes.user_profile.join(".dsh").join("profiles").join("tui");
        fs::create_dir_all(&dsh_tui).unwrap();
        let tui_cordis = dsh_tui.join("cordis.patch.yml");
        let tui_cordis_orig = format!(
            "# User DSH tui config\n- id: user-plugin\n{DSH_HOOK_START}\n- insert:\n    - id: fastsh-guard\n      name: './fastsh-guard.mjs'\n"
        );
        fs::write(&tui_cordis, &tui_cordis_orig).unwrap();
        let tui_guard = dsh_tui.join("fastsh-guard.mjs");
        fs::write(&tui_guard, DSH_GUARD_JS).unwrap();

        // Dry-run must surface identical warnings with 1-based line ranges instead of `✔ would remove`
        let dry_out = run_uninstall_with_paths(&homes, true).unwrap();
        assert!(dry_out.contains("Warnings:"), "{dry_out}");
        assert!(dry_out.contains("⚠"), "{dry_out}");
        assert!(dry_out.contains("at line 2"), "{dry_out}");
        assert!(dry_out.contains("lines 2..=4"), "{dry_out}");
        assert!(dry_out.contains("at line 3"), "{dry_out}");
        assert!(dry_out.contains("lines 3..=6"), "{dry_out}");
        assert!(dry_out.contains("cordis.patch.yml"), "{dry_out}");
        assert!(
            dry_out.contains("fastsh-guard.mjs was preserved to avoid breaking DSH's YAML import"),
            "{dry_out}"
        );
        assert!(
            !dry_out.contains(&format!(
                "would remove fastsh rules from {}",
                agents_md.display()
            )),
            "dry-run must not falsely claim it would remove unclosed rule block:\n{dry_out}"
        );
        assert!(
            !dry_out.contains(&format!(
                "would remove fastsh from {}",
                web_cordis.display()
            )),
            "dry-run must not falsely claim it would remove unclosed DSH MCP block:\n{dry_out}"
        );
        assert!(
            !dry_out.contains(&format!(
                "would remove fastsh guard from {}",
                tui_cordis.display()
            )),
            "dry-run must not falsely claim it would remove unclosed DSH hook block:\n{dry_out}"
        );
        // Dry-run modifies zero files
        assert_eq!(fs::read_to_string(&agents_md).unwrap(), agents_orig);
        assert_eq!(fs::read_to_string(&web_cordis).unwrap(), web_cordis_orig);
        assert_eq!(fs::read_to_string(&tui_cordis).unwrap(), tui_cordis_orig);
        assert!(tui_guard.is_file());

        // Live uninstall warns on all 3 unclosed files, preserves them + fastsh-guard.mjs,
        // and still cleans Claude Code MCP, Antigravity MCP, and legacy `if exist` Antigravity hook!
        let live_out = run_uninstall_with_paths(&homes, false).unwrap();
        assert!(live_out.contains("Warnings:"), "{live_out}");
        assert!(live_out.contains("⚠"), "{live_out}");
        assert!(live_out.contains("lines 2..=4"), "{live_out}");
        assert!(live_out.contains("lines 3..=6"), "{live_out}");
        assert!(
            live_out.contains("fastsh-guard.mjs was preserved to avoid breaking DSH's YAML import"),
            "{live_out}"
        );

        // Unclosed files + DSH guard file remain untouched
        assert_eq!(fs::read_to_string(&agents_md).unwrap(), agents_orig);
        assert_eq!(fs::read_to_string(&web_cordis).unwrap(), web_cordis_orig);
        assert_eq!(fs::read_to_string(&tui_cordis).unwrap(), tui_cordis_orig);
        assert_eq!(fs::read_to_string(&tui_guard).unwrap(), DSH_GUARD_JS);

        // Valid sibling targets & legacy Antigravity `if exist` hook were cleanly removed
        let claude_after: Value =
            serde_json::from_str(&fs::read_to_string(&claude_cfg).unwrap()).unwrap();
        assert!(claude_after["mcpServers"].get("fastsh").is_none());
        assert!(claude_after["mcpServers"].get("other").is_some());

        let agy_mcp_after: Value =
            serde_json::from_str(&fs::read_to_string(&agy_mcp).unwrap()).unwrap();
        assert!(agy_mcp_after["mcpServers"].get("fastsh").is_none());

        let agy_hooks_after: Value =
            serde_json::from_str(&fs::read_to_string(&agy_hooks).unwrap()).unwrap();
        assert!(agy_hooks_after.get("user-lint").is_some());
        assert!(agy_hooks_after.get("fastsh-enforce").is_none());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_codex_home_expands_tilde_and_falls_back_to_dot_codex() {
        let up = Path::new(r"C:\Users\tester");
        assert_eq!(resolve_codex_home(up, None), up.join(".codex"));
        assert_eq!(resolve_codex_home(up, Some("")), up.join(".codex"));
        assert_eq!(resolve_codex_home(up, Some("   ")), up.join(".codex"));
        assert_eq!(resolve_codex_home(up, Some("~")), up);
        assert_eq!(
            resolve_codex_home(up, Some("~/custom-codex")),
            up.join("custom-codex")
        );
        assert_eq!(
            resolve_codex_home(up, Some(r"~\custom-codex")),
            up.join("custom-codex")
        );
        assert_eq!(
            resolve_codex_home(up, Some(r"D:\codex-home")),
            PathBuf::from(r"D:\codex-home")
        );
    }

    #[test]
    fn resolve_claude_dirs_uses_claude_config_dir_or_defaults() {
        let up = Path::new(r"C:\Users\tester");
        let default = (up.to_path_buf(), up.join(".claude"));
        assert_eq!(resolve_claude_dirs(up, None), default);
        assert_eq!(resolve_claude_dirs(up, Some("")), default);
        assert_eq!(resolve_claude_dirs(up, Some("   ")), default);
        assert_eq!(resolve_claude_dirs(up, Some("~")), (up.to_path_buf(), up.to_path_buf()));
        assert_eq!(
            resolve_claude_dirs(up, Some("~/claude-alt")),
            (up.join("claude-alt"), up.join("claude-alt"))
        );
        assert_eq!(
            resolve_claude_dirs(up, Some(r"~\claude-alt")),
            (up.join("claude-alt"), up.join("claude-alt"))
        );
        assert_eq!(
            resolve_claude_dirs(up, Some(r"E:\claude-cfg")),
            (PathBuf::from(r"E:\claude-cfg"), PathBuf::from(r"E:\claude-cfg"))
        );
    }

    #[test]
    fn claude_config_dir_install_hook_and_uninstall_stay_isolated_from_default_dir() {
        let (base, mut homes) = temp_homes("claude_config_dir");
        let custom = base.join("custom_claude");
        fs::create_dir_all(&custom).unwrap();
        homes.claude_json_dir = custom.clone();
        homes.claude_config_dir = custom.clone();

        // Pre-populate a default `.claude.json` with fastsh already configured to prove
        // CLAUDE_CONFIG_DIR neither modifies it nor lets the hook treat default config as active.
        let default_json = homes.user_profile.join(".claude.json");
        let default_orig = r#"{"numStartups":1,"mcpServers":{"fastsh":{"command":"fastsh.exe","args":["mcp"]}}}"#;
        fs::write(&default_json, default_orig).unwrap();

        let claude_json = custom.join(".claude.json");
        fs::write(&claude_json, r#"{"numStartups":7}"#).unwrap();

        // Before install, custom dir lacks fastsh MCP so hook must fail open despite default dir having it.
        let bash_payload = r#"{"tool_name":"Bash","tool_input":{"command":"rg foo src"}}"#;
        assert_eq!(
            evaluate_pre_tool_use_hook_with_homes(HookHost::ClaudeCode, bash_payload, Some(&homes)),
            "{}"
        );

        let exe = std::env::current_exe().unwrap();
        let out = run_install_with_opts(&homes, &exe, false, None, true, false).unwrap();
        assert!(out.contains("Claude Code"), "{out}");

        let cj: Value =
            serde_json::from_str(strip_bom(&fs::read_to_string(&claude_json).unwrap())).unwrap();
        assert_eq!(cj["numStartups"], 7);
        assert!(cj["mcpServers"]["fastsh"].is_object());

        let rule = custom.join("rules").join("fastsh.md");
        let settings = custom.join("settings.json");
        assert!(rule.is_file());
        assert!(fs::read_to_string(&settings).unwrap().contains("hook claude-code"));

        // Default locations stay completely untouched.
        assert_eq!(fs::read_to_string(&default_json).unwrap(), default_orig);
        assert!(!homes.user_profile.join(".claude").exists());

        // Hook enforces once fastsh MCP is configured in CLAUDE_CONFIG_DIR.
        let decision =
            evaluate_pre_tool_use_hook_with_homes(HookHost::ClaudeCode, bash_payload, Some(&homes));
        assert!(decision.contains("\"deny\""), "expected deny, got: {decision}");

        // Uninstall cleans only the custom dir and leaves the default `.claude.json` untouched.
        let uout = run_uninstall_with_paths(&homes, false).unwrap();
        assert!(uout.contains("removed"), "{uout}");
        assert!(!rule.exists());
        assert!(!fs::read_to_string(&settings).unwrap().contains("hook claude-code"));
        let cj_after: Value =
            serde_json::from_str(strip_bom(&fs::read_to_string(&claude_json).unwrap())).unwrap();
        assert!(cj_after["mcpServers"].get("fastsh").is_none());
        assert_eq!(fs::read_to_string(&default_json).unwrap(), default_orig);
        assert_eq!(
            evaluate_pre_tool_use_hook_with_homes(HookHost::ClaudeCode, bash_payload, Some(&homes)),
            "{}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn codex_install_with_rules_writes_agents_md_and_tips_without_rules() {
        let (base, mut homes) = temp_homes("codex_rules");
        let custom_codex = base.join("custom_codex_home");
        fs::create_dir_all(&custom_codex).unwrap();
        homes.codex_home = custom_codex.clone();

        let cfg_path = custom_codex.join("config.toml");
        let agents_md = custom_codex.join("AGENTS.md");
        fs::write(&cfg_path, "model = \"o3\"\n").unwrap();
        fs::write(&agents_md, "# Existing Codex Rules\nKeep diffs focused.\n").unwrap();

        let exe = std::env::current_exe().unwrap();

        // Install without --with-rules writes config.toml and emits guidance toward --with-rules
        let no_rules_out = run_install_with_opts(&homes, &exe, false, None, false, false).unwrap();
        assert!(no_rules_out.contains("Codex CLI"), "{no_rules_out}");
        assert!(
            no_rules_out.contains("--with-rules"),
            "expected --with-rules tip in output:\n{no_rules_out}"
        );
        assert!(!has_marked_block(&agents_md, RULE_BLOCK_START));
        let cfg_txt = fs::read_to_string(&cfg_path).unwrap();
        assert!(cfg_txt.contains("[mcp_servers.fastsh]"));

        // Dry-run --with-rules previews AGENTS.md without mutating it
        let dry_rules_out = run_install_with_opts(&homes, &exe, true, None, true, false).unwrap();
        assert!(dry_rules_out.contains("AGENTS.md"), "{dry_rules_out}");
        assert!(!has_marked_block(&agents_md, RULE_BLOCK_START));

        // Live --with-rules writes marked fastsh block while preserving user rules, with no hook note
        let rules_out = run_install_with_opts(&homes, &exe, false, None, true, false).unwrap();
        assert!(rules_out.contains("AGENTS.md"), "{rules_out}");
        let agents_txt = fs::read_to_string(&agents_md).unwrap();
        assert!(agents_txt.starts_with("# Existing Codex Rules\nKeep diffs focused."));
        assert!(has_marked_block(&agents_md, RULE_BLOCK_START));
        assert!(agents_txt.contains("Use `fastsh` MCP (`run`, `run_batch`, `session`)"));
        assert!(!agents_txt.contains("# allow-shell"));

        // Re-running --with-rules is idempotent (only one marked block)
        run_install_with_opts(&homes, &exe, false, None, true, false).unwrap();
        let agents_again = fs::read_to_string(&agents_md).unwrap();
        assert_eq!(agents_again.matches(RULE_BLOCK_START).count(), 1);
        assert_eq!(agents_again.matches(RULE_BLOCK_END).count(), 1);

        // Uninstall strips ONLY the marked fastsh block and [mcp_servers.fastsh]
        run_uninstall_with_paths(&homes, false).unwrap();
        let agents_after = fs::read_to_string(&agents_md).unwrap();
        assert!(agents_after.contains("# Existing Codex Rules"));
        assert!(agents_after.contains("Keep diffs focused."));
        assert!(!has_marked_block(&agents_md, RULE_BLOCK_START));
        let cfg_after = fs::read_to_string(&cfg_path).unwrap();
        assert!(cfg_after.contains("model = \"o3\""));
        assert!(!cfg_after.contains("[mcp_servers.fastsh]"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn install_only_filters_agents_rules_and_hooks() {
        let (base, homes) = temp_homes("install_only");
        let exe = std::env::current_exe().unwrap();

        fs::create_dir_all(homes.user_profile.join(".gemini").join("config")).unwrap();
        fs::write(homes.user_profile.join(".claude.json"), "{}").unwrap();

        let only = vec!["claude-code".to_string()];
        let out = run_install_filtered(&homes, &exe, false, None, true, false, Some(&only)).unwrap();
        assert!(out.contains("skipped (not in --only)"), "{out}");
        assert!(homes.user_profile.join(".claude").join("rules").join("fastsh.md").is_file());
        assert!(!homes.user_profile.join(".gemini").join("config").join("mcp_config.json").exists());
        assert!(!homes.user_profile.join(".gemini").join("config").join("rules").join("fastsh.md").exists());
        assert!(!homes.user_profile.join(".gemini").join("config").join("hooks.json").exists());

        let bad = vec!["nonexistent-agent".to_string()];
        let err = run_install_filtered(&homes, &exe, true, None, false, true, Some(&bad)).unwrap_err();
        assert!(err.contains("unknown agent 'nonexistent-agent'"), "{err}");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn install_writes_physical_exe_path_when_appdata_is_virtualized() {
        let (base, homes) = temp_homes("msix_install");
        let oc_dir = homes.xdg_config.join("opencode");
        fs::create_dir_all(&oc_dir).unwrap();
        let virt_exe = homes.local_appdata.join("fastsh").join("fastsh.exe");
        let phys_exe = homes
            .local_appdata
            .join("Packages")
            .join("Claude_pzs8sxrjxfjjc")
            .join("LocalCache")
            .join("Local")
            .join("fastsh")
            .join("fastsh.exe");
        fs::create_dir_all(phys_exe.parent().unwrap()).unwrap();
        fs::create_dir_all(virt_exe.parent().unwrap()).unwrap();
        fs::write(&phys_exe, b"MZ").unwrap();
        fs::hard_link(&phys_exe, &virt_exe).unwrap();

        let only = vec!["opencode".to_string()];
        let out = run_install_filtered(&homes, &virt_exe, false, None, false, true, Some(&only)).unwrap();
        assert!(out.contains("is virtualized; agents will use"), "{out}");

        let cfg: Value = parse_json_str(&fs::read_to_string(oc_dir.join("opencode.json")).unwrap()).unwrap();
        assert_eq!(
            cfg["mcp"]["servers"]["fastsh"]["command"][0],
            phys_exe.to_string_lossy().as_ref()
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn devin_install_only_writes_shared_user_mcp_config_and_uninstall_keeps_siblings() {
        let (base, homes) = temp_homes("devin");
        let exe = std::env::current_exe().unwrap();
        #[cfg(windows)]
        let devin_dir = homes.appdata.join("devin");
        #[cfg(not(windows))]
        let devin_dir = homes.xdg_config.join("devin");
        fs::create_dir_all(&devin_dir).unwrap();
        let devin_cfg = devin_dir.join("mcp_config.json");
        fs::write(
            &devin_cfg,
            r#"{"mcpServers":{"rea":{"command":"node.exe","args":["rea.mjs","mcp"],"env":{"K":"V"}}}}"#,
        )
        .unwrap();

        let only = ["devin".to_string()];
        let out = run_install_filtered(&homes, &exe, false, None, false, false, Some(&only)).unwrap();
        assert!(out.contains("Devin") && out.contains("mcp_config.json"), "out: {out}");
        let val: Value = serde_json::from_str(&fs::read_to_string(&devin_cfg).unwrap()).unwrap();
        let fastsh = val["mcpServers"]["fastsh"].as_object().unwrap();
        assert!(fastsh["command"].as_str().unwrap().ends_with("fastsh.exe"));
        assert_eq!(fastsh["args"], json!(["mcp"]));
        assert!(!fastsh.contains_key("type"));
        assert_eq!(val["mcpServers"]["rea"]["env"]["K"], "V");
        assert!(detect_targets(&homes)
            .iter()
            .any(|t| t.id == "devin" && t.detected && is_target_configured(t)));

        run_uninstall_with_paths(&homes, false).unwrap();
        let after: Value = serde_json::from_str(&fs::read_to_string(&devin_cfg).unwrap()).unwrap();
        assert!(after["mcpServers"].get("fastsh").is_none());
        assert_eq!(after["mcpServers"]["rea"]["command"], "node.exe");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn dsh_discovers_desktop_and_custom_profiles_honors_pinned_profile_and_rejects_traversal() {
        let (base, mut homes) = temp_homes("dsh_desktop_profiles");
        let dsh_profiles = homes.user_profile.join(".dsh").join("profiles");
        let web_dir = dsh_profiles.join("web");
        let desktop_dir = dsh_profiles.join("desktop");
        let custom_dir = dsh_profiles.join("work");
        fs::create_dir_all(&web_dir).unwrap();
        fs::create_dir_all(&desktop_dir).unwrap();
        fs::create_dir_all(&custom_dir).unwrap();

        let web_cfg = web_dir.join("cordis.patch.yml");
        let desktop_cfg = desktop_dir.join("cordis.patch.yml");
        let custom_cfg = custom_dir.join("cordis.patch.yml");
        fs::write(&web_cfg, "[]\n").unwrap();
        fs::write(&desktop_cfg, "[]\n").unwrap();
        fs::write(&custom_cfg, "[]\n").unwrap();

        let exe = std::env::current_exe().unwrap();

        // 1. Dynamic discovery finds web, desktop, and custom profiles + installs hooks for all.
        let only_dsh = ["dsh".to_string()];
        let out = run_install_filtered(&homes, &exe, false, None, true, false, Some(&only_dsh))
            .unwrap();
        assert!(out.contains("DSH Desktop"), "out: {out}");
        assert!(out.contains("DSH (work)"), "out: {out}");
        assert!(dsh_cordis_has_fastsh(&fs::read_to_string(&desktop_cfg).unwrap()));
        assert!(dsh_cordis_has_fastsh(&fs::read_to_string(&web_cfg).unwrap()));
        assert!(dsh_cordis_has_fastsh(&fs::read_to_string(&custom_cfg).unwrap()));
        assert!(dsh_guard_path(&desktop_cfg).is_file());
        assert!(dsh_guard_path(&custom_cfg).is_file());

        // 2. Uninstall removes fastsh from ALL discovered profiles even when dsh_profile is pinned.
        homes.dsh_profile = Some("desktop".to_string());
        run_uninstall_with_paths(&homes, false).unwrap();
        assert!(!dsh_cordis_has_fastsh(&fs::read_to_string(&desktop_cfg).unwrap()));
        assert!(!dsh_cordis_has_fastsh(&fs::read_to_string(&web_cfg).unwrap()));
        assert!(!dsh_cordis_has_fastsh(&fs::read_to_string(&custom_cfg).unwrap()));
        assert!(!dsh_guard_path(&desktop_cfg).exists());
        assert!(!dsh_guard_path(&custom_cfg).exists());

        // 3. Pinned profile (`DSH_PROFILE` / `--profile`) narrows install exclusively to `desktop`.
        let pinned_out = run_install_filtered(&homes, &exe, false, None, false, true, Some(&only_dsh))
            .unwrap();
        assert!(pinned_out.contains("DSH Desktop"), "out: {pinned_out}");
        assert!(dsh_cordis_has_fastsh(&fs::read_to_string(&desktop_cfg).unwrap()));
        assert!(!dsh_cordis_has_fastsh(&fs::read_to_string(&web_cfg).unwrap()));
        assert!(!dsh_cordis_has_fastsh(&fs::read_to_string(&custom_cfg).unwrap()));

        // 4. Traversal and illegal profile names are rejected.
        assert_eq!(validate_dsh_profile_name("../evil"), None);
        assert_eq!(validate_dsh_profile_name("a/b"), None);
        assert_eq!(validate_dsh_profile_name("a\\b"), None);
        assert_eq!(validate_dsh_profile_name(""), None);
        assert_eq!(validate_dsh_profile_name("desktop"), Some("desktop".to_string()));
        assert!(
            run_install_opts(true, None, false, true, None, Some("../evil"), false, None).is_err()
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn antigravity_rule_and_hook_support_subagents_and_fastsh_cli_fallback() {
        let agy_rule = render_rule_content(true, RuleNaming::Antigravity, true);
        assert!(agy_rule.starts_with("---\ntrigger: always_on\n"), "{agy_rule}");
        // Eager names AND the call_mcp_tool fallback: hosts that ignore `eager` keep working.
        for name in ["mcp_fastsh_run", "mcp_fastsh_run_batch", "mcp_fastsh_session"] {
            assert!(agy_rule.contains(name), "{name}: {agy_rule}");
        }
        assert!(agy_rule.contains("call_mcp_tool"), "{agy_rule}");
        assert!(agy_rule.contains("ServerName: \"fastsh\""), "{agy_rule}");
        assert!(agy_rule.contains("ToolName: \"run\""), "{agy_rule}");
        assert!(agy_rule.contains("EnableMCPTools: true"), "{agy_rule}");
        assert!(agy_rule.contains("fastsh run"), "{agy_rule}");
        assert!(agy_rule.contains("fastsh batch"), "{agy_rule}");
        assert!(agy_rule.contains("--stdin"), "{agy_rule}");
        assert!(agy_rule.contains("/fastsh"), "{agy_rule}");
        assert!(agy_rule.contains("# allow-shell"), "{agy_rule}");
        assert!(agy_rule.contains("executable path in the fastsh MCP configuration"), "{agy_rule}");
        assert!(!agy_rule.contains("LOCALAPPDATA"), "{agy_rule}");
        assert!(agy_rule.len() < 2000, "always_on rule must stay lean (len={})", agy_rule.len());

        let agy_rule_no_hooks = render_rule_content(false, RuleNaming::Antigravity, false);
        assert!(!agy_rule_no_hooks.contains("trigger: always_on"), "{agy_rule_no_hooks}");
        assert!(!agy_rule_no_hooks.contains("# allow-shell"), "{agy_rule_no_hooks}");
        assert!(agy_rule_no_hooks.contains("call_mcp_tool"), "{agy_rule_no_hooks}");

        let agy_skill = render_skill_content(RuleNaming::Antigravity, true);
        assert!(agy_skill.starts_with("---\nname: fastsh\ndescription:"), "{agy_skill}");
        for needle in [
            "mcp_fastsh_run",
            "mcp_fastsh_run_batch",
            "mcp_fastsh_session",
            "call_mcp_tool",
            "mcp_fastsh_run_batch",
            "ToolName: \"run\" | \"run_batch\" | \"session\"",
            "EnableMCPTools: true",
            "jobs:",
            "$OUT_a",
            "outline",
            "slice",
            "rg --counts",
            "fetch <url>",
            "--query",
            "compact: true",
            "max_output_bytes",
            "# allow-shell",
            "executable path in the fastsh MCP configuration",
        ] {
            assert!(agy_skill.contains(needle), "{needle}: {agy_skill}");
        }
        assert!(!agy_skill.contains("LOCALAPPDATA"), "{agy_skill}");
        let agy_skill_no_hooks = render_skill_content(RuleNaming::Antigravity, false);
        assert!(!agy_skill_no_hooks.contains("# allow-shell"), "{agy_skill_no_hooks}");
        let cc_skill = render_skill_content(RuleNaming::DoubleUnderscore, false);
        assert!(cc_skill.contains("mcp__fastsh__run_batch"), "{cc_skill}");
        assert!(!cc_skill.contains("call_mcp_tool"), "{cc_skill}");

        let claude_rule = render_rule_content(false, RuleNaming::DoubleUnderscore, true);
        assert!(!claude_rule.contains("EnableMCPTools"), "{claude_rule}");
        assert!(claude_rule.contains("mcp__fastsh__run"), "{claude_rule}");

        let omp_rule = render_rule_content(false, RuleNaming::Omp, true);
        assert!(omp_rule.contains("mcp__fastsh_run"), "{omp_rule}");
        assert!(omp_rule.contains("mcp__fastsh_run_batch"), "{omp_rule}");
        assert!(omp_rule.contains("mcp__fastsh_session"), "{omp_rule}");
        assert!(!omp_rule.contains("mcp__fastsh__"), "{omp_rule}");
        assert!(omp_rule.contains("built-in `bash` tool"), "{omp_rule}");

        let deny = deny_json(HookHost::Antigravity);
        assert!(deny.contains("call_mcp_tool"), "{deny}");
        assert!(deny.contains("mcp_fastsh_run_batch"), "{deny}");
        assert!(deny.contains("fastsh run"), "{deny}");
        assert!(deny.contains("fastsh batch"), "{deny}");
        assert!(deny.contains("--stdin"), "{deny}");
        assert!(deny.contains("executable path in the fastsh MCP configuration"), "{deny}");
        assert!(!deny.contains("LOCALAPPDATA"), "{deny}");

        assert!(should_allow_native_shell_for_host(
            HookHost::Antigravity,
            "fastsh run \"rg foo src\"",
            false
        ));
        assert!(should_allow_native_shell_for_host(
            HookHost::Antigravity,
            "& fastsh run \"echo ok\"",
            false
        ));
        assert!(should_allow_native_shell_for_host(
            HookHost::Antigravity,
            "\"fastsh\" doctor",
            false
        ));
        assert!(should_allow_native_shell_for_host(
            HookHost::Antigravity,
            "& \"$env:LOCALAPPDATA\\fastsh\\fastsh.exe\" run \"echo ok\"",
            false
        ));
        assert!(!should_allow_native_shell_for_host(
            HookHost::Antigravity,
            "echo fastsh",
            false
        ));
        assert!(!should_allow_native_shell_for_host(
            HookHost::Antigravity,
            "Get-ChildItem",
            false
        ));
    }

    #[test]
    fn hook_allows_clean_ps_literal_pipes_blocks_smuggling_and_hooks_claude_powershell() {
        let allowed = [
            r#"'["echo a","echo b"]' | fastsh batch --stdin"#,
            r#"'[{"cmd":"echo ''hi''"},{"cmd":"echo $HOME","timeout_ms":5000}]' | fastsh batch --stdin --max-concurrency 4 --timeout-ms 15000"#,
            "'[\n  \"echo a\",\n  \"echo b\"\n]' | & fastsh batch --stdin",
            r#"'["echo a"]'|fastsh batch --stdin"#,
            r#"'["echo a"]' | "fastsh" batch --stdin --cwd "C:\Users\Alice (Work)\repo""#,
            r#"'["echo a"]' | 'fastsh' batch --stdin --cwd 'C:\Users\Alice (Work)\repo'"#,
            r#"'["echo a"]' | FASTSH batch --stdin"#,
            "@'\n[{\"cmd\":\"echo hi | wc -l; echo $(ok)\"},{\"cmd\":\"echo $HOME\",\"timeout_ms\":5000}]\n'@ | fastsh batch --stdin --max-concurrency 4",
            "@'\r\n[\"echo a\"]\r\n'@ | fastsh batch --stdin",
            "@'   \t\r\n[\"echo a\"]\r\n'@ | & \"fastsh\" batch --stdin --cwd \"C:\\Users\\Alice (Work)\\repo\"",
            "@'\n  '@\n[\"echo a\"]\n'@ | fastsh batch --stdin",
            "@'\n'@ | fastsh batch --stdin",
            "fastsh batch --stdin <<'EOF'\n[\"echo a\"]\nEOF",
        ];
        for cmd in allowed {
            assert!(
                should_allow_native_shell_for_host(HookHost::Antigravity, cmd, false),
                "expected ALLOW for: {cmd:?}"
            );
        }

        let denied = [
            r#""$(calc)" | fastsh batch --stdin"#,
            "@\"\n$(calc)\n\"@ | fastsh batch --stdin",
            r#"echo '["echo a"]' | fastsh batch --stdin"#,
            r#"Get-Content jobs.json | fastsh batch --stdin"#,
            r#"(calc) | fastsh batch --stdin"#,
            r#"calc; '["echo a"]' | fastsh batch --stdin"#,
            r#"'["a"]' + $(calc) | fastsh batch --stdin"#,
            // Unicode smart quotes (\u{2018}..\u{201F})
            "'foo\u{2018} ; calc ; ' | fastsh batch --stdin",
            "'foo\u{2019} ; calc ; ' | fastsh batch --stdin",
            "'foo\u{201A} ; calc ; ' | fastsh batch --stdin",
            "'foo\u{201B} ; calc ; ' | fastsh batch --stdin",
            "\u{2018}foo\u{2019} | fastsh batch --stdin",
            "@'\nfoo\n\u{2019}@ ; calc\n'@ | fastsh batch --stdin",
            "'[\"a\"]' | fastsh batch --cwd \u{201C}$(calc)\u{201D} --stdin",
            "'[\"a\"]' | fastsh batch --cwd \u{201E}$(calc)\u{201D} --stdin",
            // PowerShell 5.1 Unicode dashes (\u{2013}..\u{2015}) masquerading as `--%` stop-parsing
            "'[\"a\"]' | fastsh batch \u{2013}\u{2013}% '| whoami #'",
            "'[\"a\"]' | fastsh batch \u{2014}% '| whoami #'",
            "'[\"a\"]' | fastsh batch -\u{2015}% '| whoami #'",
            "fastsh batch \u{2013}\u{2013}% '| whoami #'",
            // Direct `fastsh` command chaining / heredoc smuggling
            "fastsh doctor; whoami",
            "fastsh run \"ok\" && whoami",
            "fastsh run \"$(calc)\"",
            "fastsh batch --stdin <<'EOF'; whoami\n[\"a\"]\nEOF",
            "fastsh batch --stdin <<'EOF'\n[\"a\"]\nEOF\nwhoami",
            "fastsh batch --stdin <<EOF\n$(calc)\nEOF",
            // Here-string terminator smuggling & invalid headers
            "@'\nfoo\r'@ ; calc ; @'\n'@ | fastsh batch --stdin",
            "@'\n'@ ; calc\n'@ | fastsh batch --stdin",
            "@'x\n[\"a\"]\n'@ | fastsh batch --stdin",
            "@'\r[\"a\"]\r'@ | fastsh batch --stdin",
            "@'\n[\"a\"]\n'@ + $(calc) | fastsh batch --stdin",
            "@'\n[\"a\"]\n'@; calc | fastsh batch --stdin",
            "@'\n[\"a\"]\n'@\n| fastsh batch --stdin",
            r#"'["a"]' || fastsh batch --stdin"#,
            r#"'["a"]'; fastsh batch --stdin"#,
            r#"'["a"] | fastsh batch --stdin"#,
            "@'\n[\"a\"] | fastsh batch --stdin",
            r#"'["a"]' | fastsh batch --% '| whoami #'"#,
            r#"'["a"]' | fastsh --% ' | whoami #'"#,
            "'[\"a\"]' | fastsh batch\u{00A0}--%\u{00A0}' | whoami #'",
            r#"'["a"]' | fastsh batch --stdin; whoami"#,
            r#"'["a"]' | fastsh batch --stdin | Out-Null"#,
            r#"'["a"]' | fastsh batch --stdin & whoami"#,
            r#"'["a"]' | fastsh batch --stdin && whoami"#,
            r#"'["a"]' | fastsh batch --stdin > out.txt"#,
            r#"'["a"]' | fastsh batch --stdin 2>&1"#,
            r#"'["a"]' | fastsh batch --stdin < in.txt"#,
            "'[\"a\"]' | fastsh batch --stdin\nwhoami",
            "'[\"a\"]' | fastsh batch --stdin\r\nwhoami",
            r#"'["a"]' | fastsh batch --stdin (whoami)"#,
            r#"'["a"]' | fastsh batch --stdin $(whoami)"#,
            r#"'["a"]' | fastsh batch --stdin { whoami }"#,
            "'[\"a\"]' | fastsh batch --stdin `whoami`",
            "'[\"a\"]' | fastsh batch --stdin `\n; whoami",
            r#"'["a"]' | fastsh batch --cwd $env:TEMP --stdin"#,
            r#"'["a"]' | fastsh batch --cwd "$(whoami)" --stdin"#,
            "'[\"a\"]' | fastsh batch --cwd \"a`b\" --stdin",
            r#"'["a"]' | fastsh batch --cwd "C:\repo\" ; whoami ; "" --stdin"#,
            r#"'["a"]' | fastsh batch --cwd "a\"" ; whoami ; "a\"" --stdin"#,
            r#"'["a"]' | fastsh batch --cwd "unclosed --stdin"#,
            r#"'["a"]' | fastsh batch --cwd 'unclosed --stdin"#,
            r#"'["a"]' | && fastsh batch --stdin"#,
            r#"'["a"]' | & & fastsh batch --stdin"#,
            r#"'["a"]' | . fastsh batch --stdin"#,
            r#"'["a"]' | fastsh-evil batch --stdin"#,
            r#"'["a"]' | fastsh"#,
            r#"'["a"]' | powershell -Command whoami"#,
        ];
        for cmd in denied {
            assert!(
                !should_allow_native_shell_for_host(HookHost::Antigravity, cmd, false),
                "expected DENY for: {cmd:?}"
            );
        }

        // `antigravity_` bypass token is scoped strictly to Antigravity, not Claude Code or ZCode.
        assert!(should_allow_native_shell_for_host(
            HookHost::Antigravity,
            "echo $env:ANTIGRAVITY_TOKEN",
            false
        ));
        for host in [HookHost::ClaudeCode, HookHost::Zcode] {
            assert!(!should_allow_native_shell_for_host(
                host,
                "echo antigravity_ && whoami",
                false
            ));
        }

        // Bash hosts reject PowerShell literal pipes and allow clean Bash heredocs.
        let bash_denied = [
            "@'\n'; id; '\n'@ | fastsh batch --stdin",
            r#"'id' | fastsh batch --stdin"#,
            r#"'/bin/sh' | fastsh batch --stdin"#,
            r#"'["echo a"]' | fastsh batch --stdin"#,
        ];
        let bash_heredoc = "fastsh batch --stdin <<'EOF'\n[\"echo a\"]\nEOF";
        for host in [HookHost::ClaudeCode, HookHost::Zcode] {
            for cmd in bash_denied {
                assert!(
                    !should_allow_native_shell_for_host(host, cmd, false),
                    "expected DENY on {host:?} for: {cmd:?}"
                );
            }
            assert!(
                should_allow_native_shell_for_host(host, bash_heredoc, false),
                "expected ALLOW on {host:?} for Bash heredoc"
            );
        }

        // End-to-end PreToolUse hook JSON checks including Claude Code `PowerShell` tool
        let (base, homes) = temp_homes("agy_cc_ps_hook");
        let agy_cfg = homes
            .user_profile
            .join(".gemini")
            .join("config")
            .join("mcp_config.json");
        fs::create_dir_all(agy_cfg.parent().unwrap()).unwrap();
        fs::write(
            &agy_cfg,
            r#"{"mcpServers":{"fastsh":{"command":"fastsh.exe","args":["mcp"]}}}"#,
        )
        .unwrap();
        let cc_cfg = homes.user_profile.join(".claude.json");
        fs::write(
            &cc_cfg,
            r#"{"mcpServers":{"fastsh":{"command":"fastsh.exe","args":["mcp"]}}}"#,
        )
        .unwrap();

        let ok_payload = serde_json::to_string(&json!({
            "toolCall": {
                "name": "run_command",
                "args": {
                    "CommandLine": "@'\n[{\"cmd\":\"echo hi\"}]\n'@ | fastsh batch --stdin"
                }
            }
        }))
        .unwrap();
        assert_eq!(
            evaluate_pre_tool_use_hook_with_homes(HookHost::Antigravity, &ok_payload, Some(&homes)),
            allow_json(HookHost::Antigravity)
        );

        let cc_ps_payload = serde_json::to_string(&json!({
            "tool_name": "PowerShell",
            "tool_input": { "command": "Get-ChildItem src" }
        }))
        .unwrap();
        let cc_ps_resp = evaluate_pre_tool_use_hook_with_homes(
            HookHost::ClaudeCode,
            &cc_ps_payload,
            Some(&homes),
        );
        let cc_ps_v: Value = serde_json::from_str(&cc_ps_resp).unwrap();
        assert_eq!(cc_ps_v["hookSpecificOutput"]["permissionDecision"], "deny");

        // Claude Code settings.json installs `"matcher": "Bash|PowerShell"`
        let exe = std::env::current_exe().unwrap();
        let only_cc = vec!["claude-code".to_string()];
        run_install_filtered(&homes, &exe, false, None, true, false, Some(&only_cc)).unwrap();
        let cc_settings: Value = serde_json::from_str(
            &fs::read_to_string(homes.claude_config_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            cc_settings["hooks"]["PreToolUse"][0]["matcher"],
            "Bash|PowerShell"
        );
        let cc_rule =
            fs::read_to_string(homes.claude_config_dir.join("rules").join("fastsh.md")).unwrap();
        assert!(cc_rule.contains("mcp__fastsh__run"), "{cc_rule}");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn jsonc_uninstall_prunes_empty_nested_servers_while_preserving_comments() {
        let (base, homes) = temp_homes("jsonc_prune_empty");
        let exe = std::env::current_exe().unwrap();
        let oc_dir = homes.xdg_config.join("opencode");
        fs::create_dir_all(&oc_dir).unwrap();
        let oc_jsonc = oc_dir.join("opencode.jsonc");
        fs::write(
            &oc_jsonc,
            "{\n  // Keep top comment\n  \"$schema\": \"https://opencode.ai/config.json\"\n}\n",
        )
        .unwrap();

        let only_oc = vec!["opencode".to_string()];
        run_install_filtered(&homes, &exe, false, None, false, false, Some(&only_oc)).unwrap();
        let installed = fs::read_to_string(&oc_jsonc).unwrap();
        assert!(installed.contains("// Keep top comment"), "{installed}");
        assert!(json_servers_has_fastsh(
            &installed,
            &["mcp", "servers"],
            JsonServerShape::LocalArgv
        ));

        run_uninstall_with_paths(&homes, false).unwrap();
        let after = fs::read_to_string(&oc_jsonc).unwrap();
        assert!(after.contains("// Keep top comment"), "{after}");
        let parsed = parse_json_str(&after).unwrap();
        assert_eq!(parsed["$schema"], "https://opencode.ai/config.json");
        assert!(
            parsed.get("mcp").is_none(),
            "empty mcp/servers container must be pruned on uninstall:\n{after}"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_new_client_homes_handles_env_tilde_and_fallbacks() {
        let (base, homes) = temp_homes("resolve_new_homes");
        let up = &homes.user_profile;

        assert_eq!(
            resolve_env_home(up, None, ".openclaw"),
            up.join(".openclaw")
        );
        assert_eq!(
            resolve_env_home(up, Some("~/custom-claw"), ".openclaw"),
            up.join("custom-claw")
        );
        assert_eq!(
            resolve_env_home(up, Some(r"D:\custom-minimax"), ".minimax"),
            PathBuf::from(r"D:\custom-minimax")
        );

        assert_eq!(resolve_openclaw_home(up, None, None, None), up.join(".openclaw"));
        assert_eq!(
            resolve_openclaw_home(up, None, None, Some("work")),
            up.join(".openclaw-work")
        );
        assert_eq!(
            resolve_openclaw_home(up, None, None, Some("default")),
            up.join(".openclaw")
        );
        assert_eq!(
            resolve_openclaw_home(up, None, None, Some("../escape")),
            up.join(".openclaw")
        );
        assert_eq!(
            resolve_openclaw_home(up, Some("~/oc-home"), None, Some("work")),
            up.join("oc-home").join(".openclaw-work")
        );
        assert_eq!(
            resolve_openclaw_home(up, Some("~/oc-home"), Some("~/oc-state"), Some("work")),
            up.join("oc-state")
        );
        let oc_state = up.join(".openclaw");
        assert_eq!(
            resolve_openclaw_workspace(&oc_state, None),
            oc_state.join("workspace")
        );
        assert_eq!(
            resolve_openclaw_workspace(&oc_state, Some(r"D:\oc-ws")),
            PathBuf::from(r"D:\oc-ws")
        );

        assert_eq!(resolve_minimax_home(up, None, None, None), up.join(".minimax"));
        assert_eq!(
            resolve_minimax_home(up, None, None, Some("work")),
            up.join(".minimax-work")
        );
        assert_eq!(
            resolve_minimax_home(up, None, Some("~/mavis"), Some("work")),
            up.join("mavis")
        );
        assert_eq!(
            resolve_minimax_home(up, Some("~/mm"), Some("~/mavis"), Some("work")),
            up.join("mm")
        );

        let cb = up.join(".codebuddy-order");
        fs::create_dir_all(&cb).unwrap();
        assert_eq!(
            resolve_config_file(&cb, ".mcp.json", None, Some("mcp.json")),
            cb.join(".mcp.json")
        );
        fs::write(cb.join("mcp.json"), "{}").unwrap();
        assert_eq!(
            resolve_config_file(&cb, ".mcp.json", None, Some("mcp.json")),
            cb.join("mcp.json")
        );
        fs::write(cb.join(".mcp.json"), "{}").unwrap();
        assert_eq!(
            resolve_config_file(&cb, ".mcp.json", None, Some("mcp.json")),
            cb.join(".mcp.json")
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn install_rules_and_uninstall_roundtrip_for_six_new_clients() {
        let (base, mut homes) = temp_homes("six_new_clients");
        let exe = std::env::current_exe().unwrap();

        fs::create_dir_all(&homes.openclaw_home).unwrap();
        let openclaw_cfg = homes.openclaw_home.join("openclaw.json");
        fs::write(
            &openclaw_cfg,
            r#"{"gateway":{"port":3001},"mcp":{"servers":{"fastsh":{"command":"old.exe","enabled":false}}}}"#,
        )
        .unwrap();
        assert!(!json_servers_has_fastsh(
            &fs::read_to_string(&openclaw_cfg).unwrap(),
            &["mcp", "servers"],
            JsonServerShape::StandardEnabled
        ));

        fs::create_dir_all(&homes.minimax_home).unwrap();
        let minimax_cfg = homes.minimax_home.join("mcp.json");

        fs::create_dir_all(&homes.kimi_code_home).unwrap();
        let kimi_cfg = homes.kimi_code_home.join("mcp.json");

        fs::create_dir_all(&homes.copilot_home).unwrap();
        let copilot_cfg = homes.copilot_home.join("mcp-config.json");
        fs::write(
            &copilot_cfg,
            r#"{"mcpServers":{"fastsh":{"type":"local","command":"old.exe","args":[],"tools":["run","run_batch"]}}}"#,
        )
        .unwrap();

        fs::create_dir_all(&homes.codebuddy_home).unwrap();
        let codebuddy_cfg = homes.codebuddy_home.join(".mcp.json");

        fs::create_dir_all(&homes.qoder_home).unwrap();
        let qoder_cfg = homes.qoder_home.join("settings.json");
        fs::write(&qoder_cfg, r#"{"theme":"dark"}"#).unwrap();

        let only_new: Vec<String> = [
            "openclaw",
            "minimax-code",
            "kimi-code",
            "copilot-cli",
            "codebuddy",
            "qoder-cli",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        let out = run_install_filtered(&homes, &exe, false, None, true, false, Some(&only_new))
            .unwrap();
        assert!(out.contains("OpenClaw"), "out: {out}");
        assert!(out.contains("MiniMax Code"), "out: {out}");
        assert!(out.contains("Kimi Code"), "out: {out}");
        assert!(out.contains("Copilot CLI"), "out: {out}");
        assert!(out.contains("CodeBuddy"), "out: {out}");
        assert!(out.contains("Qoder CLI"), "out: {out}");

        let oc_val: Value = serde_json::from_str(&fs::read_to_string(&openclaw_cfg).unwrap()).unwrap();
        assert_eq!(oc_val["gateway"]["port"], 3001);
        assert_eq!(oc_val["mcp"]["servers"]["fastsh"]["args"], json!(["mcp"]));
        assert!(oc_val["mcp"]["servers"]["fastsh"].get("enabled").is_none());
        assert!(json_servers_has_fastsh(
            &fs::read_to_string(&openclaw_cfg).unwrap(),
            &["mcp", "servers"],
            JsonServerShape::StandardEnabled
        ));
        assert!(!homes.openclaw_workspace.join("AGENTS.md").exists());

        fs::create_dir_all(&homes.openclaw_workspace).unwrap();
        run_install_filtered(&homes, &exe, false, None, true, false, Some(&only_new)).unwrap();
        assert!(has_marked_block(
            &homes.openclaw_workspace.join("AGENTS.md"),
            RULE_BLOCK_START
        ));

        assert!(json_servers_has_fastsh(
            &fs::read_to_string(&minimax_cfg).unwrap(),
            &["mcpServers"],
            JsonServerShape::Standard
        ));
        assert!(has_marked_block(
            &homes.minimax_home.join("AGENTS.md"),
            RULE_BLOCK_START
        ));

        assert!(json_servers_has_fastsh(
            &fs::read_to_string(&kimi_cfg).unwrap(),
            &["mcpServers"],
            JsonServerShape::Standard
        ));
        assert!(has_marked_block(
            &homes.kimi_code_home.join("AGENTS.md"),
            RULE_BLOCK_START
        ));

        let cp_val: Value = serde_json::from_str(&fs::read_to_string(&copilot_cfg).unwrap()).unwrap();
        assert_eq!(cp_val["mcpServers"]["fastsh"]["type"], "local");
        assert_eq!(cp_val["mcpServers"]["fastsh"]["args"], json!(["mcp"]));
        assert_eq!(cp_val["mcpServers"]["fastsh"]["tools"], json!(["run", "run_batch"]));
        assert_ne!(cp_val["mcpServers"]["fastsh"]["command"], "old.exe");
        assert!(has_marked_block(
            &homes.copilot_home.join("copilot-instructions.md"),
            RULE_BLOCK_START
        ));

        assert!(json_servers_has_fastsh(
            &fs::read_to_string(&codebuddy_cfg).unwrap(),
            &["mcpServers"],
            JsonServerShape::Standard
        ));
        assert!(has_marked_block(
            &homes.codebuddy_home.join("CODEBUDDY.md"),
            RULE_BLOCK_START
        ));

        let qd_val: Value = serde_json::from_str(&fs::read_to_string(&qoder_cfg).unwrap()).unwrap();
        assert_eq!(qd_val["theme"], "dark");
        assert_eq!(qd_val["mcpServers"]["fastsh"]["args"], json!(["mcp"]));
        assert!(has_marked_block(
            &homes.qoder_home.join("AGENTS.md"),
            RULE_BLOCK_START
        ));

        run_uninstall_with_paths(&homes, false).unwrap();
        assert!(!json_servers_has_fastsh(
            &fs::read_to_string(&openclaw_cfg).unwrap(),
            &["mcp", "servers"],
            JsonServerShape::Standard
        ));
        assert!(!has_marked_block(
            &homes.openclaw_workspace.join("AGENTS.md"),
            RULE_BLOCK_START
        ));
        assert!(!json_servers_has_fastsh(
            &fs::read_to_string(&copilot_cfg).unwrap(),
            &["mcpServers"],
            JsonServerShape::CopilotLocal
        ));
        assert!(!has_marked_block(
            &homes.copilot_home.join("copilot-instructions.md"),
            RULE_BLOCK_START
        ));
        assert!(!json_servers_has_fastsh(
            &fs::read_to_string(&qoder_cfg).unwrap(),
            &["mcpServers"],
            JsonServerShape::Standard
        ));
        assert!(!has_marked_block(
            &homes.qoder_home.join("AGENTS.md"),
            RULE_BLOCK_START
        ));

        let codebuddy_legacy = homes.codebuddy_home.join("mcp.json");
        fs::remove_file(&codebuddy_cfg).unwrap();
        fs::write(&codebuddy_legacy, r#"{"mcpServers":{"other":{"command":"x"}}}"#).unwrap();
        let only_cb = ["codebuddy".to_string()];
        run_install_filtered(&homes, &exe, false, None, false, false, Some(&only_cb)).unwrap();
        assert!(!codebuddy_cfg.exists(), "must not create a shadowing .mcp.json");
        let cb_val: Value =
            serde_json::from_str(&fs::read_to_string(&codebuddy_legacy).unwrap()).unwrap();
        assert_eq!(cb_val["mcpServers"]["other"]["command"], "x");
        assert!(cb_val["mcpServers"]["fastsh"].is_object());
        run_uninstall_with_paths(&homes, false).unwrap();
        assert!(!json_servers_has_fastsh(
            &fs::read_to_string(&codebuddy_legacy).unwrap(),
            &["mcpServers"],
            JsonServerShape::Standard
        ));

        let oc_custom = base.join("custom-openclaw.json");
        fs::write(&oc_custom, "{}").unwrap();
        homes.openclaw_config_path = Some(oc_custom.clone());
        let only_oc = ["openclaw".to_string()];
        run_install_filtered(&homes, &exe, false, None, false, false, Some(&only_oc)).unwrap();
        assert!(json_servers_has_fastsh(
            &fs::read_to_string(&oc_custom).unwrap(),
            &["mcp", "servers"],
            JsonServerShape::StandardEnabled
        ));
        run_uninstall_with_paths(&homes, false).unwrap();
        assert!(!json_servers_has_fastsh(
            &fs::read_to_string(&oc_custom).unwrap(),
            &["mcp", "servers"],
            JsonServerShape::StandardEnabled
        ));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn install_and_uninstall_strata_embedded_dsh() {
        let (base, mut homes) = temp_homes("strata_embedded_dsh");
        let exe = std::env::current_exe().unwrap();

        let strata_agent_dir = homes.strata_home.join("data").join("agent");
        let strata_dsh_home = strata_agent_dir.join("home");
        let strata_web_dir = strata_dsh_home.join("profiles").join("web");
        let strata_cordis = strata_web_dir.join("cordis.patch.yml");
        let strata_guard = strata_web_dir.join("fastsh-guard.mjs");
        let strata_agents_md = strata_dsh_home.join("AGENTS.md");

        // 1. Empty ~/.strata without data/agent must not trigger detection.
        fs::create_dir_all(&homes.strata_home).unwrap();
        let only_strata = ["strata".to_string()];
        let out_empty = run_install_filtered(
            &homes,
            &exe,
            false,
            None,
            true,
            false,
            Some(&only_strata),
        )
        .unwrap();
        assert!(!strata_cordis.exists(), "out: {out_empty}");
        assert!(!strata_agents_md.exists());
        assert!(!strata_guard.exists());

        // 2. Once data/agent exists, Strata installs into its embedded `web` profile regardless of
        //    DSH_PROFILE and never touches standalone ~/.dsh.
        homes.dsh_profile = Some("desktop".to_string());
        fs::create_dir_all(&strata_web_dir).unwrap();
        fs::write(&strata_cordis, "# User Strata patch\n[]\n").unwrap();
        fs::write(&strata_agents_md, "# User Strata notes\n").unwrap();

        let out_no_hooks = run_install_filtered(
            &homes,
            &exe,
            false,
            None,
            true,
            true,
            Some(&only_strata),
        )
        .unwrap();
        assert!(out_no_hooks.contains("Strata"), "out: {out_no_hooks}");
        let cordis_no_hooks = fs::read_to_string(&strata_cordis).unwrap();
        assert!(cordis_no_hooks.contains("# User Strata patch"));
        assert!(cordis_no_hooks.contains(DSH_MCP_START));
        assert!(cordis_no_hooks.contains("id: mcp-fastsh"));
        assert!(!cordis_no_hooks.contains(DSH_HOOK_START));
        assert!(!strata_guard.exists());
        let rules_no_hooks = fs::read_to_string(&strata_agents_md).unwrap();
        assert!(rules_no_hooks.contains("# User Strata notes"));
        assert!(rules_no_hooks.contains("mcp__fastsh__run"));
        assert!(!rules_no_hooks.contains("# allow-shell"));
        assert!(!homes.user_profile.join(".dsh").exists());

        // 3. With hooks enabled: installs fastsh-guard.mjs and Cordis hook block.
        let out_hooks = run_install_filtered(
            &homes,
            &exe,
            false,
            None,
            true,
            false,
            Some(&only_strata),
        )
        .unwrap();
        assert!(out_hooks.contains("Strata"), "out: {out_hooks}");
        let cordis_with_hooks = fs::read_to_string(&strata_cordis).unwrap();
        assert!(cordis_with_hooks.contains(DSH_HOOK_START));
        assert!(cordis_with_hooks.contains("id: fastsh-guard"));
        assert!(strata_guard.is_file());
        assert!(fs::read_to_string(&strata_guard)
            .unwrap()
            .contains(MANAGED_JS_MARKER));
        assert!(fs::read_to_string(&strata_agents_md)
            .unwrap()
            .contains("# allow-shell"));

        // 4. Uninstall cleanly strips MCP, guard, and rules while preserving user notes.
        run_uninstall_with_paths(&homes, false).unwrap();
        let cordis_after = fs::read_to_string(&strata_cordis).unwrap();
        assert!(cordis_after.contains("# User Strata patch"));
        assert!(!cordis_after.contains(DSH_MCP_START));
        assert!(!cordis_after.contains(DSH_HOOK_START));
        assert!(!strata_guard.exists());
        let rules_after = fs::read_to_string(&strata_agents_md).unwrap();
        assert!(rules_after.contains("# User Strata notes"));
        assert!(!rules_after.contains(RULE_BLOCK_START));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn install_and_uninstall_atomcode_mcp_rules_and_hooks_issue107() {
        let (base, homes) = temp_homes("atomcode_install");
        let exe = std::env::current_exe().unwrap();
        let mcp_cfg = homes.atomcode_home.join("mcp.json");
        let rules_md = homes.atomcode_home.join("ATOMCODE.md");
        let hooks_json = homes.atomcode_home.join("hooks.json");

        // 1. Absent ~/.atomcode must not be detected or created.
        let only_atomcode = ["atomcode".to_string()];
        let out_absent = run_install_filtered(
            &homes,
            &exe,
            false,
            None,
            true,
            false,
            Some(&only_atomcode),
        )
        .unwrap();
        assert!(!mcp_cfg.exists(), "out: {out_absent}");
        assert!(!rules_md.exists());
        assert!(!hooks_json.exists());

        // 2. Seed existing AtomCode directory, user MCP server, ATOMCODE.md, and map-based hooks.json.
        fs::create_dir_all(&homes.atomcode_home).unwrap();
        let orig_mcp = r#"{"mcpServers":{"other":{"command":"other.exe","args":[]}}}"#;
        let orig_rules = "# User AtomCode notes\nKeep existing user preferences.\n";
        let orig_hooks = r#"{"hooks":{"user-guard":{"event":"pre_tool_use","matcher":"edit","command":"echo hi"}}}"#;
        fs::write(&mcp_cfg, orig_mcp).unwrap();
        fs::write(&rules_md, orig_rules).unwrap();
        fs::write(&hooks_json, orig_hooks).unwrap();

        // 3. Dry run reports AtomCode MCP, ATOMCODE.md, and hooks.json without mutating files.
        let dry_out = run_install_filtered(
            &homes,
            &exe,
            true,
            None,
            true,
            false,
            Some(&only_atomcode),
        )
        .unwrap();
        assert!(dry_out.contains("AtomCode"), "dry_out: {dry_out}");
        assert!(dry_out.contains("mcp.json"), "dry_out: {dry_out}");
        assert!(dry_out.contains("ATOMCODE.md"), "dry_out: {dry_out}");
        assert!(dry_out.contains("hooks.json"), "dry_out: {dry_out}");
        assert_eq!(fs::read_to_string(&mcp_cfg).unwrap(), orig_mcp);
        assert_eq!(fs::read_to_string(&rules_md).unwrap(), orig_rules);
        assert_eq!(fs::read_to_string(&hooks_json).unwrap(), orig_hooks);

        // 4. Install with --no-hooks: writes Standard MCP shape (no `type`), marked rules without `# allow-shell`, and leaves hooks.json untouched.
        let out_no_hooks = run_install_filtered(
            &homes,
            &exe,
            false,
            None,
            true,
            true,
            Some(&only_atomcode),
        )
        .unwrap();
        assert!(out_no_hooks.contains("AtomCode"), "out: {out_no_hooks}");
        let mcp_val: Value = serde_json::from_str(&fs::read_to_string(&mcp_cfg).unwrap()).unwrap();
        assert_eq!(mcp_val["mcpServers"]["other"]["command"], "other.exe");
        assert!(mcp_val["mcpServers"]["fastsh"]["command"].is_string());
        assert_eq!(mcp_val["mcpServers"]["fastsh"]["args"], json!(["mcp"]));
        assert!(mcp_val["mcpServers"]["fastsh"].get("type").is_none());
        assert!(homes.atomcode_home.join("mcp.json.fastsh.bak").is_file());

        let rules_no_hooks = fs::read_to_string(&rules_md).unwrap();
        assert!(rules_no_hooks.contains("# User AtomCode notes"));
        assert!(rules_no_hooks.contains("mcp__fastsh__run"));
        assert!(rules_no_hooks.contains("mcp__fastsh__run_batch"));
        assert!(rules_no_hooks.contains("mcp__fastsh__session"));
        assert!(!rules_no_hooks.contains("# allow-shell"));
        assert_eq!(fs::read_to_string(&hooks_json).unwrap(), orig_hooks);

        // 5. Install with hooks enabled: updates ATOMCODE.md with `# allow-shell` and adds `hooks.fastsh-enforce` preserving `user-guard`.
        let out_hooks = run_install_filtered(
            &homes,
            &exe,
            false,
            None,
            true,
            false,
            Some(&only_atomcode),
        )
        .unwrap();
        assert!(out_hooks.contains("AtomCode"), "out: {out_hooks}");
        assert!(fs::read_to_string(&rules_md)
            .unwrap()
            .contains("# allow-shell"));
        let hooks_val: Value =
            serde_json::from_str(&fs::read_to_string(&hooks_json).unwrap()).unwrap();
        assert_eq!(hooks_val["hooks"]["user-guard"]["matcher"], "edit");
        let enforce = &hooks_val["hooks"]["fastsh-enforce"];
        assert_eq!(enforce["event"], "pre_tool_use");
        assert_eq!(enforce["matcher"], "bash");
        assert_eq!(enforce["timeout_ms"], 5000);
        assert!(enforce["command"]
            .as_str()
            .is_some_and(|c| c.contains("hook atomcode")));
        assert!(homes.atomcode_home.join("hooks.json.fastsh.bak").is_file());
        assert!(json_hook_has_fastsh(&hooks_json, JsonHookKind::AtomCode));

        // 6. Second install is idempotent.
        run_install_filtered(
            &homes,
            &exe,
            false,
            None,
            true,
            false,
            Some(&only_atomcode),
        )
        .unwrap();
        let hooks_after_second: Value =
            serde_json::from_str(&fs::read_to_string(&hooks_json).unwrap()).unwrap();
        assert_eq!(hooks_after_second, hooks_val);

        // 7. Uninstall removes only fastsh entries and preserves user MCP server, ATOMCODE.md notes, and user-guard hook.
        run_uninstall_with_paths(&homes, false).unwrap();
        let mcp_after: Value = serde_json::from_str(&fs::read_to_string(&mcp_cfg).unwrap()).unwrap();
        assert!(mcp_after["mcpServers"].get("fastsh").is_none());
        assert_eq!(mcp_after["mcpServers"]["other"]["command"], "other.exe");
        let rules_after = fs::read_to_string(&rules_md).unwrap();
        assert!(rules_after.contains("# User AtomCode notes"));
        assert!(!rules_after.contains(RULE_BLOCK_START));
        let hooks_after: Value =
            serde_json::from_str(&fs::read_to_string(&hooks_json).unwrap()).unwrap();
        assert!(hooks_after["hooks"].get("fastsh-enforce").is_none());
        assert_eq!(hooks_after["hooks"]["user-guard"]["matcher"], "edit");
        assert!(!json_hook_has_fastsh(&hooks_json, JsonHookKind::AtomCode));

        // 8. When hooks.json contains only fastsh-enforce, remove_json_hook removes empty `"hooks"` map cleanly.
        let solo_hooks = homes.atomcode_home.join("hooks-solo.json");
        let installed = homes.local_appdata.join("fastsh").join("fastsh.exe");
        assert!(!upsert_json_hook(&solo_hooks, JsonHookKind::AtomCode, &installed).unwrap());
        assert!(json_hook_has_fastsh(&solo_hooks, JsonHookKind::AtomCode));
        assert!(remove_json_hook(&solo_hooks, JsonHookKind::AtomCode).unwrap());
        let solo_after: Value =
            serde_json::from_str(&fs::read_to_string(&solo_hooks).unwrap()).unwrap();
        assert_eq!(solo_after, json!({}));
        assert!(!json_hook_has_fastsh(&solo_hooks, JsonHookKind::AtomCode));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn atomcode_pre_tool_use_hook_blocks_bash_and_allows_bypasses_issue107() {
        assert_eq!(HookHost::parse("atomcode"), Ok(HookHost::AtomCode));
        assert_eq!(HookHost::parse("atom-code"), Ok(HookHost::AtomCode));
        assert_eq!(hook_fallback_json("atomcode"), r#"{"action":"allow"}"#);

        let (base, homes) = temp_homes("atomcode_hook");
        let exe = std::env::current_exe().unwrap();

        // Fail open when AtomCode MCP is not configured.
        assert_eq!(
            evaluate_pre_tool_use_hook_with_homes(
                HookHost::AtomCode,
                r#"{"tool_name":"bash","tool_input":{"command":"git status"}}"#,
                Some(&homes),
            ),
            r#"{"action":"allow"}"#
        );

        // Configure AtomCode MCP.
        fs::create_dir_all(&homes.atomcode_home).unwrap();
        let only_atomcode = ["atomcode".to_string()];
        run_install_filtered(
            &homes,
            &exe,
            false,
            None,
            false,
            true,
            Some(&only_atomcode),
        )
        .unwrap();

        // Blocks bash across supported payload field aliases.
        for payload in [
            r#"{"tool_name":"bash","tool_input":{"command":"git status"}}"#,
            r#"{"toolName":"Bash","toolInput":{"command":"rg foo src"}}"#,
            r#"{"tool":"bash","input":{"cmd":"ls -la"}}"#,
            r#"{"tool":"BASH","toolArgs":{"CommandLine":"dir /s"}}"#,
            // No tool name but a command: the hook is registered with `matcher: "bash"`, so treat it as bash.
            r#"{"tool_input":{"command":"git status"}}"#,
        ] {
            let out = evaluate_pre_tool_use_hook_with_homes(
                HookHost::AtomCode,
                payload,
                Some(&homes),
            );
            let v: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(v["action"], "block", "payload: {payload}");
            assert!(
                v["reason"]
                    .as_str()
                    .is_some_and(|r| r.contains("mcp__fastsh__run")),
                "out: {out}"
            );
        }

        // Allows `# allow-shell`, background execution, non-bash tools, MCP fastsh tools, and empty/malformed stdin.
        for payload in [
            r#"{"tool_name":"bash","tool_input":{"command":"git status # allow-shell"}}"#,
            r#"{"tool_name":"bash","tool_input":{"command":"npm run dev","run_in_background":true}}"#,
            r#"{"tool_name":"bash","tool_input":{"command":"npm run dev","background":true}}"#,
            r#"{"tool_name":"bash","tool_input":{"command":"   "}}"#,
            r#"{"tool_name":"bash","tool_input":"git status"}"#,
            "{}",
            r#"{"tool_name":"read_file","tool_input":{"path":"README.md"}}"#,
            r#"{"tool_name":"mcp__fastsh__run","tool_input":{"cmd":"ls"}}"#,
            "",
            "not valid json",
        ] {
            assert_eq!(
                evaluate_pre_tool_use_hook_with_homes(
                    HookHost::AtomCode,
                    payload,
                    Some(&homes),
                ),
                r#"{"action":"allow"}"#,
                "payload: {payload}"
            );
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn atomcode_commands_handle_windows_paths_and_match_only_the_guard() {
        let owned = |cmd: &str| {
            is_fastsh_json_hook_item(JsonHookKind::AtomCode, &json!({"command": cmd}))
        };
        let plain = atomcode_hook_command(Path::new(r"C:\tools\fastsh.exe"));
        assert_eq!(plain, "C:/tools/fastsh.exe hook atomcode");
        assert!(owned(&plain));
        for dir in ["User Name", "A & B (test) %TEMP% !^", "O'Brien", "測試 🚀"] {
            let path = format!(r"C:\{dir}\Packages\Agent\LocalCache\Local\fastsh\fastsh.exe");
            let command = atomcode_hook_command(Path::new(&path));
            assert!(command.starts_with(ATOMCODE_PS_PREFIX), "{command}");
            assert!(command.contains("/Packages/Agent/LocalCache/Local/fastsh/fastsh.exe"));
            assert!(!command.contains(['"', '&', '!', '^']));
            assert!(!command.contains("%TEMP%"));
            assert!(owned(&command), "{command}");
            assert!(!owned(&format!("{command} && echo hi")));
        }
        // Custom `--binary` / `--no-copy` names (`*fastsh*.exe`) are recognized too (Issue #121),
        // in both the direct and the PowerShell-escaped forms.
        let custom = atomcode_hook_command(Path::new(r"D:\My Apps (x64)\FastSH-x64.EXE"));
        assert!(custom.starts_with(ATOMCODE_PS_PREFIX), "{custom}");
        assert!(owned(&custom), "{custom}");
        let custom_plain = atomcode_hook_command(Path::new(r"D:\tools\fastsh-dev.exe"));
        assert_eq!(custom_plain, "D:/tools/fastsh-dev.exe hook atomcode");
        assert!(owned(&custom_plain));
        assert!(!owned(&atomcode_hook_command(Path::new(r"D:\My Apps (x64)\fsh.exe"))));
        assert!(!owned(&atomcode_hook_command(Path::new(r"D:\fastsh (x64)\fsh.exe"))));
        for cmd in [
            r#""C:\Old Tools\fastsh.exe" hook atomcode"#,
            "fastsh.exe  hook  atomcode",
            "FASTSH\thook\tatom-code",
            " 'C:/bin/fastsh.exe' hook atom-code ",
            "fastsh-audit.exe hook atomcode",
        ] {
            assert!(owned(cmd), "{cmd}");
        }
        for cmd in [
            "echo fastsh hook atomcode",
            "fsh-audit.exe hook atomcode",
            "fastsh-audit.cmd hook atomcode",
            "C:/fastsh/audit.exe hook atomcode",
            "fastsh.exe hook atomcode-log",
            "fastsh.exe hook atomcode && echo hi",
            "fastsh.exe hook atomcode --custom",
            "echo&c:/tools/fastsh.exe hook atomcode",
            r#""C:/tools/fastsh.exe"hook atomcode"#,
            r#""C:/tools/fastsh.exe hook atomcode"#,
        ] {
            assert!(!owned(cmd), "{cmd}");
        }
    }

    #[test]
    fn atomcode_hook_conflicts_preserve_user_commands_and_existing_backup() {
        let (base, homes) = temp_homes("atomcode_conflict");
        fs::create_dir_all(&homes.atomcode_home).unwrap();
        let path = homes.atomcode_home.join("hooks.json");
        let bak = homes.atomcode_home.join("hooks.json.fastsh.bak");
        let exe = Path::new("C:/My Tools/fastsh.exe");
        let kind = JsonHookKind::AtomCode;
        let mut user = json!({"hooks": {
            "fastsh-enforce": {"command":"node my-policy.js"},
            "notice": {"command":"echo fastsh hook atomcode"},
            "audit": {"command":"\"C:/tools/fastsh-audit.exe\" hook atomcode-log"},
            "custom": {"event":"post_tool_use","command":"fastsh hook atomcode"},
            "other-tool": {"matcher":"edit","command":"fastsh hook atomcode"}
        }});
        let original = user.to_string();
        fs::write(&path, &original).unwrap();
        let dry = run_install_filtered(
            &homes,
            exe,
            true,
            None,
            true,
            false,
            Some(&["atomcode".to_string()]),
        )
        .unwrap();
        assert!(dry.contains("would skip") && dry.contains("user-owned"), "{dry}");
        assert!(!json_hook_has_fastsh(&path, kind));
        assert!(!remove_json_hook(&path, kind).unwrap());
        let err = upsert_json_hook(&path, kind, exe).unwrap_err();
        assert!(err.contains("user-owned"), "{err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(!bak.exists());

        // A user-owned key must survive even when another entry really is ours.
        fs::write(&bak, "original backup").unwrap();
        let mut mixed = user.clone();
        mixed["hooks"]["alias"] = json!({"command": "fastsh.exe  hook  atom-code"});
        fs::write(&path, mixed.to_string()).unwrap();
        assert!(json_hook_has_fastsh(&path, kind));
        assert!(upsert_json_hook(&path, kind, exe).is_err());
        assert_eq!(read_json_object_or_empty(&path).unwrap(), mixed);
        assert!(remove_json_hook(&path, kind).unwrap());
        assert_eq!(read_json_object_or_empty(&path).unwrap(), user);

        user["hooks"].as_object_mut().unwrap().remove("fastsh-enforce");
        fs::write(&path, user.to_string()).unwrap();
        upsert_json_hook(&path, kind, exe).unwrap();
        assert!(json_hook_has_fastsh(&path, kind));
        assert!(remove_json_hook(&path, kind).unwrap());
        assert_eq!(read_json_object_or_empty(&path).unwrap(), user);
        assert_eq!(fs::read_to_string(&bak).unwrap(), "original backup");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn atomcode_disabled_or_invalid_mcp_never_enforces_bash() {
        let (base, homes) = temp_homes("atomcode_disabled");
        fs::create_dir_all(&homes.atomcode_home).unwrap();
        let config = homes.atomcode_home.join("mcp.json");
        let rules = homes.atomcode_home.join("ATOMCODE.md");
        let hooks = homes.atomcode_home.join("hooks.json");
        let exe = std::env::current_exe().unwrap();
        let only = ["atomcode".to_string()];
        let install = |dry| {
            run_install_filtered(&homes, &exe, dry, None, true, false, Some(&only)).unwrap()
        };
        let action = || {
            let out = evaluate_pre_tool_use_hook_with_homes(
                HookHost::AtomCode,
                r#"{"tool_name":"bash","tool_input":{"command":"git status"}}"#,
                Some(&homes),
            );
            serde_json::from_str::<Value>(&out).unwrap()["action"].clone()
        };
        let set = |entry: Value| {
            fs::write(&config, json!({"mcpServers":{"fastsh":entry}}).to_string()).unwrap();
        };
        let disabled = json!({"command":"fastsh.exe","args":["mcp"],"disabled":true});
        set(disabled.clone());
        let before = fs::read(&config).unwrap();
        for dry in [true, false] {
            let out = install(dry);
            assert!(out.contains("fastsh MCP disabled"), "{out}");
            assert!(!out.contains("Restart your AI agent"));
            assert!(!out.contains("hooks.json") && !out.contains("ATOMCODE.md"));
            assert_eq!(fs::read(&config).unwrap(), before);
            assert!(!homes.atomcode_home.join("mcp.json.fastsh.bak").exists());
            assert!(!rules.exists() && !hooks.exists());
            assert_eq!(action(), "allow");
        }
        set(json!({"command":"fastsh.exe","args":["mcp"],"disabled":false}));
        install(false);
        assert!(rules.exists() && hooks.exists());
        assert_eq!(action(), "block");
        for invalid in [
            disabled,
            Value::Null,
            json!("bad"),
            json!({}),
            json!({"command":" "}),
            json!({"command":"fastsh.exe","args":[false]}),
            json!({"command":"fastsh.exe","disabled":"true"}),
        ] {
            set(invalid.clone());
            assert!(!is_hook_host_configured(HookHost::AtomCode, &homes), "{invalid}");
            assert_eq!(action(), "allow", "{invalid}");
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn atomcode_hooks_json_dedupes_aliases_and_rejects_non_object_hooks_issue107() {
        let (base, homes) = temp_homes("atomcode_hooks_edge");
        let exe = homes.local_appdata.join("fastsh").join("fastsh.exe");
        fs::create_dir_all(&homes.atomcode_home).unwrap();
        let hooks_json = homes.atomcode_home.join("hooks.json");
        let hooks_bak = homes.atomcode_home.join("hooks.json.fastsh.bak");

        // A hand-written fastsh entry under another key (spelled with the `atom-code` alias)
        // is folded into `fastsh-enforce` so the guard never runs twice; user hooks survive.
        fs::write(
            &hooks_json,
            r#"{"hooks":{"my-fastsh":{"event":"pre_tool_use","matcher":"bash","command":"\"C:/tools/fastsh.exe\" hook atom-code"},"user-guard":{"event":"pre_tool_use","matcher":"edit","command":"echo hi"}}}"#,
        )
        .unwrap();
        assert!(json_hook_has_fastsh(&hooks_json, JsonHookKind::AtomCode));
        upsert_json_hook(&hooks_json, JsonHookKind::AtomCode, &exe).unwrap();
        let v: Value = serde_json::from_str(&fs::read_to_string(&hooks_json).unwrap()).unwrap();
        let map = v["hooks"].as_object().unwrap();
        assert!(!map.contains_key("my-fastsh"), "{v}");
        assert!(map.contains_key("fastsh-enforce"), "{v}");
        assert_eq!(map["user-guard"]["matcher"], "edit");
        assert_eq!(map.len(), 2, "{v}");

        // Uninstall also removes alias-spelled fastsh entries and drops the emptied `hooks` map.
        fs::write(
            &hooks_json,
            r#"{"hooks":{"my-fastsh":{"command":"C:/tools/fastsh.exe hook atom-code"}}}"#,
        )
        .unwrap();
        assert!(remove_json_hook(&hooks_json, JsonHookKind::AtomCode).unwrap());
        let v: Value = serde_json::from_str(&fs::read_to_string(&hooks_json).unwrap()).unwrap();
        assert_eq!(v, json!({}));

        // Non-object `hooks`: install errors without touching the file or writing a backup;
        // detection and uninstall treat it as "no fastsh hook".
        for bad in [r#"{"hooks":[]}"#, r#"{"hooks":null}"#, r#"{"hooks":"x"}"#] {
            fs::write(&hooks_json, bad).unwrap();
            let _ = fs::remove_file(&hooks_bak);
            assert!(
                upsert_json_hook(&hooks_json, JsonHookKind::AtomCode, &exe).is_err(),
                "bad: {bad}"
            );
            assert_eq!(fs::read_to_string(&hooks_json).unwrap(), bad);
            assert!(!hooks_bak.exists(), "bad: {bad}");
            assert!(!json_hook_has_fastsh(&hooks_json, JsonHookKind::AtomCode));
            assert!(!remove_json_hook(&hooks_json, JsonHookKind::AtomCode).unwrap());
            assert_eq!(fs::read_to_string(&hooks_json).unwrap(), bad);
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn pretooluse_rejects_backslash_quote_desync_in_and_out_of_quotes() {
        // Bash treats `\"` / `\'` as literal quotes while PowerShell does not (and vice versa
        // for `\` itself): any sequence that desyncs the two quote states must fail closed.
        for cmd in [
            r#"fastsh run "x\"y" ; whoami # ""#,
            r#"fastsh run "x\\\"y" ; whoami # ""#,
            r#"fastsh run \" ; whoami # ""#,
            r#"fastsh run a\" ; whoami # ""#,
            r#"fastsh run \' ; whoami # '"#,
            r#"fastsh run \; whoami"#,
            r#"fastsh run "c:\repo\" ; whoami ; """#,
            r#"fastsh run \\\" ; whoami # ""#,
        ] {
            assert!(!is_clean_fastsh_cli_rhs(cmd), "expected DENY: {cmd}");
            for host in [HookHost::Antigravity, HookHost::ClaudeCode, HookHost::Zcode] {
                assert!(
                    !should_allow_native_shell_for_host(host, cmd, false),
                    "expected DENY on {host:?}: {cmd}"
                );
            }
        }
        for cmd in [
            r#"fastsh run "c:\users\foo""#,
            r#"fastsh run "c:\users\foo\\""#,
            r#"fastsh run c:\users\foo"#,
            r#"fastsh run c:\\users\\foo"#,
            r#"fastsh run \\"quoted ; text""#,
            r#"fastsh run 'it''s \ fine'"#,
            r#"fastsh run "a""b""#,
        ] {
            assert!(is_clean_fastsh_cli_rhs(cmd), "expected ALLOW: {cmd}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn explicit_binary_resolution_and_name_validation_issue121() {
        let (base, homes) = temp_homes("issue121_resolve");
        let scoop_cur = base.join("scoop").join("apps").join("fastsh").join("current");
        fs::create_dir_all(&scoop_cur).unwrap();
        let scoop_exe = scoop_cur.join("fastsh.exe");
        fs::write(&scoop_exe, b"fake").unwrap();
        // `.`/`..` are cleaned lexically: the `current` junction name is preserved.
        let rel = resolve_explicit_binary_path(
            r".\current\..\current\fastsh.exe",
            &homes.user_profile,
            scoop_cur.parent().unwrap(),
        )
        .unwrap();
        assert_eq!(rel, scoop_exe);

        let home_bin_dir = homes.user_profile.join("mytools");
        fs::create_dir_all(&home_bin_dir).unwrap();
        let home_bin = home_bin_dir.join("FastSH-x64.EXE");
        fs::write(&home_bin, b"fake").unwrap();
        for raw in [r"~\mytools\FastSH-x64.EXE", "~/mytools/FastSH-x64.EXE"] {
            assert_eq!(
                resolve_explicit_binary_path(raw, &homes.user_profile, &base).unwrap(),
                home_bin,
                "{raw}"
            );
        }
        for bad in ["", "   "] {
            assert!(resolve_explicit_binary_path(bad, &homes.user_profile, &base).is_err());
        }
        let dir_err = resolve_explicit_binary_path(
            scoop_cur.to_str().unwrap(),
            &homes.user_profile,
            &base,
        )
        .unwrap_err();
        assert!(dir_err.contains("existing file"), "{dir_err}");
        assert!(resolve_explicit_binary_path(
            base.join("missing-fastsh.exe").to_str().unwrap(),
            &homes.user_profile,
            &base
        )
        .is_err());
        let renamed = base.join("fsh.exe");
        fs::write(&renamed, b"fake").unwrap();
        let not_exe = base.join("fastsh.cmd");
        fs::write(&not_exe, b"@echo off").unwrap();
        for bad in [&renamed, &not_exe] {
            let err = resolve_explicit_binary_path(bad.to_str().unwrap(), &homes.user_profile, &base)
                .unwrap_err();
            assert!(err.contains("must be an .exe"), "{err}");
        }
        assert!(is_fastsh_exe_name(Path::new(r"C:\x\FASTSH.EXE")));
        assert!(is_fastsh_exe_name(Path::new("my-fastsh-dev.exe")));
        assert!(!is_fastsh_exe_name(Path::new(r"C:\fastsh\other.exe")));
        assert!(!is_fastsh_exe_name(Path::new("fastsh")));

        let err = run_install_opts(true, None, false, true, None, None, true, Some("x.exe")).unwrap_err();
        assert!(err.contains("cannot be used together"), "{err}");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn hook_ownership_matches_custom_names_and_dedupes_issue121() {
        let (base, _) = temp_homes("issue121_hook_ownership");
        let settings = base.join("settings.json");
        let new_exe = base.join("My Apps").join("FastSH-x64.EXE");
        for kind in [JsonHookKind::ClaudeCode, JsonHookKind::Zcode] {
            let user_hook = match kind {
                JsonHookKind::ClaudeCode => json!({
                    "type": "command", "command": r#""D:/fastsh/other.exe" hook claude-code"#
                }),
                JsonHookKind::Zcode => json!({
                    "type": "process", "command": r"D:\fastsh\other.exe", "args": ["hook", "zcode"]
                }),
                _ => unreachable!(),
            };
            fs::write(&settings, "{}").unwrap();
            upsert_json_hook(&settings, kind, Path::new("fastsh.exe")).unwrap();
            let mut root = read_json_object_or_empty(&settings).unwrap();
            let pointer = if kind == JsonHookKind::ClaudeCode {
                "/hooks/PreToolUse"
            } else {
                "/hooks/events/PreToolUse"
            };
            // Simulate an older install that left a duplicate group plus a user hook.
            let entries = root.pointer_mut(pointer).unwrap().as_array_mut().unwrap();
            entries.push(entries[0].clone());
            entries[0]["hooks"].as_array_mut().unwrap().insert(0, user_hook.clone());
            fs::write(&settings, root.to_string()).unwrap();
            for _ in 0..2 {
                upsert_json_hook(&settings, kind, &new_exe).unwrap();
                let root = read_json_object_or_empty(&settings).unwrap();
                let entries = root.pointer(pointer).unwrap().as_array().unwrap();
                assert_eq!(entries.len(), 1, "{root}");
                let hooks = entries[0]["hooks"].as_array().unwrap();
                assert_eq!(hooks.len(), 2, "{root}");
                assert_eq!(hooks[0], user_hook);
                assert!(hooks[1]["command"].as_str().unwrap().contains("FastSH-x64.EXE"));
            }
            assert!(json_hook_has_fastsh(&settings, kind));
            assert!(remove_json_hook(&settings, kind).unwrap());
            let root = read_json_object_or_empty(&settings).unwrap();
            assert_eq!(root.pointer(pointer).unwrap()[0]["hooks"], json!([user_hook]));
            assert!(!json_hook_has_fastsh(&settings, kind));
        }

        // Claude Code commands pass through a shell: `$` and backticks are escaped and still
        // recognized; a native backslash before `$` is a directory boundary, not an escape.
        assert_eq!(
            claude_code_hook_command(Path::new("D:/My $Tools/`bin`/fastsh.exe")),
            r#""D:/My \$Tools/\`bin\`/fastsh.exe" hook claude-code"#
        );
        let item = |cmd: &str| json!({ "command": cmd });
        let escaped = claude_code_hook_command(Path::new("D:/bin/fastsh$dev.exe"));
        assert!(is_fastsh_json_hook_item(JsonHookKind::ClaudeCode, &item(&escaped)));
        for not_ours in [
            r#""D:\fastsh\$other.exe" hook claude-code"#,
            r#""D:/fastsh/other.exe" hook claude-code"#,
            "echo fastsh.exe hook claude-code",
            r#""D:/fastsh.exe" hook claude-code --extra"#,
        ] {
            assert!(
                !is_fastsh_json_hook_item(JsonHookKind::ClaudeCode, &item(not_ours)),
                "{not_ours}"
            );
        }
        assert!(is_fastsh_json_hook_item(
            JsonHookKind::ClaudeCode,
            &item("fastsh hook claude-code")
        ));
        assert!(!is_fastsh_json_hook_item(
            JsonHookKind::Antigravity,
            &item("fastsh hook antigravity")
        ));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn install_no_copy_explicit_binary_and_managed_paths_issue121() {
        let (base, homes) = temp_homes("issue121_inplace");
        let appdata_dir = homes.local_appdata.join("fastsh");
        let appdata_exe = appdata_dir.join("fastsh.exe");
        let shortcut = start_menu_shortcut_path(&homes);

        let zcode_dir = homes.user_profile.join(".zcode").join("cli");
        fs::create_dir_all(&zcode_dir).unwrap();
        let zcode_cfg = zcode_dir.join("config.json");
        fs::write(&zcode_cfg, "{}").unwrap();
        let claude_cfg = homes.claude_json_dir.join(".claude.json");
        fs::write(&claude_cfg, "{}").unwrap();
        fs::create_dir_all(&homes.claude_config_dir).unwrap();
        let claude_settings = homes.claude_config_dir.join("settings.json");
        fs::write(&claude_settings, "{}").unwrap();
        let only = ["zcode".to_string(), "claude-code".to_string()];
        let install = |src: &Path, dry: bool, mode: &InstallBinaryMode| {
            run_install_with_mode(&homes, src, dry, None, true, false, Some(&only), mode)
        };
        let read = |p: &Path| -> Value { serde_json::from_str(&fs::read_to_string(p).unwrap()).unwrap() };

        // 1. `--no-copy`: no %LOCALAPPDATA% copy, no shortcut; MCP + hooks use the exe in place.
        let custom_dir = base.join("custom-bin");
        fs::create_dir_all(&custom_dir).unwrap();
        let custom_exe = custom_dir.join("fastsh.exe");
        fs::write(&custom_exe, b"fake-fastsh").unwrap();
        let dry = install(&custom_exe, true, &InstallBinaryMode::InPlace).unwrap();
        assert!(dry.contains("would use in place"), "{dry}");
        assert!(dry.contains("Start Menu: skipped (--no-copy)"), "{dry}");
        let out = install(&custom_exe, false, &InstallBinaryMode::InPlace).unwrap();
        assert!(out.contains("using in place"), "{out}");
        assert!(!appdata_dir.exists() && !shortcut.exists());
        let custom_str = custom_exe.to_string_lossy().into_owned();
        let z = read(&zcode_cfg);
        assert_eq!(z["mcp"]["servers"]["fastsh"]["command"].as_str(), Some(custom_str.as_str()));
        assert_eq!(
            z["hooks"]["events"]["PreToolUse"][0]["hooks"][0]["command"].as_str(),
            Some(custom_str.as_str())
        );
        assert_eq!(
            read(&claude_cfg)["mcpServers"]["fastsh"]["command"].as_str(),
            Some(custom_str.as_str())
        );
        let cc_hook = read(&claude_settings)["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(cc_hook.contains(&custom_str.replace('\\', "/")), "{cc_hook}");
        run_uninstall_with_paths(&homes, false).unwrap();
        let z = read(&zcode_cfg);
        assert!(z["mcp"]["servers"].get("fastsh").is_none());
        assert!(z.get("hooks").is_none(), "{z}");

        // 2. `--binary <path>` with a custom `fastsh*.exe` name.
        let home_bin = homes.user_profile.join("FastSH-x64.EXE");
        fs::write(&home_bin, b"fake-home-fastsh").unwrap();
        let out = install(&custom_exe, false, &InstallBinaryMode::Explicit(home_bin.clone())).unwrap();
        assert!(out.contains("using --binary ->"), "{out}");
        assert!(out.contains("Start Menu: skipped (--binary)"), "{out}");
        assert!(!appdata_dir.exists() && !shortcut.exists());
        let z = read(&zcode_cfg);
        assert_eq!(
            z["mcp"]["servers"]["fastsh"]["command"].as_str(),
            Some(home_bin.to_string_lossy().as_ref())
        );
        // Reinstall and uninstall both recognize the custom name (no duplicate / residue).
        install(&custom_exe, false, &InstallBinaryMode::Explicit(home_bin.clone())).unwrap();
        let cc = read(&claude_settings);
        assert_eq!(cc["hooks"]["PreToolUse"].as_array().unwrap().len(), 1, "{cc}");
        assert_eq!(cc["hooks"]["PreToolUse"][0]["hooks"].as_array().unwrap().len(), 1, "{cc}");
        run_uninstall_with_paths(&homes, false).unwrap();
        assert!(!json_hook_has_fastsh(&claude_settings, JsonHookKind::ClaudeCode));
        assert!(!json_hook_has_fastsh(&zcode_cfg, JsonHookKind::Zcode));

        // 3. A `fastsh.exe` in a Scoop layout is used in place by default; an older
        //    %LOCALAPPDATA% copy is reported, never overwritten.
        let scoop_cur = base.join("scoop").join("apps").join("fastsh").join("current");
        fs::create_dir_all(&scoop_cur).unwrap();
        let scoop_exe = scoop_cur.join("fastsh.exe");
        fs::write(&scoop_exe, b"fake-scoop-fastsh").unwrap();
        fs::create_dir_all(&appdata_dir).unwrap();
        fs::write(&appdata_exe, b"older-appdata-copy").unwrap();
        let out = install(&scoop_exe, false, &InstallBinaryMode::Default).unwrap();
        assert!(out.contains("using managed binary in place") && out.contains("Scoop"), "{out}");
        assert!(out.contains("Start Menu: skipped (managed by Scoop)"), "{out}");
        assert!(out.contains("older copy still exists"), "{out}");
        assert_eq!(fs::read(&appdata_exe).unwrap(), b"older-appdata-copy");
        assert!(!shortcut.exists());
        assert_eq!(
            read(&zcode_cfg)["mcp"]["servers"]["fastsh"]["command"].as_str(),
            Some(scoop_exe.to_string_lossy().as_ref())
        );
        run_uninstall_with_paths(&homes, false).unwrap();

        // 4. Bad names fail closed in every in-place mode; a renamed managed binary copies.
        let renamed = custom_dir.join("fsh.exe");
        fs::write(&renamed, b"fake-renamed").unwrap();
        let err = install(&custom_exe, true, &InstallBinaryMode::Explicit(renamed.clone())).unwrap_err();
        assert!(err.contains("--binary") && err.contains("must be an .exe"), "{err}");
        let err = install(&renamed, true, &InstallBinaryMode::InPlace).unwrap_err();
        assert!(err.contains("--no-copy"), "{err}");
        let scoop_renamed = scoop_cur.join("fsh.exe");
        fs::write(&scoop_renamed, b"fake-renamed-scoop").unwrap();
        let dry = install(&scoop_renamed, true, &InstallBinaryMode::Default).unwrap();
        assert!(dry.contains("would copy"), "{dry}");

        // 5. A hard link to the %LOCALAPPDATA% copy is the same file, not an "older copy".
        let linked = custom_dir.join("fastsh-linked.exe");
        fs::hard_link(&appdata_exe, &linked).unwrap();
        let dry = install(&linked, true, &InstallBinaryMode::InPlace).unwrap();
        assert!(!dry.contains("older copy still exists"), "{dry}");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn install_binary_reports_only_retained_locked_old_copy_issue121() {
        let (base, _) = temp_homes("issue121_install_binary");
        let src = base.join("src-fastsh.exe");
        let dst = base.join("dst").join("fastsh.exe");
        fs::write(&src, b"v1").unwrap();
        assert_eq!(install_binary(&src, &dst).unwrap(), None);
        fs::write(&src, b"v2").unwrap();
        assert_eq!(install_binary(&src, &dst).unwrap(), None, "unlocked old copy is removed");
        assert_eq!(fs::read(&dst).unwrap(), b"v2");
        let leftovers: Vec<_> = fs::read_dir(dst.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(leftovers.len(), 1, "{leftovers:?}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn antigravity_dual_detects_unified_config_and_legacy_target() {
        let (base, homes) = temp_homes("agy_dual_unified");
        let unified = homes.user_profile.join(".gemini").join("config").join("mcp_config.json");
        let agy_targets = |h: &HomePaths| -> Vec<AgentTarget> {
            detect_targets(h).into_iter().filter(|t| t.id == "antigravity").collect()
        };

        // Nothing but a Gemini CLI home: not Antigravity, and install creates nothing.
        let gemini_dir = homes.user_profile.join(".gemini");
        fs::create_dir_all(&gemini_dir).unwrap();
        fs::write(gemini_dir.join("settings.json"), r#"{"theme":"Default"}"#).unwrap();
        let t = agy_targets(&homes);
        assert_eq!(t.len(), 1);
        assert!(!t[0].detected);
        assert_eq!(t[0].config_path, unified);

        // App, CLI, or IDE directory alone selects the unified config.
        for dir in ["antigravity", "antigravity-cli", "antigravity-ide"] {
            let d = gemini_dir.join(dir);
            fs::create_dir_all(&d).unwrap();
            let t = agy_targets(&homes);
            assert_eq!(t.len(), 1, "{dir}");
            assert!(t[0].detected, "{dir}");
            assert_eq!(t[0].name, "Antigravity");
            assert_eq!(t[0].config_path, unified, "{dir}");
            fs::remove_dir_all(&d).unwrap();
        }

        // An existing legacy ~/.gemini/antigravity/mcp_config.json is a second target.
        let legacy = gemini_dir.join("antigravity").join("mcp_config.json");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(&legacy, "{}").unwrap();
        let t = agy_targets(&homes);
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].config_path, unified);
        assert_eq!(t[1].name, "Antigravity IDE");
        assert_eq!(t[1].config_path, legacy);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn antigravity_eager_preserves_jsonc_and_user_tools_and_clears_disabled() {
        let (base, homes) = temp_homes("agy_eager_jsonc");
        let cfg_dir = homes.user_profile.join(".gemini").join("config");
        fs::create_dir_all(&cfg_dir).unwrap();
        let cfg_path = cfg_dir.join("mcp_config.json");
        let initial = concat!(
            "{\n",
            "  // Keep user comment\n",
            "  \"mcpServers\": {\n",
            "    \"fastsh\": {\n",
            "      \"command\": \"old.exe\",\n",
            "      \"args\": [\"mcp\"],\n",
            "      \"disabled\": true,\n",
            "      \"tools\": {\n",
            "        \"run\": { \"eager\": false, \"background\": true },\n",
            "        \"custom_tool\": { \"eager\": true }\n",
            "      }\n",
            "    },\n",
            "    \"other\": { \"command\": \"other.exe\" }\n",
            "  }\n",
            "}\n"
        );
        fs::write(&cfg_path, initial).unwrap();
        assert!(!json_servers_has_fastsh(
            initial,
            &["mcpServers"],
            JsonServerShape::AntigravityEager
        ));
        upsert_json_servers(
            &cfg_path,
            &["mcpServers"],
            JsonServerShape::AntigravityEager,
            None,
            Path::new(r"C:\fastsh\fastsh.exe"),
            &["mcp".into()],
        )
        .unwrap();
        let after = fs::read_to_string(&cfg_path).unwrap();
        assert!(after.contains("// Keep user comment"), "{after}");
        assert!(json_servers_has_fastsh(&after, &["mcpServers"], JsonServerShape::AntigravityEager));
        let val = parse_json_str(&after).unwrap();
        let f = &val["mcpServers"]["fastsh"];
        assert!(f.get("disabled").is_none());
        assert_eq!(f["command"], r"C:\fastsh\fastsh.exe");
        assert_eq!(f["tools"]["run"], json!({ "eager": false, "background": true }));
        assert_eq!(f["tools"]["custom_tool"]["eager"], true);
        assert_eq!(f["tools"]["run_batch"]["eager"], true);
        assert_eq!(f["tools"]["session"]["eager"], true);
        assert_eq!(val["mcpServers"]["other"]["command"], "other.exe");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn antigravity_with_rules_upgrade_writes_skill_and_drops_legacy_workflow() {
        let (base, homes) = temp_homes("agy_skill_upgrade");
        let agy_cfg_dir = homes.user_profile.join(".gemini").join("config");
        fs::create_dir_all(&agy_cfg_dir).unwrap();
        fs::write(agy_cfg_dir.join("mcp_config.json"), "{}").unwrap();
        let wf_dir = homes.user_profile.join(".gemini").join("antigravity").join("global_workflows");
        fs::create_dir_all(&wf_dir).unwrap();
        let legacy_wf = wf_dir.join("fastsh.md");
        let legacy_body = "# fastsh Usage (Windows)\n- old call_mcp_tool guidance\n";
        let exe = std::env::current_exe().unwrap();
        let only = ["antigravity".to_string()];

        // A user-owned workflow with the same name is never touched.
        fs::write(&legacy_wf, "# My own fastsh notes\n").unwrap();
        run_install_filtered(&homes, &exe, false, None, true, false, Some(&only)).unwrap();
        assert_eq!(fs::read_to_string(&legacy_wf).unwrap(), "# My own fastsh notes\n");
        run_uninstall_with_paths(&homes, false).unwrap();
        assert!(legacy_wf.is_file());

        // Plain install (no --with-rules) keeps the old workflow; --with-rules dry-run reports it.
        fs::write(agy_cfg_dir.join("mcp_config.json"), "{}").unwrap();
        fs::write(&legacy_wf, legacy_body).unwrap();
        run_install_filtered(&homes, &exe, false, None, false, false, Some(&only)).unwrap();
        assert!(legacy_wf.is_file());
        let dry = run_install_filtered(&homes, &exe, true, None, true, false, Some(&only)).unwrap();
        assert!(dry.contains("would remove legacy"), "{dry}");
        assert!(legacy_wf.is_file());

        // --with-rules upgrade writes the skill and removes the stale fastsh-generated workflow.
        let out = run_install_filtered(&homes, &exe, false, None, true, false, Some(&only)).unwrap();
        let skill_dir = agy_cfg_dir.join("skills").join("fastsh");
        let skill = skill_dir.join("SKILL.md");
        assert!(skill.is_file(), "{out}");
        assert!(out.contains("SKILL.md") && out.contains("removed legacy"), "{out}");
        assert!(!legacy_wf.exists());
        let skill_txt = fs::read_to_string(&skill).unwrap();
        assert!(skill_txt.starts_with("---\nname: fastsh\n"), "{skill_txt}");
        assert!(skill_txt.contains("call_mcp_tool") && skill_txt.contains("mcp_fastsh_run_batch"));
        let cfg: Value = serde_json::from_str(
            &fs::read_to_string(agy_cfg_dir.join("mcp_config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(cfg["mcpServers"]["fastsh"]["tools"]["session"]["eager"], true);

        // Uninstall: a legacy copy that reappeared is removed; skills/fastsh/ goes only when empty.
        fs::write(&legacy_wf, legacy_body).unwrap();
        let dry_un = run_uninstall_with_paths(&homes, true).unwrap();
        assert!(dry_un.contains("SKILL.md") && dry_un.contains("global_workflows"), "{dry_un}");
        assert!(skill.is_file() && legacy_wf.is_file());
        run_uninstall_with_paths(&homes, false).unwrap();
        assert!(!skill.exists() && !skill_dir.exists() && !legacy_wf.exists());
        assert!(agy_cfg_dir.join("skills").exists());

        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(&skill, "---\nname: fastsh\n---\n").unwrap();
        let note = skill_dir.join("notes.txt");
        fs::write(&note, "keep me").unwrap();
        run_uninstall_with_paths(&homes, false).unwrap();
        assert!(!skill.exists() && skill_dir.is_dir() && note.is_file());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn t3_stdio_upsert_preserves_settings_env_and_validates_transport_shape() {
        let (base, _homes) = temp_homes("t3_stdio_upsert");
        let cfg_dir = base.join("userdata");
        fs::create_dir_all(&cfg_dir).unwrap();
        let cfg_path = cfg_dir.join("settings.json");
        let initial = concat!(
            "{\n",
            "  \"ui\": { \"theme\": \"dark\" },\n",
            "  \"mcpServers\": {\n",
            "    \"other\": { \"enabled\": true, \"transport\": { \"type\": \"stdio\", \"command\": \"other.exe\", \"args\": [], \"env\": [] } }\n",
            "  }\n",
            "}\n"
        );
        fs::write(&cfg_path, initial).unwrap();
        assert!(!json_t3_stdio_has_fastsh(initial, &["mcpServers"]));

        upsert_json_t3_stdio(
            &cfg_path,
            &["mcpServers"],
            Path::new(r"C:\fastsh\fastsh.exe"),
            &["mcp".into()],
        )
        .unwrap();
        let after = fs::read_to_string(&cfg_path).unwrap();
        assert!(json_t3_stdio_has_fastsh(&after, &["mcpServers"]));
        let val = parse_json_str(&after).unwrap();
        assert_eq!(
            val["mcpServers"]["fastsh"],
            json!({
                "enabled": true,
                "transport": {
                    "type": "stdio",
                    "command": r"C:\fastsh\fastsh.exe",
                    "args": ["mcp"],
                    "env": []
                }
            })
        );
        assert_eq!(val["ui"]["theme"], "dark");
        assert_eq!(val["mcpServers"]["other"]["transport"]["command"], "other.exe");

        // Re-upsert preserves valid user transport env entries and updates command.
        let mut val2 = val.clone();
        val2["mcpServers"]["fastsh"]["transport"]["env"] =
            json!([{ "name": "X_FASTSH", "value": "1" }]);
        fs::write(&cfg_path, serde_json::to_string_pretty(&val2).unwrap()).unwrap();
        upsert_json_t3_stdio(
            &cfg_path,
            &["mcpServers"],
            Path::new(r"D:\tools\fastsh.exe"),
            &["mcp".into()],
        )
        .unwrap();
        let val3 = parse_json_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(
            val3["mcpServers"]["fastsh"]["transport"]["command"],
            r"D:\tools\fastsh.exe"
        );
        assert_eq!(
            val3["mcpServers"]["fastsh"]["transport"]["env"],
            json!([{ "name": "X_FASTSH", "value": "1" }])
        );

        // Disabled entry, wrong/missing transport type, non-string args, or malformed env are rejected.
        let bad_cases: [fn(&mut Value); 5] = [
            |v| v["mcpServers"]["fastsh"]["enabled"] = json!(false),
            |v| v["mcpServers"]["fastsh"]["transport"]["type"] = json!("sse"),
            |v| {
                v["mcpServers"]["fastsh"]["transport"]
                    .as_object_mut()
                    .unwrap()
                    .remove("type");
            },
            |v| v["mcpServers"]["fastsh"]["transport"]["args"] = json!([1]),
            |v| v["mcpServers"]["fastsh"]["transport"]["env"] = json!([123]),
        ];
        for mutate in bad_cases {
            let mut bad = val3.clone();
            mutate(&mut bad);
            let raw_bad = serde_json::to_string_pretty(&bad).unwrap();
            assert!(
                !json_t3_stdio_has_fastsh(&raw_bad, &["mcpServers"]),
                "accepted invalid T3 config:\n{raw_bad}"
            );
        }

        let _ = remove_json_servers(&cfg_path, &["mcpServers"]).unwrap();
        let val5 = parse_json_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert!(val5["mcpServers"].get("fastsh").is_none());
        assert_eq!(val5["ui"]["theme"], "dark");
        assert_eq!(val5["mcpServers"]["other"]["transport"]["command"], "other.exe");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn t3_code_install_uninstall_roundtrip_emits_overwrite_note_and_keeps_agy_hook_ask() {
        let (base, homes) = temp_homes("t3_code_e2e");
        let t3_dir = homes.t3code_home.join("userdata");
        fs::create_dir_all(&t3_dir).unwrap();
        let cfg_path = t3_dir.join("settings.json");
        fs::write(
            &cfg_path,
            r#"{"ui":{"theme":"dark"},"mcpServers":{"other":{"enabled":true,"transport":{"type":"stdio","command":"other.exe","args":[],"env":[]}}}}"#,
        )
        .unwrap();
        let exe = std::env::current_exe().unwrap();
        let out = run_install_filtered(
            &homes,
            &exe,
            false,
            None,
            false,
            false,
            Some(&["t3-code".to_string()]),
        )
        .unwrap();
        assert!(out.contains("T3 Code"), "out: {out}");
        assert!(
            out.contains("may overwrite settings.json while open"),
            "missing running T3 Code overwrite note:\n{out}"
        );
        assert!(t3_dir.join("settings.json.fastsh.bak").is_file());
        let raw = fs::read_to_string(&cfg_path).unwrap();
        assert!(json_t3_stdio_has_fastsh(&raw, &["mcpServers"]));
        let val = parse_json_str(&raw).unwrap();
        let f = &val["mcpServers"]["fastsh"];
        assert_eq!(f["enabled"], true);
        assert_eq!(f["transport"]["type"], "stdio");
        assert_eq!(f["transport"]["args"], json!(["mcp"]));
        assert_eq!(f["transport"]["env"], json!([]));
        assert_eq!(val["ui"]["theme"], "dark");
        assert_eq!(val["mcpServers"]["other"]["transport"]["command"], "other.exe");

        let un_out = run_uninstall_with_paths(&homes, false).unwrap();
        assert!(un_out.contains("T3 Code"), "un_out: {un_out}");
        let val2 = parse_json_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert!(val2["mcpServers"].get("fastsh").is_none());
        assert_eq!(val2["ui"]["theme"], "dark");

        // Antigravity hook fallback must stay strictly `{"decision":"ask"}` (never `"allow"`).
        assert_eq!(hook_fallback_json("antigravity"), r#"{"decision":"ask"}"#);
        assert!(!hook_fallback_json("antigravity").contains("\"allow\""));

        let _ = fs::remove_dir_all(&base);
    }

    fn strip_guard_ts_for_node(ts: &str) -> String {
        let mut lines = Vec::new();
        let mut in_type_block = false;
        for line in ts.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("type ") && trimmed.ends_with('{') {
                in_type_block = true;
                continue;
            }
            if in_type_block {
                if trimmed == "};" {
                    in_type_block = false;
                }
                continue;
            }
            let replaced = line
                .replace("(name: string): boolean", "(name)")
                .replace("(pi: PiApi): boolean", "(pi)")
                .replace("(omp: OmpApi): boolean", "(omp)")
                .replace("export default function fastshGuard(pi: PiApi)", "function fastshGuard(pi)")
                .replace("export default function fastshGuard(omp: OmpApi)", "function fastshGuard(omp)")
                .replace("(input.launch as { enabled?: unknown }).enabled", "input.launch.enabled");
            lines.push(replaced);
        }
        lines.join("\n")
    }

    #[test]
    fn pi_and_omp_codemode_guards_enforce_exact_3_input_truth_table() {
        for guard in [PI_GUARD_TS, OMP_GUARD_TS] {
            assert!(guard.contains("CODEMODE_TOOL_RE"), "{guard}");
            assert!(guard.contains("registered && active.some("), "{guard}");
            assert!(guard.contains("return registered;"), "{guard}");
        }

        // Execute the actual rendered JS guard logic via `node` across all 8 (registered, active,
        // codemode) combinations + missing/throwing `getActiveTools` (+ OMP single/double underscore).
        let node_probe = std::process::Command::new("node").arg("--version").output();
        if node_probe.is_ok_and(|probe| probe.status.success()) {
            for (label, guard_ts, tool_names) in [
                ("pi", PI_GUARD_TS, vec!["mcp__fastsh__run"]),
                (
                    "omp",
                    OMP_GUARD_TS,
                    vec!["mcp__fastsh_run", "mcp__fastsh__run"],
                ),
            ] {
                let js_body = strip_guard_ts_for_node(guard_ts);
                for fastsh_tool in tool_names {
                    let harness = format!(
                        r#"
{js_body}
delete process.env.FASTSH_DISABLE_HOOK;
function isBlocked(api) {{
  let handler = null;
  api.on = (_ev, fn) => {{ handler = fn; }};
  fastshGuard(api);
  const res = handler({{ toolName: "bash", input: {{ command: "ls -la" }} }});
  return Boolean(res && res.block === true);
}}
const TOOL = {fastsh_tool:?};
for (const reg of [false, true]) {{
  for (const act of [false, true]) {{
    for (const cm of [false, true]) {{
      const all = reg ? [{{ name: TOOL }}, {{ name: "read" }}] : [{{ name: "read" }}];
      const active = [];
      if (act) active.push(TOOL);
      if (cm) active.push("codemode");
      const got = isBlocked({{
        getAllTools: () => all,
        getActiveTools: () => active,
      }});
      const want = act || (reg && cm);
      if (got !== want) {{
        console.error(`FAIL ${{ {label:?} }} (${{TOOL}}) reg=${{reg}} act=${{act}} cm=${{cm}}: got=${{got}} want=${{want}}`);
        process.exit(1);
      }}
    }}
  }}
  // Missing getActiveTools -> falls back to registered
  const gotMissing = isBlocked({{
    getAllTools: () => reg ? [{{ name: TOOL }}] : [{{ name: "other" }}],
  }});
  if (gotMissing !== reg) {{
    console.error(`FAIL ${{ {label:?} }} missing getActiveTools reg=${{reg}}: got=${{gotMissing}}`);
    process.exit(1);
  }}
  // Throwing getActiveTools -> falls back to registered
  const gotThrow = isBlocked({{
    getAllTools: () => reg ? [{{ name: TOOL }}] : [{{ name: "other" }}],
    getActiveTools: () => {{ throw new Error("boom"); }},
  }});
  if (gotThrow !== reg) {{
    console.error(`FAIL ${{ {label:?} }} throwing getActiveTools reg=${{reg}}: got=${{gotThrow}}`);
    process.exit(1);
  }}
}}
console.log("GUARD_TRUTH_TABLE_OK");
"#
                    );
                    let out = std::process::Command::new("node")
                        .arg("-e")
                        .arg(&harness)
                        .output()
                        .expect("failed to execute node for guard test");
                    assert!(
                        out.status.success(),
                        "node guard truth-table failed for {label} ({fastsh_tool}):\nstdout={}\nstderr={}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    );
                    assert!(
                        String::from_utf8_lossy(&out.stdout).contains("GUARD_TRUTH_TABLE_OK")
                    );
                }
            }
        }
    }

    #[test]
    fn rules_templates_include_narrow_which_and_plain_get_fetch_guidance() {
        for naming in [
            RuleNaming::Antigravity,
            RuleNaming::DoubleUnderscore,
            RuleNaming::Omp,
            RuleNaming::Plain,
        ] {
            let rule = render_rule_content(true, naming, true);
            assert!(rule.contains(MCP_TIMEOUT_RULE));
            assert_eq!(rule.contains(ANTIGRAVITY_FILE_RULE), naming == RuleNaming::Antigravity);
            assert!(
                rule.contains("Prefer built-in `which` over `where`"),
                "missing `which` over `where` in {naming:?}:\n{rule}"
            );
            assert!(
                rule.contains("plain HTTP GETs only"),
                "missing narrow plain HTTP GET scope in {naming:?}:\n{rule}"
            );
            assert!(
                rule.contains("POST, custom headers, auth, and binary downloads still use `curl`"),
                "missing curl carve-out in {naming:?}:\n{rule}"
            );
        }
    }
}
