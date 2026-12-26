//! Records what happened in a run, one JSON object per line.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::model::Reply;
use crate::status;

pub struct Log<W: Write> {
    out: W,
    /// Each model role with its number of calls, tokens in and tokens out.
    totals: BTreeMap<&'static str, [i64; 3]>,
}

impl Log<File> {
    /// Starts a new file for this run and returns its path too.
    pub fn create() -> Result<(Self, PathBuf)> {
        let state = match std::env::var_os("XDG_STATE_HOME") {
            Some(folder) if !folder.is_empty() => PathBuf::from(folder),
            _ => std::env::home_dir()
                .context("could not find your home folder")?
                .join(".local/state"),
        };
        let folder = state.join("disk-detective");
        fs::create_dir_all(&folder)
            .with_context(|| format!("could not create {}", folder.display()))?;

        let name = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S%.3f.jsonl");
        let path = folder.join(name.to_string());
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600) // It lists your file names, so only you may read it.
            .open(&path)
            .with_context(|| format!("could not create {}", path.display()))?;
        Ok((Self::new(file), path))
    }
}

impl<W: Write> Log<W> {
    pub fn new(out: W) -> Self {
        Self {
            out,
            totals: BTreeMap::new(),
        }
    }

    pub fn count_tokens(&mut self, role: &'static str, reply: &Reply) {
        let total = self.totals.entry(role).or_default();
        total[0] += 1;
        total[1] += reply.input_tokens;
        total[2] += reply.output_tokens;
    }

    /// Ends the log with the totals, and shows them in verbose mode.
    pub fn finish(&mut self, seconds: f64) -> Result<()> {
        let mut details = json!({"seconds": seconds});
        for (role, [calls, input, output]) in &self.totals {
            status::detail(format!(
                "[total] {role}: {calls} calls, {input} tokens in, {output} out"
            ));
            details[role] = json!({"calls": calls, "input_tokens": input, "output_tokens": output});
        }
        status::detail(format!("[total] {seconds:.1} seconds"));
        self.write("end", details)
    }

    /// `details` must be a JSON object.
    pub fn write(&mut self, event: &str, mut details: Value) -> Result<()> {
        details["event"] = json!(event);
        details["time"] = json!(chrono::Local::now().to_rfc3339());
        writeln!(self.out, "{details}").context("could not write to the log")
    }
}
