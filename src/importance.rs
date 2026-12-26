//! Judges how bad it would be to lose an item, from names and dates only.
//! Plain code: the model can't lower the level. When in doubt, it says so.

use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};

use crate::safety::{Allowed, Place};
use crate::tools::show;

/// An installer used this recently may still be needed.
const RECENT_DAYS: u64 = 14;

/// Can be downloaded again, or is an unfinished download.
const EASY: &[&str] = &[
    "iso",
    "deb",
    "rpm",
    "appimage",
    "flatpak",
    "flatpakref",
    "snap",
    "dmg",
    "pkg",
    "exe",
    "msi",
    "msix",
    "apk",
    "part",
    "partial",
    "crdownload",
];

/// Often made by the user or for them, so this may be the only copy.
const IMPORTANT: &[&str] = &[
    // Documents
    "pdf", "doc", "docx", "odt", "rtf", "tex", "pages", "xls", "xlsx", "ods", "numbers", "ppt",
    "pptx", "odp", // Photos and creative work
    "jpg", "jpeg", "heic", "heif", "dng", "cr2", "cr3", "nef", "arw", "orf", "rw2", "raw", "tif",
    "tiff", "psd", "xcf", "kra", "blend", "indd", // Keys and passwords
    "key", "pem", "p12", "pfx", "ppk", "gpg", "kdbx",
    "ovpn", // Mail, databases, virtual machines
    "pst", "mbox", "eml", "db", "sqlite", "sql", "qcow2", "vdi", "vmdk",
];

/// Words that make any file important, whatever its type.
const IMPORTANT_WORDS: &[&str] = &[
    "agreement",
    "backup",
    "backups",
    "bank",
    "certificate",
    "contract",
    "cv",
    "diploma",
    "insurance",
    "invoice",
    "invoices",
    "medical",
    "passport",
    "password",
    "passwords",
    "payslip",
    "receipt",
    "receipts",
    "recovery",
    "resume",
    "tax",
    "taxes",
    "thesis",
    "visa",
    "wallet",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Easy,
    /// We can't tell, so the user has to look.
    Check,
    /// May not be suggested at all.
    Important,
}

impl Level {
    pub fn label(self) -> &'static str {
        match self {
            Self::Easy => "Easy to get back",
            Self::Check => "Check first",
            Self::Important => "Important",
        }
    }
}

/// Collects the verdict on an item, one file at a time. A folder is as
/// important as the most important thing in it.
pub struct Assessment {
    place: Place,
    /// The allowed folder the item is in. Names above it say nothing.
    folder: PathBuf,
    now: i64,
    pub level: Level,
    why: String,
    /// Days since any file in it was opened or changed.
    idle_days: Option<u64>,
}

impl Assessment {
    pub fn new(item: &Allowed) -> Self {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let mut assessment = Self {
            place: item.place,
            folder: item.folder.clone(),
            now: now.map_or(0, |time| time.as_secs() as i64),
            level: Level::Easy,
            why: match item.place {
                Place::Cache => "programs rebuild their caches when needed".into(),
                Place::Downloads => "it holds no files".into(),
            },
            idle_days: None,
        };
        // Part of a repository is as important as the whole.
        let mut parents = item
            .path
            .ancestors()
            .take_while(|path| *path != item.folder);
        if item.place == Place::Downloads
            && let Some(repository) = parents.find(|path| path.join(".git").exists())
        {
            assessment.raise(Level::Important, repository, REPOSITORY);
        }
        assessment
    }

    /// Call for everything in the item, including the item itself.
    pub fn add(&mut self, path: &Path, info: &Metadata) {
        if info.is_dir() {
            if self.place == Place::Downloads && path.file_name().is_some_and(|name| name == ".git")
            {
                self.raise(Level::Important, path, REPOSITORY);
            }
            return;
        }
        // A symlink's name says nothing about data: only the link would go.
        if !info.is_file() {
            return;
        }
        // The change time covers files that keep their date when downloaded.
        let used = info.mtime().max(info.atime()).max(info.ctime());
        let days = (self.now - used).max(0) as u64 / (24 * 60 * 60);
        self.idle_days = Some(self.idle_days.map_or(days, |other| other.min(days)));

        if self.place == Place::Downloads {
            let name = path.strip_prefix(&self.folder).unwrap_or(path);
            let (level, why) = judge(name, days);
            // The first file replaces the text for an empty folder.
            if self.level == Level::Easy && level == Level::Easy {
                self.why = why.into();
            }
            self.raise(level, path, why);
        }
    }

    /// Call if there is a reason to look before deleting.
    pub fn needs_check(&mut self, why: &str) {
        if self.level < Level::Check {
            self.level = Level::Check;
            self.why = why.into();
        }
    }

    fn raise(&mut self, level: Level, path: &Path, why: &str) {
        if level > self.level {
            self.level = level;
            self.why = format!(
                "{} is {why}",
                show(path.strip_prefix(&self.folder).unwrap_or(path))
            );
        }
    }

    /// An error if the item is too important to suggest.
    pub fn ensure_not_important(&self) -> Result<()> {
        if self.level == Level::Important {
            bail!(
                "too important to suggest: {}. Don't suggest it, but you can mention it in \
                 your answer. In a folder, you can suggest other items one by one",
                self.why
            );
        }
        Ok(())
    }

    /// One line for the user, such as "Check first: ... Last used 3 days ago."
    pub fn summary(&self) -> String {
        let used = match self.idle_days {
            None => String::new(),
            Some(0) => " Last used today.".into(),
            Some(1) => " Last used yesterday.".into(),
            Some(days) => format!(" Last used {days} days ago."),
        };
        format!("{}: {}.{used}", self.level.label(), self.why)
    }
}

const REPOSITORY: &str = "a Git repository, which may hold work that is saved nowhere else";

/// Judges one file in Downloads. `name` starts below the Downloads folder, so
/// that folder names such as "taxes 2024" count too.
fn judge(name: &Path, idle_days: u64) -> (Level, &'static str) {
    let text = name.to_string_lossy().to_lowercase();
    if text
        .split(|letter: char| !letter.is_alphabetic())
        .any(|word| IMPORTANT_WORDS.contains(&word))
    {
        return (
            Level::Important,
            "named like something personal or official",
        );
    }
    let extension = name.extension().unwrap_or_default().to_string_lossy();
    let extension = extension.to_lowercase();
    if IMPORTANT.contains(&extension.as_str()) {
        return (Level::Important, "a type of file that may be the only copy");
    }
    if !EASY.contains(&extension.as_str()) {
        return (Level::Check, "a file that may or may not matter to you");
    }
    if idle_days < RECENT_DAYS {
        return (
            Level::Check,
            "an installer or download that was used recently",
        );
    }
    (Level::Easy, "an installer or unfinished download")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::safety::Safety;
    use crate::scan::Scan;

    #[test]
    fn files_are_judged_by_name_type_and_age() {
        for (name, days, level) in [
            ("ubuntu.iso", 300, Level::Easy),
            ("Setup.EXE", 14, Level::Easy),
            ("film.mkv.part", 90, Level::Easy),
            ("ubuntu.iso", 13, Level::Check),
            ("film.mkv", 900, Level::Check),
            ("stuff.zip", 900, Level::Check),
            ("no-extension", 900, Level::Check),
            ("scan.PDF", 900, Level::Important),
            ("IMG_1.jpg", 900, Level::Important),
            ("signed-contract.zip", 900, Level::Important),
            ("Taxes 2024/page1.png", 900, Level::Important),
            ("my_backup2.iso", 900, Level::Important),
            ("syntax.zip", 900, Level::Check),
        ] {
            assert_eq!(judge(Path::new(name), days).0, level, "{name}");
        }
    }

    /// Creates the files in a pretend home folder, then assesses `item`.
    fn assess(files: &[&str], item: &str) -> Assessment {
        let temp = tempfile::tempdir().unwrap();
        for file in files {
            let path = temp.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "x").unwrap();
        }
        let safety = Safety::for_home(temp.path()).unwrap();
        let item = safety.check(&temp.path().join(item)).unwrap();
        let mut assessment = Assessment::new(&item);
        let disk = fs::metadata(&item.path).unwrap().dev();
        Scan::new(disk).walk(item.path.clone(), |path, info, _| {
            assessment.add(path, info)
        });
        assessment
    }

    #[test]
    fn one_important_file_makes_the_whole_folder_important() {
        let files = ["Downloads/old/a.zip", "Downloads/old/deep/scan.pdf"];
        let folder = assess(&files, "Downloads/old");
        let error = folder.ensure_not_important().unwrap_err().to_string();
        assert!(error.contains("old/deep/scan.pdf is a type"), "{error}");

        let zip = assess(&files, "Downloads/old/a.zip");
        assert!(zip.ensure_not_important().is_ok());
        assert!(
            zip.summary()
                .starts_with("Check first: old/a.zip is a file")
        );
        assert!(zip.summary().ends_with(" Last used today."));
    }

    #[test]
    fn a_repository_and_everything_in_it_is_important() {
        let files = ["Downloads/x/app/.git/HEAD", "Downloads/x/app/src/main.rs"];
        for item in ["Downloads/x", "Downloads/x/app", "Downloads/x/app/src"] {
            assert_eq!(assess(&files, item).level, Level::Important, "{item}");
        }
    }

    #[test]
    fn caches_are_easy_to_get_back_whatever_is_in_them() {
        let cache = assess(
            &[".cache/thumbs/a.jpg", ".cache/thumbs/.git/HEAD"],
            ".cache/thumbs",
        );
        assert_eq!(cache.level, Level::Easy);
    }

    #[test]
    fn unreadable_parts_need_a_check() {
        let mut cache = assess(&[".cache/pip/a"], ".cache/pip");
        cache.needs_check("part of it could not be read");
        assert!(cache.summary().starts_with("Check first: part of it"));
    }
}
