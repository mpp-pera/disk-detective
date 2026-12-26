//! Asks Linux what is mounted and which programs use a file, through /proc.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::text::one_line;

/// Finds a disk or folder mounted at `path` or inside it. `path` must be real.
/// Also finds mounts from the same disk, which device numbers don't show.
pub fn mount_inside(path: &Path) -> Result<Option<PathBuf>> {
    let table = fs::read("/proc/self/mountinfo").context("could not check what is mounted")?;
    Ok(mount_points(&table).find(|mount| mount.starts_with(path)))
}

fn mount_points(table: &[u8]) -> impl Iterator<Item = PathBuf> {
    table
        .split(|byte| *byte == b'\n')
        // The fifth field is where it is mounted.
        .filter_map(|line| line.split(|byte| *byte == b' ').nth(4))
        .map(|field| PathBuf::from(OsString::from_vec(unescape(field))))
}

/// The kernel writes a space as \040, and some others in the same way.
fn unescape(field: &[u8]) -> Vec<u8> {
    let mut text = Vec::new();
    let mut rest = field;
    while let Some((&byte, after)) = rest.split_first() {
        let code = after
            .get(..3)
            .filter(|_| byte == b'\\')
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        match code {
            Some(code) => {
                text.push(code);
                rest = &after[3..];
            }
            None => {
                text.push(byte);
                rest = after;
            }
        }
    }
    text
}

/// Names the programs that have `path`, or something inside it, open now.
/// Other users' programs, and a few protected ones, can't be checked.
pub fn programs_using(path: &Path) -> Result<Vec<String>> {
    let mut programs = BTreeSet::new();
    for entry in fs::read_dir("/proc").context("could not check which programs are running")? {
        let Ok(entry) = entry else { continue };
        let is_process = entry
            .file_name()
            .as_bytes()
            .iter()
            .all(|byte| byte.is_ascii_digit());
        let process = entry.path();
        if is_process && uses(&process, path) {
            // Fails if the program just stopped, and then it uses nothing.
            if let Ok(name) = fs::read(process.join("comm")) {
                programs.insert(one_line(String::from_utf8_lossy(&name).trim()));
            }
        }
    }
    Ok(programs.into_iter().collect())
}

fn uses(process: &Path, path: &Path) -> bool {
    let leads_inside =
        |link: PathBuf| fs::read_link(link).is_ok_and(|target| target.starts_with(path));
    // Its working folder, its own program file, and its open files.
    if leads_inside(process.join("cwd")) || leads_inside(process.join("exe")) {
        return true;
    }
    if let Ok(files) = fs::read_dir(process.join("fd"))
        && files.flatten().any(|file| leads_inside(file.path()))
    {
        return true;
    }
    // Files loaded into memory can stay in use after they are closed.
    fs::read(process.join("maps")).is_ok_and(|maps| {
        maps.split(|byte| *byte == b'\n').any(|line| {
            let start = line.iter().position(|byte| *byte == b'/');
            start.is_some_and(|start| {
                Path::new(std::ffi::OsStr::from_bytes(&line[start..])).starts_with(path)
            })
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_points_are_read_with_their_spaces() {
        let table = b"22 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
            40 22 8:2 /x /home/a/My\\040Disk rw shared:1 - ext4 /dev/sdb rw\n";
        let found: Vec<_> = mount_points(table).collect();
        assert_eq!(found, [Path::new("/"), Path::new("/home/a/My Disk")]);
        assert_eq!(unescape(b"a\\04"), b"a\\04");
    }

    #[test]
    fn real_mounts_are_found() {
        assert!(mount_inside(Path::new("/proc")).unwrap().is_some());
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(mount_inside(temp.path()).unwrap(), None);
    }

    #[test]
    fn an_open_file_counts_as_in_use_until_it_is_closed() {
        let temp = tempfile::tempdir().unwrap();
        let folder = fs::canonicalize(temp.path()).unwrap();
        let file = fs::File::create(folder.join("a")).unwrap();
        assert_eq!(programs_using(&folder).unwrap().len(), 1);
        assert!(programs_using(&folder.join("b")).unwrap().is_empty());
        drop(file);
        assert!(programs_using(&folder).unwrap().is_empty());
    }
}
