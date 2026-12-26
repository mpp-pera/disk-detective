//! Asks the user about each suggestion, then deletes it or moves it to the
//! trash. Everything is checked again after the answer, just before acting.

use std::io::{self, IsTerminal, Write};

use anyhow::Result;
use serde_json::json;

use crate::log::Log;
use crate::remove::{self, Trash};
use crate::suggestions::Suggestions;
use crate::tools::{human, show};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Choice {
    Delete,
    Trash,
    Skip,
    Stop,
}

/// Only a person at a terminal can approve: piped input doesn't count.
pub fn is_possible() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

/// Reads one answer from the terminal. None means the input ended.
pub fn read_answer() -> Result<Option<String>> {
    let mut answer = String::new();
    let length = io::stdin().read_line(&mut answer)?;
    Ok((length > 0).then_some(answer))
}

/// Throws away keys pressed before the question was shown, so that they can't
/// approve anything.
pub fn forget_early_keys() -> Result<()> {
    rustix::termios::tcflush(io::stdin(), rustix::termios::QueueSelector::IFlush)?;
    Ok(())
}

pub fn run(
    suggestions: &Suggestions,
    trash: &Trash,
    out: &mut impl Write,
    mut before_question: impl FnMut() -> Result<()>,
    mut read_answer: impl FnMut() -> Result<Option<String>>,
    log: &mut Log<impl Write>,
) -> Result<()> {
    let count = suggestions.items().len();
    let (mut freed, mut trashed) = (0, 0);
    writeln!(
        out,
        "\nChoose what to do with each one. Deleting is permanent. \
         The trash can be undone, but frees no space until you empty it."
    )?;

    for (index, item) in suggestions.items().iter().enumerate() {
        let path = show(item.path());
        writeln!(
            out,
            "\n[{}/{count}] {}  {path}",
            index + 1,
            human(item.size())
        )?;
        writeln!(out, "{}", item.importance())?;
        let choice = loop {
            write!(out, "[d]elete, [t]rash, [s]kip or [q]uit? (Enter = skip) ")?;
            out.flush()?;
            before_question()?;
            match read_answer()? {
                None => break Choice::Stop,
                Some(answer) => match parse(&answer) {
                    Some(choice) => break choice,
                    None => writeln!(out, "Please type d, t, s or q.")?,
                },
            }
        };
        log.write(
            "decision",
            json!({"path": item.path().to_string_lossy(), "choice": format!("{choice:?}")}),
        )?;
        match choice {
            Choice::Stop => break,
            Choice::Skip => continue,
            Choice::Delete | Choice::Trash => {}
        }

        let result = suggestions.check_again(item).and_then(|size| {
            if choice == Choice::Delete {
                remove::delete(item.path())?;
                freed += size;
                return Ok(format!("Deleted, {} freed.", human(size)));
            }
            let new_path = trash.take(item.path())?;
            trashed += size;
            Ok(format!("Moved to {}", show(&new_path)))
        });
        let (message, is_error) = match result {
            Ok(message) => (message, false),
            // One problem shouldn't stop the other items.
            Err(error) => (format!("Not done: {error:#}."), true),
        };
        writeln!(out, "{message}")?;
        log.write(
            "cleanup",
            json!({
                "path": item.path().to_string_lossy(),
                "result": message,
                "is_error": is_error,
            }),
        )?;
    }

    write!(out, "\nFreed {}.", human(freed))?;
    if trashed > 0 {
        write!(out, " Empty the trash to free another {}.", human(trashed))?;
    }
    writeln!(out)?;
    Ok(())
}

fn parse(answer: &str) -> Option<Choice> {
    match answer.trim().to_lowercase().as_str() {
        "d" | "delete" => Some(Choice::Delete),
        "t" | "trash" => Some(Choice::Trash),
        "" | "s" | "skip" | "n" | "no" => Some(Choice::Skip),
        "q" | "quit" => Some(Choice::Stop),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use crate::safety::Safety;

    /// A pretend home folder where a (big), b and c (small) are suggested.
    fn home() -> (tempfile::TempDir, PathBuf, Suggestions) {
        let temp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(temp.path()).unwrap();
        for (name, kib) in [("a", 300), ("b", 200), ("c", 100)] {
            let folder = home.join("Downloads").join(name);
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join("file"), vec![1; kib * 1024]).unwrap();
        }
        let mut list = Suggestions::new(Safety::for_home(&home).unwrap());
        for name in ["a", "b", "c"] {
            list.propose(&home.join("Downloads").join(name), "old")
                .unwrap();
        }
        (temp, home, list)
    }

    /// Gives the answers in order, then ends the input. Returns the output.
    fn answer(list: &Suggestions, home: &std::path::Path, answers: &[&str]) -> String {
        let mut answers = answers.iter().map(|answer| format!("{answer}\n"));
        let mut out = Vec::new();
        run(
            list,
            &Trash::at(home.join("Trash")),
            &mut out,
            || Ok(()),
            || Ok(answers.next()),
            &mut Log::new(io::sink()),
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    }

    fn left(home: &std::path::Path) -> Vec<&'static str> {
        let exists = |name: &&str| home.join("Downloads").join(name).exists();
        ["a", "b", "c"].into_iter().filter(exists).collect()
    }

    #[test]
    fn each_item_gets_its_own_answer() {
        let (_temp, home, list) = home();
        let out = answer(&list, &home, &["d", "T", ""]);
        assert_eq!(left(&home), ["c"]);
        assert!(home.join("Trash/files/b/file").exists());
        assert!(!home.join("Trash/files/a").exists());
        assert!(out.contains("Empty the trash to free another 2"), "{out}");
    }

    #[test]
    fn nothing_is_removed_without_a_clear_answer() {
        for answers in [&[][..], &["q"], &["", "", ""], &["y", "what", "s", "no"]] {
            let (_temp, home, list) = home();
            let out = answer(&list, &home, answers);
            assert_eq!(left(&home), ["a", "b", "c"], "{answers:?}");
            assert!(out.ends_with("Freed 0.0 B.\n"), "{out}");
        }
    }

    #[test]
    fn items_that_changed_since_they_were_listed_are_refused() {
        let (_temp, home, list) = home();
        let downloads = home.join("Downloads");
        // a gets an important file, b is in use, c is replaced.
        fs::write(downloads.join("a/scan.pdf"), "x").unwrap();
        let open = fs::File::open(downloads.join("b/file")).unwrap();
        fs::create_dir(downloads.join("new")).unwrap();
        fs::rename(downloads.join("c"), downloads.join("old")).unwrap();
        fs::rename(downloads.join("new"), downloads.join("c")).unwrap();

        let out = answer(&list, &home, &["d", "t", "d"]);
        assert_eq!(left(&home), ["a", "b", "c"], "{out}");
        for reason in ["too important", "in use by", "replaced"] {
            assert!(out.contains(reason), "{reason}: {out}");
        }
        drop(open);
        answer(&list, &home, &["s", "d", "s"]);
        assert_eq!(left(&home), ["a", "c"]);
    }

    #[test]
    fn a_symlink_put_in_its_place_is_refused() {
        let (_temp, home, list) = home();
        let downloads = home.join("Downloads");
        fs::create_dir(home.join("Documents")).unwrap();
        fs::write(home.join("Documents/thesis"), "x").unwrap();
        fs::remove_dir_all(downloads.join("a")).unwrap();
        std::os::unix::fs::symlink(home.join("Documents"), downloads.join("a")).unwrap();
        fs::remove_dir_all(downloads.join("b")).unwrap();
        std::os::unix::fs::symlink(downloads.join("c"), downloads.join("b")).unwrap();

        answer(&list, &home, &["d", "d", "s"]);
        assert!(home.join("Documents/thesis").exists());
        assert_eq!(left(&home), ["a", "b", "c"]);
    }
}
