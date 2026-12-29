//! Shared resolution of the Kalari SQLite database path.
//!
//! Kept in the library so CLI commands and adapter bypass checks agree on
//! what an omitted `--db` argument means.

use std::path::PathBuf;

/// Resolve the default database path from `KALARI_DB_PATH` or OS data dirs.
pub fn default_db_path() -> Result<PathBuf, String> {
    if let Some(env_path) = std::env::var_os("KALARI_DB_PATH")
        && !env_path.is_empty()
    {
        return Ok(PathBuf::from(env_path));
    }

    #[cfg(windows)]
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA")
        && !local_app_data.is_empty()
    {
        return Ok(PathBuf::from(local_app_data)
            .join("kalari")
            .join("kalari.db"));
    }

    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return Ok(PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("kalari")
            .join("kalari.db"));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME")
            && !xdg.is_empty()
        {
            return Ok(PathBuf::from(xdg).join("kalari").join("kalari.db"));
        }
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            return Ok(PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("kalari")
                .join("kalari.db"));
        }
    }

    Err(
        "could not determine Kalari database path from OS data directory; pass --db <path> or set KALARI_DB_PATH"
            .to_string(),
    )
}

/// Resolve an explicit `--db` value or fall back to [`default_db_path`].
pub fn resolve_db_path(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    match explicit {
        Some(path) => Ok(path),
        None => default_db_path(),
    }
}

/// Ensure the parent directory of a database path exists.
pub fn create_parent_dir(db_path: PathBuf) -> Result<PathBuf, String> {
    if let Some(parent) = db_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|err| {
            format!(
                "failed to create database directory '{}': {err}",
                parent.display()
            )
        })?;
    }
    Ok(db_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_db_path_wins() {
        let path = PathBuf::from("explicit/kalari.db");
        assert_eq!(resolve_db_path(Some(path.clone())).unwrap(), path);
    }

    #[test]
    fn create_parent_dir_creates_missing_parents() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = dir.path().join("nested").join("kalari.db");
        let resolved = create_parent_dir(db.clone()).unwrap();
        assert_eq!(resolved, db);
        assert!(db.parent().unwrap().is_dir());
    }
}
