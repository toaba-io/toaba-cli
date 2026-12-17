//! `toaba functions dev`: a functions project deployed to a channel on every save, with the
//! channel's invocations and logs alongside.

use std::collections::BTreeSet;
use std::future::{Future, ready};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use futures_util::stream::{self, Stream, StreamExt, TryStreamExt};
use indicatif::{HumanBytes, ProgressBar};
use notify_debouncer_full::notify::event::{CreateKind, ModifyKind, RemoveKind};
use notify_debouncer_full::notify::{EventKind, RecommendedWatcher, RecursiveMode};
use notify_debouncer_full::{DebounceEventResult, Debouncer, RecommendedCache, new_debouncer};
use serde::Serialize;

use super::logs::{self, TIME, note, out, quiet};
use super::{build, changes, live, plan, read, running, runs, serving, serving_hash, upload};
use crate::api;
use crate::output::{Output, Stdio, bold, clock, few, lines, plain, row, short_hash, took};
use crate::prompt::YesArg;
use crate::target::Target;
use crate::{progress, theme};

const QUIET: Duration = Duration::from_millis(300);

const SOURCES: [&str; 5] = ["cs", "csproj", "props", "targets", "json"];

#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Report {
    Building {
        changed: Vec<String>,
    },
    Deployed {
        sha256: String,
        functions: Vec<String>,
        #[serde(skip)]
        before: Vec<String>,
        #[serde(skip)]
        took: Duration,
    },
    Unchanged {
        sha256: String,
    },
    BuildFailed {
        errors: Vec<String>,
    },
    StartFailed {
        sha256: String,
        reason: String,
    },
    DeployFailed {
        error: String,
    },
}

pub async fn run(
    target: &Target,
    path: &Path,
    channel: &str,
    yes: &YesArg,
    output: Output,
) -> anyhow::Result<()> {
    let project = build::project(path)?.with_context(|| {
        format!(
            "{} is a build `dotnet publish` wrote: dev rebuilds on every save, so it takes the \
             functions project, a folder with one .csproj or the .csproj itself",
            path.display()
        )
    })?;
    let name = build::name(&project);
    let own = read(target, channel).await?;
    let main = running(target, channel, own.as_ref()).await?;
    plan(
        &plan_rows(&name, &project, channel, own.as_ref(), main.as_ref()),
        &format!("Deploy to channel {channel} on every save?"),
        yes,
    )?;

    let (_watcher, changes) = watch(&project)?;
    let main = main.map(|main| main.functions).unwrap_or_default();
    let (project, name, main) = (&project, &name, &main);
    let reports = builds(changes, move || {
        deploy(target, project, name, channel, main, output)
    })
    .map(|report| show(&report, name, channel, output));
    let listening = format!("listening on channel {channel}, Ctrl+C to stop");
    let idle = logs::idle(channel, channel);
    let feed = logs::hinted(logs::feed(&target.client, &target.app_id, channel))
        .map(|feed| feed.and_then(|feed| logs::show(feed, channel, &listening, &idle, output)));
    quiet(stream::select(feed, reports).try_collect().await)
}

fn plan_rows(
    name: &str,
    project: &Path,
    channel: &str,
    own: Option<&api::FunctionsDeployment>,
    main: Option<&api::Deployment>,
) -> [String; 3] {
    let path = plain(&project.display().to_string());
    [
        row(
            "Project",
            format!("{}  {}", bold(name), theme::track().apply_to(path)),
        ),
        row("Channel", bold(channel)),
        row("Serving", serving(runs(channel, own, main))),
    ]
}

type Watcher = Debouncer<RecommendedWatcher, RecommendedCache>;

fn watch(
    project: &Path,
) -> anyhow::Result<(
    Watcher,
    futures_channel::mpsc::UnboundedReceiver<Vec<String>>,
)> {
    let root = project
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let root =
        std::fs::canonicalize(root).with_context(|| format!("couldn't read {}", root.display()))?;
    let (changed, changes) = futures_channel::mpsc::unbounded();
    let mut watcher = new_debouncer(QUIET, None, {
        let root = root.clone();
        move |events: DebounceEventResult| {
            let names: Vec<String> = events
                .into_iter()
                .flatten()
                .flat_map(|event| {
                    let kind = event.kind;
                    event
                        .event
                        .paths
                        .into_iter()
                        .filter_map(|path| source_change(&root, &kind, &path))
                        .collect::<Vec<_>>()
                })
                .collect();
            if !names.is_empty() {
                let _ = changed.unbounded_send(names);
            }
        }
    })?;
    watcher
        .watch(&root, RecursiveMode::Recursive)
        .with_context(|| format!("couldn't watch {} for changes", root.display()))?;
    Ok((watcher, changes))
}

fn source_change(root: &Path, kind: &EventKind, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let skipped = relative.components().any(|part| {
        part.as_os_str()
            .to_str()
            .is_some_and(|name| name == "bin" || name == "obj" || name.starts_with('.'))
    });
    let source = relative
        .extension()
        .is_some_and(|extension| SOURCES.iter().any(|source| extension == *source));
    let edit = match kind {
        EventKind::Create(_) | EventKind::Remove(_) => true,
        EventKind::Modify(modify) => !matches!(modify, ModifyKind::Metadata(_)),
        _ => false,
    };
    (!skipped && ((source && edit) || folder(kind, path)))
        .then(|| plain(&relative.to_string_lossy()))
}

fn folder(kind: &EventKind, path: &Path) -> bool {
    match kind {
        EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder) => true,
        EventKind::Create(CreateKind::File) | EventKind::Remove(RemoveKind::File) => false,
        // A rename doesn't say what it moved: a folder moved away is known by its missing extension.
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_)) => {
            path.is_dir() || path.extension().is_none()
        }
        _ => false,
    }
}

/// A build at once, then one for each batch of changes; changes during a build wait for it, and
/// lead to one more build after it.
fn builds<'a, F, Fut>(
    changes: impl Stream<Item = Vec<String>> + 'a,
    deploy: F,
) -> impl Stream<Item = Report> + 'a
where
    F: Fn() -> Fut + 'a,
    Fut: Future<Output = Report> + 'a,
{
    let batches = changes.ready_chunks(64).map(|batches| {
        let names: BTreeSet<String> = batches.into_iter().flatten().collect();
        names.into_iter().collect()
    });
    stream::once(ready(Vec::new()))
        .chain(batches)
        .flat_map(move |changed| {
            stream::once(ready(Report::Building { changed })).chain(stream::once(deploy()))
        })
}

async fn deploy(
    target: &Target,
    project: &Path,
    name: &str,
    channel: &str,
    main: &[String],
    output: Output,
) -> Report {
    let since = Instant::now();
    let line = match output {
        Output::Text => progress::ticking(format!("Building {name}…")),
        Output::Json => ProgressBar::hidden(),
    };
    let report = match build::built(project, name).await {
        Ok(bundle) => shipped(target, channel, main, bundle, since, &line)
            .await
            .unwrap_or_else(|err| Report::DeployFailed {
                error: format!("{err:#}"),
            }),
        Err(err) => Report::BuildFailed {
            errors: err.root_cause().to_string().lines().map(plain).collect(),
        },
    };
    line.finish_and_clear();
    report
}

async fn shipped(
    target: &Target,
    channel: &str,
    main: &[String],
    bundle: build::Bundle,
    since: Instant,
    line: &ProgressBar,
) -> anyhow::Result<Report> {
    let own = target
        .client
        .functions_deployment(&target.app_id, channel)
        .await?;
    if serving_hash(own.as_ref()) == Some(bundle.sha256.as_str()) {
        return Ok(Report::Unchanged {
            sha256: bundle.sha256,
        });
    }
    let before = own
        .and_then(|own| own.serving)
        .map_or_else(|| main.to_vec(), |serving| serving.functions);
    let size = HumanBytes(bundle.zip.len() as u64);
    progress::step(line, format!("Uploading {size}…"));
    let sha256 = upload(target, channel, bundle.zip).await?.bundle_sha256;
    progress::step(line, format!("Starting {}…", short_hash(&sha256)));
    Ok(match live(target, channel, &sha256).await {
        Ok(_) => Report::Deployed {
            sha256,
            functions: bundle.functions,
            before,
            took: since.elapsed(),
        },
        Err(err) => Report::StartFailed {
            sha256,
            reason: format!("{err:#}"),
        },
    })
}

fn show(report: &Report, name: &str, channel: &str, output: Output) -> anyhow::Result<()> {
    match output {
        Output::Json => {
            let json = serde_json::to_string(report)?;
            progress::above(|| out(&json))?;
        }
        Output::Text => {
            let line = report_line(&Utc::now(), name, channel, report);
            progress::above(|| eprintln!("{line}"));
        }
    }
    Ok(())
}

fn report_line(time: &DateTime<Utc>, name: &str, channel: &str, report: &Report) -> String {
    let at = |text: String| format!("{}  {text}", theme::track().apply_to(clock(time)));
    let failed = |heading: &str, rest: &str| {
        let rest = textwrap::dedent(rest);
        let under = if rest.trim().is_empty() {
            String::new()
        } else {
            format!("\n{}{}", " ".repeat(TIME + 2), lines(&rest, TIME + 2))
        };
        at(format!(
            "{}{under}",
            theme::failure().apply_to(format!("✗ {heading}"))
        ))
    };
    match report {
        Report::Building { changed } if changed.is_empty() => {
            note(time, &format!("building {name}…"), Stdio::Stderr)
        }
        Report::Building { changed } => note(
            time,
            &format!("{} changed, building…", few(changed, ", ")),
            Stdio::Stderr,
        ),
        Report::Deployed {
            sha256,
            functions,
            before,
            took: elapsed,
        } => at(format!(
            "{} deployed {} {}   {}",
            theme::accent().apply_to("✓"),
            short_hash(sha256),
            took(*elapsed),
            changes(functions, before, usize::MAX)
        )),
        Report::Unchanged { sha256 } => note(
            time,
            &format!(
                "no change: channel {channel} already serves {}",
                short_hash(sha256)
            ),
            Stdio::Stderr,
        ),
        Report::BuildFailed { errors } => failed("build failed", &errors.join("\n")),
        Report::StartFailed { reason: text, .. } | Report::DeployFailed { error: text } => {
            let (heading, rest) = text.split_once('\n').unwrap_or((text, ""));
            failed(heading, rest)
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;
    use notify_debouncer_full::notify::event::{AccessKind, MetadataKind, RenameMode};

    use super::*;
    use crate::config;
    use crate::testing::{put, strings, unstyled};

    const HASH: &str = "907199ed4a6f8b5c3e1d9a7f6b4c2e0d8a6f4b2c0e9d7a5f3b1c8e6d4a20aaaa";

    #[tokio::test]
    async fn changes_during_a_build_lead_to_one_more_build() {
        let (changed, changes) = futures_channel::mpsc::unbounded();
        for batch in [&["Units.cs"][..], &["Summons.cs", "Units.cs"]] {
            changed.unbounded_send(strings(batch)).unwrap();
        }
        let done = || async {
            Report::Unchanged {
                sha256: HASH.into(),
            }
        };
        let reports = builds(changes, done);
        let mut reports = std::pin::pin!(reports);
        let mut next = async || reports.next().await.unwrap();

        assert_eq!(next().await, Report::Building { changed: vec![] });
        assert!(matches!(next().await, Report::Unchanged { .. }));
        assert_eq!(
            next().await,
            Report::Building {
                changed: strings(&["Summons.cs", "Units.cs"])
            }
        );
        assert!(matches!(next().await, Report::Unchanged { .. }));
        drop(changed);
        assert_eq!(reports.next().await, None);
    }

    #[test]
    fn source_files_and_folders_count_and_build_output_does_not() {
        let dir = config::use_test_dir();
        let root = dir.path();
        put(root, &[("Functions.csproj", ""), ("Models/Player.cs", "")]);
        let modified = EventKind::Modify(ModifyKind::Any);
        let counts = |kind: &EventKind, path: &str| source_change(root, kind, &root.join(path));

        for path in [
            "Units.cs",
            "Models/Player.cs",
            "Functions.csproj",
            "Directory.Build.props",
            "build.targets",
            "appsettings.json",
        ] {
            assert_eq!(counts(&modified, path).as_deref(), Some(path));
        }
        for path in [
            "bin/Release/functions.json",
            "obj/Functions.AssemblyInfo.cs",
            ".vs/settings.json",
            "Models/.#Player.cs",
            "Units.cs~",
            "notes.md",
        ] {
            assert_eq!(counts(&modified, path), None, "{path}");
        }
        let renamed = EventKind::Modify(ModifyKind::Name(RenameMode::From));
        assert_eq!(counts(&renamed, "Models").as_deref(), Some("Models"));
        assert_eq!(counts(&renamed, "Trashed").as_deref(), Some("Trashed"));
        let folder = EventKind::Create(CreateKind::Folder);
        assert_eq!(counts(&folder, "Shop").as_deref(), Some("Shop"));
        assert_eq!(counts(&folder, "obj/Release"), None);
        assert_eq!(counts(&EventKind::Create(CreateKind::File), "4913"), None);
        let metadata = EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any));
        assert_eq!(counts(&metadata, "Units.cs"), None);
        assert_eq!(
            counts(&EventKind::Access(AccessKind::Any), "Units.cs"),
            None
        );
        assert_eq!(
            source_change(root, &modified, Path::new("/elsewhere/Units.cs")),
            None
        );
    }

    #[test]
    fn deploys_stand_apart_with_their_errors_under_them() {
        let time = "2026-12-14T12:04:31Z".parse().unwrap();
        let at = clock(&time);
        let line = |report: Report| unstyled(&report_line(&time, "Functions", "beta", &report));

        assert_eq!(
            line(Report::Building { changed: vec![] }),
            format!("{at}  building Functions…")
        );
        assert_eq!(
            line(Report::Building {
                changed: strings(&["Models", "Units.cs"])
            }),
            format!("{at}  Models, Units.cs changed, building…")
        );
        assert_eq!(
            line(Report::Deployed {
                sha256: HASH.into(),
                functions: strings(&["grant_gold", "level_up", "summon", "toggle_music"]),
                before: strings(&["grant_gold", "summon", "toggle_music"]),
                took: Duration::from_millis(11_200),
            }),
            format!("{at}  ✓ deployed 907199ed (11s 200ms)   + level_up   4 functions in all")
        );
        assert_eq!(
            line(Report::Unchanged {
                sha256: HASH.into()
            }),
            format!("{at}  no change: channel beta already serves 907199ed")
        );
        let error = "Units.cs(12,5): error CS0103: The name 'gold' does not exist";
        assert_eq!(
            line(Report::BuildFailed {
                errors: strings(&[error])
            }),
            format!("{at}  ✗ build failed\n            {error}")
        );
        assert_eq!(
            line(Report::StartFailed {
                sha256: HASH.into(),
                reason: "functions 907199ed failed to start:\n    Missing ScoreTable\n       at \
                         Main()\nChannel beta still serves functions 3f9a1c0b"
                    .into(),
            }),
            format!(
                "{at}  ✗ functions 907199ed failed to start:\n                Missing ScoreTable\n\
                 \x20                  at Main()\n            Channel beta still serves functions \
                 3f9a1c0b"
            )
        );
        assert_eq!(
            line(Report::DeployFailed {
                error: "channel beta does not exist".into()
            }),
            format!("{at}  ✗ channel beta does not exist")
        );
    }

    #[test]
    fn json_reports_are_events() {
        let deployed = Report::Deployed {
            sha256: HASH.into(),
            functions: strings(&["summon"]),
            before: vec![],
            took: Duration::ZERO,
        };
        assert_eq!(
            serde_json::to_value(&deployed).unwrap(),
            serde_json::json!({ "event": "deployed", "sha256": HASH, "functions": ["summon"] })
        );
        let failed = Report::BuildFailed {
            errors: strings(&["Units.cs(1,1): error"]),
        };
        assert_eq!(
            serde_json::to_value(&failed).unwrap(),
            serde_json::json!({ "event": "build_failed", "errors": ["Units.cs(1,1): error"] })
        );
    }

    #[tokio::test]
    async fn dev_refuses_main_and_a_finished_build() {
        let cli = crate::Cli::try_parse_from(["toaba", "functions", "dev", "--channel", "main"]);
        let crate::Command::Functions { command } = cli.unwrap().command else {
            panic!("not a functions command")
        };
        let err = super::super::run(command, Output::Text).await.unwrap_err();
        assert!(err.to_string().contains("toaba functions promote"), "{err}");

        let dir = config::use_test_dir();
        put(dir.path(), &[("publish/functions.json", "{}")]);
        assert_eq!(build::project(&dir.path().join("publish")).unwrap(), None);
    }
}
