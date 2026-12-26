//! Runs tools for the decider. Shortens long results, and keeps the hidden rows
//! so the decider can still ask for them.

use std::io::Write;
use std::time::Instant;

use anyhow::{Context, Result};
use serde_json::json;

use crate::agent::ToolRunner;
use crate::filter;
use crate::log::Log;
use crate::model::{Action, Conversation, Input, ToolCall, ToolResult};
use crate::status;
use crate::suggestions::Suggestions;
use crate::tools::{self, MAX_ROWS, Output, Row, human};

/// The filter sees at most this many rows, the largest ones.
const MAX_FILTER_ROWS: usize = 1000;

/// `F` starts a new conversation with the filter model.
pub struct Toolbox<F> {
    question: String,
    /// Without a filter, long results are cut to the largest rows.
    filter: Option<F>,
    /// The hidden rows of each shortened result. Result 1 comes first.
    hidden: Vec<Vec<Row>>,
    pub suggestions: Suggestions,
}

impl<F, C> Toolbox<F>
where
    F: Fn() -> Result<C>,
    C: Conversation,
{
    pub fn new(question: &str, filter: Option<F>, suggestions: Suggestions) -> Self {
        Self {
            question: question.to_string(),
            filter,
            hidden: Vec::new(),
            suggestions,
        }
    }

    async fn shorten(
        &mut self,
        call: &ToolCall,
        mut rows: Vec<Row>,
        log: &mut Log<impl Write>,
    ) -> Result<String> {
        rows.sort_by_key(|row| std::cmp::Reverse(row.size));
        if rows.len() <= MAX_ROWS {
            return Ok(lines(&rows));
        }

        let picked = match &self.filter {
            Some(connect) => ask_filter(connect, &self.question, call, &rows, log).await?,
            None => None,
        };
        let (kept, hidden) = match picked {
            Some(picked) => picked.split(rows),
            None => {
                let hidden = rows.split_off(MAX_ROWS);
                (lines(&rows), hidden)
            }
        };
        if hidden.is_empty() {
            return Ok(kept);
        }

        let total = hidden.iter().map(|row| row.size).sum();
        let note = format!(
            "{} rows hidden, {} in total, the largest {}. \
             To see them, call show_hidden with result {} and page 1 to {}.",
            hidden.len(),
            human(total),
            human(hidden[0].size),
            self.hidden.len() + 1,
            hidden.len().div_ceil(MAX_ROWS),
        );
        self.hidden.push(hidden);
        Ok(format!("{kept}\n{note}"))
    }

    fn propose_cleanup(&mut self, call: &ToolCall) -> Result<String> {
        let path = tools::path_input(call, "path")?;
        let reason = call.input["reason"]
            .as_str()
            .context("the input needs a text value called reason")?;
        self.suggestions.propose(&path, reason)
    }

    fn show_hidden(&self, call: &ToolCall) -> Result<String> {
        let number = |name: &str| {
            call.input[name]
                .as_f64()
                .filter(|number| *number >= 1.0)
                .map(|number| number as usize)
                .with_context(|| format!("the input needs a number from 1 called {name}"))
        };
        let (result, page) = (number("result")?, number("page")?);
        let rows = self
            .hidden
            .get(result - 1)
            .with_context(|| format!("there is no result {result} with hidden rows"))?;
        let pages = rows.len().div_ceil(MAX_ROWS);
        let shown = rows
            .chunks(MAX_ROWS)
            .nth(page - 1)
            .with_context(|| format!("result {result} has only {pages} pages"))?;
        Ok(format!("{}\npage {page} of {pages}", lines(shown)))
    }
}

impl<F, C> ToolRunner for Toolbox<F>
where
    F: Fn() -> Result<C>,
    C: Conversation,
{
    async fn run(&mut self, call: &ToolCall, log: &mut Log<impl Write>) -> Result<ToolResult> {
        let outcome = if call.name == "show_hidden" {
            self.show_hidden(call)
        } else if call.name == "propose_cleanup" {
            self.propose_cleanup(call)
        } else {
            match tools::run(call) {
                Ok(Output::Text(text)) => Ok(text),
                Ok(Output::Rows { rows, note }) => Ok(self.shorten(call, rows, log).await? + &note),
                Err(error) => Err(error),
            }
        };
        // An error becomes text for the model, so it can react.
        let (content, is_error) = match outcome {
            Ok(text) => (text, false),
            Err(error) => (format!("{error:#}"), true),
        };
        Ok(ToolResult {
            call_id: call.id.clone(),
            content,
            is_error,
        })
    }
}

/// The rows the filter chose, by index, with its notes.
struct Picked(std::collections::BTreeMap<usize, String>);

impl Picked {
    /// Returns the kept rows as text, and the rest. Both stay biggest first.
    fn split(self, rows: Vec<Row>) -> (String, Vec<Row>) {
        let mut kept = vec![
            "Rows picked by a helper model. Text after # is its note and may be wrong.".into(),
        ];
        let mut hidden = Vec::new();
        for (index, row) in rows.into_iter().enumerate() {
            match self.0.get(&index) {
                Some(note) => kept.push(format!("{row}  # {note}")),
                None => hidden.push(row),
            }
        }
        (kept.join("\n"), hidden)
    }
}

/// Returns None if the filter failed, because the run can go on without it.
/// Only a problem with the log is an error.
async fn ask_filter<C: Conversation>(
    connect: impl Fn() -> Result<C>,
    question: &str,
    call: &ToolCall,
    rows: &[Row],
    log: &mut Log<impl Write>,
) -> Result<Option<Picked>> {
    let started = Instant::now();
    let rows = &rows[..rows.len().min(MAX_FILTER_ROWS)];
    let goal = call.input["goal"].as_str().unwrap_or("not given");
    let prompt = filter::prompt(question, goal, rows);
    let mut entry = json!({"call_id": call.id, "rows": rows.len(), "input": prompt});

    status::update(format!("Sending {} rows to the filter", rows.len()));
    let reply = async { connect()?.send(Input::Question(prompt)).await }.await;
    let picked = match reply {
        Ok(reply) => {
            log.count_tokens("filter", &reply);
            entry["input_tokens"] = json!(reply.input_tokens);
            entry["output_tokens"] = json!(reply.output_tokens);
            match reply.action {
                Action::Answer(text) => {
                    entry["output"] = json!(text);
                    filter::parse(&text, rows.len())
                }
                Action::CallTools(_) => Err(anyhow::anyhow!("the filter asked for a tool")),
            }
        }
        Err(error) => Err(error),
    };
    entry["seconds"] = json!(started.elapsed().as_secs_f64());

    match &picked {
        Ok(keep) => {
            status::detail(format!(
                "[filter] kept {} of {} rows",
                keep.len(),
                rows.len()
            ));
            entry["kept"] = json!(keep.len());
        }
        Err(error) => {
            status::detail(format!(
                "[filter] failed, using the {MAX_ROWS} largest rows: {error:#}"
            ));
            entry["error"] = json!(format!("{error:#}"));
        }
    }
    log.write("filter", entry)?;
    Ok(picked.ok().map(Picked))
}

fn lines(rows: &[Row]) -> String {
    let lines: Vec<String> = rows.iter().map(Row::to_string).collect();
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use anyhow::bail;

    use super::*;
    use crate::model::Reply;
    use crate::safety::Safety;

    /// A pretend filter that always gives the same reply, or fails.
    struct FakeFilter(Option<&'static str>);

    impl Conversation for FakeFilter {
        async fn send(&mut self, input: Input) -> Result<Reply> {
            let Input::Question(prompt) = input else {
                panic!("the filter only gets a question");
            };
            assert!(prompt.contains("Question: why full?\nGoal: find old files\n"));
            assert!(prompt.contains("\n1:    1.2 KiB  row120\n"), "{prompt}");
            let Some(text) = self.0 else {
                bail!("overloaded");
            };
            Ok(Reply {
                action: Action::Answer(text.into()),
                input_tokens: 5,
                output_tokens: 2,
            })
        }
    }

    /// An empty list for a home folder where nothing may be suggested.
    fn no_suggestions() -> Suggestions {
        let home = tempfile::tempdir().unwrap();
        Suggestions::new(Safety::for_home(home.path()).unwrap())
    }

    #[tokio::test]
    async fn a_proposal_ends_up_on_the_list() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("Downloads/old.iso");
        std::fs::create_dir(home.path().join("Downloads")).unwrap();
        std::fs::write(&path, "x").unwrap();
        let suggestions = Suggestions::new(Safety::for_home(home.path()).unwrap());
        let mut toolbox = Toolbox::new("?", Some(|| Ok(FakeFilter(None))), suggestions);
        let call = call("propose_cleanup", json!({"path": path, "reason": "old"}));
        let mut log = Log::new(std::io::sink());
        let result = toolbox.run(&call, &mut log).await.unwrap();
        assert!(!result.is_error, "{}", result.content);
        assert!(!toolbox.suggestions.is_empty());
    }

    fn call(name: &str, input: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "1".into(),
            name: name.into(),
            input,
        }
    }

    fn rows(count: u64) -> Vec<Row> {
        (1..=count)
            .map(|number| Row {
                size: number * 10,
                text: format!("row{number}"),
            })
            .collect()
    }

    /// Shortens 120 rows, and returns the text and the toolbox.
    async fn shorten(
        filter: Option<Option<&'static str>>,
    ) -> (Vec<String>, Toolbox<impl Fn() -> Result<FakeFilter>>) {
        let filter = filter.map(|reply| move || Ok(FakeFilter(reply)));
        let mut toolbox = Toolbox::new("why full?", filter, no_suggestions());
        let call = call("list_folder", json!({"goal": "find old files"}));
        let mut log = Log::new(std::io::sink());
        let text = toolbox.shorten(&call, rows(120), &mut log).await.unwrap();
        (text.lines().map(str::to_string).collect(), toolbox)
    }

    fn assert_is_cut_to_the_largest(lines: &[String]) {
        assert_eq!(lines.len(), MAX_ROWS + 1);
        assert!(lines[0].ends_with("row120") && lines[49].ends_with("row71"));
        assert!(lines[50].starts_with("70 rows hidden, 24.3 KiB in total, the largest 700.0 B."));
        assert!(lines[50].ends_with("result 1 and page 1 to 2."));
    }

    #[tokio::test]
    async fn the_filter_picks_rows_and_the_rest_can_be_shown() {
        let (lines, toolbox) = shorten(Some(Some("119: tiny but old\n1: biggest"))).await;
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[1], "   1.2 KiB  row120  # biggest");
        assert_eq!(lines[2], "    20.0 B  row2  # tiny but old");
        assert!(lines[3].starts_with("118 rows hidden"));

        let show =
            |page| toolbox.show_hidden(&call("show_hidden", json!({"result": 1, "page": page})));
        let first = show(1).unwrap();
        assert!(first.starts_with("   1.2 KiB  row119\n") && first.ends_with("page 1 of 3"));
        assert!(show(3).unwrap().contains("  row1\n"));
        assert!(show(4).is_err());
        assert!(show(0).is_err());
    }

    #[tokio::test]
    async fn a_failed_filter_falls_back_to_the_largest_rows() {
        assert_is_cut_to_the_largest(&shorten(Some(None)).await.0);
        assert_is_cut_to_the_largest(&shorten(Some(Some("no idea"))).await.0);
    }

    #[tokio::test]
    async fn without_a_filter_the_largest_rows_are_kept() {
        assert_is_cut_to_the_largest(&shorten(None).await.0);
    }

    #[tokio::test]
    async fn short_results_are_left_alone() {
        let unused = Some(|| -> Result<FakeFilter> { panic!("should not ask the filter") });
        let mut toolbox = Toolbox::new("why full?", unused, no_suggestions());
        let mut log = Log::new(std::io::sink());
        let call = call("list_folder", json!({}));
        let text = toolbox.shorten(&call, rows(50), &mut log).await.unwrap();
        assert_eq!(text.lines().count(), 50);
    }

    #[tokio::test]
    async fn tool_errors_are_reported_to_the_model() {
        let mut toolbox = Toolbox::new("?", Some(|| Ok(FakeFilter(None))), no_suggestions());
        let mut log = Log::new(std::io::sink());
        for (name, input) in [
            ("delete_everything", json!({})),
            ("list_folder", json!({"folder": "/no/such/folder"})),
            ("show_hidden", json!({"result": 1, "page": 1})),
            ("propose_cleanup", json!({"path": "/usr", "reason": "big"})),
            ("propose_cleanup", json!({"path": "/usr"})),
        ] {
            let result = toolbox.run(&call(name, input), &mut log).await.unwrap();
            assert!(result.is_error && result.call_id == "1", "{name}");
        }
    }
}
