//! Decides which paths may be suggested for cleanup. Plain code, so a model
//! can't talk its way past it.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::system;
use crate::tools::show;

/// Folders in the home folder whose contents may be suggested.
const ALLOWED: [(&str, Place); 2] = [(".cache", Place::Cache), ("Downloads", Place::Downloads)];

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Place {
    Cache,
    Downloads,
}

/// An item that passed the check.
#[derive(Debug)]
pub struct Allowed {
    /// The real path.
    pub path: PathBuf,
    /// The allowed folder it is in.
    pub folder: PathBuf,
    pub place: Place,
}

pub struct Safety {
    /// Real paths, with symlinks resolved.
    allowed: Vec<(PathBuf, Place)>,
}

impl Safety {
    pub fn for_home(home: &Path) -> Result<Self> {
        let home = fs::canonicalize(home).context("could not open the home folder")?;
        let allowed = ALLOWED
            .iter()
            // A folder that doesn't exist has nothing to clean up.
            .filter_map(|(name, place)| Some((fs::canonicalize(home.join(name)).ok()?, *place)))
            // A symlink to / or to the home folder would allow far too much.
            .filter(|(folder, _)| !home.starts_with(folder))
            .collect();
        Ok(Self { allowed })
    }

    /// Returns the item with its real path if it is inside an allowed folder.
    pub fn check(&self, path: &Path) -> Result<Allowed> {
        // Also resolves "..", so the comparison below can be trusted.
        let real =
            fs::canonicalize(path).with_context(|| format!("could not open {}", show(path)))?;
        if self.allowed.iter().any(|(folder, _)| *folder == real) {
            bail!(
                "{} can't be suggested as a whole: suggest items inside it",
                show(&real)
            );
        }
        let found = self
            .allowed
            .iter()
            .find(|(folder, _)| real.starts_with(folder));
        let Some((folder, place)) = found else {
            let allowed: Vec<_> = self
                .allowed
                .iter()
                .map(|(folder, _)| show(folder))
                .collect();
            bail!(
                "{} is outside the folders that may be cleaned up ({}). \
                 You can still mention it in your answer",
                show(&real),
                if allowed.is_empty() {
                    "none exist".to_string()
                } else {
                    allowed.join(", ")
                }
            );
        };
        // Deleting would reach into the mounted disk too.
        if let Some(mount) = system::mount_inside(&real)? {
            bail!(
                "{} can't be suggested: another disk or folder is mounted at {}",
                show(&real),
                show(&mount)
            );
        }
        Ok(Allowed {
            folder: folder.clone(),
            place: *place,
            path: real,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    /// A pretend home folder, with its real path.
    fn home() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(temp.path()).unwrap();
        for folder in [".cache/pip", "Downloads", "Downloads-old", "Documents"] {
            fs::create_dir_all(home.join(folder)).unwrap();
        }
        fs::write(home.join("Documents/thesis"), "x").unwrap();
        (temp, home)
    }

    #[test]
    fn only_items_inside_allowed_folders_pass() {
        let (_temp, home) = home();
        let safety = Safety::for_home(&home).unwrap();
        let pip = home.join(".cache/pip");
        assert_eq!(safety.check(&pip).unwrap().path, pip);
        for path in [
            "",
            ".cache",
            "Downloads",
            "Downloads/",
            ".cache/pip/..",
            "Downloads-old",
            "Documents/thesis",
            "Downloads/../Documents/thesis",
            "Downloads/missing",
        ] {
            assert!(safety.check(&home.join(path)).is_err(), "{path}");
        }
        assert!(safety.check(Path::new("/")).is_err());
    }

    #[test]
    fn symlinks_are_judged_by_where_they_lead() {
        let (_temp, home) = home();
        symlink(home.join("Documents"), home.join("Downloads/out")).unwrap();
        symlink(home.join(".cache/pip"), home.join("Downloads/in")).unwrap();
        let safety = Safety::for_home(&home).unwrap();
        assert!(safety.check(&home.join("Downloads/out")).is_err());
        assert!(safety.check(&home.join("Downloads/out/thesis")).is_err());
        assert_eq!(
            safety.check(&home.join("Downloads/in")).unwrap().path,
            home.join(".cache/pip")
        );
    }

    #[test]
    fn a_mounted_disk_is_refused() {
        let (_temp, home) = home();
        fs::remove_dir(home.join("Downloads")).unwrap();
        // Linux mounts something at /dev/shm on practically every system.
        symlink("/dev", home.join("Downloads")).unwrap();
        let safety = Safety::for_home(&home).unwrap();
        let error = safety.check(Path::new("/dev/shm")).unwrap_err().to_string();
        assert!(error.contains("mounted at /dev/shm"), "{error}");
        assert!(safety.check(Path::new("/dev/null")).is_ok());
    }

    #[test]
    fn an_allowed_folder_that_leads_to_the_whole_home_is_ignored() {
        let (_temp, home) = home();
        fs::remove_dir(home.join("Downloads")).unwrap();
        for target in [home.as_path(), Path::new("/")] {
            symlink(target, home.join("Downloads")).unwrap();
            let safety = Safety::for_home(&home).unwrap();
            assert!(safety.check(&home.join("Documents/thesis")).is_err());
            fs::remove_file(home.join("Downloads")).unwrap();
        }
    }
}
