# Disk detective

Ask "what's eating my disk?" in your terminal. An AI model looks through your folders, explains what it found and suggests cleanups. You decide about each one.

> **Warning:** this tool can permanently delete files that you approve. It is a young side project and comes with no warranty. Keep backups, and choose trash instead of delete when unsure.

## What you need

- Linux
- [Rust](https://rustup.rs) (the right version is installed automatically)
- An API key for Gemini or Claude

## Run it

With Gemini:

```bash
export AOS_GEMINI_KEY=your-key
export DECIDER_MODEL=gemini-3.5-flash-lite
cargo run -- "What can I clean up?"
```

With Claude, which is the default:

```bash
export ANTHROPIC_API_KEY=your-key
cargo run -- "What can I clean up?"
```

Add `-v` to see every step and the tokens used.

After the answer, it asks about each suggestion:

```
[1/3] 80.0 MiB  /home/you/.cache/pip
Easy to get back: programs rebuild their caches when needed. Last used today.
[d]elete, [t]rash, [s]kip or [q]uit? (Enter = skip)
```

Trash can be undone, but frees no space until you empty it.

## Privacy

Your question and the names, sizes and dates of files and folders are sent to the model's provider (Google or Anthropic). What is written inside your files is never read or sent.

Each run is logged in `~/.local/state/disk-detective/`, on your computer only.

## How it stays safe

The model can only look and suggest. These rules are in code, so the model can't skip them:

- Only items inside `~/.cache` and `~/Downloads` can be suggested.
- In Downloads, files that look important are refused, such as documents, photos, keys and Git repositories.
- Items with another disk mounted inside are refused.
- Nothing is removed without your answer, and every check runs again just before it is. Items in use by a program are refused then.

A cheap model also checks your request first and rejects unrelated or suspicious ones.

**Limits:** importance is judged from file names, types and dates, not contents, and the word list is English. An important file with an unusual name is only marked "Check first", so read that line before you delete.

## Settings

| Variable | What it sets |
|---|---|
| `DECIDER_MODEL` | The main model. Names starting with `gemini-` use Gemini, others use Claude |
| `FILTER_MODEL` | The cheaper model that shortens long lists, or `off` |
| `GUARD_MODEL` | The model that checks your request |

## License

[MIT](LICENSE)
