//! `toaba game-data download`: the files of the deploy a channel or bookmark serves, laid out as
//! `TestGameData.LoadAsync` reads them.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use indicatif::{HumanBytes, ProgressBar};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{Served, TEMP, create, delete, explain, temp, write};
use crate::api::{self, GameDataBookmark, GameDataFile, is_sha256};
use crate::output::{Output, bold, count, done, print_json, row, short_hash};
use crate::target::Target;
use crate::{mirror, progress};

const INDEX: &str = "game-data.json";

const FILES: &str = "files";

const PARALLEL: usize = 8;

#[derive(clap::Args)]
pub struct Args {
    #[command(flatten)]
    served: Served,
    /// The folder to write into, created if missing
    #[arg(long, value_name = "DIR")]
    out: PathBuf,
}

#[derive(Deserialize)]
struct Manifest {
    definitions: GameDataFile,
    templates: Vec<Template>,
}

#[derive(Deserialize)]
struct Template {
    parts: Vec<GameDataFile>,
}

#[derive(Debug, PartialEq, Eq)]
struct Plan {
    fetch: Vec<String>,
    kept: usize,
    removed: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct Synced {
    downloaded: usize,
    bytes: u64,
    kept: usize,
    removed: usize,
}

pub async fn run(target: &Target, args: &Args, output: Output) -> anyhow::Result<()> {
    let client = &target.client;
    let deploy = progress::during("Reading the game data…", args.served.deploy(target))
        .await
        .map_err(|err| explain(err, &args.served, target))?;
    eprintln!("{}", deploy_row(&deploy));
    let synced = progress::timed(
        "Downloading",
        &format!("into {}", args.out.display()),
        sync(client, &target.app_id, &deploy, &args.out),
        downloaded,
    )
    .await?;
    for line in rows(&synced) {
        eprintln!("{line}");
    }
    if output == Output::Json {
        print_json(&result(&deploy, &synced))?;
    }
    Ok(())
}

async fn sync(
    client: &api::Client,
    app_id: &str,
    deploy: &GameDataBookmark,
    out: &Path,
) -> anyhow::Result<Synced> {
    let files = out.join(FILES);
    create(&files)?;
    let manifest = &deploy.manifest.sha256;
    let present = mirror::scan(&files, &[])?;
    let names: Vec<String> = present.iter().map(|(name, _, _)| name.clone()).collect();
    let manifest_kept = verified(&present, |name| name == manifest)?.contains(manifest);
    let manifest_size = if manifest_kept {
        None
    } else {
        Some(fetch(client, app_id, &files, manifest).await?)
    };
    let named = named(&files.join(manifest))?;
    let verified = verified(&present, |name| named.contains(name))?;
    let plan = plan(manifest, &named, &names, &verified);
    let sizes: Vec<u64> = stream::iter(&plan.fetch)
        .map(|sha256| fetch(client, app_id, &files, sha256))
        .buffer_unordered(PARALLEL)
        .try_collect()
        .await?;
    plan.removed
        .iter()
        .try_for_each(|name| delete(&files.join(name)))?;
    write(&out.join(INDEX), &index(deploy)?)?;
    let sizes: Vec<u64> = manifest_size.into_iter().chain(sizes).collect();
    Ok(Synced {
        downloaded: sizes.len(),
        bytes: sizes.iter().sum(),
        kept: plan.kept + usize::from(manifest_kept),
        removed: plan.removed.len(),
    })
}

async fn fetch(
    client: &api::Client,
    app_id: &str,
    files: &Path,
    sha256: &str,
) -> anyhow::Result<u64> {
    let failed = || format!("couldn't download game data file {sha256}");
    let (file, hasher, size) = client
        .game_data_file(app_id, sha256)
        .await?
        .bytes_stream()
        .map_err(anyhow::Error::from)
        .try_fold(
            (temp(files)?, Sha256::new(), 0),
            |(mut file, mut hasher, size), chunk| async move {
                hasher.update(&chunk);
                file.write_all(&chunk)?;
                Ok((file, hasher, size + chunk.len() as u64))
            },
        )
        .await
        .with_context(failed)?;
    if mirror::sha256_hex(hasher) != sha256 {
        bail!("game data file {sha256} arrived with bytes of another hash");
    }
    file.persist(files.join(sha256)).with_context(failed)?;
    Ok(size)
}

fn named(manifest: &Path) -> anyhow::Result<BTreeSet<String>> {
    let unreadable = || {
        format!(
            "couldn't read the game data's manifest {}",
            manifest.display()
        )
    };
    let bytes = std::fs::read(manifest).with_context(unreadable)?;
    let Manifest {
        definitions,
        templates,
    } = serde_json::from_slice(&bytes).with_context(unreadable)?;
    let named: BTreeSet<String> = std::iter::once(definitions)
        .chain(templates.into_iter().flat_map(|template| template.parts))
        .map(|file| file.sha256)
        .collect();
    if !named.iter().all(|sha256| is_sha256(sha256)) {
        bail!(unreadable());
    }
    Ok(named)
}

fn verified(
    present: &[(String, PathBuf, u64)],
    wanted: impl Fn(&str) -> bool,
) -> anyhow::Result<BTreeSet<String>> {
    let files = present
        .iter()
        .filter(|(name, _, _)| wanted(name))
        .cloned()
        .collect();
    Ok(mirror::hash(files, &ProgressBar::hidden())?
        .into_iter()
        .filter(|file| file.path == file.sha256)
        .map(|file| file.path)
        .collect())
}

fn plan(
    manifest: &str,
    named: &BTreeSet<String>,
    present: &[String],
    verified: &BTreeSet<String>,
) -> Plan {
    Plan {
        fetch: named.difference(verified).cloned().collect(),
        kept: named.intersection(verified).count(),
        removed: present
            .iter()
            .filter(|name| {
                name.starts_with(TEMP)
                    || (is_sha256(name) && *name != manifest && !named.contains(*name))
            })
            .cloned()
            .collect(),
    }
}

fn index(deploy: &GameDataBookmark) -> anyhow::Result<Vec<u8>> {
    let mut json = serde_json::to_vec_pretty(&json!({
        "bookmark": deploy.id,
        "manifest_sha256": deploy.manifest.sha256,
    }))?;
    json.push(b'\n');
    Ok(json)
}

fn deploy_row(deploy: &GameDataBookmark) -> String {
    row(
        "Deploy",
        format!(
            "{} {}",
            bold(&deploy.id),
            short_hash(&deploy.manifest.sha256)
        ),
    )
}

fn downloaded(synced: &Synced, took: &str) -> String {
    match synced.downloaded {
        0 => done("Up to date", took),
        n => done(
            "Downloaded",
            format!(
                "{}, {} {took}",
                count(n as u64, "file"),
                HumanBytes(synced.bytes)
            ),
        ),
    }
}

fn rows(synced: &Synced) -> Vec<String> {
    [
        (synced.kept, "Kept", "already there"),
        (synced.removed, "Removed", "of earlier deploys"),
    ]
    .into_iter()
    .filter(|(n, _, _)| *n > 0)
    .map(|(n, label, what)| row(label, format!("{} {what}", count(n as u64, "file"))))
    .collect()
}

fn result(deploy: &GameDataBookmark, synced: &Synced) -> serde_json::Value {
    json!({
        "bookmark": deploy.id,
        "manifest_sha256": deploy.manifest.sha256,
        "downloaded": synced.downloaded,
        "downloaded_bytes": synced.bytes,
        "kept": synced.kept,
        "removed": synced.removed,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use clap::Parser as _;
    use serde_json::Value;
    use wiremock::matchers::{header, method, path, path_regex};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    use super::*;
    use crate::config;
    use crate::testing::{self, put, unstyled};

    struct Deploy {
        manifest: String,
        files: Vec<(String, Vec<u8>)>,
    }

    impl Deploy {
        fn of(parts: &[&str]) -> Self {
            let hashed = |bytes: Vec<u8>| (hex::encode(Sha256::digest(&bytes)), bytes);
            let definitions = hashed(b"definitions".to_vec());
            let parts: Vec<(String, Vec<u8>)> = parts
                .iter()
                .map(|part| hashed(part.as_bytes().to_vec()))
                .collect();
            let manifest = hashed(
                serde_json::to_vec(&json!({
                    "definitions": { "sha256": definitions.0 },
                    "templates": [{ "parts": parts.iter()
                        .map(|(sha256, _)| json!({ "sha256": sha256 }))
                        .collect::<Vec<_>>() }],
                }))
                .unwrap(),
            );
            Self {
                manifest: manifest.0.clone(),
                files: [manifest, definitions].into_iter().chain(parts).collect(),
            }
        }
    }

    const CHANNELS: &str = "/v1/game_data/apps/app_a/channels";
    const LIVE: &str = "/v1/game_data/apps/app_a/bookmarks/live";

    fn pointing(bookmark: Option<&str>, effective: Option<&str>) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({ "data": {
            "id": "beta", "bookmark": bookmark, "effective_bookmark": effective,
            "update_time": "2026-12-01T10:00:00Z",
        }}))
    }

    fn bookmark(manifest: Option<&str>) -> ResponseTemplate {
        let manifest = manifest.map(|sha256| json!({ "sha256": sha256, "size_bytes": 120 }));
        ResponseTemplate::new(200).set_body_json(json!({ "data": {
            "id": "live", "change": null, "min_client_version": null, "manifest": manifest,
        }}))
    }

    async fn serving(deploy: &Deploy, channel: &str) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("{CHANNELS}/{channel}")))
            .and(header("authorization", testing::BEARER))
            .respond_with(pointing(Some("live"), Some("live")))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(LIVE))
            .and(header("authorization", testing::BEARER))
            .respond_with(bookmark(Some(&deploy.manifest)))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex("^/v1/game_data/apps/app_a/files/[0-9a-f]{64}$"))
            .and(header("authorization", testing::BEARER))
            .respond_with(|request: &Request| {
                let sha256 = request.url.path().rsplit('/').next().unwrap();
                ResponseTemplate::new(302).insert_header("location", format!("/stored/{sha256}"))
            })
            .mount(&server)
            .await;
        for (sha256, bytes) in &deploy.files {
            Mock::given(method("GET"))
                .and(path(format!("/stored/{sha256}")))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
                .mount(&server)
                .await;
        }
        server
    }

    async fn sync_on(server: &MockServer, channel: &str, out: &Path) -> anyhow::Result<Synced> {
        let target = testing::target(server).await;
        let served = Served {
            channel: channel.into(),
            bookmark: None,
        };
        let deploy = served.deploy(&target).await?;
        sync(&target.client, &target.app_id, &deploy, out).await
    }

    fn names(dir: &Path) -> Vec<String> {
        mirror::scan(dir, &[])
            .unwrap()
            .into_iter()
            .map(|(name, _, _)| name)
            .collect()
    }

    #[test]
    fn the_plan_fetches_what_is_missing_or_damaged_and_removes_only_old_deploys() {
        let [manifest, a, b, c, old] = ["1", "a", "b", "c", "0"].map(|digit| digit.repeat(64));
        let named = BTreeSet::from([a.clone(), b.clone(), c.clone()]);
        let present = [
            manifest.as_str(),
            &b,
            &c,
            &old,
            "notes.txt",
            ".toaba-x1",
            "sub/.toaba-x2",
        ]
        .map(ToString::to_string);
        let verified = BTreeSet::from([b.clone()]);
        assert_eq!(
            plan(&manifest, &named, &present, &verified),
            Plan {
                fetch: vec![a, c],
                kept: 1,
                removed: vec![old, ".toaba-x1".into()],
            }
        );
    }

    #[tokio::test]
    async fn a_download_writes_the_deploy_s_files_by_hash_and_names_it() {
        let deploy = Deploy::of(&["part 0", "part 1"]);
        let server = serving(&deploy, "beta").await;
        let dir = config::use_test_dir();
        let out = dir.path().join("TestData");

        let synced = sync_on(&server, "beta", &out).await.unwrap();

        assert_eq!((synced.downloaded, synced.kept, synced.removed), (4, 0, 0));
        let bytes: usize = deploy.files.iter().map(|(_, bytes)| bytes.len()).sum();
        assert_eq!(synced.bytes, bytes as u64);
        for (sha256, bytes) in &deploy.files {
            assert_eq!(&fs::read(out.join("files").join(sha256)).unwrap(), bytes);
        }
        let index: Value = serde_json::from_slice(&fs::read(out.join(INDEX)).unwrap()).unwrap();
        assert_eq!(
            index,
            json!({ "bookmark": "live", "manifest_sha256": deploy.manifest })
        );
        let requests = server.received_requests().await.unwrap();
        let (stored, api): (Vec<&Request>, Vec<&Request>) = requests
            .iter()
            .partition(|request| request.url.path().starts_with("/stored/"));
        assert!(
            stored
                .iter()
                .all(|request| !request.headers.contains_key("authorization"))
        );
        assert!(
            api.iter()
                .all(|request| request.headers["authorization"] == testing::BEARER)
        );
    }

    #[tokio::test]
    async fn a_new_deploy_keeps_intact_files_and_removes_only_earlier_deploys() {
        let first = Deploy::of(&["part 0", "part 1"]);
        let second = Deploy::of(&["part 0", "part 1 changed"]);
        let dir = config::use_test_dir();
        let out = dir.path().join("TestData");
        sync_on(&serving(&first, "main").await, "main", &out)
            .await
            .unwrap();
        let definitions = format!("files/{}", first.files[1].0);
        put(
            &out,
            &[
                (definitions.as_str(), "damaged"),
                ("files/notes.txt", "mine"),
                ("files/.toaba-abc", "half"),
                ("README.md", "mine"),
            ],
        );

        let server = serving(&second, "main").await;
        let synced = sync_on(&server, "main", &out).await.unwrap();

        assert_eq!((synced.downloaded, synced.kept, synced.removed), (3, 1, 3));
        let mut wanted: Vec<String> = second
            .files
            .iter()
            .map(|(sha256, _)| sha256.clone())
            .chain(["notes.txt".into()])
            .collect();
        wanted.sort();
        assert_eq!(names(&out.join("files")), wanted);
        assert_eq!(fs::read(out.join(&definitions)).unwrap(), second.files[1].1);
        assert_eq!(fs::read_to_string(out.join("README.md")).unwrap(), "mine");

        let again = sync_on(&server, "main", &out).await.unwrap();
        assert_eq!((again.downloaded, again.kept, again.removed), (0, 4, 0));
    }

    #[tokio::test]
    async fn an_unchanged_deploy_fetches_nothing_and_a_damaged_manifest_is_fetched_again() {
        let deploy = Deploy::of(&["part 0", "part 1", "part 2"]);
        let server = serving(&deploy, "main").await;
        let dir = config::use_test_dir();
        let out = dir.path().join("TestData");
        sync_on(&server, "main", &out).await.unwrap();
        let fetched = || async {
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|request| request.url.path().starts_with("/stored/"))
                .count()
        };
        let before = fetched().await;

        let again = sync_on(&server, "main", &out).await.unwrap();

        assert_eq!((again.downloaded, again.kept, again.removed), (0, 5, 0));
        assert_eq!(fetched().await, before);

        let manifest = format!("files/{}", deploy.manifest);
        put(&out, &[(manifest.as_str(), "damaged")]);
        let repaired = sync_on(&server, "main", &out).await.unwrap();

        assert_eq!(
            (repaired.downloaded, repaired.kept, repaired.removed),
            (1, 4, 0)
        );
        assert_eq!(fetched().await, before + 1);
        assert_eq!(fs::read(out.join(&manifest)).unwrap(), deploy.files[0].1);
    }

    #[tokio::test]
    async fn bytes_that_do_not_match_their_hash_are_refused_and_nothing_is_named() {
        let deploy = Deploy::of(&["part 0"]);
        let server = serving(&deploy, "main").await;
        let part = &deploy.files[2].0;
        Mock::given(method("GET"))
            .and(path(format!("/stored/{part}")))
            .respond_with(ResponseTemplate::new(200).set_body_string("tampered"))
            .with_priority(1)
            .mount(&server)
            .await;
        let dir = config::use_test_dir();
        let out = dir.path().join("TestData");

        let err = sync_on(&server, "main", &out).await.unwrap_err();

        assert_eq!(
            err.to_string(),
            format!("game data file {part} arrived with bytes of another hash")
        );
        assert_eq!(names(&out.join("files")).len(), 2);
        assert!(!out.join(INDEX).exists());
    }

    #[tokio::test]
    async fn a_channel_serves_its_effective_bookmark_and_a_missing_one_is_an_error() {
        let deploy = Deploy::of(&["part 0"]);
        let server = serving(&deploy, "main").await;
        Mock::given(method("GET"))
            .and(path(format!("{CHANNELS}/beta")))
            .respond_with(pointing(None, Some("live")))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("{CHANNELS}/delta")))
            .respond_with(pointing(None, None))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("{CHANNELS}/gamma")))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({ "error": "not_found" })))
            .mount(&server)
            .await;
        let dir = config::use_test_dir();

        let synced = sync_on(&server, "beta", dir.path()).await.unwrap();
        assert_eq!(synced.downloaded, 3);

        let err = sync_on(&server, "gamma", dir.path()).await.unwrap_err();
        assert_eq!(err.to_string(), "Space Shooter has no channel gamma");

        let err = sync_on(&server, "delta", dir.path()).await.unwrap_err();
        assert!(
            err.to_string()
                .starts_with("channel delta serves no game data yet"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_bookmark_that_serves_nothing_says_so() {
        let deploy = Deploy::of(&[]);
        let server = serving(&deploy, "main").await;
        Mock::given(method("GET"))
            .and(path(LIVE))
            .respond_with(bookmark(None))
            .with_priority(1)
            .mount(&server)
            .await;
        let target = testing::target(&server).await;
        let main = Served {
            channel: "main".into(),
            bookmark: None,
        };
        let live = Served {
            channel: "main".into(),
            bookmark: Some("live".into()),
        };

        let err = main.deploy(&target).await.unwrap_err();
        assert!(
            err.to_string()
                .starts_with("channel main serves no game data yet")
        );
        let err = live.deploy(&target).await.unwrap_err();
        assert!(
            err.to_string()
                .starts_with("bookmark live has no deploy yet")
        );
    }

    #[tokio::test]
    async fn a_rate_limited_file_waits_and_continues() {
        let deploy = Deploy::of(&["part 0"]);
        let server = serving(&deploy, "main").await;
        Mock::given(method("GET"))
            .and(path(format!(
                "/v1/game_data/apps/app_a/files/{}",
                deploy.manifest
            )))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("retry-after", "1")
                    .set_body_json(json!({ "error": "rate_limited" })),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        let dir = config::use_test_dir();

        let synced = sync_on(&server, "main", dir.path()).await.unwrap();

        assert_eq!(synced.downloaded, 3);
    }

    #[tokio::test]
    async fn a_storage_answer_other_than_the_file_names_its_status() {
        let deploy = Deploy::of(&[]);
        let server = serving(&deploy, "main").await;
        Mock::given(method("GET"))
            .and(path(format!("/stored/{}", deploy.manifest)))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/elsewhere"))
            .with_priority(1)
            .mount(&server)
            .await;
        let dir = config::use_test_dir();

        let err = sync_on(&server, "main", dir.path()).await.unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "couldn't download game data file {}: the storage answered 302 Found",
                deploy.manifest
            )
        );
    }

    #[test]
    fn a_channel_and_a_bookmark_are_one_or_the_other() {
        let parse = |extra: &[&str]| {
            crate::Cli::try_parse_from(
                ["toaba", "game-data", "download", "--out", "TestData"]
                    .iter()
                    .chain(extra),
            )
        };
        assert!(parse(&["--channel", "beta"]).is_ok());
        assert!(parse(&["--bookmark", "live"]).is_ok());
        assert!(parse(&["--channel", "beta", "--bookmark", "live"]).is_err());
    }

    #[test]
    fn the_result_reads_as_rows_and_as_json() {
        let synced = Synced {
            downloaded: 2,
            bytes: 3072,
            kept: 30,
            removed: 1,
        };
        let deploy: GameDataBookmark = serde_json::from_value(json!({
            "id": "live",
            "manifest": { "sha256": "c41d".repeat(16) },
        }))
        .unwrap();
        assert_eq!(unstyled(&deploy_row(&deploy)), "Deploy     live c41dc41d");
        assert_eq!(
            unstyled(&downloaded(&synced, "(1s)")),
            "✓ Downloaded 2 files, 3.00 KiB (1s)"
        );
        assert_eq!(
            rows(&synced),
            [
                "Kept       30 files already there",
                "Removed    1 file of earlier deploys"
            ]
        );
        let fresh = Synced {
            kept: 0,
            removed: 0,
            ..synced
        };
        assert!(rows(&fresh).is_empty());
        let unchanged = Synced {
            downloaded: 0,
            bytes: 0,
            ..synced
        };
        assert_eq!(
            unstyled(&downloaded(&unchanged, "(0s)")),
            "✓ Up to date (0s)"
        );
        assert_eq!(
            result(&deploy, &synced),
            json!({
                "bookmark": "live",
                "manifest_sha256": "c41d".repeat(16),
                "downloaded": 2,
                "downloaded_bytes": 3072,
                "kept": 30,
                "removed": 1,
            })
        );
    }
}
