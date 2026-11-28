//! `toaba game-data`: the code generated from an app's game data, written as the Unity editor does.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, anyhow, bail};
use clap::{Subcommand, ValueEnum};
use console::style;
use serde_json::json;

use crate::output::{LISTED, Output, Reported, few, listing, pad, plain, print_json, width};
use crate::target::{self, AppArg, Target};
use crate::{api, mirror, progress, theme};

/// The newest format of the generated code the CLI knows, for every target.
const FORMAT: u32 = 1;

/// Only files whose name ends so are written or deleted.
const GENERATED: &str = ".g.cs";

#[derive(Subcommand)]
pub enum Command {
    /// Write the code generated from a bookmark's game data into a folder
    ///
    /// Rewrites the .g.cs files that changed and deletes those the code no longer has, keeping
    /// your own files, as the Unity editor's Generate Game Data Code does. --check writes
    /// nothing and exits with code 1 when the files would change.
    Generate {
        #[command(flatten)]
        args: GenerateArgs,
        #[command(flatten)]
        app: AppArg,
    },
}

#[derive(clap::Args)]
pub struct GenerateArgs {
    /// The bookmark whose deploy the code is generated from
    #[arg(long, default_value = "production", value_parser = bookmark)]
    bookmark: String,
    /// The namespace of the generated code
    #[arg(long, default_value = "GameDefinitions")]
    namespace: String,
    /// The language and engine the code is for
    #[arg(long, value_enum, default_value_t = CodeTarget::CsharpUnity)]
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
    /// C# for Unity
    CsharpUnity,
}

fn bookmark(text: &str) -> Result<String, String> {
    if target::is_slug(text) {
        Ok(text.to_string())
    } else {
        Err("a bookmark is lowercase letters, digits and hyphens, starting with a letter".into())
    }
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
            let (code, changes) = generate(&target, &args).await?;
            report(&args, &code, &changes, output)
        }
    }
}

async fn generate(
    target: &Target,
    args: &GenerateArgs,
) -> anyhow::Result<(api::GameCode, Changes)> {
    let code = progress::during("Generating the code…", fetch(target, args)).await?;
    let changes = plan(&args.out, &code.files)?;
    if !args.check {
        apply(&args.out, &code.files, &changes)?;
    }
    Ok((code, changes))
}

async fn fetch(target: &Target, args: &GenerateArgs) -> anyhow::Result<api::GameCode> {
    let key = target.newest_publishable_key().await?;
    let refused = format!(
        "{} has no usable publishable key, create one in the dashboard",
        target.app_name
    );
    let code_target = args
        .target
        .to_possible_value()
        .expect("no target is skipped");
    target
        .client
        .with_publishable_key(&key.key, refused.as_str())
        .game_code(
            &target.app_id,
            &args.bookmark,
            code_target.get_name(),
            FORMAT,
            &args.namespace,
        )
        .await
        .map_err(|err| explain(err, args, &refused))
}

/// What a refusal means for generating code, where it says more than the API's error does.
fn explain(err: anyhow::Error, args: &GenerateArgs, refused: &str) -> anyhow::Error {
    let Some(answer) = err.downcast_ref::<api::Error>() else {
        return err;
    };
    match answer.code.as_deref() {
        Some("not_found") => anyhow!(
            "bookmark {} has no deploy yet, deploy the catalog to it first",
            args.bookmark
        ),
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
                "some names in the catalog become the same name in the code, rename one of each, \
                 deploy, and generate again:{clashes}"
            )
        }
        Some("validation_failed") if answer.fields.contains_key("namespace") => anyhow!(
            "the namespace {} was refused: {}",
            args.namespace,
            answer.fields["namespace"].join(", ")
        ),
        Some("forbidden") => anyhow!("{refused}"),
        _ => err,
    }
}

/// What writing `files` into `out` changes. Fails, before anything is written, when a path isn't
/// a generated file inside `out`.
fn plan(out: &Path, files: &[api::CodeFile]) -> anyhow::Result<Changes> {
    if let Some(file) = files.iter().find(|file| !generated(&file.path)) {
        bail!(
            "Toaba's answer names {:?}, which isn't a {GENERATED} file inside {}, so nothing was \
             written",
            file.path,
            out.display()
        );
    }
    let answered: BTreeSet<&str> = files.iter().map(|file| file.path.as_str()).collect();
    let present = if out.is_dir() {
        mirror::scan(out, &[])?
    } else {
        Vec::new()
    };
    let removed = present
        .into_iter()
        .map(|(path, _, _)| path)
        .filter(|path| path.ends_with(GENERATED) && !answered.contains(path.as_str()))
        .map(|path| Ok((path, Change::Removed)));
    files
        .iter()
        .filter_map(|file| {
            change(out, file)
                .map(|change| change.map(|change| (file.path.clone(), change)))
                .transpose()
        })
        .chain(removed)
        .collect()
}

/// What writing `file` into `out` does, or `None` when it's there already.
fn change(out: &Path, file: &api::CodeFile) -> anyhow::Result<Option<Change>> {
    let target = out.join(&file.path);
    match std::fs::read(&target) {
        Ok(bytes) if bytes == file.content.as_bytes() => Ok(None),
        Ok(_) => Ok(Some(Change::Changed)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(Some(Change::New)),
        Err(err) => Err(err).with_context(|| format!("couldn't read {}", target.display())),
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

/// Writes the new and changed files, then deletes the removed ones with their .meta and the
/// folders that leaves empty, below `out`.
fn apply(out: &Path, files: &[api::CodeFile], changes: &Changes) -> anyhow::Result<()> {
    create(out)?;
    files
        .iter()
        .filter(|file| {
            changes
                .get(&file.path)
                .is_some_and(|change| WRITTEN.contains(change))
        })
        .try_for_each(|file| write(&out.join(&file.path), &file.content))?;
    let removed: Vec<PathBuf> = paths(changes, &[Change::Removed])
        .iter()
        .map(|path| out.join(path))
        .collect();
    removed
        .iter()
        .try_for_each(|path| delete(path).and_then(|()| delete(&meta(path))))?;
    removed
        .iter()
        .flat_map(|path| path.ancestors().skip(1).take_while(|dir| *dir != out))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .rev()
        .try_for_each(prune)
}

fn create(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("couldn't create {}", dir.display()))
}

fn write(path: &Path, content: &str) -> anyhow::Result<()> {
    path.parent().map_or(Ok(()), create)?;
    std::fs::write(path, content).with_context(|| format!("couldn't write {}", path.display()))
}

fn prune(dir: &Path) -> anyhow::Result<()> {
    match std::fs::remove_dir(dir) {
        Ok(()) => delete(&meta(dir)),
        Err(err) => match err.kind() {
            ErrorKind::DirectoryNotEmpty | ErrorKind::NotFound => Ok(()),
            _ => Err(err).with_context(|| format!("couldn't delete {}", dir.display())),
        },
    }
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
fn report(
    args: &GenerateArgs,
    code: &api::GameCode,
    changes: &Changes,
    output: Output,
) -> anyhow::Result<()> {
    let failed = args.check && !changes.is_empty();
    match (output, failed) {
        (Output::Json, _) => print_json(&result(args, code, changes))?,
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
    if failed { Err(Reported.into()) } else { Ok(()) }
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
    let bookmark = style(&code.bookmark).bold().for_stderr();
    let out = args.out.display();
    if changes.is_empty() {
        return format!("The code of bookmark {bookmark} in {out} is up to date");
    }
    if args.check {
        return format!(
            "The code in {out} isn't bookmark {bookmark}'s: run `toaba game-data generate` to \
             update it"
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
        "Generated the code of bookmark {bookmark} in {out}: {}",
        done.join("; ")
    )
}

fn result(args: &GenerateArgs, code: &api::GameCode, changes: &Changes) -> serde_json::Value {
    json!({
        "bookmark": code.bookmark,
        "target": code.target,
        "format": code.format,
        "definitions_sha256": code.definitions_sha256,
        "out": args.out.display().to_string(),
        "written": paths(changes, WRITTEN),
        "removed": paths(changes, &[Change::Removed]),
        "up_to_date": changes.is_empty(),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::Value;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::config;

    const KEYS: &str = "/v1/iam/apps/app_a/publishable_keys";
    const CODE: &str = "/v1/game_code/apps/app_a/bookmarks/production/code";

    fn put(root: &Path, files: &[(&str, &str)]) {
        for (path, content) in files {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
    }

    fn args(out: &Path, check: bool) -> GenerateArgs {
        GenerateArgs {
            bookmark: "production".into(),
            namespace: "GameDefinitions".into(),
            target: CodeTarget::CsharpUnity,
            out: out.to_path_buf(),
            check,
        }
    }

    fn code(files: &[(&str, &str)]) -> ResponseTemplate {
        let files: Vec<Value> = files
            .iter()
            .map(|(path, content)| json!({ "path": path, "content": content }))
            .collect();
        ResponseTemplate::new(200).set_body_json(json!({ "data": {
            "target": "csharp-unity", "format": 1, "bookmark": "production",
            "definitions_sha256": "c41d", "files": files,
        }}))
    }

    /// A server where app_a has an older and a newer key, and the newer reads `answer`.
    async fn serving(answer: ResponseTemplate) -> MockServer {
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
            .and(path(CODE))
            .and(header("apikey", "pk_new"))
            .and(query_param("target", "csharp-unity"))
            .and(query_param("format", "1"))
            .and(query_param("namespace", "GameDefinitions"))
            .respond_with(answer)
            .mount(&server)
            .await;
        server
    }

    async fn run_on(
        server: &MockServer,
        args: &GenerateArgs,
    ) -> anyhow::Result<(api::GameCode, Changes)> {
        let target = Target {
            client: api::testing::client(server).await,
            app_id: "app_a".into(),
            app_name: "Space Shooter".into(),
        };
        generate(&target, args).await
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

        let (_, changes) = run_on(&server, &args(&out, false)).await.unwrap();
        assert_eq!(
            paths(&changes, &[Change::New]),
            ["Hero.g.cs", "Values/Rarity.g.cs"]
        );
        assert_eq!(
            fs::read_to_string(out.join("Values/Rarity.g.cs")).unwrap(),
            "enum Rarity {}"
        );

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert!(!request.url.as_str().contains("pk_"), "{}", request.url);
        }
        assert_eq!(requests[1].url.path(), CODE);
        assert!(!requests[1].headers.contains_key("authorization"));
    }

    #[tokio::test]
    async fn generating_replaces_only_generated_files() {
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
                ("Gone/Deep/Weapon.g.cs", "class Weapon {}"),
                ("Gone/Deep/Weapon.g.cs.meta", "guid: weapon"),
                ("Gone/Deep.meta", "guid: deep"),
                ("Gone.meta", "guid: gone"),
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
                "Values/Rarity.g.cs",
            ]
        );
        assert!(!out.join("Gone").exists());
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

        let (code, changes) = run_on(&server, &check).await.unwrap();
        assert!(report(&check, &code, &changes, Output::Text).is_ok());

        put(
            &out,
            &[("Hero.g.cs", "class Hero { old }"), ("Old.g.cs", "x")],
        );
        let (code, changes) = run_on(&server, &check).await.unwrap();
        let err = report(&check, &code, &changes, Output::Text).unwrap_err();
        assert!(err.is::<Reported>());
        assert_eq!(
            fs::read_to_string(out.join("Hero.g.cs")).unwrap(),
            "class Hero { old }"
        );
        assert!(out.join("Old.g.cs").exists());

        let missing = dir.path().join("Missing");
        let (code, changes) = run_on(&server, &args(&missing, true)).await.unwrap();
        assert!(report(&args(&missing, true), &code, &changes, Output::Json).is_err());
        assert!(!missing.exists());
    }

    #[tokio::test]
    async fn refusals_name_what_to_fix() {
        let refused = |status: u16, body: Value| ResponseTemplate::new(status).set_body_json(body);
        let cases = [
            (refused(404, json!({ "error": "not_found" })), "production"),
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
            assert!(!dir.path().exists());
        }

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

        let (code, changes) = run_on(&server, &generate).await.unwrap();
        assert!(report(&generate, &code, &changes, Output::Json).is_ok());
        assert_eq!(
            result(&generate, &code, &changes),
            json!({
                "bookmark": "production",
                "target": "csharp-unity",
                "format": 1,
                "definitions_sha256": "c41d",
                "out": dir.path().display().to_string(),
                "written": ["Hero.g.cs"],
                "removed": ["Old.g.cs"],
                "up_to_date": false,
            })
        );

        let (code, changes) = run_on(&server, &generate).await.unwrap();
        assert_eq!(result(&generate, &code, &changes)["up_to_date"], true);
    }
}
