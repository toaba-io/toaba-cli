//! How commands print their results: text for people, or JSON for scripts and agents. JSON goes
//! to stdout alone; messages for people stay on stderr.

use std::fmt::Display;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use indicatif::HumanBytes;
use serde::Serialize;

use crate::theme;

/// Set while a command has cleaning up to do on Ctrl+C, which it then handles itself. Otherwise
/// Ctrl+C stops the CLI at once.
pub static CLEANS_UP_ON_CTRL_C: AtomicBool = AtomicBool::new(false);

/// Runs `work` with Ctrl+C left to the caller: `None` when Ctrl+C came first.
pub async fn until_ctrl_c<T>(work: impl Future<Output = T>) -> Option<T> {
    CLEANS_UP_ON_CTRL_C.store(true, Ordering::Relaxed);
    let done = tokio::select! {
        done = work => Some(done),
        _ = tokio::signal::ctrl_c() => None,
    };
    CLEANS_UP_ON_CTRL_C.store(false, Ordering::Relaxed);
    done
}

/// Stops the CLI as Ctrl+C does, giving back the cursor a picker or a bar hides.
pub fn exit_interrupted() -> ! {
    let _ = console::Term::stderr().show_cursor();
    std::process::exit(130)
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Output {
    Text,
    Json,
}

/// Prints `value` as JSON on stdout.
pub fn print_json(value: &impl Serialize) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

/// `text` starting with a capital, for an error shown as a line of its own.
pub fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// An error the command has already shown: it exits with 1 and prints nothing more.
#[derive(Debug)]
pub struct Reported;

impl std::fmt::Display for Reported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("already reported")
    }
}

impl std::error::Error for Reported {}

#[derive(Debug)]
pub struct Unsettled {
    pub message: String,
    pub idempotency_key: String,
}

impl std::fmt::Display for Unsettled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Unsettled {}

/// Shows `err` on stderr, and with -o json on stdout too, so stdout always holds JSON.
pub fn fail(err: &anyhow::Error, output: Output) {
    eprintln!("Error: {err:?}");
    if output == Output::Json {
        let _ = print_json(&error_object(err));
    }
}

pub fn error_object(err: &anyhow::Error) -> serde_json::Value {
    let mut object = serde_json::json!({ "error": format!("{err:#}") });
    if let Some(unsettled) = err.downcast_ref::<Unsettled>() {
        object["idempotency_key"] = unsettled.idempotency_key.clone().into();
    }
    object
}

#[derive(Clone, Copy)]
pub enum Stdio {
    Stdout,
    Stderr,
}

impl Stdio {
    pub fn on(self, style: console::Style) -> console::Style {
        match self {
            Stdio::Stdout => style.for_stdout(),
            Stdio::Stderr => style.for_stderr(),
        }
    }
}

/// The widest of `header` and `values`, in terminal cells, to line up a column. An emoji or a CJK
/// character takes two cells, so widths are measured as displayed, not by counting characters.
pub fn width<S: AsRef<str>>(header: &str, values: impl IntoIterator<Item = S>) -> usize {
    values
        .into_iter()
        .map(|value| console::measure_text_width(value.as_ref()))
        .chain([console::measure_text_width(header)])
        .max()
        .unwrap_or(0)
}

/// `text` with each control character, such as an escape or a line break, replaced by \u{fffd}.
pub fn plain(text: &str) -> String {
    controls_replaced(text, &[])
}

/// `text` with each control character but line breaks and tabs replaced by \u{fffd}.
pub fn printable(text: &str) -> String {
    controls_replaced(text, &['\n', '\t'])
}

fn controls_replaced(text: &str, kept: &[char]) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() && !kept.contains(&c) {
                '\u{fffd}'
            } else {
                c
            }
        })
        .collect()
}

/// A file with its type and size, such as `ui/logo.png (image/png, 3.00 KiB)`.
pub fn file(path: &str, content_type: &str, size_bytes: u64) -> String {
    format!(
        "{} ({}, {})",
        plain(path),
        plain(content_type),
        HumanBytes(size_bytes)
    )
}

/// `text` cut to `max` terminal cells, ending in … when it was longer.
pub fn short(text: &str, max: usize) -> String {
    console::truncate_str(text, max, "…").into_owned()
}

/// A day in the local time zone, such as `9 Nov 2026`.
pub fn date(time: &DateTime<Utc>) -> String {
    time.with_timezone(&chrono::Local)
        .format("%-d %b %Y")
        .to_string()
}

/// A moment on the local clock, such as `12:04:52`.
pub fn clock(time: &DateTime<Utc>) -> String {
    time.with_timezone(&chrono::Local)
        .format("%H:%M:%S")
        .to_string()
}

/// A day and a moment on the local clock, such as `2026-12-15 12:04:52`.
pub fn moment(time: &DateTime<Utc>) -> String {
    time.with_timezone(&chrono::Local)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

/// How long ago `time` was, such as `3 hours ago`: it reads the same in any time zone. JSON keeps
/// the exact time.
pub fn ago(time: &DateTime<Utc>) -> String {
    ago_from(time, &Utc::now())
}

fn ago_from(time: &DateTime<Utc>, now: &DateTime<Utc>) -> String {
    // A clock a little ahead of the server's makes a moment ago look like the future.
    let elapsed = (*now - *time).to_std().unwrap_or_default();
    timeago::Formatter::new()
        .min_unit(timeago::TimeUnit::Minutes)
        .too_low("just now")
        .convert(elapsed)
}

/// The first three of `items`, then how many more there are.
pub fn few(items: &[String], separator: &str) -> String {
    match items.len() {
        0..=3 => items.join(separator),
        n => format!("{}{separator}+{} more", items[..3].join(separator), n - 3),
    }
}

/// How many changes of each kind a plan lists before it says how many more there are.
pub const LISTED: usize = 20;

/// A line for each row, ending in `what`, then how many of the `total` aren't among them.
pub fn listing(
    mark: &str,
    rows: &[String],
    total: usize,
    what: &str,
    dim: &dyn Fn(&str) -> String,
) -> String {
    let mut text = String::new();
    for row in rows {
        text.push_str(&format!("  {mark} {row}  {}\n", dim(what)));
    }
    if total > rows.len() {
        let more = format!("… and {} more {what}", total - rows.len());
        text.push_str(&format!("  {mark} {}\n", dim(&more)));
    }
    text
}

/// Prints a table on stdout: the headers, then the rows, each column as wide as its widest cell.
pub fn table<const N: usize>(headers: [&str; N], rows: &[[String; N]]) {
    for line in table_lines(headers, rows) {
        println!("{line}");
    }
}

pub fn table_lines<const N: usize>(headers: [&str; N], rows: &[[String; N]]) -> Vec<String> {
    let widths: [usize; N] =
        std::array::from_fn(|column| width(headers[column], rows.iter().map(|row| &row[column])));
    let line = |cells: [&str; N]| {
        let padded: Vec<String> = cells
            .iter()
            .zip(&widths)
            .map(|(cell, width)| pad(cell, *width))
            .collect();
        padded.join("  ").trim_end().to_string()
    };
    std::iter::once(line(headers))
        .chain(
            rows.iter()
                .map(|row| line(std::array::from_fn(|column| row[column].as_str()))),
        )
        .collect()
}

pub const LABEL: usize = 11;

pub const NESTED: usize = 2;

pub const FIELD: usize = NESTED + LABEL;

pub fn row(label: &str, value: impl Display) -> String {
    format!("{}{value}", pad(label, LABEL))
}

pub fn field(label: &str, value: impl Display) -> String {
    format!("{}{}", " ".repeat(NESTED), row(label, value))
}

pub fn mark(symbol: impl Display, label: &str, value: impl Display) -> String {
    format!("{symbol} {}", row(label, value))
}

pub fn done(label: &str, value: impl Display) -> String {
    mark(theme::accent().apply_to("✓"), label, value)
}

/// `items` joined by `separator` and wrapped between items into lines of `width`, each after the
/// first starting `indent` cells in.
pub fn wrap(items: &[String], separator: &str, indent: usize, width: usize) -> String {
    let room = width.saturating_sub(indent).max(20);
    let last = items.len().saturating_sub(1);
    let separated: Vec<String> = items
        .iter()
        .enumerate()
        .map(|(n, item)| {
            if n == last {
                item.clone()
            } else {
                format!("{item}{separator}")
            }
        })
        .collect();
    let words: Vec<textwrap::core::Word> = separated
        .iter()
        .map(|item| textwrap::core::Word::from(item.as_str()))
        .collect();
    textwrap::wrap_algorithms::wrap_first_fit(&words, &[room as f64])
        .iter()
        .map(|line| {
            let text: String = line
                .iter()
                .map(|word| format!("{}{}", word.word, word.whitespace))
                .collect();
            text.trim_end().to_string()
        })
        .collect::<Vec<_>>()
        .join(&format!("\n{}", " ".repeat(indent)))
}

/// Each line of `text` without control characters, the lines after the first `indent` cells in.
pub fn lines(text: &str, indent: usize) -> String {
    text.lines()
        .map(plain)
        .collect::<Vec<_>>()
        .join(&format!("\n{}", " ".repeat(indent)))
}

/// How long a step took, to a tenth of a second, dim, such as `(11s 200ms)`.
pub fn took(took: Duration) -> String {
    let tenths = Duration::from_millis(((took.as_millis() + 50) / 100 * 100) as u64);
    theme::track()
        .apply_to(format!("({})", humantime::format_duration(tenths)))
        .to_string()
}

/// `1 file`, `3 files`.
pub fn count(n: u64, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

pub fn bold(text: &str) -> console::StyledObject<String> {
    console::style(text.to_string()).bold().for_stderr()
}

/// The first 8 characters of a hash, enough to tell deploys apart.
pub fn short_hash(sha256: &str) -> &str {
    &sha256[..8]
}

/// `text` with spaces after it up to `width` terminal cells.
pub fn pad(text: &str, width: usize) -> String {
    console::pad_str(text, width, console::Alignment::Left, None).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_names_and_long_lists_are_cut_short() {
        assert_eq!(short("v1.4", 10), "v1.4");
        // A two-cell character that would straddle the limit is left out.
        let cut = short(&"夏".repeat(40), 10);
        assert!(cut.ends_with('…') && console::measure_text_width(&cut) <= 10);
        let tags: Vec<String> = (1..=5).map(|n| format!("t{n}")).collect();
        assert_eq!(few(&tags, ", "), "t1, t2, t3, +2 more");
        assert_eq!(few(&tags[..3], ", "), "t1, t2, t3");
    }

    #[test]
    fn times_read_as_how_long_ago_in_the_largest_whole_unit() {
        let now: DateTime<Utc> = "2026-11-10T12:00:00Z".parse().unwrap();
        let ago = |time: &str| ago_from(&time.parse().unwrap(), &now);
        assert_eq!(ago("2026-11-10T12:00:05Z"), "just now");
        assert_eq!(ago("2026-11-10T11:59:30Z"), "just now");
        assert_eq!(ago("2026-11-10T11:59:00Z"), "1 minute ago");
        assert_eq!(ago("2026-11-10T09:30:00Z"), "2 hours ago");
        assert_eq!(ago("2026-11-09T11:00:00Z"), "1 day ago");
        assert_eq!(ago("2026-10-27T12:00:00Z"), "2 weeks ago");
        assert_eq!(ago("2026-10-01T12:00:00Z"), "1 month ago");
        assert_eq!(ago("2024-11-01T12:00:00Z"), "2 years ago");
    }

    #[test]
    fn durations_read_to_a_tenth_of_a_second() {
        let took =
            |millis| console::strip_ansi_codes(&took(Duration::from_millis(millis))).into_owned();
        assert_eq!(took(200), "(200ms)");
        assert_eq!(took(11_234), "(11s 200ms)");
        assert_eq!(took(90_000), "(1m 30s)");
    }

    #[test]
    fn columns_line_up_by_displayed_width() {
        let names = ["Beta", "夏イベント", "Summer 🎉"];
        let widest = width("NAME", names);
        assert_eq!(widest, 10);
        for name in names {
            assert_eq!(console::measure_text_width(&pad(name, widest)), 10);
        }
    }
}
