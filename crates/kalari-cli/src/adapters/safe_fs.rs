//! Directory-relative file operations that refuse symlink traversal.
//!
//! Restore and connect only touch agent configs beneath the project root and
//! backups beneath the Kalari state directory. Every path component is opened
//! relative to a capability rooted at that directory with symlink following
//! disabled, so a linked parent directory cannot redirect writes or deletes.

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn absolute(path: &Path) -> Result<PathBuf, String> {
    std::path::absolute(path).map_err(|err| format!("cannot resolve '{}': {err}", path.display()))
}

fn relative_under(root: &Path, path: &Path) -> Result<(PathBuf, Vec<OsString>), String> {
    let root_abs = absolute(root)?;
    let path_abs = absolute(path)?;
    let relative = path_abs.strip_prefix(&root_abs).map_err(|_| {
        format!(
            "path '{}' is outside '{}'",
            path_abs.display(),
            root_abs.display()
        )
    })?;
    let mut names = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(name) => names.push(name.to_os_string()),
            Component::CurDir => {}
            _ => {
                return Err(format!(
                    "path '{}' contains an unsupported component",
                    path.display()
                ));
            }
        }
    }
    if names.is_empty() {
        return Err(format!("path '{}' names a directory", path.display()));
    }
    Ok((root_abs, names))
}

fn open_parent_dir(
    root_abs: &Path,
    ancestors: &[OsString],
    create: bool,
) -> Result<Dir, std::io::Error> {
    let mut dir = Dir::open_ambient_dir(root_abs, ambient_authority()).map_err(|err| {
        std::io::Error::new(
            err.kind(),
            format!("cannot open '{}': {err}", root_abs.display()),
        )
    })?;
    let mut display = root_abs.to_path_buf();
    for name in ancestors {
        display.push(name);
        reject_reparse_point(&display)
            .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message))?;
        match dir.open_dir_nofollow(name) {
            Ok(next) => dir = next,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && create => {
                match dir.create_dir(name) {
                    Ok(()) => {}
                    Err(create_err) if create_err.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(create_err) => {
                        return Err(std::io::Error::new(
                            create_err.kind(),
                            format!("cannot create '{}': {create_err}", display.display()),
                        ));
                    }
                }
                dir = dir.open_dir_nofollow(name).map_err(|open_err| {
                    std::io::Error::new(
                        open_err.kind(),
                        format!(
                            "refusing to traverse symlink or non-directory path '{}': {open_err}",
                            display.display()
                        ),
                    )
                })?;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(std::io::Error::new(
                    err.kind(),
                    format!("'{}' does not exist", display.display()),
                ));
            }
            Err(err) => {
                return Err(std::io::Error::new(
                    err.kind(),
                    format!(
                        "refusing to traverse symlink or non-directory path '{}': {err}",
                        display.display()
                    ),
                ));
            }
        }
    }
    Ok(dir)
}

fn split_target(root: &Path, path: &Path) -> Result<(PathBuf, OsString, Vec<OsString>), String> {
    let (root_abs, mut names) = relative_under(root, path)?;
    let file_name = names
        .pop()
        .ok_or_else(|| format!("path '{}' names a directory", path.display()))?;
    Ok((root_abs, file_name, names))
}

fn reject_reparse_point(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 => {
                return Err(format!(
                    "refusing to traverse symlink or reparse point path '{}'",
                    path.display()
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("cannot inspect '{}': {err}", path.display())),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
    }
    Ok(())
}

fn check_regular_or_absent(
    parent: &Dir,
    file_name: &Path,
    original: &Path,
) -> Result<bool, String> {
    reject_reparse_point(original)?;
    match parent.symlink_metadata(file_name) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing to follow symlink path '{}'",
                    original.display()
                ));
            }
            if !meta.is_file() {
                return Err(format!(
                    "refusing to operate on non-file path '{}'",
                    original.display()
                ));
            }
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!("cannot inspect '{}': {err}", original.display())),
    }
}

/// Read an optional raw byte file beneath `root`, refusing links or missing
/// intermediate directories.
pub(crate) fn read_bytes_optional_beneath(
    root: &Path,
    path: &Path,
) -> Result<Option<Vec<u8>>, String> {
    let (root_abs, file_name, ancestors) = split_target(root, path)?;
    let file_name_path = Path::new(&file_name);
    let parent = match open_parent_dir(&root_abs, &ancestors, false) {
        Ok(dir) => dir,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };
    if !check_regular_or_absent(&parent, file_name_path, path)? {
        return Ok(None);
    }
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let mut file = match parent.open_with(&file_name, &options) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(format!(
                "cannot read '{}' without following symlinks: {err}",
                path.display()
            ));
        }
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|err| format!("cannot read '{}': {err}", path.display()))?;
    Ok(Some(bytes))
}

/// Read an optional UTF-8 file beneath `root`, refusing links or missing
/// intermediate directories.
pub(crate) fn read_optional_beneath(root: &Path, path: &Path) -> Result<Option<String>, String> {
    let Some(bytes) = read_bytes_optional_beneath(root, path)? else {
        return Ok(None);
    };
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|err| format!("cannot read '{}' as UTF-8: {err}", path.display()))
}

/// Atomically replace `path` beneath `root` using directory-relative
/// operations, refusing links in any parent or at the final path.
pub(crate) fn write_atomic_beneath(root: &Path, path: &Path, bytes: &[u8]) -> Result<(), String> {
    let (root_abs, file_name, ancestors) = split_target(root, path)?;
    let file_name_path = Path::new(&file_name);
    let parent = open_parent_dir(&root_abs, &ancestors, true)
        .map_err(|err| format!("cannot prepare parent of '{}': {err}", path.display()))?;
    check_regular_or_absent(&parent, file_name_path, path)?;

    let mut tmp_path = None;
    let mut options = OpenOptions::new();
    options
        .create_new(true)
        .write(true)
        .follow(FollowSymlinks::No);
    let mut file = None;
    for _ in 0..8 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!(
            ".{}.kalari-tmp-{}-{counter}",
            file_name.to_string_lossy(),
            std::process::id()
        );
        let candidate = PathBuf::from(&name);
        match parent.open_with(&candidate, &options) {
            Ok(opened) => {
                tmp_path = Some(candidate);
                file = Some(opened);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!(
                    "failed to create temporary file beside '{}': {err}",
                    path.display()
                ));
            }
        }
    }
    let (tmp_path, mut file) = match (tmp_path, file) {
        (Some(tmp), Some(file)) => (tmp, file),
        _ => {
            return Err(format!(
                "failed to create a unique temporary file beside '{}'",
                path.display()
            ));
        }
    };

    let write_result = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = write_result {
        let _ = parent.remove_file(&tmp_path);
        return Err(format!("failed to write '{}': {err}", path.display()));
    }
    if let Err(err) = parent.rename(&tmp_path, &parent, file_name_path) {
        let _ = parent.remove_file(&tmp_path);
        return Err(format!("failed to replace '{}': {err}", path.display()));
    }
    kalari_storage::sync_parent_dir(path).map_err(|err| {
        format!(
            "failed to sync parent directory of '{}': {err}",
            path.display()
        )
    })?;
    Ok(())
}

/// Validate that an optional path beneath `root` has no linked components and
/// is either a regular file or absent, without reading its contents.
pub(crate) fn validate_beneath(root: &Path, path: &Path) -> Result<(), String> {
    let (root_abs, file_name, ancestors) = split_target(root, path)?;
    let file_name_path = Path::new(&file_name);
    let parent = match open_parent_dir(&root_abs, &ancestors, false) {
        Ok(dir) => dir,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.to_string()),
    };
    let _ = check_regular_or_absent(&parent, file_name_path, path)?;
    Ok(())
}

/// Remove a file beneath `root` using directory-relative operations. A missing
/// file or parent directory succeeds, while links are refused.
pub(crate) fn remove_file_beneath(root: &Path, path: &Path) -> Result<(), String> {
    let (root_abs, file_name, ancestors) = split_target(root, path)?;
    let file_name_path = Path::new(&file_name);
    let parent = match open_parent_dir(&root_abs, &ancestors, false) {
        Ok(dir) => dir,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.to_string()),
    };
    if !check_regular_or_absent(&parent, file_name_path, path)? {
        return Ok(());
    }
    match parent.remove_file(file_name_path) {
        Ok(()) => {
            kalari_storage::sync_parent_dir(path).map_err(|err| {
                format!(
                    "failed to sync parent directory of '{}': {err}",
                    path.display()
                )
            })?;
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("failed to remove '{}': {err}", path.display())),
    }
}
