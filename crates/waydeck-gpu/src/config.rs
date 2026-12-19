//! Persisted GPU / encoder selection (`~/.config/waydeck/gpu.toml`).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::types::EncoderBackend;

pub const AUTO: &str = "auto";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuConfig {
    /// `auto` or a stable GPU id / DRM node / PCI address / `vulkan:<index>`.
    #[serde(default = "default_auto")]
    pub device: String,
    /// `auto`, `vulkan`, `vaapi` (plus reserved `nvenc` / `qsv` names known to config).
    #[serde(default = "default_auto")]
    pub backend: String,
}

fn default_auto() -> String {
    AUTO.to_owned()
}

impl Default for GpuConfig {
    fn default() -> Self {
        Self {
            device: default_auto(),
            backend: default_auto(),
        }
    }
}

pub fn default_gpu_config_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("WAYDECK_GPU_CONFIG")
        && !explicit.trim().is_empty()
    {
        return PathBuf::from(explicit);
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("waydeck/gpu.toml");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(".config/waydeck/gpu.toml");
    }
    PathBuf::from("/tmp/waydeck-gpu.toml")
}

impl GpuConfig {
    pub fn new(device: impl Into<String>, backend: impl Into<String>) -> Self {
        Self {
            device: device.into(),
            backend: backend.into(),
        }
        .normalized()
    }

    /// Normalize whitespace / casing and fall back to `auto` for unknown backend names.
    pub fn normalized(mut self) -> Self {
        self.device = self.device.trim().to_owned();
        if self.device.is_empty() || self.device.eq_ignore_ascii_case(AUTO) {
            self.device = AUTO.to_owned();
        }
        self.backend = self.backend.trim().to_ascii_lowercase();
        if self.backend.is_empty() || self.backend == AUTO {
            self.backend = AUTO.to_owned();
        } else if let Some(parsed) = EncoderBackend::parse_str(&self.backend) {
            self.backend = parsed.as_str().to_owned();
        } else {
            warn!(
                backend = %self.backend,
                "unknown GPU encoder backend in config; falling back to auto"
            );
            self.backend = AUTO.to_owned();
        }
        self
    }

    pub fn requested_backend(&self) -> Option<EncoderBackend> {
        if self.backend == AUTO || self.backend.trim().is_empty() {
            None
        } else {
            EncoderBackend::parse_str(&self.backend)
        }
    }

    pub fn load(path: Option<&Path>) -> Self {
        let p = path
            .map(PathBuf::from)
            .unwrap_or_else(default_gpu_config_path);
        match std::fs::read_to_string(&p) {
            Ok(raw) => match toml::from_str::<GpuConfig>(&raw) {
                Ok(cfg) => cfg.normalized(),
                Err(e) => {
                    warn!(path = %p.display(), error = %e, "failed to parse gpu.toml; using auto selection");
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, path: Option<&Path>) -> Result<PathBuf> {
        let p = path
            .map(PathBuf::from)
            .unwrap_or_else(default_gpu_config_path);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create dir {}", parent.display()))?;
        }
        let cfg = self.clone().normalized();
        let body = toml::to_string_pretty(&cfg).context("failed to serialize gpu.toml")?;
        std::fs::write(&p, body).with_context(|| format!("failed to write {}", p.display()))?;
        Ok(p)
    }
}
