//! `toaba functions invoke`: one invocation of a function as a player, with its answer and log
//! lines.

use std::io::{Read, Write};

use anyhow::{Context as _, anyhow};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;

use super::InvokeArgs;
use super::logs::{Event, line, note, quiet};
use crate::api::{self, Call, Log};
use crate::output::{self, Output, Reported, Stdio, Unsettled, clock, plain, printable};
use crate::progress;
use crate::target::Target;

#[derive(Serialize)]
struct Invoked<'a> {
    channel: &'a str,
    function: &'a str,
    player_id: &'a str,
    #[serde(flatten)]
    answer: &'a api::FunctionInvocation,
}

struct Text {
    lines: Vec<String>,
    changed: Option<String>,
}

pub fn request(args: &InvokeArgs, stdin: Option<impl Read>) -> anyhow::Result<api::InvokeFunction> {
    Ok(api::InvokeFunction {
        player_id: args.player.clone(),
        function: args
            .function
            .strip_prefix('/')
            .unwrap_or(&args.function)
            .to_string(),
        data: args
            .data
            .as_deref()
            .map(|data| read(data, stdin))
            .transpose()?,
        idempotency_key: args
            .idempotency_key
            .clone()
            .unwrap_or_else(|| api::idempotency_key(&args.function)),
    })
}

fn read(data: &str, stdin: Option<impl Read>) -> anyhow::Result<Value> {
    let (text, source) = if data == "-" {
        let stdin = stdin.context(
            "--data - reads the JSON from stdin: pipe the JSON to stdin, or pass it inline or as \
             @file",
        )?;
        (
            std::io::read_to_string(stdin).context("couldn't read the data from stdin")?,
            "stdin",
        )
    } else if let Some(path) = data.strip_prefix('@') {
        (
            std::fs::read_to_string(path)
                .with_context(|| format!("couldn't read the data file {path}"))?,
            path,
        )
    } else {
        (data.to_string(), "--data")
    };
    serde_json::from_str(&text).with_context(|| format!("the data in {source} isn't valid JSON"))
}

pub async fn run(
    target: &Target,
    channel: &str,
    request: &api::InvokeFunction,
    output: Output,
    out: impl Write,
    terminal: bool,
) -> anyhow::Result<()> {
    let invocation = progress::during(
        "Invoking the function…",
        target
            .client
            .invoke_function(&target.app_id, channel, request),
    );
    let Some(answer) = output::until_ctrl_c(invocation).await else {
        progress::clear();
        output::fail(
            &unsettled("the invocation may have run", request).into(),
            output,
        );
        output::exit_interrupted();
    };
    let answer = answer.map_err(|err| explain(err, channel, request))?;
    if answer.still_running() {
        return Err(unsettled("the invocation is still running", request).into());
    }
    let shown = match output {
        Output::Json => json(
            &Invoked {
                channel,
                function: &request.function,
                player_id: &request.player_id,
                answer: &answer,
            },
            out,
        ),
        Output::Text => show(
            &text(&answer, &request.function, &Utc::now()),
            &body(&answer.body, terminal),
            out,
        ),
    };
    quiet(shown)?;
    if (200..300).contains(&answer.status) {
        Ok(())
    } else {
        Err(Reported.into())
    }
}

fn unsettled(state: &str, request: &api::InvokeFunction) -> Unsettled {
    Unsettled {
        message: format!(
            "{state}: run the command again with --idempotency-key {} to get its answer",
            request.idempotency_key
        ),
        idempotency_key: request.idempotency_key.clone(),
    }
}

fn explain(err: anyhow::Error, channel: &str, request: &api::InvokeFunction) -> anyhow::Error {
    if api::may_have_run(&err) {
        return err.context(unsettled("the invocation may have run", request));
    }
    let Some(answer) = err.downcast_ref::<api::Error>() else {
        return err;
    };
    let player = &request.player_id;
    let other = answer.extra.get("channel").and_then(Value::as_str);
    match (answer.code.as_deref(), other) {
        (Some("player_on_another_channel"), Some(other)) => {
            let other = plain(other);
            anyhow!(
                "player {player} is on channel {other}: invoke with --channel {other}, or move \
                 the player to channel {channel} on the dashboard's Players page"
            )
        }
        (Some("player_not_found"), _) => anyhow!(
            "the app has no player {player}: the dashboard's Players page lists your players' ids"
        ),
        (Some("functions_not_deployed"), _) if channel == "main" => {
            anyhow!(super::no_functions_deployed(channel))
        }
        (Some("functions_not_deployed"), _) => anyhow!(
            "neither channel {channel} nor main has functions deployed: deploy with `toaba \
             functions deploy --channel {channel}`"
        ),
        (Some("forbidden"), _) => anyhow!(
            "your login needs permission to invoke functions and to read players; `toaba login` \
             picks up permissions granted since you logged in"
        ),
        _ => super::missing_channel(err, channel),
    }
}

fn text(answer: &api::FunctionInvocation, function: &str, now: &DateTime<Utc>) -> Text {
    let function = plain(function);
    let invocation = Event::Call(Call {
        time: *now,
        request_id: answer.request_id.clone(),
        function: Some(function.clone()),
        status: answer.status,
        duration_ms: answer.duration_ms,
        error: answer.error.clone(),
        manual: false,
    });
    let logs = match &answer.logs {
        Some(logs) => logs
            .iter()
            .map(|log| {
                let log = Event::Log(Log {
                    time: log.time,
                    level: log.level.clone(),
                    message: log.message.clone(),
                    function: Some(function.clone()),
                    request_id: Some(answer.request_id.clone()),
                });
                line(&log, Stdio::Stderr, clock)
            })
            .collect(),
        None => vec![note(
            now,
            "the invocation's log lines could not be collected",
            Stdio::Stderr,
        )],
    };
    Text {
        lines: [vec![line(&invocation, Stdio::Stderr, clock)], logs].concat(),
        changed: answer.state_changed.as_ref().map(|lists| {
            let changed = format!("changed: {}", plain(&lists.join(", ")));
            note(now, &changed, Stdio::Stderr)
        }),
    }
}

fn body(body: &str, terminal: bool) -> String {
    if !terminal {
        return body.to_string();
    }
    let shown = printable(body);
    if shown.is_empty() || shown.ends_with('\n') {
        shown
    } else {
        shown + "\n"
    }
}

fn json(invoked: &Invoked, mut out: impl Write) -> anyhow::Result<()> {
    writeln!(out, "{}", serde_json::to_string_pretty(invoked)?)?;
    Ok(())
}

fn show(text: &Text, body: &str, mut out: impl Write) -> anyhow::Result<()> {
    for line in &text.lines {
        eprintln!("{line}");
    }
    out.write_all(body.as_bytes())?;
    out.flush()?;
    if let Some(changed) = &text.changed {
        eprintln!("{changed}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use clap::Parser as _;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::output::clock;
    use crate::testing::{put, target, unstyled};

    const PLAYER: &str = "player_01jfc3x8kq2w7v9m4t6r5yzh0a";

    fn args(function: &str, extra: &[&str]) -> InvokeArgs {
        let base = [
            "toaba",
            "functions",
            "invoke",
            function,
            "--player",
            PLAYER,
            "--channel",
            "dev",
        ];
        let parsed = crate::Cli::try_parse_from([&base[..], extra].concat()).unwrap();
        let crate::Command::Functions {
            command: super::super::Command::Invoke(args),
        } = parsed.command
        else {
            panic!("not an invoke")
        };
        args
    }

    fn new_request() -> api::InvokeFunction {
        request(&args("level_up", &[]), None::<&[u8]>).unwrap()
    }

    fn data(extra: &[&str], stdin: Option<&[u8]>) -> anyhow::Result<Option<Value>> {
        request(&args("level_up", extra), stdin).map(|request| request.data)
    }

    fn invocations(channel: &str) -> String {
        format!("/v1/functions/apps/app_a/channels/{channel}/invocations")
    }

    fn invocation() -> Value {
        json!({
            "request_id": "r1", "status": 200, "error": null, "duration_ms": 38.2,
            "content_type": "application/json", "body": "{\"level\":4,\"gold\":120}",
            "state_changed": ["collectibles", "counters"], "idempotency_key": "k1",
            "logs": [{ "time": "2026-12-14T12:04:52.101Z", "level": "information",
                       "message": "pulled unit_017" }],
        })
    }

    fn failed() -> Value {
        let mut failed = invocation();
        failed["status"] = json!(409);
        failed["error"] = json!("not_enough_gold");
        failed["content_type"] = json!("text/plain");
        failed["body"] = json!("not enough gold");
        failed["state_changed"] = Value::Null;
        failed["logs"] = Value::Null;
        failed
    }

    fn answer(invocation: Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({ "data": invocation }))
    }

    fn refusal(status: u16, code: &str) -> ResponseTemplate {
        ResponseTemplate::new(status).set_body_json(json!({ "error": code }))
    }

    async fn answers(server: &MockServer, channel: &str, answers: Vec<ResponseTemplate>) {
        let last = answers.len() - 1;
        for (n, answer) in answers.into_iter().enumerate() {
            let mock = Mock::given(method("POST"))
                .and(path(invocations(channel)))
                .respond_with(answer);
            let mock = if n == last {
                mock
            } else {
                mock.up_to_n_times(1)
            };
            mock.mount(server).await;
        }
    }

    async fn keys(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|request| request.body_json::<Value>().unwrap()["idempotency_key"].to_string())
            .collect()
    }

    async fn invoked(
        target: &Target,
        channel: &str,
        request: &api::InvokeFunction,
        output: Output,
    ) -> (anyhow::Result<()>, String) {
        let mut out = Vec::new();
        let result = run(target, channel, request, output, &mut out, false).await;
        (result, String::from_utf8(out).unwrap())
    }

    #[test]
    fn each_run_has_a_new_key_unless_one_is_given() {
        let (first, second) = (new_request(), new_request());
        assert!(!first.idempotency_key.is_empty());
        assert_ne!(first.idempotency_key, second.idempotency_key);
        let given = request(
            &args("level_up", &["--idempotency-key", "retry-7"]),
            None::<&[u8]>,
        )
        .unwrap();
        assert_eq!(given.idempotency_key, "retry-7");
    }

    #[test]
    fn data_comes_inline_from_a_file_or_from_piped_stdin_and_must_be_json() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), &[("data.json", "[1, 2]\n")]);
        let file = format!("@{}", dir.path().join("data.json").display());

        assert_eq!(data(&[], None).unwrap(), None);
        assert_eq!(
            data(&["--data", r#"{"unit":"unit_017"}"#], None).unwrap(),
            Some(json!({ "unit": "unit_017" }))
        );
        assert_eq!(data(&["--data", &file], None).unwrap(), Some(json!([1, 2])));
        assert_eq!(
            data(&["--data", "-"], Some(br#""gold""#)).unwrap(),
            Some(json!("gold"))
        );
        let message = |extra: &[&str], stdin| format!("{:#}", data(extra, stdin).unwrap_err());
        assert!(
            message(&["--data", "{unit"], None)
                .starts_with("the data in --data isn't valid JSON: ")
        );
        assert!(
            message(&["--data", "-"], Some(b""))
                .starts_with("the data in stdin isn't valid JSON: ")
        );
        assert_eq!(
            message(&["--data", "-"], None),
            "--data - reads the JSON from stdin: pipe the JSON to stdin, or pass it inline or as \
             @file"
        );
        assert!(
            message(&["--data", "@missing.json"], None)
                .starts_with("couldn't read the data file missing.json: ")
        );
    }

    #[tokio::test]
    async fn an_invocation_sends_the_player_the_function_its_data_and_its_key() {
        let server = MockServer::start().await;
        answers(&server, "dev", vec![answer(invocation())]).await;
        let target = target(&server).await;
        let with_data = request(
            &args("level_up", &["--data", r#"{"unit":"unit_017"}"#]),
            None::<&[u8]>,
        )
        .unwrap();
        let without = request(
            &args("/shop/42", &["--idempotency-key", "k1"]),
            None::<&[u8]>,
        )
        .unwrap();

        invoked(&target, "dev", &with_data, Output::Json)
            .await
            .0
            .unwrap();
        invoked(&target, "dev", &without, Output::Text)
            .await
            .0
            .unwrap();

        let sent: Vec<Value> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|request| request.body_json().unwrap())
            .collect();
        assert_eq!(
            sent,
            [
                json!({
                    "player_id": PLAYER, "function": "level_up", "data": { "unit": "unit_017" },
                    "idempotency_key": with_data.idempotency_key,
                }),
                json!({ "player_id": PLAYER, "function": "shop/42", "idempotency_key": "k1" }),
            ]
        );
    }

    #[tokio::test]
    async fn gateway_errors_and_a_running_first_invocation_are_sent_again_with_the_same_key() {
        let server = MockServer::start().await;
        let mut running = invocation();
        running["status"] = json!(409);
        running["error"] = json!("idempotency_key_in_use");
        answers(
            &server,
            "dev",
            vec![
                refusal(502, "bad_gateway"),
                refusal(503, "service_unavailable"),
                answer(running.clone()),
                refusal(504, "gateway_timeout"),
                answer(running),
                answer(invocation()),
            ],
        )
        .await;
        let target = target(&server).await;
        let request = new_request();

        let (result, out) = invoked(&target, "dev", &request, Output::Text).await;
        result.unwrap();
        assert_eq!(out, r#"{"level":4,"gold":120}"#);
        assert_eq!(
            keys(&server).await,
            vec![json!(request.idempotency_key).to_string(); 6]
        );
    }

    #[tokio::test]
    async fn an_invocation_left_unsettled_says_how_to_get_its_answer() {
        let server = MockServer::start().await;
        let mut running = invocation();
        running["error"] = json!("idempotency_key_in_use");
        let late = answer(invocation()).set_delay(Duration::from_secs(3));
        let table = [
            ("qa", refusal(503, "service_unavailable"), 3),
            ("beta", refusal(500, "internal"), 1),
            ("dev", late, 1),
            ("main", answer(running), 1 + 26),
        ];
        for (channel, answer, tries) in table {
            Mock::given(method("POST"))
                .and(path(invocations(channel)))
                .respond_with(answer)
                .expect(tries)
                .mount(&server)
                .await;
        }
        let target = target(&server).await;
        let request = new_request();
        let unsettled = |channel| {
            let (target, request) = (&target, &request);
            async move {
                let (result, out) = invoked(target, channel, request, Output::Json).await;
                assert_eq!(out, "");
                let err = result.unwrap_err();
                assert_eq!(
                    output::error_object(&err)["idempotency_key"],
                    json!(request.idempotency_key)
                );
                format!("{err:#}")
            }
        };
        let rerun = format!(
            "run the command again with --idempotency-key {} to get its answer",
            request.idempotency_key
        );

        assert_eq!(
            unsettled("qa").await,
            format!(
                "the invocation may have run: {rerun}: the API answered 503 Service Unavailable: \
                 service_unavailable"
            )
        );
        assert!(unsettled("beta").await.starts_with(&format!(
            "the invocation may have run: {rerun}: the API answered 500"
        )));
        assert!(unsettled("dev").await.starts_with(&format!(
            "the invocation may have run: {rerun}: the Toaba API at "
        )));
        assert_eq!(
            unsettled("main").await,
            format!("the invocation is still running: {rerun}")
        );
    }

    #[tokio::test]
    async fn an_invocation_that_never_left_is_an_ordinary_error() {
        let url = "http://toaba.invalid";
        let target = Target {
            client: api::Client::new(url, "toaba_pat_test", "refused").unwrap(),
            app_id: "app_a".into(),
            app_name: "Space Shooter".into(),
        };

        let (result, _) = invoked(&target, "dev", &new_request(), Output::Json).await;
        let err = result.unwrap_err();
        assert_eq!(
            format!("{err}"),
            format!("couldn't reach the Toaba API at {url}")
        );
        assert_eq!(output::error_object(&err).get("idempotency_key"), None);
    }

    #[test]
    fn text_shows_the_invocation_its_lines_and_what_changed() {
        let now: DateTime<Utc> = "2026-12-14T12:04:52.140Z".parse().unwrap();
        let at = clock(&now);
        let shown = |invocation: Value| {
            let answer: api::FunctionInvocation = serde_json::from_value(invocation).unwrap();
            let text = text(&answer, "level_up", &now);
            (
                text.lines
                    .iter()
                    .map(|line| unstyled(line))
                    .collect::<Vec<_>>(),
                text.changed.map(|changed| unstyled(&changed)),
            )
        };

        assert_eq!(
            shown(invocation()),
            (
                vec![
                    format!("{at}  level_up           200   38 ms"),
                    format!("{at}  level_up           ›     pulled unit_017"),
                ],
                Some(format!("{at}  changed: collectibles, counters")),
            )
        );
        assert_eq!(
            shown(failed()),
            (
                vec![
                    format!("{at}  level_up           409   38 ms   not_enough_gold"),
                    format!("{at}  the invocation's log lines could not be collected"),
                ],
                None,
            )
        );
    }

    #[test]
    fn the_body_goes_out_as_received_and_reads_safely_on_a_terminal() {
        let exact = "{\"id\":123456789012345678901234567890,\"a\":1,\"a\":2}";
        assert_eq!(body(exact, false), exact);
        assert_eq!(body(exact, true), format!("{exact}\n"));
        assert_eq!(body("a\u{1b}[2J\tb\r\n", false), "a\u{1b}[2J\tb\r\n");
        assert_eq!(body("a\u{1b}[2J\tb\r\n", true), "a\u{fffd}[2J\tb\u{fffd}\n");
        assert_eq!(body("", true), "");
    }

    #[tokio::test]
    async fn json_is_one_object_with_the_body_as_received() {
        let server = MockServer::start().await;
        let mut big = invocation();
        big["body"] = json!("{\"id\":123456789012345678901234567890,\"a\":1,\"a\":2}");
        answers(&server, "dev", vec![answer(big)]).await;
        let target = target(&server).await;

        let (result, out) = invoked(&target, "dev", &new_request(), Output::Json).await;
        result.unwrap();
        let printed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            printed,
            json!({
                "channel": "dev", "function": "level_up", "player_id": PLAYER,
                "request_id": "r1", "status": 200, "error": null, "duration_ms": 38.2,
                "content_type": "application/json",
                "body": "{\"id\":123456789012345678901234567890,\"a\":1,\"a\":2}",
                "state_changed": ["collectibles", "counters"], "idempotency_key": "k1",
                "logs": [{ "time": "2026-12-14T12:04:52.101Z", "level": "information",
                           "message": "pulled unit_017" }],
            })
        );
    }

    #[tokio::test]
    async fn a_function_answering_outside_2xx_exits_with_1_after_its_output() {
        let server = MockServer::start().await;
        answers(&server, "dev", vec![answer(failed())]).await;
        let target = target(&server).await;
        let request = new_request();

        let (result, out) = invoked(&target, "dev", &request, Output::Text).await;
        assert!(result.unwrap_err().is::<Reported>());
        assert_eq!(out, "not enough gold");
        let (result, out) = invoked(&target, "dev", &request, Output::Json).await;
        assert!(result.unwrap_err().is::<Reported>());
        let printed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            (&printed["status"], &printed["error"], &printed["logs"]),
            (&json!(409), &json!("not_enough_gold"), &Value::Null)
        );
    }

    #[tokio::test]
    async fn refusals_say_what_to_do_and_are_not_sent_again() {
        let server = MockServer::start().await;
        let elsewhere = ResponseTemplate::new(409).set_body_json(
            json!({ "error": "player_on_another_channel", "message": "x", "channel": "beta" }),
        );
        let table = [
            (
                "qa",
                elsewhere,
                format!(
                    "player {PLAYER} is on channel beta: invoke with --channel beta, or move the \
                     player to channel qa on the dashboard's Players page"
                ),
            ),
            (
                "dev",
                refusal(404, "player_not_found"),
                format!(
                    "the app has no player {PLAYER}: the dashboard's Players page lists your \
                     players' ids"
                ),
            ),
            (
                "beta",
                refusal(409, "functions_not_deployed"),
                "neither channel beta nor main has functions deployed: deploy with `toaba \
                 functions deploy --channel beta`"
                    .to_string(),
            ),
            (
                "main",
                refusal(409, "functions_not_deployed"),
                "channel main has no functions deployed: deploy with `toaba functions deploy \
                 --channel main`"
                    .to_string(),
            ),
            (
                "staging",
                refusal(403, "forbidden"),
                "your login needs permission to invoke functions and to read players; `toaba \
                 login` picks up permissions granted since you logged in"
                    .to_string(),
            ),
            (
                "gone",
                refusal(404, "not_found"),
                "channel gone does not exist: create it on the dashboard's Channels page"
                    .to_string(),
            ),
        ];
        let target = target(&server).await;
        let request = new_request();
        for (channel, refusal, said) in table {
            Mock::given(method("POST"))
                .and(path(invocations(channel)))
                .respond_with(refusal)
                .expect(1)
                .mount(&server)
                .await;
            let (result, _) = invoked(&target, channel, &request, Output::Text).await;
            assert_eq!(format!("{:#}", result.unwrap_err()), said);
        }
    }
}
