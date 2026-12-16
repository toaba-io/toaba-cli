//! `toaba game-data`: an app's game data, downloaded for tests, and the code generated from it,
//! written as the Unity editor does.

mod download;
mod summary;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, anyhow, bail};
use clap::{Subcommand, ValueEnum};
use console::style;
use serde_json::json;
use tempfile::NamedTempFile;

use crate::output::{
    LISTED, Output, Reported, ago, bold, few, listing, pad, plain, print_json, width,
};
use crate::target::{self, AppArg, Target};
use crate::{api, progress, theme};

/// The newest format of the generated code the CLI knows, for every target.
const FORMAT: u32 = 1;

/// Only files whose name ends so are written or deleted.
const GENERATED: &str = ".g.cs";

const TEMP: &str = ".toaba-";

#[derive(Subcommand)]
pub enum Command {
    /// Write the code generated from a channel's game data into a folder
    ///
    /// Rewrites the .g.cs files that changed and deletes the other .g.cs files in the folder
    /// itself. --check writes nothing and exits with code 1 when the files would change. Prints
    /// how many types of each kind the code holds and what changed since the code in the folder
    /// was generated.
    Generate {
        #[command(flatten)]
        args: GenerateArgs,
        #[command(flatten)]
        app: AppArg,
    },
    /// Download the game data a channel serves into a folder, for tests
    ///
    /// Writes each file as `files/<sha256>` and names the deploy in `game-data.json`, which
    /// `TestGameData.LoadAsync` reads. Keeps the intact files already there and removes those of
    /// earlier deploys.
    Download {
        #[command(flatten)]
        args: download::Args,
        #[command(flatten)]
        app: AppArg,
    },
}

#[derive(clap::Args)]
pub struct Served {
    /// The channel whose game data to use
    #[arg(long, default_value = "main", value_parser = target::slug("channel"))]
    channel: String,
    /// The bookmark whose game data to use, in place of a channel's
    #[arg(long, value_parser = target::slug("bookmark"), conflicts_with = "channel")]
    bookmark: Option<String>,
}

impl Served {
    async fn deploy(
        &self,
        client: &api::Client,
        app_id: &str,
    ) -> anyhow::Result<api::GameDataBookmark> {
        match &self.bookmark {
            Some(bookmark) => client.bookmark(app_id, bookmark).await,
            None => client.served_deploy(app_id, &self.channel).await,
        }
    }

    /// The options that pick this game data again.
    fn options(&self) -> String {
        match (&self.bookmark, self.channel.as_str()) {
            (Some(bookmark), _) => format!(" --bookmark {bookmark}"),
            (None, "main") => String::new(),
            (None, channel) => format!(" --channel {channel}"),
        }
    }
}

#[derive(clap::Args)]
pub struct GenerateArgs {
    #[command(flatten)]
    served: Served,
    /// The namespace of the generated code
    #[arg(long, default_value = "GameDefinitions")]
    namespace: String,
    /// The language the code is for
    #[arg(long, value_enum, default_value_t = CodeTarget::Csharp)]
    target: CodeTarget,
    /// The folder to write into, created if missing
    #[arg(long, value_name = "DIR", default_value = "Assets/Toaba/Generated")]
    out: PathBuf,
    /// Write nothing, and exit with code 1 when the files would change
    #[arg(long)]
    check: bool,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum CodeTarget {
    /// C#, for Unity and .NET
    Csharp,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    New,
    Changed,
    Removed,
}

const WRITTEN: &[Change] = &[Change::New, Change::Changed];

type Changes = BTreeMap<String, Change>;

fn paths(changes: &Changes, kinds: &[Change]) -> Vec<String> {
    changes
        .iter()
        .filter(|(_, change)| kinds.contains(change))
        .map(|(path, _)| path.clone())
        .collect()
}

pub async fn run(command: Command, output: Output) -> anyhow::Result<()> {
    match command {
        Command::Generate { args, app } => {
            // Found before the spinner starts, since finding it may ask which app.
            let target = target::app(app).await?;
            let generated = generate(&target, &args).await?;
            report(&args, &generated, output)
        }
        Command::Download { args, app } => {
            let target = target::app(app).await?;
            download::run(&target, &args, output).await
        }
    }
}

struct Generated {
    code: api::GameCode,
    changes: Changes,
    since_last: Option<summary::Differences>,
}

async fn generate(target: &Target, args: &GenerateArgs) -> anyhow::Result<Generated> {
    let code = progress::during("Generating the code…", fetch(target, args)).await?;
    let (changes, existing) = plan(&args.out, &code.files)?;
    let since_last = summary::since_last(&code.files, &existing, &code.summary);
    if !args.check {
        apply(&args.out, &code.files, &changes)?;
    }
    Ok(Generated {
        code,
        changes,
        since_last,
    })
}

async fn game_client(target: &Target) -> anyhow::Result<(api::Client, String)> {
    let key = target.newest_publishable_key().await?;
    let refused = format!(
        "{} has no usable publishable key, create one in the dashboard",
        target.app_name
    );
    let client = target
        .client
        .with_publishable_key(&key.key, refused.as_str());
    Ok((client, refused))
}

async fn fetch(target: &Target, args: &GenerateArgs) -> anyhow::Result<api::GameCode> {
    let (client, refused) = game_client(target).await?;
    let code_target = args
        .target
        .to_possible_value()
        .expect("no target is skipped");
    let served = &args.served;
    let bookmark = match &served.bookmark {
        Some(bookmark) => bookmark.clone(),
        None => {
            client
                .served_deploy(&target.app_id, &served.channel)
                .await
                .map_err(|err| explain(err, served, &refused))?
                .id
        }
    };
    client
        .game_code(
            &target.app_id,
            &bookmark,
            code_target.get_name(),
            FORMAT,
            &args.namespace,
        )
        .await
        .map_err(|err| explain_code(err, args, &refused))
}

fn explain(err: anyhow::Error, served: &Served, refused: &str) -> anyhow::Error {
    match err
        .downcast_ref::<api::Error>()
        .and_then(|answer| answer.code.as_deref())
    {
        Some("not_found") => match &served.bookmark {
            None => anyhow!(
                "channel {} serves no game data yet: deploy game data in the dashboard, or pass \
                 `--bookmark <name>`",
                served.channel
            ),
            Some(bookmark) => anyhow!(
                "bookmark {bookmark} has no deploy yet: deploy game data to it in the dashboard"
            ),
        },
        Some("forbidden") => anyhow!("{refused}"),
        _ => err,
    }
}

fn explain_code(err: anyhow::Error, args: &GenerateArgs, refused: &str) -> anyhow::Error {
    let Some(answer) = err.downcast_ref::<api::Error>() else {
        return err;
    };
    match answer.code.as_deref() {
        Some("names_clash") => {
            let clashes: String = answer
                .extra
                .get("clashes")
                .and_then(|clashes| clashes.as_array())
                .into_iter()
                .flatten()
                .filter_map(|clash| clash.as_str())
                .map(|clash| format!("\n  {}", plain(clash)))
                .collect();
            anyhow!(
                "some names in the game data become the same name in the code, rename one of each, \
                 deploy, and generate again:{clashes}"
            )
        }
        Some("validation_failed") if answer.fields.contains_key("namespace") => anyhow!(
            "the namespace {} was refused: {}",
            args.namespace,
            answer.fields["namespace"].join(", ")
        ),
        _ => explain(err, &args.served, refused),
    }
}

/// What writing `files` into `out` changes, and the bytes of each already there. Fails, before
/// anything is written, when a path isn't a generated file inside `out`.
fn plan(out: &Path, files: &[api::CodeFile]) -> anyhow::Result<(Changes, Vec<Option<Vec<u8>>>)> {
    if let Some(file) = files.iter().find(|file| !generated(&file.path)) {
        bail!(
            "Toaba's answer names {:?}, which isn't a {GENERATED} file inside {}, so nothing was \
             written",
            file.path,
            out.display()
        );
    }
    let answered: BTreeSet<&str> = files.iter().map(|file| file.path.as_str()).collect();
    let removed = top_level(out)?
        .into_iter()
        .filter(|name| name.ends_with(GENERATED) && !answered.contains(name.as_str()))
        .map(|name| (name, Change::Removed));
    let existing = files
        .iter()
        .map(|file| existing(&out.join(&file.path)))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let changes = files
        .iter()
        .zip(&existing)
        .filter_map(|(file, bytes)| Some((file.path.clone(), change(file, bytes.as_deref())?)))
        .chain(removed)
        .collect();
    Ok((changes, existing))
}

fn existing(path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("couldn't read {}", path.display())),
    }
}

/// What writing `file` over `existing` does, or `None` when it's there already.
fn change(file: &api::CodeFile, existing: Option<&[u8]>) -> Option<Change> {
    match existing {
        Some(bytes) if bytes == file.content.as_bytes() => None,
        Some(_) => Some(Change::Changed),
        None => Some(Change::New),
    }
}

/// Whether `path` names a generated file inside the folder: names joined by `/`, none of them
/// empty, `.` or `..`, nor holding `\`, `:` or a control character.
fn generated(path: &str) -> bool {
    path.ends_with(GENERATED)
        && path.split('/').all(|name| {
            !matches!(name, "" | "." | "..")
                && !name.contains(['\\', ':'])
                && !name.chars().any(char::is_control)
        })
}

/// The names of the files directly in `dir`, none when it's missing.
fn top_level(dir: &Path) -> anyhow::Result<Vec<String>> {
    let unreadable = || format!("couldn't read {}", dir.display());
    match std::fs::read_dir(dir) {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        entries => entries
            .with_context(unreadable)?
            .filter_map(|entry| {
                entry
                    .and_then(|entry| {
                        Ok(entry
                            .file_type()?
                            .is_file()
                            .then(|| entry.file_name().to_string_lossy().into_owned()))
                    })
                    .transpose()
            })
            .collect::<Result<_, _>>()
            .with_context(unreadable),
    }
}

/// Writes the new and changed files, then deletes the removed ones with their .meta.
fn apply(out: &Path, files: &[api::CodeFile], changes: &Changes) -> anyhow::Result<()> {
    create(out)?;
    files
        .iter()
        .filter(|file| {
            changes
                .get(&file.path)
                .is_some_and(|change| WRITTEN.contains(change))
        })
        .try_for_each(|file| write(&out.join(&file.path), file.content.as_bytes()))?;
    paths(changes, &[Change::Removed])
        .iter()
        .map(|name| out.join(name))
        .try_for_each(|path| delete(&path).and_then(|()| delete(&meta(&path))))
}

fn create(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("couldn't create {}", dir.display()))
}

/// Writes `content` to `path` through a file beside it, so `path` is never seen half written.
fn write(path: &Path, content: &[u8]) -> anyhow::Result<()> {
    let failed = || format!("couldn't write {}", path.display());
    let dir = path.parent().expect("a file is in a folder");
    create(dir)?;
    let mut file = temp(dir)?;
    file.write_all(content).with_context(failed)?;
    file.persist(path).with_context(failed)?;
    Ok(())
}

/// A file in `dir` that goes when dropped, made as `File::create` makes files.
fn temp(dir: &Path) -> anyhow::Result<NamedTempFile> {
    tempfile::Builder::new()
        .prefix(TEMP)
        .make_in(dir, |path| File::create_new(path))
        .with_context(|| format!("couldn't write in {}", dir.display()))
}

fn meta(path: &Path) -> PathBuf {
    let mut meta = path.as_os_str().to_owned();
    meta.push(".meta");
    PathBuf::from(meta)
}

fn delete(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Err(err) if err.kind() != ErrorKind::NotFound => {
            Err(err).with_context(|| format!("couldn't delete {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// A --check that finds changes fails.
fn report(args: &GenerateArgs, generated: &Generated, output: Output) -> anyhow::Result<()> {
    let Generated { code, changes, .. } = generated;
    let failed = args.check && !changes.is_empty();
    match (output, failed) {
        (Output::Json, _) => print_json(&result(args, generated))?,
        (_, true) => {
            print!("{}", changes_text(changes));
            eprintln!(
                "{} {}",
                theme::failure().apply_to("✗"),
                summary(args, code, changes)
            );
        }
        (_, false) => eprintln!(
            "{} {}",
            theme::accent().apply_to("✓"),
            summary(args, code, changes)
        ),
    }
    if output == Output::Text {
        eprint!("{}", holdings(generated));
    }
    if failed { Err(Reported.into()) } else { Ok(()) }
}

/// What the code holds, and what changed since the code in the folder was generated.
fn holdings(generated: &Generated) -> String {
    let counts = summary::counts(&generated.code.summary);
    (!counts.is_empty())
        .then_some(counts)
        .into_iter()
        .chain(generated.since_last.as_ref().map(summary::since))
        .map(|line| format!("  {line}\n"))
        .collect()
}

fn deployed(code: &api::GameCode) -> String {
    code.deploy_time
        .map(|time| format!(" (deployed {})", ago(&time)))
        .unwrap_or_default()
}

fn changes_text(changes: &Changes) -> String {
    let dim = |text: &str| style(text).dim().to_string();
    let groups = [
        (theme::accent().apply_to("+"), Change::New, "new"),
        (theme::accent().apply_to("~"), Change::Changed, "changed"),
        (theme::failure().apply_to("-"), Change::Removed, "to remove"),
    ]
    .map(|(mark, kind, what)| (mark.to_string(), paths(changes, &[kind]), what));
    let path_width = width(
        "",
        groups
            .iter()
            .flat_map(|(_, paths, _)| paths.iter().take(LISTED)),
    );
    groups
        .iter()
        .map(|(mark, paths, what)| {
            let rows: Vec<String> = paths
                .iter()
                .take(LISTED)
                .map(|path| pad(path, path_width))
                .collect();
            listing(mark, &rows, paths.len(), what, &dim)
        })
        .collect()
}

fn summary(args: &GenerateArgs, code: &api::GameCode, changes: &Changes) -> String {
    let bookmark = bold(&code.bookmark);
    let deployed = deployed(code);
    let out = args.out.display();
    if changes.is_empty() {
        return format!("The code of bookmark {bookmark}{deployed} in {out} is up to date");
    }
    if args.check {
        return format!(
            "The code in {out} isn't bookmark {bookmark}'s: run `toaba game-data generate{}` to \
             update it",
            args.served.options()
        );
    }
    let done: Vec<String> = [
        ("wrote", paths(changes, WRITTEN)),
        ("removed", paths(changes, &[Change::Removed])),
    ]
    .into_iter()
    .filter(|(_, paths)| !paths.is_empty())
    .map(|(verb, paths)| format!("{verb} {}", few(&paths, ", ")))
    .collect();
    format!(
        "Generated the code of bookmark {bookmark}{deployed} in {out}: {}",
        done.join("; ")
    )
}

fn result(args: &GenerateArgs, generated: &Generated) -> serde_json::Value {
    let Generated { code, changes, .. } = generated;
    json!({
        "bookmark": code.bookmark,
        "target": code.target,
        "format": code.format,
        "definitions_sha256": code.definitions_sha256,
        "out": args.out.display().to_string(),
        "written": paths(changes, WRITTEN),
        "removed": paths(changes, &[Change::Removed]),
        "up_to_date": changes.is_empty(),
        "deploy_time": code.deploy_time,
        "summary": code.summary,
        "since_last_generation": generated.since_last,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::Value;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::testing::{self, put};
    use crate::{config, mirror};

    const KEYS: &str = "/v1/iam/apps/app_a/publishable_keys";
    const CHANNEL: &str = "/v1/game_data/apps/app_a/channels/main";
    const CODE: &str = "/v1/game_code/apps/app_a/bookmarks/live/code";

    fn args(out: &Path, check: bool) -> GenerateArgs {
        GenerateArgs {
            served: main(),
            namespace: "GameDefinitions".into(),
            target: CodeTarget::Csharp,
            out: out.to_path_buf(),
            check,
        }
    }

    fn main() -> Served {
        Served {
            channel: "main".into(),
            bookmark: None,
        }
    }

    fn channel(bookmark: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({ "data": { "id": "main", "bookmark": {
            "id": bookmark, "manifest": { "sha256": "c".repeat(64) },
        }}}))
    }

    fn gacha() -> Value {
        json!({ "types": [
            {"name": "Banner", "kind": "document", "ownable": false, "counters": ["Pity", "PullsToday"]},
            {"name": "Currency", "kind": "document", "ownable": true, "counters": []},
            {"name": "Pulls", "kind": "singleton", "ownable": false, "counters": ["FreeToday"]},
            {"name": "Drop", "kind": "component"},
            {"name": "Progress", "kind": "player_singleton"},
            {"name": "Rarity", "kind": "value_set"},
        ]})
    }

    fn headed(summary: &Value) -> String {
        format!(
            "// <auto-generated>\n// Summary: {summary}\n// </auto-generated>\nclass Hero {{}}\n"
        )
    }

    /// The code of bookmark live, deployed two hours ago, holding `gacha()`.
    fn code(files: &[(&str, &str)]) -> ResponseTemplate {
        let files: Vec<Value> = files
            .iter()
            .map(|(path, content)| json!({ "path": path, "content": content }))
            .collect();
        let deployed = (chrono::Utc::now() - chrono::Duration::hours(2))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        ResponseTemplate::new(200).set_body_json(json!({ "data": {
            "target": "csharp", "format": 1, "bookmark": "live",
            "definitions_sha256": "c41d", "files": files,
            "deploy_time": deployed, "summary": gacha(),
        }}))
    }

    /// A server where main serves bookmark live, and app_a's newer key reads `answer` from it.
    async fn serving(answer: ResponseTemplate) -> MockServer {
        served(channel("live"), answer).await
    }

    /// A server where app_a has an older and a newer key, and the newer reads `channel` for main
    /// and `answer` for bookmark live.
    async fn served(channel: ResponseTemplate, answer: ResponseTemplate) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(KEYS))
            .and(header("authorization", "Bearer toaba_pat_test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [
                { "id": "k1", "key": "pk_old", "create_time": "2026-11-01T10:00:00Z" },
                { "id": "k2", "key": "pk_new", "create_time": "2026-12-01T10:00:00Z" },
            ]})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(CHANNEL))
            .and(header("apikey", "pk_new"))
            .respond_with(channel)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(CODE))
            .and(header("apikey", "pk_new"))
            .and(query_param("target", "csharp"))
            .and(query_param("format", "1"))
            .and(query_param("namespace", "GameDefinitions"))
            .respond_with(answer)
            .mount(&server)
            .await;
        server
    }

    async fn run_on(server: &MockServer, args: &GenerateArgs) -> anyhow::Result<Generated> {
        generate(&testing::target(server).await, args).await
    }

    #[tokio::test]
    async fn the_newest_key_reads_the_code_in_a_header_and_never_in_the_url() {
        let server = serving(code(&[
            ("Hero.g.cs", "class Hero {}"),
            ("Values/Rarity.g.cs", "enum Rarity {}"),
        ]))
        .await;
        let dir = config::use_test_dir();
        let out = dir.path().join("Assets/Toaba/Generated");

        let Generated { changes, .. } = run_on(&server, &args(&out, false)).await.unwrap();
        assert_eq!(
            paths(&changes, &[Change::New]),
            ["Hero.g.cs", "Values/Rarity.g.cs"]
        );
        assert_eq!(
            fs::read_to_string(out.join("Values/Rarity.g.cs")).unwrap(),
            "enum Rarity {}"
        );

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3);
        for request in &requests {
            assert!(!request.url.as_str().contains("pk_"), "{}", request.url);
        }
        assert_eq!(requests[1].url.path(), CHANNEL);
        assert_eq!(requests[2].url.path(), CODE);
        for request in &requests[1..] {
            assert!(!request.headers.contains_key("authorization"));
        }
    }

    #[tokio::test]
    async fn a_named_bookmark_is_read_without_asking_main() {
        let beta = "/v1/game_code/apps/app_a/bookmarks/beta/code";
        let server = serving(code(&[])).await;
        Mock::given(method("GET"))
            .and(path(beta))
            .and(header("apikey", "pk_new"))
            .respond_with(code(&[("Hero.g.cs", "class Hero {}")]))
            .mount(&server)
            .await;
        let dir = config::use_test_dir();
        let check = GenerateArgs {
            served: Served {
                bookmark: Some("beta".into()),
                ..main()
            },
            ..args(dir.path(), true)
        };

        let generated = run_on(&server, &check).await.unwrap();
        let asked: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|request| request.url.path().to_string())
            .collect();
        assert_eq!(asked, [KEYS, beta]);
        let summary = summary(&check, &generated.code, &generated.changes);
        assert!(
            summary.contains("`toaba game-data generate --bookmark beta`"),
            "{summary}"
        );
    }

    #[tokio::test]
    async fn generating_replaces_only_the_generated_files_directly_in_the_folder() {
        let server = serving(code(&[
            ("Hero.g.cs", "class Hero {}"),
            ("Item.g.cs", "class Item { int Price; }"),
            ("Values/Rarity.g.cs", "enum Rarity {}"),
        ]))
        .await;
        let dir = config::use_test_dir();
        let out = dir.path().join("Generated");
        put(
            &out,
            &[
                ("Hero.g.cs", "class Hero {}"),
                ("Hero.g.cs.meta", "guid: hero"),
                ("Item.g.cs", "class Item {}"),
                ("Old.g.cs", "class Old {}"),
                ("Old.g.cs.meta", "guid: old"),
                ("Values/Old.g.cs", "enum Old {}"),
                ("obj/Debug/Project.AssemblyInfo.g.cs", "[assembly: X]"),
                ("Hero.cs", "partial class Hero {}"),
                ("Game.asmref", "{}"),
            ],
        );
        let unchanged = fs::metadata(out.join("Hero.g.cs"))
            .unwrap()
            .modified()
            .unwrap();

        run_on(&server, &args(&out, false)).await.unwrap();

        let left: Vec<String> = mirror::scan(&out, &[])
            .unwrap()
            .into_iter()
            .map(|(path, _, _)| path)
            .collect();
        assert_eq!(
            left,
            [
                "Game.asmref",
                "Hero.cs",
                "Hero.g.cs",
                "Hero.g.cs.meta",
                "Item.g.cs",
                "Values/Old.g.cs",
                "Values/Rarity.g.cs",
                "obj/Debug/Project.AssemblyInfo.g.cs",
            ]
        );
        assert_eq!(
            fs::read_to_string(out.join("Item.g.cs")).unwrap(),
            "class Item { int Price; }"
        );
        let modified = fs::metadata(out.join("Hero.g.cs"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(modified, unchanged);
    }

    #[test]
    fn only_generated_files_inside_the_folder_are_accepted() {
        assert!(generated("Values/Rarity.g.cs"));
        for bad in [
            "Hero.cs",
            "Values//Hero.g.cs",
            "./Hero.g.cs",
            "../Hero.g.cs",
            "..\\Hero.g.cs",
            "C:Hero.g.cs",
            "Hero\n.g.cs",
        ] {
            assert!(!generated(bad), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn one_unsafe_path_refuses_the_answer_and_nothing_is_written() {
        let server = serving(code(&[
            ("Hero.g.cs", "class Hero {}"),
            ("../Escape.g.cs", "x"),
        ]))
        .await;
        let dir = config::use_test_dir();
        let out = dir.path().join("Generated");
        put(&out, &[("Old.g.cs", "class Old {}")]);

        let err = run_on(&server, &args(&out, false)).await.err().unwrap();
        assert!(err.to_string().contains("../Escape.g.cs"), "{err}");
        assert!(!out.join("Hero.g.cs").exists());
        assert!(out.join("Old.g.cs").exists());
        assert!(!dir.path().join("Escape.g.cs").exists());
    }

    #[tokio::test]
    async fn a_check_fails_when_the_files_would_change_and_changes_nothing() {
        let server = serving(code(&[("Hero.g.cs", "class Hero {}")])).await;
        let dir = config::use_test_dir();
        let out = dir.path().join("Generated");
        put(&out, &[("Hero.g.cs", "class Hero {}"), ("Hero.cs", "mine")]);
        let check = args(&out, true);

        let generated = run_on(&server, &check).await.unwrap();
        assert!(report(&check, &generated, Output::Text).is_ok());

        put(
            &out,
            &[("Hero.g.cs", "class Hero { old }"), ("Old.g.cs", "x")],
        );
        let generated = run_on(&server, &check).await.unwrap();
        let err = report(&check, &generated, Output::Text).unwrap_err();
        assert!(err.is::<Reported>());
        assert_eq!(
            fs::read_to_string(out.join("Hero.g.cs")).unwrap(),
            "class Hero { old }"
        );
        assert!(out.join("Old.g.cs").exists());

        let summary = summary(&check, &generated.code, &generated.changes);
        assert!(
            summary.contains("run `toaba game-data generate` to update it"),
            "{summary}"
        );

        let missing = dir.path().join("Missing");
        let generated = run_on(&server, &args(&missing, true)).await.unwrap();
        assert!(report(&args(&missing, true), &generated, Output::Json).is_err());
        assert!(!missing.exists());
    }

    #[tokio::test]
    async fn refusals_name_what_to_fix() {
        let refused = |status: u16, body: Value| ResponseTemplate::new(status).set_body_json(body);
        let cases = [
            (
                refused(
                    400,
                    json!({ "error": "names_clash", "clashes": [
                        "\"Hero\" from template 3 \"hero\", template 4 \"Hero\"",
                    ]}),
                ),
                "template 4 \"Hero\"",
            ),
            (
                refused(
                    400,
                    json!({ "error": "validation_failed",
                    "errors": { "namespace": ["isn't a C# namespace"] } }),
                ),
                "GameDefinitions",
            ),
            (
                refused(403, json!({ "error": "forbidden" })),
                "Space Shooter",
            ),
        ];
        for (answer, named) in cases {
            let server = serving(answer).await;
            let dir = config::use_test_dir();
            let err = run_on(&server, &args(dir.path(), false))
                .await
                .err()
                .unwrap();
            assert!(!err.is::<api::Error>());
            assert!(format!("{err:#}").contains(named), "{err:#}");
            assert!(!format!("{err:#}").contains("catalog"), "{err:#}");
            assert!(!dir.path().exists());
        }

        let server = served(
            refused(404, json!({ "error": "not_found" })),
            code(&[("Hero.g.cs", "class Hero {}")]),
        )
        .await;
        let dir = config::use_test_dir();
        let err = run_on(&server, &args(dir.path(), false))
            .await
            .err()
            .unwrap();
        assert_eq!(
            err.to_string(),
            "channel main serves no game data yet: deploy game data in the dashboard, or pass \
             `--bookmark <name>`"
        );
        assert!(!dir.path().exists());

        let server = serving(refused(404, json!({ "error": "not_found" }))).await;
        let live = GenerateArgs {
            served: Served {
                bookmark: Some("live".into()),
                ..main()
            },
            ..args(dir.path(), false)
        };
        let err = run_on(&server, &live).await.err().unwrap();
        assert_eq!(
            err.to_string(),
            "bookmark live has no deploy yet: deploy game data to it in the dashboard"
        );

        let server = serving(refused(401, json!({ "error": "unauthenticated" }))).await;
        let dir = config::use_test_dir();
        let err = run_on(&server, &args(dir.path(), false))
            .await
            .err()
            .unwrap();
        assert!(err.is::<api::Refused>());
        assert!(err.to_string().contains("Space Shooter"));

        let server = serving(refused(503, json!({ "error": "service_unavailable" }))).await;
        let err = run_on(&server, &args(dir.path(), false))
            .await
            .err()
            .unwrap();
        assert!(api::answered(&err, "service_unavailable"));
    }

    #[tokio::test]
    async fn a_refused_channel_request_keeps_its_error() {
        let dir = config::use_test_dir();
        let answers = [
            ResponseTemplate::new(401).set_body_json(json!({ "error": "unauthenticated" })),
            ResponseTemplate::new(503).set_body_json(json!({ "error": "service_unavailable" })),
            channel("../live"),
        ];
        let mut errors = Vec::new();
        for answer in answers {
            let server = served(answer, code(&[])).await;
            let err = run_on(&server, &args(dir.path(), false))
                .await
                .err()
                .unwrap();
            assert!(!err.to_string().contains("serves no game data"), "{err}");
            let asked = server.received_requests().await.unwrap();
            assert!(asked.iter().all(|request| request.url.path() != CODE));
            errors.push(err);
        }
        assert!(errors[0].is::<api::Refused>());
        assert!(api::answered(&errors[1], "service_unavailable"));
        assert!(
            errors[2]
                .to_string()
                .contains("wasn't what the CLI expects")
        );
        assert!(!dir.path().exists());
    }

    #[tokio::test]
    async fn an_app_without_a_publishable_key_says_so() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(KEYS))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [] })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(CODE))
            .respond_with(code(&[]))
            .expect(0)
            .mount(&server)
            .await;
        let dir = config::use_test_dir();

        let err = run_on(&server, &args(dir.path(), false))
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("no publishable key"), "{err}");
    }

    #[tokio::test]
    async fn json_gives_the_bookmark_and_the_files_written_and_removed() {
        let server = serving(code(&[("Hero.g.cs", "class Hero {}")])).await;
        let dir = config::use_test_dir();
        put(dir.path(), &[("Old.g.cs", "x")]);
        let generate = args(dir.path(), false);

        let generated = run_on(&server, &generate).await.unwrap();
        assert!(report(&generate, &generated, Output::Json).is_ok());
        assert_eq!(
            result(&generate, &generated),
            json!({
                "bookmark": "live",
                "target": "csharp",
                "format": 1,
                "definitions_sha256": "c41d",
                "out": dir.path().display().to_string(),
                "written": ["Hero.g.cs"],
                "removed": ["Old.g.cs"],
                "up_to_date": false,
                "deploy_time": generated.code.deploy_time,
                "summary": gacha(),
                "since_last_generation": null,
            })
        );

        let generated = run_on(&server, &generate).await.unwrap();
        assert_eq!(result(&generate, &generated)["up_to_date"], true);
    }

    #[tokio::test]
    async fn the_code_says_what_it_holds_and_what_changed_since_the_last_generation() {
        let old = json!({ "types": [
            {"name": "Banner", "kind": "document", "ownable": false, "counters": ["Pity"]},
            {"name": "Currency", "kind": "document", "ownable": true, "counters": []},
            {"name": "Pulls", "kind": "singleton", "ownable": false, "counters": ["FreeToday"]},
            {"name": "Drop", "kind": "component"},
            {"name": "Progress", "kind": "player_singleton"},
            {"name": "Rarity", "kind": "value_set"},
            {"name": "Shard", "kind": "document", "ownable": true, "counters": []},
        ]});
        let content = headed(&gacha());
        let server = serving(code(&[("GameData.g.cs", &content)])).await;
        let dir = config::use_test_dir();
        let out = dir.path().join("Generated");
        let generate = args(&out, false);
        let plain = |text: String| console::strip_ansi_codes(&text).into_owned();

        let generated = run_on(&server, &generate).await.unwrap();
        assert_eq!(
            plain(summary(&generate, &generated.code, &generated.changes)),
            format!(
                "Generated the code of bookmark live (deployed 2 hours ago) in {}: wrote \
                 GameData.g.cs",
                out.display()
            )
        );
        assert_eq!(holdings(&generated).lines().count(), 1);
        assert_eq!(result(&generate, &generated)["summary"], gacha());
        assert!(result(&generate, &generated)["deploy_time"].is_string());
        assert_eq!(
            result(&generate, &generated)["since_last_generation"],
            Value::Null
        );

        let generated = run_on(&server, &generate).await.unwrap();
        assert!(holdings(&generated).ends_with("\n  Nothing changed since the last generation\n"));
        assert_eq!(
            plain(summary(&generate, &generated.code, &generated.changes)),
            format!(
                "The code of bookmark live (deployed 2 hours ago) in {} is up to date",
                out.display()
            )
        );

        put(&out, &[("GameData.g.cs", &headed(&old))]);
        let generated = run_on(&server, &generate).await.unwrap();
        assert!(
            holdings(&generated).ends_with(
                "\n  Since the last generation: added Banner.PullsToday; removed Shard\n"
            )
        );
        assert_eq!(
            result(&generate, &generated)["since_last_generation"],
            json!({ "added": ["Banner.PullsToday"], "removed": ["Shard"], "changed": [] })
        );
        assert_eq!(
            fs::read_to_string(out.join("GameData.g.cs")).unwrap(),
            content
        );
    }
}
