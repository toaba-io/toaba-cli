//! `toaba functions`: an app's functions, deployed to each of its channels.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};
use clap::Subcommand;
use console::style;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::output::{Output, ago, plain, print_json};
use crate::prompt::YesArg;
use crate::target::{self, AppArg, Target};
use crate::{api, mirror, progress, theme};

const POLL: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 2 });

const WAIT: Duration = Duration::from_secs(10 * 60);

#[derive(Subcommand)]
pub enum Command {
    /// Upload functions and deploy them to a channel
    ///
    /// PATH is the folder `dotnet publish` wrote, with functions.json at its root,
    /// or a zip of it. Waits until the functions serve; until then, and if they
    /// fail, the channel's calls run what they ran before.
    Deploy(DeployArgs),
    /// Show the functions serving a channel, and the ones before them
    Status(ChannelArgs),
    /// Deploy again the functions that served a channel before the ones serving it now
    Rollback(ChangeArgs),
    /// Deploy the functions serving one channel to another, main by default
    Promote(PromoteArgs),
    /// Delete a channel's functions; its calls then run main's
    ///
    /// Deleting main's leaves the app's other channels without functions, unless
    /// they have their own. Asks first, unless --yes is passed.
    Delete(ChangeArgs),
}

#[derive(clap::Args)]
pub struct ChannelArg {
    /// The channel
    #[arg(long, default_value = "main", value_parser = target::slug("channel"))]
    channel: String,
}

#[derive(clap::Args)]
pub struct DeployArgs {
    /// The `dotnet publish` folder, or a zip of it
    path: PathBuf,
    #[command(flatten)]
    channel: ChannelArg,
    #[command(flatten)]
    app: AppArg,
    #[command(flatten)]
    yes: YesArg,
}

#[derive(clap::Args)]
pub struct ChannelArgs {
    #[command(flatten)]
    channel: ChannelArg,
    #[command(flatten)]
    app: AppArg,
}

#[derive(clap::Args)]
pub struct ChangeArgs {
    #[command(flatten)]
    channel: ChannelArg,
    #[command(flatten)]
    app: AppArg,
    #[command(flatten)]
    yes: YesArg,
}

#[derive(clap::Args)]
pub struct PromoteArgs {
    /// The channel whose functions to deploy
    #[arg(value_parser = target::slug("channel"))]
    from: String,
    /// The channel to deploy them to
    #[arg(long, value_name = "CHANNEL", default_value = "main", value_parser = target::slug("channel"))]
    to: String,
    #[command(flatten)]
    app: AppArg,
    #[command(flatten)]
    yes: YesArg,
}

pub async fn run(command: Command, output: Output) -> anyhow::Result<()> {
    match command {
        Command::Deploy(args) => {
            args.yes
                .require("deploying changes the channel's functions: pass --yes to go ahead")?;
            let target = target::app(args.app).await?;
            deploy(
                &target,
                &args.path,
                &args.channel.channel,
                &args.yes,
                output,
            )
            .await
        }
        Command::Status(args) => {
            let target = target::app(args.app).await?;
            status(&target, &args.channel.channel, output).await
        }
        Command::Rollback(args) => {
            args.yes
                .require("rolling back changes the channel's functions: pass --yes to go ahead")?;
            let target = target::app(args.app).await?;
            rollback(&target, &args.channel.channel, &args.yes, output).await
        }
        Command::Promote(args) => {
            args.yes.require(
                "promoting changes the target channel's functions: pass --yes to go ahead",
            )?;
            let target = target::app(args.app).await?;
            promote(&target, &args.from, &args.to, &args.yes, output).await
        }
        Command::Delete(args) => {
            args.yes
                .require("deleting stops the channel's functions: pass --yes to go ahead")?;
            let target = target::app(args.app).await?;
            delete(&target, &args.channel.channel, &args.yes, output).await
        }
    }
}

async fn deploy(
    target: &Target,
    path: &Path,
    channel: &str,
    yes: &YesArg,
    output: Output,
) -> anyhow::Result<()> {
    let zip = progress::during("Reading the functions…", async { bundle(path) }).await?;
    let current = read(target, channel).await?;
    let sha256: String = Sha256::digest(&zip)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    eprintln!(
        "Deploy functions {} to channel {}{}",
        bold(short_hash(&sha256)),
        bold(channel),
        replacing(target, channel, current.as_ref()).await?
    );
    yes.confirm("Deploy?")?;
    let started = progress::during(
        "Uploading the functions…",
        target.client.upload_bundle(&target.app_id, channel, zip),
    )
    .await
    .map_err(|err| {
        if api::answered(&err, "not_found") {
            anyhow!("channel {channel} does not exist: create it on the dashboard's Channels page")
        } else {
            err
        }
    })?;
    follow(target, channel, &started.bundle_sha256, output).await
}

async fn rollback(
    target: &Target,
    channel: &str,
    yes: &YesArg,
    output: Output,
) -> anyhow::Result<()> {
    let current = read(target, channel)
        .await?
        .with_context(|| no_functions_deployed(channel))?;
    let previous = current
        .previous
        .as_ref()
        .with_context(|| format!("channel {channel} has no earlier functions to roll back to"))?;
    eprintln!(
        "Roll channel {} back to functions {}{}",
        bold(channel),
        bold(short_hash(&previous.bundle_sha256)),
        replacing(target, channel, Some(&current)).await?
    );
    yes.confirm("Roll back?")?;
    redeploy(target, channel, &previous.bundle_sha256, None, output).await
}

async fn promote(
    target: &Target,
    from: &str,
    to: &str,
    yes: &YesArg,
    output: Output,
) -> anyhow::Result<()> {
    if from == to {
        bail!("channel {from} can't be promoted to itself: pass --to another channel");
    }
    let source = read(target, from)
        .await?
        .with_context(|| no_functions_deployed(from))?;
    let serving = source
        .serving
        .with_context(|| format!("channel {from} has no functions serving yet"))?;
    let current = read(target, to).await?;
    let sha256 = &serving.bundle_sha256;
    if serving_hash(current.as_ref()) == Some(sha256) {
        eprintln!(
            "Channel {} already serves functions {}",
            bold(to),
            bold(short_hash(sha256))
        );
        return Ok(());
    }
    eprintln!(
        "Promote functions {} from channel {} to channel {}{}",
        bold(short_hash(sha256)),
        bold(from),
        bold(to),
        replacing(target, to, current.as_ref()).await?
    );
    yes.confirm("Promote?")?;
    redeploy(target, to, sha256, Some(from), output).await
}

async fn redeploy(
    target: &Target,
    channel: &str,
    sha256: &str,
    from: Option<&str>,
    output: Output,
) -> anyhow::Result<()> {
    progress::during(
        "Starting the deploy…",
        target
            .client
            .deploy_stored_bundle(&target.app_id, channel, sha256, from),
    )
    .await
    .map_err(|err| {
        if api::answered(&err, "not_found") {
            anyhow!("that deploy is no longer kept, or the channel no longer exists")
        } else {
            err
        }
    })?;
    follow(target, channel, sha256, output).await
}

async fn read(target: &Target, channel: &str) -> anyhow::Result<Option<api::FunctionsDeployment>> {
    progress::during(
        "Reading the channel…",
        target.client.functions_deployment(&target.app_id, channel),
    )
    .await
}

fn bundle(path: &Path) -> anyhow::Result<Vec<u8>> {
    if path.is_dir() {
        zip_folder(path)
    } else {
        std::fs::read(path).with_context(|| format!("couldn't read {}", path.display()))
    }
}

fn zip_folder(dir: &Path) -> anyhow::Result<Vec<u8>> {
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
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

async fn follow(
    target: &Target,
    channel: &str,
    sha256: &str,
    output: Output,
) -> anyhow::Result<()> {
    eprintln!(
        "Deploying functions {} to channel {}",
        bold(short_hash(sha256)),
        bold(channel)
    );
    let deadline = Instant::now() + WAIT;
    let deployment = progress::during("Deploying…", async {
        loop {
            tokio::time::sleep(POLL).await;
            if let Ok(Some(deployment)) = target
                .client
                .functions_deployment(&target.app_id, channel)
                .await
                && deployment.latest.bundle_sha256 == sha256
                && deployment.latest.state != "deploying"
            {
                return Ok(deployment);
            }
            if Instant::now() >= deadline {
                bail!(
                    "functions {} are still deploying to channel {channel} after 10 minutes; \
                     the deploy carries on, see `toaba functions status --channel {channel}`",
                    short_hash(sha256)
                );
            }
        }
    })
    .await?;

    let latest = &deployment.latest;
    if latest.state == "failed" {
        let still = match &deployment.serving {
            Some(serving) => format!(
                "channel {channel} still serves functions {}",
                short_hash(&serving.bundle_sha256)
            ),
            None => format!("channel {channel} runs what it ran before"),
        };
        bail!(
            "functions {} failed to start, {still}:\n{}",
            short_hash(sha256),
            message(latest)
        );
    }
    eprintln!(
        "{} Channel {} serves functions {}",
        theme::accent().apply_to("✓"),
        bold(channel),
        bold(short_hash(sha256))
    );
    eprintln!("Players get them within 30 seconds.");
    if output == Output::Json {
        return print_json(&json!({ "channel": channel, "deployment": deployment }));
    }
    print_functions(&latest.functions);
    Ok(())
}

async fn status(target: &Target, channel: &str, output: Output) -> anyhow::Result<()> {
    let deployment = read(target, channel).await?;
    if output == Output::Json {
        return print_json(&json!({ "channel": channel, "deployment": deployment }));
    }
    let Some(deployment) = deployment else {
        eprintln!("{}", no_functions(channel));
        return Ok(());
    };
    println!("Channel {channel}");
    match &deployment.serving {
        Some(serving) => {
            println!(
                "  Serving    functions {}, deployed {}",
                short_hash(&serving.bundle_sha256),
                ago(&serving.create_time)
            );
            println!(
                "  Instances  {} of at most {}",
                deployment.instances, deployment.limits.max_instances
            );
        }
        None => println!("  Serving    nothing yet"),
    }
    if let Some(previous) = &deployment.previous {
        println!(
            "  Previous   functions {}, deployed {}",
            short_hash(&previous.bundle_sha256),
            ago(&previous.create_time)
        );
    }
    let latest = &deployment.latest;
    let serves_latest = deployment
        .serving
        .as_ref()
        .is_some_and(|serving| serving.id == latest.id);
    if !serves_latest {
        let when = ago(&latest.create_time);
        let hash = short_hash(&latest.bundle_sha256);
        match latest.state.as_str() {
            "failed" => println!(
                "  Latest     functions {hash} failed {when}:\n{}",
                message(latest)
            ),
            _ => println!("  Latest     functions {hash} deploying since {when}"),
        }
    }
    if let Some(serving) = &deployment.serving {
        print_functions(&serving.functions);
    }
    Ok(())
}

async fn delete(
    target: &Target,
    channel: &str,
    yes: &YesArg,
    output: Output,
) -> anyhow::Result<()> {
    let deleted = match read(target, channel).await? {
        None => {
            eprintln!("{}", no_functions(channel));
            false
        }
        Some(deployment) => {
            let hash = serving_hash(Some(&deployment))
                .map(|sha256| format!(" {}", short_hash(sha256)))
                .unwrap_or_default();
            let then = if channel == "main" {
                "calls to main, and to channels without functions of their own, then fail"
            } else {
                "its calls then run main's"
            };
            eprintln!("Delete channel {channel}'s functions{hash}: {then}");
            yes.confirm(&format!("Delete channel {channel}'s functions?"))?;
            progress::during(
                "Deleting the functions…",
                target
                    .client
                    .delete_functions_deployment(&target.app_id, channel),
            )
            .await?;
            eprintln!(
                "{} Deleted channel {channel}'s functions",
                theme::accent().apply_to("✓")
            );
            true
        }
    };
    if output == Output::Json {
        print_json(&json!({ "channel": channel, "deleted": deleted }))?;
    }
    Ok(())
}

fn bold(text: &str) -> console::StyledObject<String> {
    style(text.to_string()).bold().for_stderr()
}

fn serving_hash(deployment: Option<&api::FunctionsDeployment>) -> Option<&str> {
    deployment?
        .serving
        .as_ref()
        .map(|serving| serving.bundle_sha256.as_str())
}

async fn replacing(
    target: &Target,
    channel: &str,
    current: Option<&api::FunctionsDeployment>,
) -> anyhow::Result<String> {
    if let Some(sha256) = serving_hash(current) {
        return Ok(format!(", replacing functions {}", short_hash(sha256)));
    }
    if channel != "main" && serving_hash(read(target, "main").await?.as_ref()).is_some() {
        return Ok(", which runs main's now".to_string());
    }
    Ok(", which has no functions now".to_string())
}

fn no_functions(channel: &str) -> String {
    if channel == "main" {
        "Channel main has no functions deployed".to_string()
    } else {
        format!("Channel {channel} has no functions of its own: it runs main's")
    }
}

fn no_functions_deployed(channel: &str) -> String {
    format!("channel {channel} has no functions deployed: deploy with `toaba functions deploy`")
}

fn print_functions(functions: &[String]) {
    println!("  Functions  {}", functions.len());
    for function in functions {
        println!("    {}", plain(function));
    }
}

fn short_hash(sha256: &str) -> &str {
    &sha256[..8]
}

fn message(deployment: &api::Deployment) -> String {
    let message = deployment.message.as_deref().unwrap_or("no reason given");
    message
        .lines()
        .map(|line| format!("    {}", plain(line)))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;

    use serde_json::Value;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::config;
    use crate::testing::{put, target};

    const SERVING: &str = "3f9a1c0b7e2d4a6f8b5c3e1d9a7f6b4c2e0d8a6f4b2c0e9d7a5f3b1c8e6d4a20";
    const PREVIOUS: &str = "a8e4c2f0d6b9a1e3c5f7d9b2a4c6e8f0a1b3c5d7e9f2a4b6c8d0e1f3a5b7c9d2";
    const NEW: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const YES: YesArg = YesArg { yes: true };

    fn channel_path(channel: &str, rest: &str) -> String {
        format!("/v1/functions/apps/app_a/channels/{channel}/{rest}")
    }

    fn deploy_of(sha256: &str, state: &str, message: Option<&str>) -> Value {
        json!({
            "id": format!("d-{sha256}-{state}"), "bundle_sha256": sha256, "state": state,
            "message": message, "functions": ["players/{id}/score", "matches/finish"],
            "deployed_by": { "type": "user", "id": "usr_a" },
            "create_time": "2026-12-01T10:00:00Z",
        })
    }

    fn deployment(
        serving: Option<&str>,
        previous: Option<&str>,
        latest: Value,
    ) -> ResponseTemplate {
        let ready = |sha256: Option<&str>| sha256.map(|sha256| deploy_of(sha256, "ready", None));
        ResponseTemplate::new(200).set_body_json(json!({ "data": {
            "serving": ready(serving), "previous": ready(previous), "latest": latest,
            "instances": 1,
            "limits": { "request_timeout_seconds": 90, "memory_bytes": 268435456,
                        "cpu_cores": 1, "max_instances": 3 },
        }}))
    }

    fn serving(sha256: &str) -> ResponseTemplate {
        deployment(Some(sha256), None, deploy_of(sha256, "ready", None))
    }

    fn not_found() -> ResponseTemplate {
        ResponseTemplate::new(404).set_body_json(json!({ "error": "not_found" }))
    }

    fn started(sha256: &str) -> ResponseTemplate {
        ResponseTemplate::new(202).set_body_json(json!({ "data": { "bundle_sha256": sha256 } }))
    }

    async fn reads(server: &MockServer, channel: &str, answers: Vec<ResponseTemplate>) {
        let last = answers.len() - 1;
        for (n, answer) in answers.into_iter().enumerate() {
            let mock = Mock::given(method("GET"))
                .and(path(channel_path(channel, "deployment")))
                .respond_with(answer);
            let mock = if n == last {
                mock
            } else {
                mock.up_to_n_times(1)
            };
            mock.mount(server).await;
        }
    }

    #[tokio::test]
    async fn the_plan_says_what_a_channel_without_its_own_functions_runs() {
        let server = MockServer::start().await;
        reads(&server, "main", vec![not_found(), serving(SERVING)]).await;
        let target = target(&server).await;

        let plan = replacing(&target, "beta", None).await.unwrap();
        assert_eq!(plan, ", which has no functions now");
        let plan = replacing(&target, "beta", None).await.unwrap();
        assert_eq!(plan, ", which runs main's now");
        let plan = replacing(&target, "main", None).await.unwrap();
        assert_eq!(plan, ", which has no functions now");
    }

    #[tokio::test]
    async fn a_folder_is_zipped_and_followed_until_its_own_deploy_serves() {
        let server = MockServer::start().await;
        reads(&server, "main", vec![serving(SERVING)]).await;
        Mock::given(method("PUT"))
            .and(path(channel_path("beta", "bundle")))
            .and(header("content-type", "application/zip"))
            .respond_with(started(NEW))
            .expect(1)
            .mount(&server)
            .await;
        reads(
            &server,
            "beta",
            vec![
                not_found(),
                serving(SERVING),
                deployment(Some(SERVING), None, deploy_of(NEW, "deploying", None)),
                serving(NEW),
            ],
        )
        .await;
        let dir = config::use_test_dir();
        put(
            dir.path(),
            &[
                ("functions.json", "{}"),
                ("Game.dll", "dll"),
                ("runtimes/linux/native.so", "so"),
            ],
        );

        deploy(
            &target(&server).await,
            dir.path(),
            "beta",
            &YES,
            Output::Json,
        )
        .await
        .unwrap();

        let requests = server.received_requests().await.unwrap();
        let upload = requests
            .iter()
            .find(|r| r.method.as_str() == "PUT")
            .unwrap();
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(upload.body.clone())).unwrap();
        let mut names: Vec<String> = zip
            .file_names()
            .map(|name| name.unwrap().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            ["Game.dll", "functions.json", "runtimes/linux/native.so"]
        );
        let mut manifest = String::new();
        zip.by_name("functions.json")
            .unwrap()
            .read_to_string(&mut manifest)
            .unwrap();
        assert_eq!(manifest, "{}");
    }

    #[tokio::test]
    async fn the_wait_outlasts_a_failed_read_and_another_deploy() {
        let server = MockServer::start().await;
        reads(
            &server,
            "beta",
            vec![
                ResponseTemplate::new(503).set_body_json(json!({ "error": "service_unavailable" })),
                deployment(
                    Some(SERVING),
                    None,
                    deploy_of(PREVIOUS, "failed", Some("other")),
                ),
                serving(NEW),
            ],
        )
        .await;

        follow(&target(&server).await, "beta", NEW, Output::Text)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_failed_deploy_fails_with_its_message_and_what_still_serves() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path(channel_path("main", "bundle")))
            .respond_with(started(NEW))
            .mount(&server)
            .await;
        let failed = deploy_of(
            NEW,
            "failed",
            Some("Unhandled exception.\nMissing ScoreTable"),
        );
        reads(
            &server,
            "main",
            vec![deployment(Some(SERVING), None, failed)],
        )
        .await;
        let dir = config::use_test_dir();
        put(dir.path(), &[("bundle.zip", "PK")]);

        let err = deploy(
            &target(&server).await,
            &dir.path().join("bundle.zip"),
            "main",
            &YES,
            Output::Text,
        )
        .await
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("Missing ScoreTable"), "{text}");
        assert!(text.contains("still serves functions 3f9a1c0b"), "{text}");
    }

    #[tokio::test]
    async fn deploys_to_a_missing_channel_say_what_to_do() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(not_found())
            .mount(&server)
            .await;
        reads(&server, "beta", vec![serving(NEW)]).await;
        reads(&server, "qa", vec![not_found()]).await;
        reads(&server, "main", vec![not_found()]).await;
        let dir = config::use_test_dir();
        put(dir.path(), &[("functions.json", "{}")]);
        let target = target(&server).await;

        let err = deploy(&target, dir.path(), "qa", &YES, Output::Text)
            .await
            .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "channel qa does not exist: create it on the dashboard's Channels page"
        );
        let err = promote(&target, "beta", "qa", &YES, Output::Text)
            .await
            .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "that deploy is no longer kept, or the channel no longer exists"
        );
    }

    #[tokio::test]
    async fn rollback_deploys_the_channel_s_previous_functions() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path(channel_path("beta", "deployment")))
            .and(body_json(json!({ "bundle_sha256": PREVIOUS })))
            .respond_with(started(PREVIOUS))
            .expect(1)
            .mount(&server)
            .await;
        reads(
            &server,
            "beta",
            vec![
                deployment(
                    Some(SERVING),
                    Some(PREVIOUS),
                    deploy_of(SERVING, "ready", None),
                ),
                deployment(
                    Some(PREVIOUS),
                    Some(SERVING),
                    deploy_of(PREVIOUS, "ready", None),
                ),
            ],
        )
        .await;

        rollback(&target(&server).await, "beta", &YES, Output::Text)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn rollback_needs_earlier_functions() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(started(SERVING))
            .expect(0)
            .mount(&server)
            .await;
        reads(&server, "main", vec![serving(SERVING)]).await;
        reads(&server, "beta", vec![not_found()]).await;
        let target = target(&server).await;

        let err = rollback(&target, "main", &YES, Output::Text)
            .await
            .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "channel main has no earlier functions to roll back to"
        );
        let err = rollback(&target, "beta", &YES, Output::Text)
            .await
            .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "channel beta has no functions deployed: deploy with `toaba functions deploy`"
        );
    }

    #[tokio::test]
    async fn promote_deploys_the_functions_serving_the_source_from_it() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path(channel_path("main", "deployment")))
            .and(body_json(
                json!({ "bundle_sha256": NEW, "from_channel": "beta" }),
            ))
            .respond_with(started(NEW))
            .expect(1)
            .mount(&server)
            .await;
        reads(&server, "beta", vec![serving(NEW)]).await;
        reads(&server, "main", vec![serving(SERVING), serving(NEW)]).await;

        promote(&target(&server).await, "beta", "main", &YES, Output::Json)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn promote_refuses_its_own_channel_and_skips_functions_already_serving() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(started(NEW))
            .expect(0)
            .mount(&server)
            .await;
        reads(&server, "beta", vec![serving(NEW)]).await;
        reads(&server, "main", vec![serving(NEW)]).await;
        let target = target(&server).await;

        let err = promote(&target, "main", "main", &YES, Output::Text)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("itself"), "{err:#}");
        promote(&target, "beta", "main", &YES, Output::Text)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn delete_removes_only_a_channel_s_own_functions() {
        let server = MockServer::start().await;
        reads(&server, "beta", vec![serving(SERVING)]).await;
        reads(&server, "qa", vec![not_found()]).await;
        Mock::given(method("DELETE"))
            .and(path(channel_path("beta", "deployment")))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let target = target(&server).await;

        delete(&target, "qa", &YES, Output::Json).await.unwrap();
        delete(&target, "beta", &YES, Output::Text).await.unwrap();
    }
}
