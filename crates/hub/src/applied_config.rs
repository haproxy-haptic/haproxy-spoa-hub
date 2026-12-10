//! Which config file content the running hub was built from. Reloads use it
//! to skip byte-identical rewrites; `GET /ready` uses it to report whether
//! the hub runs the config currently on disk.

use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::Mutex,
};

use sha2::{Digest, Sha256};

use crate::{config::PluginConfig, plugin_loader::LoadedPlugin};

type Sha256Digest = [u8; 32];

struct Applied {
    digest: Sha256Digest,
    failed_plugins: Vec<String>,
}

pub struct AppliedConfig {
    path: PathBuf,
    applied: Mutex<Option<Applied>>,
}

impl AppliedConfig {
    #[must_use]
    pub fn new(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            applied: Mutex::new(None),
        }
    }

    /// Record that the active registry was built from `bytes`. Any
    /// `failed_plugins` keep the hub unready.
    pub fn record(&self, bytes: &[u8], failed_plugins: Vec<String>) {
        *self.lock() = Some(Applied {
            digest: sha256(bytes),
            failed_plugins,
        });
    }

    #[must_use]
    pub fn matches(&self, bytes: &[u8]) -> bool {
        self.lock()
            .as_ref()
            .is_some_and(|a| a.digest == sha256(bytes))
    }

    /// `Ok` with the applied digest when the hub runs the config file's current
    /// content with every configured plugin; otherwise `Err` with the reason.
    /// Reads the config file, so call it off the async workers.
    ///
    /// # Errors
    ///
    /// The reason the hub is not ready.
    pub fn readiness(&self) -> Result<String, String> {
        let on_disk = std::fs::read(&self.path)
            .map_err(|e| format!("cannot read {}: {e}", self.path.display()))?;
        let guard = self.lock();
        let applied = guard.as_ref().ok_or("no config applied yet")?;
        let on_disk = sha256(&on_disk);
        if applied.digest != on_disk {
            return Err(format!(
                "config on disk (sha256:{}) is not applied; running sha256:{}",
                hex(&on_disk),
                hex(&applied.digest)
            ));
        }
        if !applied.failed_plugins.is_empty() {
            return Err(format!(
                "plugins failed to load: {}",
                applied.failed_plugins.join(", ")
            ));
        }
        Ok(format!("sha256:{}", hex(&applied.digest)))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Applied>> {
        self.applied
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Names of the `configured` plugins missing from `loaded`.
#[must_use]
pub fn failed_plugins(configured: &[PluginConfig], loaded: &[LoadedPlugin]) -> Vec<String> {
    configured
        .iter()
        .filter(|c| !loaded.iter().any(|p| p.name == c.name))
        .map(|c| c.name.clone())
        .collect()
}

fn sha256(bytes: &[u8]) -> Sha256Digest {
    Sha256::digest(bytes).into()
}

fn hex(digest: &Sha256Digest) -> String {
    digest.iter().fold(String::with_capacity(64), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::test_support::plugin_config;

    fn applied_to(dir: &tempfile::TempDir, content: &[u8]) -> AppliedConfig {
        let path = dir.path().join("config.toml");
        fs::write(&path, content).unwrap();
        let applied = AppliedConfig::new(&path);
        applied.record(content, Vec::new());
        applied
    }

    #[test]
    fn ready_when_the_file_holds_the_applied_content() {
        let dir = tempfile::tempdir().unwrap();
        let applied = applied_to(&dir, b"a");
        assert_eq!(
            applied.readiness(),
            Ok(format!("sha256:{}", hex(&sha256(b"a"))))
        );
    }

    #[test]
    fn unready_before_any_config_is_applied() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, b"a").unwrap();
        assert!(AppliedConfig::new(&path).readiness().is_err());
    }

    #[test]
    fn unready_while_a_changed_file_is_not_applied() {
        let dir = tempfile::tempdir().unwrap();
        let applied = applied_to(&dir, b"a");
        fs::write(dir.path().join("config.toml"), b"b").unwrap();
        assert!(applied.readiness().unwrap_err().contains("not applied"));
    }

    #[test]
    fn unready_when_the_file_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let applied = applied_to(&dir, b"a");
        fs::remove_file(dir.path().join("config.toml")).unwrap();
        assert!(applied.readiness().unwrap_err().contains("cannot read"));
    }

    #[test]
    fn unready_when_a_configured_plugin_failed_to_load() {
        let dir = tempfile::tempdir().unwrap();
        let applied = applied_to(&dir, b"a");
        let configured = [plugin_config("waf", "libwaf.so", &["check"], 100)];
        applied.record(b"a", failed_plugins(&configured, &[]));
        assert_eq!(
            applied.readiness(),
            Err("plugins failed to load: waf".to_owned())
        );
    }

    #[test]
    fn matches_only_the_applied_content() {
        let dir = tempfile::tempdir().unwrap();
        let applied = applied_to(&dir, b"a");
        assert!(applied.matches(b"a"));
        assert!(!applied.matches(b"a "));
        assert!(!AppliedConfig::new(dir.path()).matches(b"a"));
    }
}
