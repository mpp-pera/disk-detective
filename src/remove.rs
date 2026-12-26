//! The only file that deletes or moves anything. `approve.rs` decides when.

use std::ffi::OsString;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// Deletes for good. Symlinks inside a folder are removed, not followed.
pub fn delete(path: &Path) -> Result<()> {
    let result = if fs::symlink_metadata(path)?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    result.context("could not delete all of it, so part of it may be gone")
}

/// The desktop's trash folder, so file managers can show and restore items.
/// See https://specifications.freedesktop.org/trash-spec/
pub struct Trash {
    folder: PathBuf,
}

impl Trash {
    pub fn for_home(home: &Path) -> Self {
        let data = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|folder| folder.is_absolute())
            .unwrap_or_else(|| home.join(".local/share"));
        Self::at(data.join("Trash"))
    }

    pub fn at(folder: PathBuf) -> Self {
        Self { folder }
    }

    /// Returns the item's new path.
    pub fn take(&self, path: &Path) -> Result<PathBuf> {
        let (files, info) = (self.folder.join("files"), self.folder.join("info"));
        for folder in [&files, &info] {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(folder)
                .context("could not create the trash folder")?;
        }

        let name = path.file_name().context("the item has no name")?;
        for number in 1..1000 {
            let mut new_name = name.to_os_string();
            if number > 1 {
                new_name.push(format!(".{number}"));
            }
            let target = files.join(&new_name);
            // Moving onto an existing file would replace it.
            if fs::symlink_metadata(&target).is_ok() {
                continue;
            }
            let mut info_name: OsString = new_name;
            info_name.push(".trashinfo");
            let info_path = info.join(info_name);
            // Creating this file reserves the name.
            let mut info_file = match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&info_path)
            {
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                result => result.context("could not write to the trash folder")?,
            };
            let moved = info_file
                .write_all(info_text(path).as_bytes())
                .and_then(|()| fs::rename(path, &target));
            if let Err(error) = moved {
                // Nothing was moved, so the reservation has no use.
                let _ = fs::remove_file(&info_path);
                if error.kind() == ErrorKind::CrossesDevices {
                    bail!("the trash is on another disk, so it can't be moved there");
                }
                return Err(error).context("could not move it to the trash");
            }
            return Ok(target);
        }
        bail!("the trash has too many items with this name")
    }
}

fn info_text(path: &Path) -> String {
    let mut encoded = String::new();
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    let date = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S");
    format!("[Trash Info]\nPath={encoded}\nDeletionDate={date}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleting_a_folder_leaves_what_its_symlinks_point_to() {
        let temp = tempfile::tempdir().unwrap();
        let (item, other) = (temp.path().join("item"), temp.path().join("other"));
        fs::create_dir(&item).unwrap();
        fs::create_dir(&other).unwrap();
        fs::write(other.join("keep"), "x").unwrap();
        std::os::unix::fs::symlink(&other, item.join("link")).unwrap();
        delete(&item).unwrap();
        assert!(!item.exists() && other.join("keep").exists());
    }

    #[test]
    fn the_trash_keeps_items_with_the_same_name_apart() {
        let temp = tempfile::tempdir().unwrap();
        let trash = Trash::at(temp.path().join("Trash"));
        let item = temp.path().join("my film.mkv");
        for text in ["first", "second"] {
            fs::write(&item, text).unwrap();
            trash.take(&item).unwrap();
            assert!(!item.exists());
        }
        let files = temp.path().join("Trash/files");
        assert_eq!(fs::read(files.join("my film.mkv")).unwrap(), b"first");
        assert_eq!(fs::read(files.join("my film.mkv.2")).unwrap(), b"second");
        let info = temp.path().join("Trash/info/my film.mkv.2.trashinfo");
        let info = fs::read_to_string(info).unwrap();
        assert!(info.starts_with("[Trash Info]\nPath=/"), "{info}");
        assert!(info.contains("/my%20film.mkv\nDeletionDate=20"), "{info}");
    }

    #[test]
    fn a_failed_move_leaves_no_trace_in_the_trash() {
        let temp = tempfile::tempdir().unwrap();
        let trash = Trash::at(temp.path().join("Trash"));
        assert!(trash.take(&temp.path().join("missing")).is_err());
        let info = fs::read_dir(temp.path().join("Trash/info")).unwrap();
        assert_eq!(info.count(), 0);
    }
}
