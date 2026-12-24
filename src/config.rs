//! BurnCloud Node configuration. The previous executable used OLAMA_
//! (one L). Never consume OLLAMA_ variables from a separate installation.
use anyhow::{Context, Result, ensure};
use std::{
    env::{self, VarError},
    ffi::OsString,
    path::{Path, PathBuf},
};

fn lookup(key: &str, read: impl Fn(&str) -> Option<OsString>) -> Option<OsString> {
    read(key).or_else(|| {
        let suffix = key.strip_prefix("BURNCLOUD_")?;
        read(&format!("OLAMA_{suffix}"))
    })
}

pub fn var_os(key: &str) -> Option<OsString> {
    lookup(key, |name| env::var_os(name))
}

pub fn var(key: &str) -> Result<String, VarError> {
    var_os(key)
        .ok_or(VarError::NotPresent)?
        .into_string()
        .map_err(VarError::NotUnicode)
}

// Keep each registry URL and its token in the same namespace. In particular,
// changing just the new URL must never forward a token for an old host.
fn registry_pair(
    read: impl Fn(&str) -> Option<OsString>,
) -> Result<(Option<String>, Option<String>)> {
    for prefix in ["BURNCLOUD", "OLAMA"] {
        let Some(base) = read(&format!("{prefix}_REGISTRY")) else {
            continue;
        };
        let url = base
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid {prefix}_REGISTRY"))?;
        let token = if url == "off" {
            None
        } else {
            read(&format!("{prefix}_REGISTRY_TOKEN")).and_then(|v| v.into_string().ok())
        };
        return Ok((Some(url), token));
    }
    Ok((None, None))
}

pub fn registry() -> Result<(Option<String>, Option<String>)> {
    registry_pair(|name| env::var_os(name))
}

fn default_models(home: &Path) -> Result<PathBuf> {
    let current = home.join(".burncloud/models");
    let previous = home.join(".olama/models");
    // Use the old directory in place so the daemon lock, peer identity,
    // grants and partial downloads stay together. Never move or merge files.
    if !current.try_exists()? && previous.try_exists()? {
        ensure!(previous.is_dir(), "legacy model path is not a directory");
        return Ok(previous);
    }
    Ok(current)
}

pub fn models() -> Result<PathBuf> {
    if let Some(dir) = var_os("BURNCLOUD_MODELS") {
        ensure!(!dir.is_empty(), "BURNCLOUD_MODELS must not be empty");
        return Ok(PathBuf::from(dir));
    }
    default_models(&env::home_dir().context("set BURNCLOUD_MODELS to a writable directory")?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn prefers_burncloud_but_never_reads_ollama_settings() {
        let get = |name: &str| match name {
            "BURNCLOUD_HOST" => Some("current".into()),
            "OLAMA_HOST" | "OLAMA_MODELS" => Some("previous".into()),
            "OLLAMA_DEBUG" => Some("unrelated".into()),
            _ => None,
        };
        assert_eq!(lookup("BURNCLOUD_HOST", get), Some("current".into()));
        assert_eq!(lookup("BURNCLOUD_MODELS", get), Some("previous".into()));
        assert_eq!(lookup("BURNCLOUD_DEBUG", get), None);
    }

    #[test]
    fn url_and_token_must_belong_to_the_same_configuration() -> Result<()> {
        let legacy = |name: &str| match name {
            "OLAMA_REGISTRY" => Some("https://old.test".into()),
            "OLAMA_REGISTRY_TOKEN" => Some("previous".into()),
            _ => None,
        };
        let changed = |name: &str| match name {
            "BURNCLOUD_REGISTRY" => Some("https://new.test".into()),
            _ => legacy(name),
        };
        assert_eq!(
            registry_pair(legacy)?,
            (Some("https://old.test".into()), Some("previous".into()))
        );
        assert_eq!(
            registry_pair(changed)?,
            (Some("https://new.test".into()), None)
        );
        assert_eq!(
            registry_pair(|key| if key == "BURNCLOUD_REGISTRY_TOKEN" {
                Some("new".into())
            } else {
                legacy(key)
            })?
            .1,
            Some("previous".into())
        );
        assert_eq!(
            registry_pair(|key| if key == "BURNCLOUD_REGISTRY" {
                Some("off".into())
            } else {
                legacy(key)
            })?,
            (Some("off".into()), None)
        );
        Ok(())
    }

    #[test]
    fn prior_models_are_reused_without_moving_or_combining_stores() -> Result<()> {
        let root = tempdir()?;
        let home = root.path();
        let current = home.join(".burncloud/models");
        let old = home.join(".olama/models");
        std::fs::create_dir_all(home.join(".ollama/models"))?;
        assert_eq!(default_models(home)?, current);
        std::fs::create_dir_all(old.join("blobs"))?;
        let marker = old.join("blobs/unit.partial");
        std::fs::write(&marker, b"resume")?;
        assert_eq!(default_models(home)?, old);
        assert!(!current.exists());
        std::fs::create_dir_all(&current)?;
        assert_eq!(default_models(home)?, current);
        assert_eq!(std::fs::read(marker)?, b"resume");
        Ok(())
    }
}
