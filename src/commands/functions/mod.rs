//! `toaba functions`: an app's functions, deployed to each of its channels.

mod build;
mod dev;
mod invoke;
mod logs;

use std::collections::BTreeSet;
use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};
use clap::Subcommand;
use console::{Term, style};
use futures_util::future::try_join_all;
use indicatif::HumanBytes;
use serde_json::{Value, json};

use crate::output::{
    FIELD, LABEL, Output, ago, bold, count, done, field, lines, plain, print_json, row, short_hash,
    table_lines, wrap,
};
use crate::prompt::YesArg;
use crate::target::{self, AppArg, Target};
use crate::{api, progress, theme};

const POLL: Duration = Duration::from_millis(if cfg!(test) { 0 } else { 500 });

const WAIT: Duration = Duration::from_secs(10 * 60);

const RUNS_MAIN: &str = "runs main's";

const NOTHING_YET: &str = "nothing serving yet";

const NEVER: &str = "never deployed";

#[derive(Subcommand)]
pub enum Command {
    /// Build functions and deploy them to a channel
    ///
    /// Waits until the functions are live. If they fail, the channel keeps running what it ran
    /// before.
    Deploy(DeployArgs),
    /// Deploy a functions project on every save, with the channel's invocations and logs
    ///
    /// Runs until Ctrl+C. A failed build leaves the channel running what it ran before.
    Dev(DevArgs),
    /// Show the functions serving each channel, or one channel's in detail
    Status(StatusArgs),
    /// Stream a channel's invocations and logs as they happen, or show past ones
    ///
    /// Runs until Ctrl+C. With --since it shows the stored invocations from then on, up to the
    /// newest 500 of the last 30 days, and exits. A channel without functions of its own shows
    /// main's.
    Logs(LogsArgs),
    /// Run a function as one of your players and print its answer and log lines
    ///
    /// The invocation runs as the game makes it: what it changes in the player's state stays
    /// changed, and it shows in `toaba functions logs`. The answer's body goes to stdout, the
    /// invocation and its log lines to stderr. Exits with code 1 when the function answers with a
    /// status outside 2xx.
    ///
    /// With -o json it prints one object: channel, function, player_id, request_id, status, error
    /// (the invocation's error code), duration_ms, content_type, body (the answer as text),
    /// state_changed, idempotency_key, and logs (null when the log lines could not be collected).
    /// When the invocation can't be made it exits with code 1 and prints an object with error, and
    /// with idempotency_key when the invocation may have run.
    ///
    /// `toaba functions status --channel <CHANNEL>` lists the paths a channel serves.
    ///
    /// For example: `toaba functions invoke level_up --player player_01jfc3x8kq2w7v9m4t6r5yzh0a
    /// --channel dev --data '{"unit":"unit_017"}'`
    Invoke(InvokeArgs),
    /// Deploy again the functions that served a channel before the ones serving it now
    Rollback(ChangeArgs),
    /// Deploy the functions serving one channel to another, main by default
    Promote(PromoteArgs),
    /// Delete a channel's functions; its invocations then run main's
    Delete(ChangeArgs),
}

#[derive(clap::Args)]
pub struct DeployArgs {
    /// The functions project, the folder `dotnet publish` wrote, or a zip of it [default: the
    /// current folder]
    path: Option<PathBuf>,
    /// The channel
    #[arg(long, value_parser = target::slug("channel"))]
    channel: String,
    #[command(flatten)]
    app: AppArg,
    #[command(flatten)]
    yes: YesArg,
}

#[derive(clap::Args)]
pub struct DevArgs {
    /// The functions project: a folder with one .csproj, or the .csproj itself [default: the
    /// current folder]
    path: Option<PathBuf>,
    /// The channel to deploy to
    #[arg(long, value_parser = target::slug("channel"))]
    channel: String,
    #[command(flatten)]
    app: AppArg,
    #[command(flatten)]
    yes: YesArg,
}

#[derive(clap::Args)]
pub struct LogsArgs {
    /// The channel
    #[arg(long, value_parser = target::slug("channel"))]
    channel: String,
    /// Show the stored invocations since this long ago, such as 2h, or a time such as
    /// 2026-12-15T16:43:41Z, then exit
    #[arg(long, value_name = "TIME", value_parser = logs::when)]
    since: Option<chrono::DateTime<chrono::Utc>>,
    /// With --since, show only the invocations before this long ago, such as 2h, or a time such as
    /// 2026-12-15T16:43:41Z
    #[arg(long, value_name = "TIME", requires = "since", value_parser = logs::when)]
    until: Option<chrono::DateTime<chrono::Utc>>,
    #[command(flatten)]
    app: AppArg,
}

#[derive(clap::Args)]
pub struct InvokeArgs {
    /// The function's path as the game invokes it, such as level_up or shop/42; a leading / is
    /// optional, route values may use %XX escapes, and ?, # and \ are refused, so values outside
    /// the route go in --data
    function: String,
    /// The id of the player the function runs as; the dashboard's Players page lists your
    /// players and their ids
    #[arg(long, value_name = "PLAYER_ID")]
    player: String,
    /// The player's channel; the dashboard's Players page moves a player to another channel
    #[arg(long, value_parser = target::slug("channel"))]
    channel: String,
    /// The invocation's JSON body: the JSON itself, @ followed by a file's path, or - for stdin
    /// [default: no body]
    #[arg(long, value_name = "JSON")]
    data: Option<String>,
    /// The invocation's idempotency key, 1 to 255 visible ASCII characters; pass your own to run
    /// an invocation again safely. Running again within 24 hours with the same key, player,
    /// function and data answers the first run's saved answer, with error replayed, and runs
    /// nothing; the same key with other data answers 422 idempotency_key_reused [default: a new
    /// key]
    #[arg(long, value_name = "KEY")]
    idempotency_key: Option<String>,
    #[command(flatten)]
    app: AppArg,
}

#[derive(clap::Args)]
pub struct StatusArgs {
    /// The channel to show in detail [default: every channel, in a table]
    #[arg(long, value_parser = target::slug("channel"))]
    channel: Option<String>,
    #[command(flatten)]
    app: AppArg,
}

#[derive(clap::Args)]
pub struct ChangeArgs {
    /// The channel
    #[arg(long, value_parser = target::slug("channel"))]
    channel: String,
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
            let path = args.path.as_deref().unwrap_or(Path::new("."));
            deploy(&target, path, &args.channel, &args.yes, output).await
        }
        Command::Dev(args) => {
            if args.channel == "main" {
                bail!(
                    "channel main serves your players, so dev deploys to other channels: develop on \
                     one, then move its functions to main with `toaba functions promote <channel>` \
                     or `toaba functions deploy --channel main`"
                );
            }
            args.yes.require(
                "deploying on every save changes the channel's functions: pass --yes to go ahead",
            )?;
            let target = target::app(args.app).await?;
            let path = args.path.as_deref().unwrap_or(Path::new("."));
            dev::run(&target, path, &args.channel, &args.yes, output).await
        }
        Command::Logs(args) => {
            let target = target::app(args.app).await?;
            match args.since {
                Some(since) => {
                    logs::history(&target, &args.channel, since, args.until, output).await
                }
                None => logs::run(&target, &args.channel, output).await,
            }
        }
        Command::Invoke(args) => {
            let stdin = std::io::stdin();
            let request = invoke::request(&args, (!stdin.is_terminal()).then_some(stdin))?;
            let target = target::app(args.app).await?;
            let stdout = std::io::stdout();
            let terminal = stdout.is_terminal();
            invoke::run(&target, &args.channel, &request, output, stdout, terminal).await
        }
        Command::Status(args) => {
            let target = target::app(args.app).await?;
            match args.channel {
                Some(channel) => status(&target, &channel, output).await,
                None => overview(&target, output).await,
            }
        }
        Command::Rollback(args) => {
            args.yes
                .require("rolling back changes the channel's functions: pass --yes to go ahead")?;
            let target = target::app(args.app).await?;
            rollback(&target, &args.channel, &args.yes, output).await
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
            delete(&target, &args.channel, &args.yes, output).await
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
    let bundle = build::package(path).await?;
    let own = read(target, channel).await?;
    if serving_hash(own.as_ref()) == Some(bundle.sha256.as_str()) {
        eprintln!(
            "{}",
            row(
                "Channel",
                format!(
                    "{} already serves this build: nothing to deploy",
                    bold(channel)
                )
            )
        );
        return result(channel, own.as_ref(), output);
    }
    let main = running(target, channel, own.as_ref()).await?;
    let rows = plan_rows(
        channel,
        own.as_ref(),
        main.as_ref(),
        &bundle.functions,
        stderr_width(),
    );
    plan(&rows, "Deploy?", yes)?;
    let size = HumanBytes(bundle.zip.len() as u64).to_string();
    let started = progress::timed(
        "Uploading",
        &size,
        upload(target, channel, bundle.zip),
        |_, took| done("Uploaded", format!("{size} {took}")),
    )
    .await?;
    follow(target, channel, &started.bundle_sha256, output).await
}

async fn upload(target: &Target, channel: &str, zip: Vec<u8>) -> anyhow::Result<api::Started> {
    target
        .client
        .upload_bundle(&target.app_id, channel, zip)
        .await
        .map_err(|err| missing_channel(err, channel))
}

fn missing_channel(err: anyhow::Error, channel: &str) -> anyhow::Error {
    if api::answered(&err, "not_found") {
        unknown_channel(channel)
    } else {
        err
    }
}

fn unknown_channel(channel: &str) -> anyhow::Error {
    anyhow!("channel {channel} does not exist: create it on the dashboard's Channels page")
}

async fn serving_channel<'a>(target: &Target, channel: &'a str) -> anyhow::Result<&'a str> {
    let own = read(target, channel).await?;
    if channel == "main" || serving_hash(own.as_ref()).is_some() {
        return Ok(channel);
    }
    let known = own.is_some()
        || target
            .client
            .channels(&target.app_id)
            .await?
            .iter()
            .any(|known| known.name == channel);
    if known {
        Ok("main")
    } else {
        Err(unknown_channel(channel))
    }
}

async fn rollback(
    target: &Target,
    channel: &str,
    yes: &YesArg,
    output: Output,
) -> anyhow::Result<()> {
    let own = read(target, channel)
        .await?
        .with_context(|| no_functions_deployed(channel))?;
    let previous = own
        .previous
        .as_ref()
        .with_context(|| format!("channel {channel} has no earlier functions to roll back to"))?;
    let main = running(target, channel, Some(&own)).await?;
    eprintln!("{}", row("Back to", deployed(previous)));
    let rows = plan_rows(
        channel,
        Some(&own),
        main.as_ref(),
        &previous.functions,
        stderr_width(),
    );
    plan(&rows, "Roll back?", yes)?;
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
    let client = &target.client;
    let (source, current) = progress::during("Reading the channels…", async {
        tokio::try_join!(
            client.functions_deployment(&target.app_id, from),
            client.functions_deployment(&target.app_id, to)
        )
    })
    .await?;
    let source = source.with_context(|| no_functions_deployed(from))?;
    let serving = source
        .serving
        .as_ref()
        .with_context(|| format!("channel {from} has no functions serving yet"))?;
    eprintln!(
        "{}",
        row(
            "Functions",
            format!("channel {}'s {}", bold(from), deployed(serving))
        )
    );
    if serving_hash(current.as_ref()) == Some(serving.bundle_sha256.as_str()) {
        eprintln!(
            "{}",
            row(
                "Channel",
                format!("{} already serves them: nothing to promote", bold(to))
            )
        );
        return result(to, current.as_ref(), output);
    }
    let fetched = if from == "main" {
        None
    } else {
        running(target, to, current.as_ref()).await?
    };
    let main = if from == "main" {
        Some(serving)
    } else {
        fetched.as_ref()
    };
    let rows = plan_rows(
        to,
        current.as_ref(),
        main,
        &serving.functions,
        stderr_width(),
    );
    plan(&rows, "Promote?", yes)?;
    redeploy(target, to, &serving.bundle_sha256, Some(from), output).await
}

fn plan(rows: &[String], question: &str, yes: &YesArg) -> anyhow::Result<()> {
    for line in rows {
        eprintln!("{line}");
    }
    eprintln!();
    yes.confirm(question)
}

async fn redeploy(
    target: &Target,
    channel: &str,
    sha256: &str,
    from: Option<&str>,
    output: Output,
) -> anyhow::Result<()> {
    target
        .client
        .deploy_stored_bundle(&target.app_id, channel, sha256, from)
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

async fn running(
    target: &Target,
    channel: &str,
    own: Option<&api::FunctionsDeployment>,
) -> anyhow::Result<Option<api::Deployment>> {
    if channel == "main" || serving_hash(own).is_some() {
        return Ok(None);
    }
    Ok(read(target, "main").await?.and_then(|main| main.serving))
}

async fn follow(
    target: &Target,
    channel: &str,
    sha256: &str,
    output: Output,
) -> anyhow::Result<()> {
    let what = format!("{} on channel {}", short_hash(sha256), bold(channel));
    let deployment = progress::timed(
        "Starting",
        &what,
        live(target, channel, sha256),
        |_, took| done("Live", format!("{what} {took}")),
    )
    .await?;
    eprintln!(
        "{}",
        theme::track().apply_to("Players get it within 30 seconds.")
    );
    result(channel, Some(&deployment), output)
}

async fn live(
    target: &Target,
    channel: &str,
    sha256: &str,
) -> anyhow::Result<api::FunctionsDeployment> {
    let deployment = settled(target, channel, sha256).await?;
    if deployment.latest.state == "failed" {
        bail!("{}", failure(channel, &deployment));
    }
    Ok(deployment)
}

async fn settled(
    target: &Target,
    channel: &str,
    sha256: &str,
) -> anyhow::Result<api::FunctionsDeployment> {
    let deadline = Instant::now() + WAIT;
    loop {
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
        tokio::time::sleep(POLL).await;
    }
}

fn failure(channel: &str, deployment: &api::FunctionsDeployment) -> String {
    let still = match &deployment.serving {
        Some(serving) => format!(
            "Channel {channel} still serves functions {}",
            short_hash(&serving.bundle_sha256)
        ),
        None => format!("Channel {channel} runs what it ran before"),
    };
    format!(
        "functions {} failed to start:\n    {}\n{still}",
        short_hash(&deployment.latest.bundle_sha256),
        lines(reason(&deployment.latest), 4)
    )
}

fn result(
    channel: &str,
    deployment: Option<&api::FunctionsDeployment>,
    output: Output,
) -> anyhow::Result<()> {
    if output == Output::Json {
        print_json(&json!({ "channel": channel, "deployment": deployment }))?;
    }
    Ok(())
}

async fn status(target: &Target, channel: &str, output: Output) -> anyhow::Result<()> {
    let own = read(target, channel).await?;
    if output == Output::Json {
        return result(channel, own.as_ref(), output);
    }
    let main = running(target, channel, own.as_ref()).await?;
    let width = usize::from(Term::stdout().size().1);
    for line in detail(channel, own.as_ref(), main.as_ref(), width) {
        println!("{line}");
    }
    Ok(())
}

async fn overview(target: &Target, output: Output) -> anyhow::Result<()> {
    let channels = progress::during("Reading the channels…", channels(target)).await?;
    if output == Output::Json {
        let channels: Vec<Value> = channels
            .iter()
            .map(|(channel, deployment)| json!({ "channel": channel, "deployment": deployment }))
            .collect();
        return print_json(&json!({ "channels": channels }));
    }
    for line in overview_lines(&channels) {
        println!("{line}");
    }
    Ok(())
}

async fn channels(
    target: &Target,
) -> anyhow::Result<Vec<(String, Option<api::FunctionsDeployment>)>> {
    let names: Vec<String> = target
        .client
        .channels(&target.app_id)
        .await?
        .into_iter()
        .map(|channel| channel.name)
        .collect();
    let deployments = try_join_all(
        names
            .iter()
            .map(|name| target.client.functions_deployment(&target.app_id, name)),
    )
    .await?;
    Ok(names.into_iter().zip(deployments).collect())
}

enum Runs<'a> {
    Own(&'a api::Deployment),
    Main(&'a api::Deployment),
    Empty(&'static str),
}

fn runs<'a>(
    channel: &str,
    own: Option<&'a api::FunctionsDeployment>,
    main: Option<&'a api::Deployment>,
) -> Runs<'a> {
    match (
        own.and_then(|own| own.serving.as_ref()),
        main.filter(|_| channel != "main"),
        own,
    ) {
        (Some(serving), _, _) => Runs::Own(serving),
        (None, Some(main), _) => Runs::Main(main),
        (None, None, Some(_)) => Runs::Empty(NOTHING_YET),
        (None, None, None) => Runs::Empty(NEVER),
    }
}

fn plan_rows(
    channel: &str,
    own: Option<&api::FunctionsDeployment>,
    main: Option<&api::Deployment>,
    new: &[String],
    width: usize,
) -> [String; 2] {
    let (now, functions): (String, &[String]) = match runs(channel, own, main) {
        Runs::Own(serving) => (
            format!("replacing {}", deployed(serving)),
            &serving.functions,
        ),
        Runs::Main(main) => (RUNS_MAIN.to_string(), &main.functions),
        Runs::Empty(phrase) => (phrase.to_string(), &[]),
    };
    [
        row("Changes", changes(new, functions, width)),
        row("Channel", format!("{}, {now}", bold(channel))),
    ]
}

fn overview_lines(channels: &[(String, Option<api::FunctionsDeployment>)]) -> Vec<String> {
    let main = channels
        .iter()
        .find(|(channel, _)| channel == "main")
        .and_then(|(_, deployment)| deployment.as_ref()?.serving.as_ref());
    let rows: Vec<[String; 5]> = channels
        .iter()
        .map(|(channel, deployment)| overview_row(channel, deployment.as_ref(), main))
        .collect();
    let latest = if rows.iter().any(|row| !row[4].is_empty()) {
        "LATEST"
    } else {
        ""
    };
    table_lines(
        ["CHANNEL", "FUNCTIONS", "DEPLOYED", "INSTANCES", latest],
        &rows,
    )
}

fn overview_row(
    channel: &str,
    own: Option<&api::FunctionsDeployment>,
    main: Option<&api::Deployment>,
) -> [String; 5] {
    let dim = |text: &str| theme::track().for_stdout().apply_to(text).to_string();
    let [functions, deployed, instances] = match runs(channel, own, main) {
        Runs::Own(serving) => [
            short_hash(&serving.bundle_sha256).to_string(),
            ago(&serving.create_time),
            own.map(instances).unwrap_or_default(),
        ],
        Runs::Main(_) => [dim(RUNS_MAIN), String::new(), String::new()],
        Runs::Empty(phrase) => [dim(phrase), String::new(), String::new()],
    };
    let latest = own
        .and_then(latest)
        .map_or(String::new(), |(latest, text)| {
            let symbol = if failed(latest) {
                theme::failure().for_stdout().apply_to("✗")
            } else {
                theme::accent().for_stdout().apply_to("…")
            };
            format!("{symbol} {text}")
        });
    [
        style(channel).bold().to_string(),
        functions,
        deployed,
        instances,
        latest,
    ]
}

fn instances(deployment: &api::FunctionsDeployment) -> String {
    format!(
        "{} of {}",
        deployment.instances, deployment.limits.max_instances
    )
}

fn latest(deployment: &api::FunctionsDeployment) -> Option<(&api::Deployment, String)> {
    let latest = &deployment.latest;
    let serves_latest = deployment
        .serving
        .as_ref()
        .is_some_and(|serving| serving.id == latest.id);
    let (hash, when) = (short_hash(&latest.bundle_sha256), ago(&latest.create_time));
    let text = if failed(latest) {
        format!("{hash} failed {when}")
    } else {
        format!("{hash} deploying, started {when}")
    };
    (!serves_latest).then_some((latest, text))
}

fn failed(deployment: &api::Deployment) -> bool {
    deployment.state == "failed"
}

fn serving(runs: Runs) -> String {
    match runs {
        Runs::Own(serving) => deployed(serving),
        Runs::Main(_) => RUNS_MAIN.to_string(),
        Runs::Empty(phrase) => phrase.to_string(),
    }
}

fn detail(
    channel: &str,
    own: Option<&api::FunctionsDeployment>,
    main: Option<&api::Deployment>,
    width: usize,
) -> Vec<String> {
    let serving = serving(runs(channel, own, main));
    let pending = own.and_then(latest).map(|(latest, text)| {
        if failed(latest) {
            field(
                &theme::failure().for_stdout().apply_to("Latest").to_string(),
                format!("{text}: {}", lines(reason(latest), FIELD)),
            )
        } else {
            field("Latest", text)
        }
    });
    let previous = own
        .and_then(|own| own.previous.as_ref())
        .map(|previous| field("Previous", deployed(previous)));
    let load = own.and_then(|own| {
        own.serving.as_ref().map(|serving| {
            [
                field("Instances", instances(own)),
                field("Functions", names(&serving.functions, width)),
            ]
        })
    });
    std::iter::once(format!("Channel {}", style(channel).bold()))
        .chain(pending)
        .chain(std::iter::once(field("Serving", serving)))
        .chain(previous)
        .chain(load.into_iter().flatten())
        .collect()
}

fn names(functions: &[String], width: usize) -> String {
    if functions.is_empty() {
        return "none".to_string();
    }
    let names: Vec<String> = functions.iter().map(|name| plain(name)).collect();
    wrap(&names, ", ", FIELD, width)
}

async fn delete(
    target: &Target,
    channel: &str,
    yes: &YesArg,
    output: Output,
) -> anyhow::Result<()> {
    let deleted = match read(target, channel).await? {
        None => {
            eprintln!("Channel {channel} has no functions of its own: nothing to delete");
            false
        }
        Some(deployment) => {
            let serving = deployment.serving.as_ref().map_or_else(
                || NOTHING_YET.to_string(),
                |serving| format!("serving {}", deployed(serving)),
            );
            let then = if channel == "main" {
                theme::warning()
                    .apply_to(
                        "invocations on main, and on channels without functions of their own, fail",
                    )
                    .to_string()
            } else {
                "its invocations run main's".to_string()
            };
            eprintln!(
                "{}",
                row("Channel", format!("{}, {serving}", bold(channel)))
            );
            eprintln!("{}", row("Then", then));
            eprintln!();
            yes.confirm(&format!("Delete channel {channel}'s functions?"))?;
            let what = format!("channel {channel}'s functions");
            progress::timed(
                "Deleting",
                &what,
                target
                    .client
                    .delete_functions_deployment(&target.app_id, channel),
                |_, took| done("Deleted", format!("{what} {took}")),
            )
            .await?;
            true
        }
    };
    if output == Output::Json {
        print_json(&json!({ "channel": channel, "deleted": deleted }))?;
    }
    Ok(())
}

fn changes(new: &[String], now: &[String], width: usize) -> String {
    let new: BTreeSet<&str> = new.iter().map(String::as_str).collect();
    let now: BTreeSet<&str> = now.iter().map(String::as_str).collect();
    let added = new
        .difference(&now)
        .map(|name| format!("{} {}", theme::accent().apply_to("+"), bold(&plain(name))));
    let removed = now.difference(&new).map(|name| {
        theme::warning()
            .apply_to(format!("- {}", plain(name)))
            .to_string()
    });
    let listed: Vec<String> = added.chain(removed).collect();
    let total = count(new.len() as u64, "function");
    if listed.is_empty() {
        return format!("same {total}");
    }
    let all = theme::track()
        .apply_to(format!("{total} in all"))
        .to_string();
    wrap(&[listed, vec![all]].concat(), "   ", LABEL, width)
}

fn deployed(deployment: &api::Deployment) -> String {
    format!(
        "{}, deployed {}",
        short_hash(&deployment.bundle_sha256),
        ago(&deployment.create_time)
    )
}

fn stderr_width() -> usize {
    usize::from(Term::stderr().size().1)
}

fn serving_hash(deployment: Option<&api::FunctionsDeployment>) -> Option<&str> {
    deployment?
        .serving
        .as_ref()
        .map(|serving| serving.bundle_sha256.as_str())
}

fn no_functions_deployed(channel: &str) -> String {
    format!(
        "channel {channel} has no functions deployed: deploy with `toaba functions deploy --channel {channel}`"
    )
}

fn reason(deployment: &api::Deployment) -> &str {
    deployment.message.as_deref().unwrap_or("no reason given")
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;

    use clap::Parser as _;
    use sha2::{Digest, Sha256};
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::config;
    use crate::mirror;
    use crate::output::pad;
    use crate::testing::{put, strings, target, unstyled};

    const SERVING: &str = "3f9a1c0b7e2d4a6f8b5c3e1d9a7f6b4c2e0d8a6f4b2c0e9d7a5f3b1c8e6d4a20";
    const PREVIOUS: &str = "a8e4c2f0d6b9a1e3c5f7d9b2a4c6e8f0a1b3c5d7e9f2a4b6c8d0e1f3a5b7c9d2";
    const NEW: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const YES: YesArg = YesArg { yes: true };
    const MANIFEST: &str =
        r#"{"format":1,"level":1,"functions":["players/{id}/score","matches/start"]}"#;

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

    fn deployment_of(serving: Option<&str>, previous: Option<&str>, latest: Value) -> Value {
        let ready = |sha256: Option<&str>| sha256.map(|sha256| deploy_of(sha256, "ready", None));
        json!({
            "serving": ready(serving), "previous": ready(previous), "latest": latest,
            "instances": 1,
            "limits": { "request_timeout_seconds": 90, "memory_bytes": 268435456,
                        "cpu_cores": 1, "max_instances": 3 },
        })
    }

    fn deployment(
        serving: Option<&str>,
        previous: Option<&str>,
        latest: Value,
    ) -> ResponseTemplate {
        ResponseTemplate::new(200)
            .set_body_json(json!({ "data": deployment_of(serving, previous, latest) }))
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

    fn zipped(dir: &Path, files: &[(&str, &str)]) -> PathBuf {
        let folder = dir.join("publish");
        put(&folder, files);
        let zip = dir.join("bundle.zip");
        std::fs::write(&zip, build::zip_folder(&folder).unwrap()).unwrap();
        zip
    }

    fn parsed(deployment: Value) -> api::FunctionsDeployment {
        serde_json::from_value(deployment).unwrap()
    }

    fn when() -> String {
        ago(&"2026-12-01T10:00:00Z".parse().unwrap())
    }

    #[tokio::test]
    async fn a_channel_s_invocations_come_from_main_until_it_serves_functions_of_its_own() {
        let server = MockServer::start().await;
        reads(&server, "beta", vec![serving(SERVING)]).await;
        let failed = deploy_of(NEW, "failed", Some("Missing ScoreTable"));
        reads(&server, "dev", vec![deployment(None, None, failed)]).await;
        reads(&server, "qa", vec![not_found()]).await;
        reads(&server, "gone", vec![not_found()]).await;
        reads(&server, "main", vec![not_found()]).await;
        Mock::given(method("GET"))
            .and(path("/v1/iam/apps/app_a/channels"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{ "name": "main" }, { "name": "qa" }, { "name": "dev" }]
            })))
            .mount(&server)
            .await;
        let target = target(&server).await;

        for (channel, served) in [
            ("beta", "beta"),
            ("dev", "main"),
            ("qa", "main"),
            ("main", "main"),
        ] {
            assert_eq!(
                serving_channel(&target, channel).await.unwrap(),
                served,
                "{channel}"
            );
        }
        assert_eq!(
            serving_channel(&target, "gone")
                .await
                .unwrap_err()
                .to_string(),
            "channel gone does not exist: create it on the dashboard's Channels page"
        );
    }

    #[tokio::test]
    async fn the_plan_says_what_the_channel_runs_now() {
        let server = MockServer::start().await;
        reads(&server, "main", vec![not_found(), serving(SERVING)]).await;
        let target = target(&server).await;

        assert!(running(&target, "beta", None).await.unwrap().is_none());
        let main = running(&target, "beta", None).await.unwrap();
        assert!(running(&target, "main", None).await.unwrap().is_none());
        assert_eq!(server.received_requests().await.unwrap().len(), 2);

        let first = parsed(deployment_of(None, None, deploy_of(NEW, "failed", None)));
        let own = parsed(deployment_of(
            Some(SERVING),
            None,
            deploy_of(SERVING, "ready", None),
        ));
        let channel = |own: Option<&api::FunctionsDeployment>, main: Option<&api::Deployment>| {
            unstyled(&plan_rows("beta", own, main, &[], 120)[1])
        };
        assert_eq!(channel(None, main.as_ref()), "Channel    beta, runs main's");
        assert_eq!(channel(None, None), "Channel    beta, never deployed");
        assert_eq!(
            channel(Some(&first), None),
            "Channel    beta, nothing serving yet"
        );
        assert_eq!(
            channel(Some(&own), main.as_ref()),
            format!("Channel    beta, replacing 3f9a1c0b, deployed {}", when())
        );
        let rows = plan_rows(
            "beta",
            None,
            main.as_ref(),
            &strings(&["matches/finish"]),
            120,
        );
        assert_eq!(
            unstyled(&rows[0]),
            "Changes    - players/{id}/score   1 function in all"
        );
    }

    #[test]
    fn changes_name_the_functions_added_and_removed() {
        let now = strings(&["grant_gold", "summon", "level_up"]);
        let new = strings(&["grant_gold", "level_up", "toggle_music", "trade"]);
        assert_eq!(
            unstyled(&changes(&new, &now, 120)),
            "+ toggle_music   + trade   - summon   4 functions in all"
        );
        assert_eq!(unstyled(&changes(&now, &now, 120)), "same 3 functions");
        assert_eq!(
            unstyled(&changes(&strings(&["level_up"]), &[], 120)),
            "+ level_up   1 function in all"
        );

        let many: Vec<String> = (1..=8).map(|n| format!("function_{n}")).collect();
        let wrapped = unstyled(&changes(&many, &[], 60));
        let lines: Vec<&str> = wrapped.lines().collect();
        assert!(lines.len() > 1, "{wrapped}");
        for line in &lines[1..] {
            assert!(line.starts_with(&" ".repeat(LABEL)), "{wrapped}");
            assert!(console::measure_text_width(line) <= 60, "{wrapped}");
        }
    }

    #[test]
    fn status_shows_each_fact_on_its_own_aligned_line() {
        let mut both = deployment_of(
            Some(SERVING),
            Some(PREVIOUS),
            deploy_of(
                NEW,
                "failed",
                Some("Unhandled exception.\nMissing ScoreTable"),
            ),
        );
        both["serving"]["functions"] = json!(["grant_gold", "level_up", "summon", "toggle_music"]);
        let when = when();

        assert_eq!(
            unstyled(&detail("dev", Some(&parsed(both)), None, 120).join("\n")),
            [
                "Channel dev".to_string(),
                format!("  Latest     01234567 failed {when}: Unhandled exception."),
                "             Missing ScoreTable".to_string(),
                format!("  Serving    3f9a1c0b, deployed {when}"),
                format!("  Previous   a8e4c2f0, deployed {when}"),
                "  Instances  1 of 3".to_string(),
                "  Functions  grant_gold, level_up, summon, toggle_music".to_string(),
            ]
            .join("\n")
        );

        let first = parsed(deployment_of(None, None, deploy_of(NEW, "deploying", None)));
        assert_eq!(
            unstyled(&detail("qa", Some(&first), None, 120).join("\n")),
            format!(
                "Channel qa\n  Latest     01234567 deploying, started {when}\n  Serving    \
                 nothing serving yet"
            )
        );
        let main = parsed(deployment_of(
            Some(SERVING),
            None,
            deploy_of(SERVING, "ready", None),
        ));
        assert_eq!(
            unstyled(&detail("qa", None, main.serving.as_ref(), 120).join("\n")),
            "Channel qa\n  Serving    runs main's"
        );
        assert_eq!(
            unstyled(&detail("main", None, None, 120).join("\n")),
            "Channel main\n  Serving    never deployed"
        );

        let many: Vec<String> = (1..=12).map(|n| format!("function_{n}")).collect();
        let wrapped = names(&many, 50);
        assert!(wrapped.lines().count() > 1, "{wrapped}");
        assert!(
            wrapped
                .lines()
                .all(|line| line.trim_end().ends_with(',') || line.ends_with("function_12"))
        );
        assert!(
            wrapped
                .lines()
                .all(|line| console::measure_text_width(line) <= 50)
        );
        assert_eq!(names(&[], 50), "none");
    }

    #[tokio::test]
    async fn status_without_a_channel_shows_a_row_for_each_channel() {
        let server = MockServer::start().await;
        let listed = ["main", "dev", "qa", "beta"]
            .map(|name| json!({ "name": name, "create_time": "2026-11-01T10:00:00Z" }));
        Mock::given(method("GET"))
            .and(path("/v1/iam/apps/app_a/channels"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": listed })))
            .mount(&server)
            .await;
        reads(&server, "main", vec![serving(SERVING)]).await;
        let failed = deploy_of(NEW, "failed", Some("Missing ScoreTable"));
        reads(
            &server,
            "dev",
            vec![deployment(Some(SERVING), None, failed)],
        )
        .await;
        reads(&server, "qa", vec![not_found()]).await;
        let first = deploy_of(NEW, "deploying", None);
        reads(&server, "beta", vec![deployment(None, None, first.clone())]).await;

        let channels = channels(&target(&server).await).await.unwrap();
        let when = when();
        let deployed = pad(&when, "DEPLOYED".len().max(when.len()));
        let blank = " ".repeat(deployed.len());
        assert_eq!(
            unstyled(&overview_lines(&channels).join("\n")),
            [
                format!(
                    "CHANNEL  FUNCTIONS    {}  INSTANCES  LATEST",
                    pad("DEPLOYED", deployed.len())
                ),
                format!("main     3f9a1c0b     {deployed}  1 of 3"),
                format!("dev      3f9a1c0b     {deployed}  1 of 3     ✗ 01234567 failed {when}"),
                "qa       runs main's".to_string(),
                format!(
                    "beta     runs main's  {blank}             … 01234567 deploying, started {when}"
                ),
            ]
            .join("\n")
        );

        let without_main = [
            ("main".to_string(), None),
            (
                "beta".to_string(),
                Some(parsed(deployment_of(None, None, first))),
            ),
        ];
        let lines: Vec<String> = overview_lines(&without_main)
            .iter()
            .map(|line| unstyled(line))
            .collect();
        assert!(lines[1].starts_with("main     never deployed"), "{lines:?}");
        assert!(
            lines[2].starts_with("beta     nothing serving yet"),
            "{lines:?}"
        );
    }

    #[test]
    fn commands_on_one_channel_name_it() {
        for command in ["deploy", "dev", "logs", "rollback", "delete"] {
            let err = crate::Cli::try_parse_from(["toaba", "functions", command])
                .err()
                .unwrap();
            assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
            let named = ["toaba", "functions", command, "--channel", "dev"];
            assert!(crate::Cli::try_parse_from(named).is_ok());
        }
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
                ("functions.json", MANIFEST),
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
        assert_eq!(manifest, MANIFEST);
    }

    #[tokio::test]
    async fn functions_already_serving_are_not_deployed_again() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(started(NEW))
            .expect(0)
            .mount(&server)
            .await;
        let dir = config::use_test_dir();
        let zip = zipped(dir.path(), &[("functions.json", MANIFEST)]);
        let sha256 = mirror::sha256_hex(Sha256::new_with_prefix(std::fs::read(&zip).unwrap()));
        reads(&server, "beta", vec![serving(&sha256)]).await;

        deploy(&target(&server).await, &zip, "beta", &YES, Output::Json)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn bundles_without_their_list_of_functions_are_refused_before_uploading() {
        let server = MockServer::start().await;
        let dir = config::use_test_dir();
        let zip = zipped(dir.path(), &[("Game.dll", "dll")]);
        put(dir.path(), &[("broken.zip", "PK")]);
        let target = target(&server).await;

        let err = deploy(&target, &zip, "main", &YES, Output::Text)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("has no functions.json"),
            "{err:#}"
        );
        let err = deploy(
            &target,
            &dir.path().join("broken.zip"),
            "main",
            &YES,
            Output::Text,
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("isn't a zip file"), "{err:#}");
        assert!(server.received_requests().await.unwrap().is_empty());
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
    async fn a_failed_deploy_fails_with_its_reason_then_what_still_serves() {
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
        let zip = zipped(dir.path(), &[("functions.json", MANIFEST)]);

        let err = deploy(&target(&server).await, &zip, "main", &YES, Output::Text)
            .await
            .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "functions 01234567 failed to start:\n    Unhandled exception.\n    Missing \
             ScoreTable\nChannel main still serves functions 3f9a1c0b"
        );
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
        put(dir.path(), &[("functions.json", MANIFEST)]);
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
            "channel beta has no functions deployed: deploy with `toaba functions deploy --channel \
             beta`"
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
