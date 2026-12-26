//! The list of cleanups the decider suggests, and the checks on each item.
//! Nothing here deletes anything.

use std::fmt;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::importance::Assessment;
use crate::safety::{Allowed, Place, Safety};
use crate::scan::{Scan, size_on_disk};
use crate::system;
use crate::text::one_line;
use crate::tools::{human, show};

/// What we found out about an item ourselves.
struct Finding {
    /// The real path, as returned by the safety check.
    path: PathBuf,
    place: Place,
    /// The disk and inode number, to notice if something else takes its place.
    identity: (u64, u64),
    /// The space deleting it would free.
    size: u64,
    /// Also counts data that has names elsewhere.
    full_size: u64,
    importance: Assessment,
    /// The programs that have it open.
    programs: Vec<String>,
    /// Other things to know before deleting it.
    notes: Vec<String>,
}

pub struct Suggestion {
    found: Finding,
    /// The model's words.
    reason: String,
}

impl Suggestion {
    pub fn path(&self) -> &Path {
        &self.found.path
    }

    pub fn size(&self) -> u64 {
        self.found.size
    }

    /// Our judgement and notes, one per line.
    pub fn importance(&self) -> String {
        self.found.summary()
    }
}

impl Finding {
    fn summary(&self) -> String {
        let mut lines = vec![self.importance.summary()];
        lines.extend(self.notes.iter().cloned());
        lines.join("\n")
    }
}

pub struct Suggestions {
    safety: Safety,
    /// No item is inside another one, so sizes can be added up.
    items: Vec<Suggestion>,
}

impl Suggestions {
    pub fn new(safety: Safety) -> Self {
        Self {
            safety,
            items: Vec::new(),
        }
    }

    /// Adds an item and returns a confirmation for the model.
    pub fn propose(&mut self, path: &Path, reason: &str) -> Result<String> {
        let reason = one_line(reason.trim());
        if reason.is_empty() {
            bail!("the reason is empty");
        }
        let allowed = self.safety.check(path)?;
        let covers = |item: &&Suggestion| allowed.path.starts_with(item.path());
        if let Some(item) = self.items.iter().find(covers) {
            bail!("already covered by the suggestion {}", show(item.path()));
        }
        let found = examine(allowed)?;

        let before = self.items.len();
        self.items
            .retain(|item| !item.path().starts_with(&found.path));
        let replaced = match before - self.items.len() {
            0 => String::new(),
            count => format!("\nit replaces {count} earlier suggestions inside it"),
        };
        let added = format!(
            "added {} ({})\n{}{replaced}",
            show(&found.path),
            human(found.size),
            found.summary(),
        );
        self.items.push(Suggestion { found, reason });
        self.items
            .sort_by_key(|item| std::cmp::Reverse(item.size()));
        Ok(added)
    }

    /// Repeats every check just before an item is removed. Returns the space
    /// that would be freed, or an error if it must stay.
    pub fn check_again(&self, item: &Suggestion) -> Result<u64> {
        let listed = &item.found;
        let now = examine(self.safety.check(&listed.path)?)?;
        if now.path != listed.path || now.identity != listed.identity {
            bail!("something else has replaced it since it was listed");
        }
        if !now.programs.is_empty() {
            bail!(
                "it is in use by {}, so close that first",
                now.programs.join(", ")
            );
        }
        // Caches change all the time, but a download shouldn't.
        let changed = now.place == Place::Downloads && now.full_size != listed.full_size;
        if changed || now.importance.level > listed.importance.level {
            bail!("it has changed since it was listed");
        }
        Ok(now.size)
    }

    pub fn items(&self) -> &[Suggestion] {
        &self.items
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn total(&self) -> u64 {
        self.items.iter().map(|item| item.size()).sum()
    }

    pub fn to_json(&self) -> Value {
        let items: Vec<_> = self
            .items
            .iter()
            .map(|item| {
                json!({
                    "path": item.path().to_string_lossy(),
                    "size": item.size(),
                    "reason": item.reason,
                    "importance": item.found.importance.summary(),
                    "notes": item.found.notes,
                })
            })
            .collect();
        json!({"items": items, "total_size": self.total()})
    }
}

impl fmt::Display for Suggestions {
    fn fmt(&self, out: &mut fmt::Formatter) -> fmt::Result {
        writeln!(out, "Suggested cleanups (nothing has been deleted):")?;
        for item in &self.items {
            writeln!(out, "{:>10}  {}", human(item.size()), show(item.path()))?;
            for line in item.importance().lines() {
                writeln!(out, "{:>10}  {line}", "")?;
            }
            writeln!(out, "{:>10}  Why: {}", "", item.reason)?;
        }
        write!(out, "{:>10}  in total", human(self.total()))
    }
}

/// Measures and judges an item. An error means it must not be removed.
fn examine(allowed: Allowed) -> Result<Finding> {
    let path = allowed.path.clone();
    let info = fs::symlink_metadata(&path)
        .with_context(|| format!("could not look at {}", show(&path)))?;
    let mut scan = Scan::new(info.dev());
    let mut full_size = 0;
    let mut importance = Assessment::new(&allowed);
    scan.walk(path.clone(), |path, info, is_new| {
        if is_new {
            full_size += size_on_disk(info);
        }
        importance.add(path, info);
    });
    if scan.unreadable > 0 {
        importance.needs_check("part of it could not be read");
    }
    importance.ensure_not_important()?;
    if scan.other_disks > 0 {
        bail!("part of {} is on another disk", show(&path));
    }

    let mut notes = Vec::new();
    let shared = scan.shared_size();
    let size = full_size - shared;
    if shared > 0 {
        if size == 0 {
            bail!(
                "deleting {} would free no space: the same data also has names elsewhere \
                 (hard links)",
                show(&path)
            );
        }
        notes.push(format!(
            "Another {} in it would not be freed, because that data also has names elsewhere.",
            human(shared)
        ));
    }
    let programs = system::programs_using(&path)?;
    if !programs.is_empty() {
        importance.needs_check("it is in use right now");
        notes.push(format!(
            "In use: close {} before deleting it.",
            programs.join(", ")
        ));
    }
    Ok(Finding {
        path,
        place: allowed.place,
        identity: (info.dev(), info.ino()),
        size,
        full_size,
        importance,
        programs,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> (tempfile::TempDir, PathBuf, Suggestions) {
        let temp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(temp.path()).unwrap();
        fs::create_dir_all(home.join("Downloads/old")).unwrap();
        fs::create_dir_all(home.join("Documents")).unwrap();
        fs::write(home.join("Downloads/old/a"), vec![1; 400 * 1024]).unwrap();
        fs::write(home.join("Downloads/old/b"), vec![1; 400 * 1024]).unwrap();
        fs::write(home.join("Downloads/c"), vec![1; 100 * 1024]).unwrap();
        let suggestions = Suggestions::new(Safety::for_home(&home).unwrap());
        (temp, home, suggestions)
    }

    #[test]
    fn overlapping_items_are_counted_once() {
        let (_temp, home, mut list) = home();
        let old = home.join("Downloads/old");
        list.propose(&old.join("a"), "x").unwrap();
        list.propose(&old.join("b"), "x").unwrap();
        assert!(list.propose(&old.join("a"), "again").is_err());

        let reply = list.propose(&old, "all old").unwrap();
        assert!(reply.contains("replaces 2 earlier"), "{reply}");
        assert_eq!(list.items.len(), 1);
        assert!(list.propose(&old.join("a"), "x").is_err());
        assert!(list.total() >= 800 * 1024 && list.total() < 900 * 1024);
        assert!(old.join("a").exists());
    }

    #[test]
    fn the_list_is_biggest_first_and_a_reason_cannot_fake_a_row() {
        let (_temp, home, mut list) = home();
        list.propose(&home.join("Downloads/c"), "small\n9 GiB  /fake")
            .unwrap();
        list.propose(&home.join("Downloads/old"), "big").unwrap();
        let text = list.to_string();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 8, "{text}");
        assert!(lines[1].ends_with("/Downloads/old"));
        assert!(lines[6].ends_with("small\\n9 GiB  /fake"));
        assert_eq!(list.to_json()["items"][0]["reason"], "big");
    }

    #[test]
    fn data_with_names_elsewhere_is_not_counted_as_freed() {
        let (_temp, home, mut list) = home();
        let old = home.join("Downloads/old");
        // Both names inside: deleting the folder frees it.
        fs::hard_link(old.join("a"), old.join("a2")).unwrap();
        // One name outside: it doesn't.
        fs::hard_link(old.join("b"), home.join("Documents/b")).unwrap();

        let error = list.propose(&old.join("b"), "x").unwrap_err().to_string();
        assert!(error.contains("would free no space"), "{error}");
        assert!(list.propose(&old.join("a"), "x").is_err());
        let reply = list.propose(&old, "x").unwrap();
        assert!(reply.contains("Another 400.0 KiB in it"), "{reply}");
        assert!(list.total() >= 400 * 1024 && list.total() < 500 * 1024);
    }

    #[test]
    fn every_name_of_a_file_is_judged() {
        let (_temp, home, mut list) = home();
        let old = home.join("Downloads/old");
        fs::hard_link(old.join("a"), old.join("scan.pdf")).unwrap();
        assert!(list.propose(&old, "x").is_err());
    }

    #[test]
    fn an_item_in_use_says_what_to_close() {
        let (_temp, home, mut list) = home();
        let _open = fs::File::open(home.join("Downloads/old/a")).unwrap();
        list.propose(&home.join("Downloads/old"), "x").unwrap();
        assert!(list.to_string().contains("In use: close "), "{list}");
    }

    #[test]
    fn rejected_items_are_not_added() {
        let (_temp, home, mut list) = home();
        assert!(list.propose(&home.join("Documents"), "x").is_err());
        assert!(list.propose(&home.join("Downloads/c"), "  ").is_err());
        fs::write(home.join("Downloads/old/scan.pdf"), "x").unwrap();
        assert!(list.propose(&home.join("Downloads/old"), "x").is_err());
        assert!(list.is_empty());
    }
}
