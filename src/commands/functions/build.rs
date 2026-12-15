//! The bundle a deploy uploads: a functions project built with `dotnet publish`, or a folder or
//! zip built elsewhere.

use std::io::{Cursor, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use anyhow::{Context as _, anyhow, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::output::{CLEANS_UP_ON_CTRL_C, bold, plain, row, short_hash};
use crate::{mirror, progress};

pub struct Bundle {
    pub zip: Vec<u8>,
    pub sha256: String,
    pub functions: Vec<String>,
}

impl Bundle {
    fn new(zip: Vec<u8>, functions: Vec<String>) -> Self {
        let sha256 = mirror::sha256_hex(Sha256::new_with_prefix(&zip));
        Self {
            zip,
            sha256,
            functions,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Source {
    Project(PathBuf),
    Published(PathBuf),
}

pub async fn package(path: &Path) -> anyhow::Result<Bundle> {
    match source(path)? {
        Source::Project(project) => {
            let name = name(&project);
            progress::timed("Building", &name, built(&project, &name), |bundle, took| {
                row(
                    "Built",
                    format!("{} {} {took}", bold(&name), short_hash(&bundle.sha256)),
                )
            })
            .await
        }
        Source::Published(path) => {
            let zip = published(&path)?;
            let functions = listed(&zip, &path)?.with_context(|| {
                format!(
                    "{} has no functions.json at its root, which the Toaba.Functions package \
                     writes as the project builds",
                    path.display()
                )
            })?;
            let bundle = Bundle::new(zip, functions);
            eprintln!(
                "{}",
                row(
                    "From",
                    format!("{} {}", path.display(), short_hash(&bundle.sha256))
                )
            );
            Ok(bundle)
        }
    }
}

/// The project at `path`, or nothing for a build `dotnet publish` already wrote.
pub fn project(path: &Path) -> anyhow::Result<Option<PathBuf>> {
    Ok(match source(path)? {
        Source::Project(project) => Some(project),
        Source::Published(_) => None,
    })
}

pub fn name(project: &Path) -> String {
    project
        .file_stem()
        .map(|stem| plain(&stem.to_string_lossy()))
        .unwrap_or_default()
}

fn source(path: &Path) -> anyhow::Result<Source> {
    if is_project(path) {
        return Ok(Source::Project(path.to_path_buf()));
    }
    if !path.is_dir() {
        return Ok(Source::Published(path.to_path_buf()));
    }
    let projects: Vec<PathBuf> = std::fs::read_dir(path)
        .with_context(|| format!("couldn't read {}", path.display()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| is_project(path))
        .collect();
    match projects.as_slice() {
        [project] => Ok(Source::Project(project.clone())),
        [] if path.join("functions.json").is_file() => Ok(Source::Published(path.to_path_buf())),
        [] => bail!(
            "{} holds no .csproj and no functions.json: pass your functions project, or the \
             folder `dotnet publish` wrote",
            folder(path)
        ),
        _ => bail!(
            "{} holds several projects: pass the .csproj of your functions",
            folder(path)
        ),
    }
}

fn folder(path: &Path) -> String {
    if path == Path::new(".") {
        "the current folder".to_string()
    } else {
        path.display().to_string()
    }
}

fn is_project(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "csproj")
        && path.is_file()
}

pub async fn built(project: &Path, name: &str) -> anyhow::Result<Bundle> {
    let zip = build(project).await?;
    let functions = listed(&zip, project)?.with_context(|| {
        format!(
            "the build of {name} produced no functions.json: the project needs a reference to \
             the Toaba.Functions package"
        )
    })?;
    Ok(Bundle::new(zip, functions))
}

async fn build(project: &Path) -> anyhow::Result<Vec<u8>> {
    let out = tempfile::Builder::new()
        .prefix("toaba-functions-")
        .tempdir()
        .context("couldn't create a folder for the build")?;
    let mut command = tokio::process::Command::new("dotnet");
    command
        .arg("publish")
        .arg(project)
        .args(["--configuration", "Release", "--nologo", "--output"])
        .arg(out.path())
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    CLEANS_UP_ON_CTRL_C.store(true, Ordering::Relaxed);
    let built = tokio::select! {
        built = publish(command, out.path()) => Some(built),
        _ = tokio::signal::ctrl_c() => None,
    };
    CLEANS_UP_ON_CTRL_C.store(false, Ordering::Relaxed);
    let Some(built) = built else {
        drop(out);
        progress::clear();
        let _ = console::Term::stderr().show_cursor();
        eprintln!("Interrupted: the build stopped, and nothing was deployed");
        std::process::exit(130);
    };
    built
}

async fn publish(mut command: tokio::process::Command, out: &Path) -> anyhow::Result<Vec<u8>> {
    let ran = match command.output().await {
        Err(err) if err.kind() == ErrorKind::NotFound => bail!(
            "building the project needs the .NET SDK, and `dotnet` is missing from PATH: \
             install the SDK from https://dotnet.microsoft.com/download"
        ),
        ran => ran.context("couldn't run `dotnet publish`")?,
    };
    if !ran.status.success() {
        return Err(anyhow!("{}", build_errors(&ran).join("\n")).context("the build failed"));
    }
    let out = out.to_path_buf();
    tokio::task::spawn_blocking(move || zip_folder(&out)).await?
}

fn build_errors(ran: &std::process::Output) -> Vec<String> {
    let text = [&ran.stdout[..], b"\n", &ran.stderr[..]].concat();
    let text = String::from_utf8_lossy(&text);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let found: Vec<&str> = lines
        .iter()
        .filter(|line| line.contains(": error "))
        .map(|line| {
            line.rsplit_once(" [")
                .filter(|(_, project)| project.ends_with(".csproj]"))
                .map_or(*line, |(error, _)| error)
        })
        .collect();
    let errors: Vec<&str> = found
        .iter()
        .enumerate()
        .filter(|(n, line)| !found[..*n].contains(line))
        .map(|(_, line)| *line)
        .collect();
    let shown = if errors.is_empty() {
        &lines[lines.len().saturating_sub(20)..]
    } else {
        &errors[..]
    };
    shown.iter().map(|line| plain(line)).collect()
}

fn published(path: &Path) -> anyhow::Result<Vec<u8>> {
    if path.is_dir() {
        zip_folder(path)
    } else {
        std::fs::read(path).with_context(|| format!("couldn't read {}", path.display()))
    }
}

pub(super) fn zip_folder(dir: &Path) -> anyhow::Result<Vec<u8>> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, file, _) in mirror::scan(dir, &[])? {
        let mut reader = std::fs::File::open(&file)
            .with_context(|| format!("couldn't read {}", file.display()))?;
        zip.start_file(name, options)?;
        std::io::copy(&mut reader, &mut zip)
            .with_context(|| format!("couldn't read {}", file.display()))?;
    }
    Ok(zip.finish()?.into_inner())
}

#[derive(Deserialize)]
struct Manifest {
    functions: Vec<String>,
}

fn listed(zip: &[u8], path: &Path) -> anyhow::Result<Option<Vec<String>>> {
    let mut archive = zip::ZipArchive::new(Cursor::new(zip)).map_err(|_| {
        anyhow!(
            "{} isn't a zip file: pass your functions project, the folder `dotnet publish` \
             wrote, or a zip of it",
            path.display()
        )
    })?;
    let Ok(manifest) = archive.by_name("functions.json") else {
        return Ok(None);
    };
    let manifest: Manifest = serde_json::from_reader(manifest)
        .with_context(|| format!("couldn't read the functions in {}", path.display()))?;
    Ok(Some(manifest.functions))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;
    use crate::testing::put;

    #[test]
    fn projects_are_built_and_publish_folders_go_as_they_are() {
        let dir = config::use_test_dir();
        let root = dir.path();
        put(
            root,
            &[
                ("Functions/Functions.csproj", "<Project />"),
                ("Functions/Scores.cs", ""),
                ("publish/functions.json", "{}"),
                ("two/A.csproj", ""),
                ("two/B.csproj", ""),
                ("empty/readme.txt", ""),
            ],
        );
        let project = root.join("Functions/Functions.csproj");

        assert_eq!(
            source(&root.join("Functions")).unwrap(),
            Source::Project(project.clone())
        );
        assert_eq!(super::project(&project).unwrap(), Some(project.clone()));
        assert_eq!(super::project(&root.join("publish")).unwrap(), None);
        assert_eq!(source(&project).unwrap(), Source::Project(project.clone()));
        assert_eq!(
            source(&root.join("publish")).unwrap(),
            Source::Published(root.join("publish"))
        );
        assert_eq!(
            source(&root.join("bundle.zip")).unwrap(),
            Source::Published(root.join("bundle.zip"))
        );
        let several = source(&root.join("two")).unwrap_err().to_string();
        assert!(several.contains("several projects"), "{several}");
        let neither = source(&root.join("empty")).unwrap_err().to_string();
        assert!(
            neither.contains("no .csproj and no functions.json"),
            "{neither}"
        );
    }

    #[test]
    fn a_failed_build_shows_the_compiler_s_errors_once() {
        let error = "/src/Functions/Scores.cs(12,5): error CS0103: The name 'gold' does not \
                     exist in the current context";
        let stdout = format!(
            "  Determining projects to restore...\n  {error} [/src/Functions/Functions.csproj]\n\
             \nBuild FAILED.\n\n    {error} [/src/Functions/Functions.csproj]\n    0 Warning(s)\n"
        );
        let ran = |stdout: &str| std::process::Output {
            status: std::process::ExitStatus::default(),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        };
        assert_eq!(build_errors(&ran(&stdout)), [error]);

        let other: String = (1..=30).map(|n| format!("line {n}\n")).collect();
        let shown = build_errors(&ran(&other));
        assert_eq!(shown.len(), 20);
        assert_eq!(
            (shown[0].as_str(), shown[19].as_str()),
            ("line 11", "line 30")
        );
    }

    #[test]
    fn a_bundle_lists_its_functions_or_says_it_has_none() {
        let dir = config::use_test_dir();
        put(
            &dir.path().join("with"),
            &[("functions.json", r#"{"format":1,"functions":["hello"]}"#)],
        );
        put(&dir.path().join("without"), &[("Game.dll", "dll")]);
        let zip = |name: &str| zip_folder(&dir.path().join(name)).unwrap();

        assert_eq!(
            listed(&zip("with"), dir.path()).unwrap(),
            Some(vec!["hello".to_string()])
        );
        assert_eq!(listed(&zip("without"), dir.path()).unwrap(), None);
        let err = listed(b"PK", Path::new("broken.zip")).unwrap_err();
        assert!(
            err.to_string().contains("broken.zip isn't a zip file"),
            "{err}"
        );
    }
}
