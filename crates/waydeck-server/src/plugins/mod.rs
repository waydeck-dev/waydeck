use std::collections::{BTreeMap, HashSet};
use std::env;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::apps::{default_state_dir, is_executable_available, AppEntry};

pub const DEFAULT_PLUGIN_REGISTRY_URL: &str =
    "https://raw.githubusercontent.com/waydeck-dev/.github/main/plugins/registry.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginKind {
    Desktop,
    Session,
    Tool,
}

impl Default for PluginKind {
    fn default() -> Self {
        Self::Desktop
    }
}

impl PluginKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Session => "session",
            Self::Tool => "tool",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default)]
    pub kind: PluginKind,
    #[serde(default = "default_category")]
    pub category: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub cover: Option<String>,
    pub entrypoint: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default = "default_true")]
    pub isolated_dbus: bool,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub homepage: Option<String>,
}

fn default_version() -> String {
    "0.1.0".into()
}

fn default_category() -> String {
    "Desktop".into()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginSourceMeta {
    pub url: String,
    #[serde(default)]
    pub official: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryPluginEntry {
    pub id: String,
    pub name: String,
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default)]
    pub kind: PluginKind,
    #[serde(default = "default_category")]
    pub category: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub requires: Vec<String>,
    pub install_url: String,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub homepage: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginRegistry {
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub plugins: Vec<RegistryPluginEntry>,
}

#[derive(Debug, Clone)]
pub struct InstalledPlugin {
    pub manifest: PluginManifest,
    pub dir: PathBuf,
    pub entrypoint_path: PathBuf,
    pub cover_path: Option<PathBuf>,
    pub entrypoint_executable: bool,
    pub missing_requires: Vec<String>,
    pub available: bool,
    pub user_installed: bool,
    pub source: Option<PluginSourceMeta>,
}

impl InstalledPlugin {
    /// Convert this plugin into an `AppEntry` so `AppManager` can supervise it with the same
    /// bwrap gamepad masking, isolated D-Bus, PipeWire audio jail, and process-group teardown.
    pub fn to_app_entry(&self) -> AppEntry {
        let mut env = self.manifest.env.clone();
        env.insert(
            "WAYDECK_PLUGIN_DIR".into(),
            self.dir.to_string_lossy().into_owned(),
        );
        env.insert(
            "WAYDECK_PLUGIN_STATE_DIR".into(),
            plugin_state_dir(&self.manifest.id)
                .to_string_lossy()
                .into_owned(),
        );
        AppEntry {
            id: self.manifest.id.clone(),
            title: self.manifest.name.clone(),
            category: self.manifest.category.clone(),
            command: self.entrypoint_path.to_string_lossy().into_owned(),
            args: self.manifest.args.clone(),
            env,
            working_dir: Some(self.dir.to_string_lossy().into_owned()),
            description: self.manifest.description.clone(),
            cover: self
                .cover_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            isolated_dbus: self.manifest.isolated_dbus,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PluginCatalog {
    plugins: Vec<InstalledPlugin>,
    search_paths: Vec<PathBuf>,
}

impl PluginCatalog {
    /// Discover installed Waydeck plugins across standard search directories (highest priority first).
    pub fn load() -> Self {
        let search_paths = default_plugin_search_paths();
        Self::load_from_dirs(search_paths)
    }

    pub fn load_from_dirs(search_paths: Vec<PathBuf>) -> Self {
        let mut plugins = Vec::new();
        let mut seen_ids = HashSet::new();

        for base_dir in &search_paths {
            let Ok(entries) = std::fs::read_dir(base_dir) else {
                continue;
            };
            let mut subdirs: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            subdirs.sort();

            for plugin_dir in subdirs {
                let manifest_path = plugin_dir.join("plugin.toml");
                if !manifest_path.is_file() {
                    continue;
                }
                match load_single_plugin(&plugin_dir, &manifest_path) {
                    Ok(plugin) => {
                        if !seen_ids.insert(plugin.manifest.id.clone()) {
                            info!(
                                id = %plugin.manifest.id,
                                dir = %plugin.dir.display(),
                                "skipping lower-priority duplicate plugin"
                            );
                            continue;
                        }
                        info!(
                            id = %plugin.manifest.id,
                            name = %plugin.manifest.name,
                            version = %plugin.manifest.version,
                            kind = %plugin.manifest.kind.as_str(),
                            available = plugin.available,
                            missing = ?plugin.missing_requires,
                            dir = %plugin.dir.display(),
                            "discovered Waydeck plugin"
                        );
                        plugins.push(plugin);
                    }
                    Err(err) => {
                        warn!(
                            path = %manifest_path.display(),
                            error = %err,
                            "skipping invalid Waydeck plugin manifest"
                        );
                    }
                }
            }
        }

        Self {
            plugins,
            search_paths,
        }
    }

    pub fn plugins(&self) -> &[InstalledPlugin] {
        &self.plugins
    }

    pub fn search_paths(&self) -> &[PathBuf] {
        &self.search_paths
    }

    pub fn find(&self, id: &str) -> Option<&InstalledPlugin> {
        self.plugins.iter().find(|p| p.manifest.id == id)
    }
}

pub fn default_plugin_search_paths() -> Vec<PathBuf> {
    let mut dirs = Vec::new();

    if let Ok(explicit) = env::var("WAYDECK_PLUGIN_DIR")
        && !explicit.trim().is_empty()
    {
        for p in env::split_paths(&explicit) {
            if !p.as_os_str().is_empty() && !dirs.contains(&p) {
                dirs.push(p);
            }
        }
    }

    if let Some(user_dir) = user_plugin_dir()
        && !dirs.contains(&user_dir)
    {
        dirs.push(user_dir);
    }

    for sys in ["/usr/local/share/waydeck/plugins", "/usr/share/waydeck/plugins"] {
        let p = PathBuf::from(sys);
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    }

    dirs
}

pub fn user_plugin_dir() -> Option<PathBuf> {
    if let Ok(xdg) = env::var("XDG_DATA_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("waydeck/plugins"));
    }
    env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".local/share/waydeck/plugins"))
}

pub fn plugin_state_dir(plugin_id: &str) -> PathBuf {
    default_state_dir().join("plugins").join(plugin_id)
}

fn validate_plugin_id(id: &str) -> Result<()> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("invalid plugin id `{id}` (allowed: ASCII alphanumeric, `-`, `_`)");
    }
    Ok(())
}

fn resolve_entrypoint(plugin_dir: &Path, entrypoint: &str) -> Result<PathBuf> {
    let trimmed = entrypoint.trim();
    if trimmed.is_empty() {
        bail!("plugin entrypoint cannot be empty");
    }
    let rel = Path::new(trimmed);
    if rel.is_absolute() {
        bail!("plugin entrypoint `{trimmed}` must be relative to the plugin directory");
    }
    for comp in rel.components() {
        match comp {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("plugin entrypoint `{trimmed}` escapes plugin directory");
            }
            Component::CurDir | Component::Normal(_) => {}
        }
    }
    Ok(plugin_dir.join(rel))
}

fn load_single_plugin(plugin_dir: &Path, manifest_path: &Path) -> Result<InstalledPlugin> {
    let raw = std::fs::read_to_string(manifest_path)
        .with_context(|| format!("failed reading {}", manifest_path.display()))?;
    let mut manifest: PluginManifest = toml::from_str(&raw)
        .with_context(|| format!("failed parsing {}", manifest_path.display()))?;

    manifest.id = manifest.id.trim().to_owned();
    manifest.name = manifest.name.trim().to_owned();
    if manifest.name.is_empty() {
        bail!("plugin name cannot be empty");
    }
    validate_plugin_id(&manifest.id)?;

    let entrypoint_path = resolve_entrypoint(plugin_dir, &manifest.entrypoint)?;
    let cover_path = manifest
        .cover
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|rel| resolve_entrypoint(plugin_dir, rel).ok())
        .filter(|p| p.is_file());
    let entrypoint_executable = is_executable_available(&entrypoint_path.to_string_lossy());

    let missing_requires: Vec<String> = manifest
        .requires
        .iter()
        .filter(|bin| !is_executable_available(bin))
        .cloned()
        .collect();

    let available = entrypoint_executable && missing_requires.is_empty();
    let user_installed = user_plugin_dir()
        .map(|u| plugin_dir.starts_with(&u))
        .unwrap_or(false);
    let source = std::fs::read_to_string(plugin_dir.join(".waydeck-source.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<PluginSourceMeta>(&s).ok());

    Ok(InstalledPlugin {
        manifest,
        dir: plugin_dir.to_path_buf(),
        entrypoint_path,
        cover_path,
        entrypoint_executable,
        missing_requires,
        available,
        user_installed,
        source,
    })
}

pub fn plugin_registry_url() -> String {
    env::var("WAYDECK_PLUGIN_REGISTRY_URL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_PLUGIN_REGISTRY_URL.to_owned())
}

fn validate_plugin_url(url: &str) -> Result<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        bail!("invalid plugin URL");
    }
    let ok_scheme = trimmed.starts_with("https://")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("file://");
    if !ok_scheme {
        bail!("unsupported URL scheme (allowed: https://, http://, file://)");
    }
    Ok(trimmed.to_owned())
}

/// Fetch the official Waydeck plugin registry JSON from `WAYDECK_PLUGIN_REGISTRY_URL` or default.
pub fn fetch_plugin_registry(override_url: Option<&str>) -> Result<(String, PluginRegistry)> {
    let url = override_url
        .map(validate_plugin_url)
        .transpose()?
        .unwrap_or_else(plugin_registry_url);
    if !is_executable_available("curl") {
        bail!("`curl` is required to fetch the Waydeck plugin registry");
    }
    let output = Command::new("curl")
        .args(["-fsSL", "--max-time", "15", "--", &url])
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("failed executing curl for {url}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("failed fetching plugin registry from {url}: {}", stderr.trim());
    }
    let registry: PluginRegistry = serde_json::from_slice(&output.stdout)
        .with_context(|| format!("invalid plugin registry JSON from {url}"))?;
    Ok((url, registry))
}

fn looks_like_archive_url(url: &str) -> bool {
    let clean = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    clean.ends_with(".tar.gz") || clean.ends_with(".tgz") || clean.ends_with(".tar")
}

fn locate_plugin_root(stage_dir: &Path) -> Result<PathBuf> {
    if stage_dir.join("plugin.toml").is_file() {
        return Ok(stage_dir.to_path_buf());
    }
    let mut dirs = Vec::new();
    for entry in std::fs::read_dir(stage_dir)? {
        let p = entry?.path();
        if p.is_dir() {
            dirs.push(p);
        }
    }
    if dirs.len() == 1 && dirs[0].join("plugin.toml").is_file() {
        return Ok(dirs.remove(0));
    }
    bail!("repository or archive does not contain a valid `plugin.toml` at its root")
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        let meta = std::fs::symlink_metadata(&from)?;
        if meta.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if meta.is_file() {
            std::fs::copy(&from, &to)?;
            #[cfg(unix)]
            {
                let perms = meta.permissions();
                let _ = std::fs::set_permissions(&to, perms);
            }
        }
    }
    Ok(())
}

/// Download/clone and install a Waydeck plugin from a Git repo URL or `.tar.gz`/`.tgz`/`.tar` archive URL
/// into `~/.local/share/waydeck/plugins/<id>`.
pub fn install_plugin_from_url(
    url: &str,
    expected_id: Option<&str>,
    official: bool,
) -> Result<InstalledPlugin> {
    let url = validate_plugin_url(url)?;
    let base_dir =
        user_plugin_dir().ok_or_else(|| anyhow::anyhow!("cannot determine user plugin directory"))?;
    install_plugin_from_url_into(&url, &base_dir, expected_id, official)
}

pub fn install_plugin_from_url_into(
    url: &str,
    base_dir: &Path,
    expected_id: Option<&str>,
    official: bool,
) -> Result<InstalledPlugin> {
    let url = validate_plugin_url(url)?;
    std::fs::create_dir_all(base_dir)
        .with_context(|| format!("failed creating plugin directory {}", base_dir.display()))?;

    let nonce = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let stage_dir = base_dir.join(format!(".staging-{nonce}"));
    let cleanup = || {
        let _ = std::fs::remove_dir_all(&stage_dir);
    };
    std::fs::create_dir_all(&stage_dir)?;

    let fetch_res = (|| -> Result<()> {
        if looks_like_archive_url(&url) {
            if !is_executable_available("curl") || !is_executable_available("tar") {
                bail!("`curl` and `tar` are required to install archive plugins");
            }
            let archive_path = stage_dir.join("plugin-archive.tar");
            let extract_dir = stage_dir.join("extracted");
            std::fs::create_dir_all(&extract_dir)?;
            let out = Command::new("curl")
                .args(["-fsSL", "--max-time", "60", "-o"])
                .arg(&archive_path)
                .args(["--", &url])
                .stdin(Stdio::null())
                .output()
                .context("failed executing curl")?;
            if !out.status.success() {
                bail!(
                    "failed downloading plugin archive: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            let tar_flag = if url
                .split(['?', '#'])
                .next()
                .unwrap_or(&url)
                .to_ascii_lowercase()
                .ends_with(".tar")
            {
                "-xf"
            } else {
                "-xzf"
            };
            let tar_out = Command::new("tar")
                .arg(tar_flag)
                .arg(&archive_path)
                .arg("-C")
                .arg(&extract_dir)
                .arg("--no-same-owner")
                .stdin(Stdio::null())
                .output()
                .context("failed executing tar")?;
            if !tar_out.status.success() {
                bail!(
                    "failed extracting plugin archive: {}",
                    String::from_utf8_lossy(&tar_out.stderr).trim()
                );
            }
            let _ = std::fs::remove_file(&archive_path);
            let root = locate_plugin_root(&extract_dir)?;
            let normalized = stage_dir.join("payload");
            copy_dir_recursive(&root, &normalized)?;
        } else {
            if !is_executable_available("git") {
                bail!("`git` is required to install plugins from Git repositories");
            }
            let clone_dir = stage_dir.join("repo");
            let out = Command::new("git")
                .args(["clone", "--depth", "1", "--", &url])
                .arg(&clone_dir)
                .env("GIT_TERMINAL_PROMPT", "0")
                .stdin(Stdio::null())
                .output()
                .context("failed executing git clone")?;
            if !out.status.success() {
                bail!(
                    "failed cloning plugin repository: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            let root = locate_plugin_root(&clone_dir)?;
            let normalized = stage_dir.join("payload");
            copy_dir_recursive(&root, &normalized)?;
        }
        Ok(())
    })();

    if let Err(e) = fetch_res {
        cleanup();
        return Err(e);
    }

    let payload_dir = stage_dir.join("payload");
    let manifest_path = payload_dir.join("plugin.toml");
    let staged_plugin = match load_single_plugin(&payload_dir, &manifest_path) {
        Ok(p) => p,
        Err(e) => {
            cleanup();
            return Err(e);
        }
    };

    if let Some(exp) = expected_id
        && !exp.trim().is_empty()
        && staged_plugin.manifest.id != exp.trim()
    {
        cleanup();
        bail!(
            "plugin id mismatch: expected `{}`, got `{}`",
            exp.trim(),
            staged_plugin.manifest.id
        );
    }

    let source_meta = PluginSourceMeta {
        url: url.clone(),
        official,
    };
    if let Ok(meta_json) = serde_json::to_string_pretty(&source_meta) {
        let _ = std::fs::write(payload_dir.join(".waydeck-source.json"), meta_json);
    }

    let target_dir = base_dir.join(&staged_plugin.manifest.id);
    let backup_dir = base_dir.join(format!(".backup-{nonce}"));
    let had_existing = target_dir.exists();
    if had_existing {
        std::fs::rename(&target_dir, &backup_dir).with_context(|| {
            format!("failed moving existing plugin {} aside", target_dir.display())
        })?;
    }

    if let Err(e) = std::fs::rename(&payload_dir, &target_dir) {
        if had_existing {
            let _ = std::fs::rename(&backup_dir, &target_dir);
        }
        cleanup();
        return Err(e).with_context(|| {
            format!("failed installing plugin into {}", target_dir.display())
        });
    }

    if had_existing {
        let _ = std::fs::remove_dir_all(&backup_dir);
    }
    cleanup();

    let installed = load_single_plugin(&target_dir, &target_dir.join("plugin.toml"))?;
    info!(
        id = %installed.manifest.id,
        version = %installed.manifest.version,
        url = %url,
        official,
        dir = %target_dir.display(),
        "installed Waydeck plugin"
    );
    Ok(installed)
}

/// Partial update payload for configuring an existing user-installed plugin's `plugin.toml`.
#[derive(Debug, Clone, Default)]
pub struct PluginManifestPatch {
    pub name: Option<String>,
    pub version: Option<String>,
    pub kind: Option<PluginKind>,
    pub category: Option<String>,
    pub description: Option<String>,
    pub cover: Option<Option<String>>,
    pub entrypoint: Option<String>,
    pub args: Option<Vec<String>>,
    pub env: Option<BTreeMap<String, String>>,
    pub requires: Option<Vec<String>>,
    pub isolated_dbus: Option<bool>,
    pub author: Option<Option<String>>,
    pub homepage: Option<Option<String>>,
}

/// Create (or overwrite) a local user plugin under `~/.local/share/waydeck/plugins/<id>`.
pub fn create_user_plugin(
    manifest: PluginManifest,
    entrypoint_script: Option<&str>,
    overwrite: bool,
) -> Result<InstalledPlugin> {
    let base_dir =
        user_plugin_dir().ok_or_else(|| anyhow::anyhow!("cannot determine user plugin directory"))?;
    create_user_plugin_in(&base_dir, manifest, entrypoint_script, overwrite)
}

pub fn create_user_plugin_in(
    base_dir: &Path,
    mut manifest: PluginManifest,
    entrypoint_script: Option<&str>,
    overwrite: bool,
) -> Result<InstalledPlugin> {
    manifest.id = manifest.id.trim().to_owned();
    manifest.name = manifest.name.trim().to_owned();
    manifest.entrypoint = manifest.entrypoint.trim().to_owned();
    validate_plugin_id(&manifest.id)?;
    if manifest.name.is_empty() {
        bail!("plugin name cannot be empty");
    }
    let target_dir = base_dir.join(&manifest.id);
    if target_dir.exists() && !overwrite {
        bail!(
            "plugin `{}` already exists in {} (set overwrite=true or use configure_plugin)",
            manifest.id,
            base_dir.display()
        );
    }

    let entry_path = resolve_entrypoint(&target_dir, &manifest.entrypoint)?;
    if let Some(ref cov) = manifest.cover
        && !cov.trim().is_empty()
    {
        let _ = resolve_entrypoint(&target_dir, cov)?;
    }

    std::fs::create_dir_all(&target_dir)
        .with_context(|| format!("failed creating plugin dir {}", target_dir.display()))?;

    if let Some(script) = entrypoint_script {
        if let Some(parent) = entry_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&entry_path, script)
            .with_context(|| format!("failed writing plugin entrypoint {}", entry_path.display()))?;
        let mut perms = std::fs::metadata(&entry_path)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&entry_path, perms)?;
    }

    let manifest_path = target_dir.join("plugin.toml");
    let toml_text =
        toml::to_string_pretty(&manifest).context("failed serializing plugin.toml")?;
    std::fs::write(&manifest_path, toml_text)
        .with_context(|| format!("failed writing {}", manifest_path.display()))?;

    let loaded = load_single_plugin(&target_dir, &manifest_path)?;
    info!(
        id = %loaded.manifest.id,
        version = %loaded.manifest.version,
        dir = %target_dir.display(),
        "created local user Waydeck plugin"
    );
    Ok(loaded)
}

/// Update `plugin.toml` (and optionally the entrypoint script) of an existing user-installed plugin.
pub fn update_user_plugin(
    id: &str,
    patch: PluginManifestPatch,
    entrypoint_script: Option<&str>,
) -> Result<InstalledPlugin> {
    validate_plugin_id(id)?;
    let base_dir =
        user_plugin_dir().ok_or_else(|| anyhow::anyhow!("cannot determine user plugin directory"))?;
    update_user_plugin_in(&base_dir, id, patch, entrypoint_script)
}

pub fn update_user_plugin_in(
    base_dir: &Path,
    id: &str,
    patch: PluginManifestPatch,
    entrypoint_script: Option<&str>,
) -> Result<InstalledPlugin> {
    validate_plugin_id(id)?;
    let target_dir = base_dir.join(id);
    let manifest_path = target_dir.join("plugin.toml");
    if !manifest_path.is_file() {
        bail!(
            "user-installed plugin `{id}` not found in {} (system plugins cannot be edited in place)",
            base_dir.display()
        );
    }
    let old_raw = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("failed reading {}", manifest_path.display()))?;
    let mut manifest: PluginManifest = toml::from_str(&old_raw)
        .with_context(|| format!("failed parsing {}", manifest_path.display()))?;

    if let Some(name) = patch.name {
        let trimmed = name.trim().to_owned();
        if trimmed.is_empty() {
            bail!("plugin name cannot be empty");
        }
        manifest.name = trimmed;
    }
    if let Some(version) = patch.version {
        let trimmed = version.trim().to_owned();
        if !trimmed.is_empty() {
            manifest.version = trimmed;
        }
    }
    if let Some(kind) = patch.kind {
        manifest.kind = kind;
    }
    if let Some(category) = patch.category {
        let trimmed = category.trim().to_owned();
        if !trimmed.is_empty() {
            manifest.category = trimmed;
        }
    }
    if let Some(description) = patch.description {
        manifest.description = description.trim().to_owned();
    }
    if let Some(cover) = patch.cover {
        let cleaned = cover.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        if let Some(ref c) = cleaned {
            let _ = resolve_entrypoint(&target_dir, c)?;
        }
        manifest.cover = cleaned;
    }
    if let Some(entrypoint) = patch.entrypoint {
        let trimmed = entrypoint.trim().to_owned();
        let _ = resolve_entrypoint(&target_dir, &trimmed)?;
        manifest.entrypoint = trimmed;
    }
    if let Some(args) = patch.args {
        manifest.args = args;
    }
    if let Some(env) = patch.env {
        manifest.env = env;
    }
    if let Some(requires) = patch.requires {
        manifest.requires = requires;
    }
    if let Some(isolated_dbus) = patch.isolated_dbus {
        manifest.isolated_dbus = isolated_dbus;
    }
    if let Some(author) = patch.author {
        manifest.author = author.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
    }
    if let Some(homepage) = patch.homepage {
        manifest.homepage = homepage.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
    }

    let entry_path = resolve_entrypoint(&target_dir, &manifest.entrypoint)?;
    if let Some(script) = entrypoint_script {
        if let Some(parent) = entry_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&entry_path, script)
            .with_context(|| format!("failed writing plugin entrypoint {}", entry_path.display()))?;
        let mut perms = std::fs::metadata(&entry_path)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&entry_path, perms)?;
    }

    let new_raw = toml::to_string_pretty(&manifest).context("failed serializing plugin.toml")?;
    std::fs::write(&manifest_path, &new_raw)
        .with_context(|| format!("failed writing {}", manifest_path.display()))?;

    match load_single_plugin(&target_dir, &manifest_path) {
        Ok(loaded) => {
            info!(
                id = %loaded.manifest.id,
                version = %loaded.manifest.version,
                dir = %target_dir.display(),
                "updated local user Waydeck plugin"
            );
            Ok(loaded)
        }
        Err(e) => {
            let _ = std::fs::write(&manifest_path, old_raw);
            Err(e)
        }
    }
}

/// Remove a user-installed plugin directory safely. Refuses to remove system plugins.
pub fn uninstall_plugin(id: &str) -> Result<()> {
    validate_plugin_id(id)?;
    let base_dir =
        user_plugin_dir().ok_or_else(|| anyhow::anyhow!("cannot determine user plugin directory"))?;
    uninstall_plugin_from(&base_dir, id)
}

pub fn uninstall_plugin_from(base_dir: &Path, id: &str) -> Result<()> {
    validate_plugin_id(id)?;
    let target = base_dir.join(id);
    if !target.exists() {
        bail!("user-installed plugin `{id}` not found in {}", base_dir.display());
    }
    std::fs::remove_dir_all(&target)
        .with_context(|| format!("failed removing plugin directory {}", target.display()))?;
    info!(id = %id, dir = %target.display(), "uninstalled user Waydeck plugin");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn make_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "waydeck-plugin-test-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_exec(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    #[test]
    fn discovers_valid_plugin_and_checks_requires() {
        let root = make_temp_dir("valid");
        let pdir = root.join("kde-desktop");
        std::fs::create_dir_all(&pdir).unwrap();
        write_exec(&pdir.join("start.sh"), "#!/bin/sh\nexit 0\n");
        std::fs::write(
            pdir.join("plugin.toml"),
            r#"
id = "kde-desktop"
name = "KDE Plasma Desktop"
version = "0.1.0"
kind = "desktop"
category = "Desktop"
description = "Nested KDE Plasma"
entrypoint = "start.sh"
requires = ["sh"]
"#,
        )
        .unwrap();

        let cat = PluginCatalog::load_from_dirs(vec![root.clone()]);
        assert_eq!(cat.plugins().len(), 1);
        let p = cat.find("kde-desktop").unwrap();
        assert_eq!(p.manifest.name, "KDE Plasma Desktop");
        assert_eq!(p.manifest.kind, PluginKind::Desktop);
        assert!(p.entrypoint_executable);
        assert!(p.missing_requires.is_empty());
        assert!(p.available);

        let entry = p.to_app_entry();
        assert_eq!(entry.id, "kde-desktop");
        assert!(entry.env.contains_key("WAYDECK_PLUGIN_DIR"));
        assert!(entry.env.contains_key("WAYDECK_PLUGIN_STATE_DIR"));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn high_priority_dir_shadows_duplicate_plugin_id() {
        let hi = make_temp_dir("prio-hi");
        let lo = make_temp_dir("prio-lo");

        for (root, ver) in [(&hi, "2.0.0"), (&lo, "1.0.0")] {
            let pdir = root.join("demo");
            std::fs::create_dir_all(&pdir).unwrap();
            write_exec(&pdir.join("run.sh"), "#!/bin/sh\n");
            std::fs::write(
                pdir.join("plugin.toml"),
                format!(
                    "id = \"demo\"\nname = \"Demo\"\nversion = \"{ver}\"\nentrypoint = \"run.sh\"\n"
                ),
            )
            .unwrap();
        }

        let cat = PluginCatalog::load_from_dirs(vec![hi.clone(), lo.clone()]);
        assert_eq!(cat.plugins().len(), 1);
        assert_eq!(cat.find("demo").unwrap().manifest.version, "2.0.0");

        let _ = std::fs::remove_dir_all(hi);
        let _ = std::fs::remove_dir_all(lo);
    }

    #[test]
    fn rejects_path_traversal_and_tracks_missing_requires() {
        let root = make_temp_dir("security");

        let bad = root.join("bad");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(
            bad.join("plugin.toml"),
            "id = \"bad\"\nname = \"Bad\"\nentrypoint = \"../../bin/sh\"\n",
        )
        .unwrap();

        let missing = root.join("missing-dep");
        std::fs::create_dir_all(&missing).unwrap();
        write_exec(&missing.join("run.sh"), "#!/bin/sh\n");
        std::fs::write(
            missing.join("plugin.toml"),
            "id = \"missing-dep\"\nname = \"Missing\"\nentrypoint = \"run.sh\"\nrequires = [\"definitely_nonexistent_waydeck_bin_12345\"]\n",
        )
        .unwrap();

        let cat = PluginCatalog::load_from_dirs(vec![root.clone()]);
        assert!(cat.find("bad").is_none());
        let p = cat.find("missing-dep").unwrap();
        assert!(!p.available);
        assert_eq!(
            p.missing_requires,
            vec!["definitely_nonexistent_waydeck_bin_12345".to_owned()]
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn installs_from_tar_gz_and_uninstalls_cleanly() {
        let work = make_temp_dir("install-tar");
        let src = work.join("demo-plugin-src");
        let dest = work.join("installed");
        std::fs::create_dir_all(&src).unwrap();
        write_exec(&src.join("run.sh"), "#!/bin/sh\nexit 0\n");
        std::fs::write(
            src.join("plugin.toml"),
            r#"
id = "demo-tar"
name = "Demo Tar Plugin"
version = "1.2.3"
kind = "desktop"
entrypoint = "run.sh"
requires = ["sh"]
"#,
        )
        .unwrap();

        let archive = work.join("demo-tar.tar.gz");
        let status = Command::new("tar")
            .args(["-czf"])
            .arg(&archive)
            .arg("-C")
            .arg(&work)
            .arg("demo-plugin-src")
            .status()
            .unwrap();
        assert!(status.success());

        let url = format!("file://{}", archive.display());
        let installed = install_plugin_from_url_into(&url, &dest, Some("demo-tar"), true).unwrap();
        assert_eq!(installed.manifest.id, "demo-tar");
        assert_eq!(installed.manifest.version, "1.2.3");
        assert!(installed.available);
        assert!(installed.source.as_ref().is_some_and(|s| s.official));

        let err = install_plugin_from_url_into(&url, &dest, Some("wrong-id"), false);
        assert!(err.is_err());

        uninstall_plugin_from(&dest, "demo-tar").unwrap();
        assert!(!dest.join("demo-tar").exists());

        let _ = std::fs::remove_dir_all(work);
    }

    #[test]
    fn creates_configures_and_uninstalls_local_user_plugin() {
        let base = make_temp_dir("create-config");
        let manifest = PluginManifest {
            id: "custom-session".into(),
            name: "Custom Session".into(),
            version: "0.1.0".into(),
            kind: PluginKind::Session,
            category: "Session".into(),
            description: "Initial description".into(),
            cover: None,
            entrypoint: "launch.sh".into(),
            args: vec!["--flag".into()],
            env: BTreeMap::from([("FOO".into(), "bar".into())]),
            requires: vec!["sh".into()],
            isolated_dbus: true,
            author: Some("agent".into()),
            homepage: None,
        };

        let created = create_user_plugin_in(
            &base,
            manifest.clone(),
            Some("#!/bin/sh\necho hello\n"),
            false,
        )
        .unwrap();
        assert_eq!(created.manifest.id, "custom-session");
        assert!(created.entrypoint_executable);
        assert!(created.available);

        // Duplicate create without overwrite fails
        assert!(create_user_plugin_in(&base, manifest, None, false).is_err());

        // Configure plugin manifest & script
        let updated = update_user_plugin_in(
            &base,
            "custom-session",
            PluginManifestPatch {
                name: Some("Custom Session v2".into()),
                version: Some("0.2.0".into()),
                env: Some(BTreeMap::from([("FOO".into(), "baz".into())])),
                ..Default::default()
            },
            Some("#!/bin/sh\necho updated\n"),
        )
        .unwrap();
        assert_eq!(updated.manifest.name, "Custom Session v2");
        assert_eq!(updated.manifest.version, "0.2.0");
        assert_eq!(updated.manifest.env.get("FOO").map(String::as_str), Some("baz"));
        assert!(updated.available);

        // Rejects path traversal in entrypoint update
        let bad = update_user_plugin_in(
            &base,
            "custom-session",
            PluginManifestPatch {
                entrypoint: Some("../../bin/sh".into()),
                ..Default::default()
            },
            None,
        );
        assert!(bad.is_err());

        uninstall_plugin_from(&base, "custom-session").unwrap();
        assert!(!base.join("custom-session").exists());
        let _ = std::fs::remove_dir_all(base);
    }
}
