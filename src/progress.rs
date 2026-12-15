//! One spinner line that follows a command's steps and ends as its result, in the brand's colours.
//! indicatif hides it when stderr isn't a terminal.

use std::borrow::Cow;
use std::sync::Mutex;
use std::time::Duration;

use indicatif::{ProgressBar, ProgressStyle};

use crate::{output, theme};

/// The line or bar on screen now, so a note can be printed above it rather than through it.
static CURRENT: Mutex<Option<ProgressBar>> = Mutex::new(None);

/// Starts the line, spinning beside `message`.
pub fn start(message: impl Into<Cow<'static, str>>) -> ProgressBar {
    spin("{spinner} {msg}", message)
}

/// Starts the line, spinning beside `message` and how long its step has run.
pub fn ticking(message: impl Into<Cow<'static, str>>) -> ProgressBar {
    spin("{spinner} {msg} {elapsed:.dim}", message)
}

/// Moves the line on to the next step, timed from now.
pub fn step(line: &ProgressBar, message: impl Into<Cow<'static, str>>) {
    line.reset_elapsed();
    line.set_message(message);
}

fn spin(template: &str, message: impl Into<Cow<'static, str>>) -> ProgressBar {
    let line = ProgressBar::new_spinner()
        .with_style(spinner(template))
        .with_message(message);
    line.enable_steady_tick(Duration::from_millis(100));
    show(line)
}

/// Starts a bar of `total` bytes after `label`.
pub fn bar(total: u64, label: &str) -> ProgressBar {
    show(ProgressBar::new(total).with_style(bytes(label)))
}

fn show(line: ProgressBar) -> ProgressBar {
    *CURRENT.lock().expect("no panics") = Some(line.clone());
    line
}

/// Prints a line for the person while work goes on: above the line or bar on screen, if any.
pub fn note(message: &str) {
    above(|| eprintln!("{message}"));
}

/// Runs `print` with the line or bar on screen, if any, out of its way, so what it prints to
/// stdout or stderr lands above it.
pub fn above<R>(print: impl FnOnce() -> R) -> R {
    let current = CURRENT.lock().expect("no panics").clone();
    match current {
        Some(line) if !line.is_finished() && !line.is_hidden() => line.suspend(print),
        _ => print(),
    }
}

/// Runs `work` behind the line. When it fails, the line ends with ✗ and the step, which is
/// `message` without its ellipsis; otherwise the line goes, leaving room for the result.
pub async fn during<T>(
    message: &'static str,
    work: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    let line = start(message);
    let result = work.await;
    match &result {
        Ok(_) => line.finish_and_clear(),
        Err(_) => failed(&line, message.trim_end_matches('…')),
    }
    result
}

pub async fn timed<T>(
    doing: &str,
    what: &str,
    work: impl Future<Output = anyhow::Result<T>>,
    done: impl FnOnce(&T, &str) -> String,
) -> anyhow::Result<T> {
    let line = start(output::row(doing, what));
    let result = work.await;
    let took = output::took(line.elapsed());
    match &result {
        Ok(value) => finish(&line, done(value, &took)),
        Err(_) => failed(&line, &output::row(doing, format!("{what} {took}"))),
    }
    result
}

pub fn clear() {
    if let Some(line) = &*CURRENT.lock().expect("no panics") {
        line.finish_and_clear();
    }
}

/// `template` with a Tangerine spinner.
pub fn spinner(template: &str) -> ProgressStyle {
    let ticks: Vec<String> = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏ "
        .chars()
        .map(|tick| theme::accent().apply_to(tick).to_string())
        .collect();
    let ticks: Vec<&str> = ticks.iter().map(String::as_str).collect();
    ProgressStyle::with_template(template)
        .expect("the template is valid")
        .tick_strings(&ticks)
}

/// Ends the line, leaving `message` in its place as an ordinary line of output.
pub fn finish(line: &ProgressBar, message: String) {
    line.finish_and_clear();
    eprintln!("{message}");
}

/// Ends the line with ✗ and the step that failed. The error follows on its own line.
pub fn failed(line: &ProgressBar, step: &str) {
    line.finish_and_clear();
    eprintln!("{} {step}", theme::failure().apply_to("✗"));
}

/// A Tangerine bar of bytes done, after `label`. 209 is Tangerine among the 256 colours.
fn bytes(label: &str) -> ProgressStyle {
    ProgressStyle::with_template(&format!(
        "{label}  {{bar:24.209/dim}}  {{bytes}} / {{total_bytes}}"
    ))
    .expect("the template is valid")
    .progress_chars("━━─")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_renames_the_line_and_times_it_afresh() {
        let line = ProgressBar::hidden().with_message("Building Functions…");
        std::thread::sleep(Duration::from_millis(50));
        step(&line, "Uploading 60.91 KiB…");
        assert_eq!(line.message(), "Uploading 60.91 KiB…");
        assert!(line.elapsed() < Duration::from_millis(50));
        assert_eq!(above(|| 7), 7);
    }
}
