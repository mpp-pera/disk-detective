//! Walks folders and adds up sizes. Only reads.

use std::collections::HashMap;
use std::fs::{self, Metadata};
use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// One look at part of a disk. It doesn't follow symlinks or enter other
/// disks, and counts a file with several names (hard links) once.
pub struct Scan {
    disk: u64,
    /// Files with several names, by inode number.
    linked: HashMap<u64, Linked>,
    /// How many files and folders we were not allowed to look at.
    pub unreadable: usize,
    /// How many folders were skipped because they are on another disk.
    pub other_disks: usize,
}

struct Linked {
    size: u64,
    names: u64,
    names_seen: u64,
}

impl Scan {
    /// `disk` is the device number that every counted file must be on.
    pub fn new(disk: u64) -> Self {
        Self {
            disk,
            linked: HashMap::new(),
            unreadable: 0,
            other_disks: 0,
        }
    }

    /// Calls `visit` for `start` and everything inside it. The last value is
    /// false for a file that was already visited under another name.
    pub fn walk(&mut self, start: PathBuf, mut visit: impl FnMut(&Path, &Metadata, bool)) {
        let mut to_visit = vec![start];
        while let Some(path) = to_visit.pop() {
            let Some(info) = self.check(fs::symlink_metadata(&path)) else {
                continue;
            };
            if info.dev() != self.disk {
                self.other_disks += 1;
                continue;
            }
            let mut is_new = true;
            if !info.is_dir() && info.nlink() > 1 {
                let linked = self.linked.entry(info.ino()).or_insert(Linked {
                    size: size_on_disk(&info),
                    names: info.nlink(),
                    names_seen: 0,
                });
                linked.names_seen += 1;
                is_new = linked.names_seen == 1;
            }
            visit(&path, &info, is_new);
            if info.is_dir()
                && let Some(entries) = self.check(fs::read_dir(&path))
            {
                for entry in entries {
                    if let Some(entry) = self.check(entry) {
                        to_visit.push(entry.path());
                    }
                }
            }
        }
    }

    /// The size of files that also have a name we didn't see. Deleting only the
    /// names we saw would not free their space.
    pub fn shared_size(&self) -> u64 {
        let shared = self.linked.values();
        shared
            .filter(|file| file.names_seen < file.names)
            .map(|file| file.size)
            .sum()
    }

    /// Counts a failure, unless the file was simply deleted while we looked.
    fn check<T>(&mut self, result: io::Result<T>) -> Option<T> {
        if let Err(error) = &result
            && error.kind() != ErrorKind::NotFound
        {
            self.unreadable += 1;
        }
        result.ok()
    }
}

/// The space a file really takes up, which can differ from its length.
pub fn size_on_disk(info: &Metadata) -> u64 {
    info.blocks() * 512 // Always 512, whatever the disk's own block size.
}
