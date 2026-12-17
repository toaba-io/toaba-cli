//! `toaba functions logs`: a channel's invocations, and the lines its functions log, as they
//! happen or from its stored history.

use std::future::{Future, ready};
use std::io::{ErrorKind, Write as _};
use std::time::Duration;

use anyhow::{Context as _, anyhow};
use backon::{ExponentialBuilder, Retryable as _};
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use console::Style;
use eventsource_stream::{EventStreamError, Eventsource as _};
use futures_util::stream::{self, BoxStream, Stream, StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};

use crate::api::{self, Call, Log};
use crate::output::{Output, Stdio, clock, lines, moment, pad};
use crate::target::Target;
use crate::{progress, theme};

/// A ping arrives every 15 seconds, so a stream that has sent nothing by then is gone.
const CONNECT: Duration = Duration::from_secs(20);

const HISTORY: Duration = Duration::from_secs(60);

const IDLE: Duration = Duration::from_secs(60);

const BACKOFF: Duration = Duration::from_millis(if cfg!(test) { 0 } else { 1000 });

pub const TIME: usize = 10;

const NAME: usize = 16;

const MESSAGE: usize = 2 + NAME + 3 + 3 + 3;

type Stamp = fn(&DateTime<Utc>) -> String;

#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "lowercase")]
pub enum Event {
    Call(Call),
    Log(Log),
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "lowercase")]
enum Stored {
    Truncated(Truncated),
    #[serde(untagged)]
    Event(Event),
}

#[derive(Debug, PartialEq, Deserialize, Serialize)]
pub struct Truncated {
    pub limit: u64,
    pub until: DateTime<Utc>,
}

#[derive(Debug, PartialEq)]
pub enum Feed {
    Listening,
    Lost,
    Back,
    Idle,
    Event(Event),
}

type Events =
    BoxStream<'static, Result<eventsource_stream::Event, EventStreamError<reqwest::Error>>>;

enum Link {
    Start,
    Open(Events),
    Reopen,
    Retry,
    Closed,
}

pub async fn run(target: &Target, channel: &str, output: Output) -> anyhow::Result<()> {
    let streamed = super::serving_channel(target, channel).await?;
    let listening = if streamed == channel {
        format!("listening on channel {channel}, Ctrl+C to stop")
    } else {
        format!(
            "channel {channel} runs main's functions: listening on channel main, Ctrl+C to stop"
        )
    };
    let idle = idle(channel, streamed);
    let shown = hinted(feed(&target.client, &target.app_id, streamed))
        .try_for_each(|feed| ready(show(feed, streamed, &listening, &idle, output)))
        .await;
    quiet(shown)
}

pub async fn history(
    target: &Target,
    channel: &str,
    since: DateTime<Utc>,
    until: Option<DateTime<Utc>>,
    output: Output,
) -> anyhow::Result<()> {
    let streamed = super::serving_channel(target, channel).await?;
    if streamed != channel {
        progress::note(&format!(
            "channel {channel} runs main's functions: showing channel main's invocations"
        ));
    }
    let shown = stored(
        &target.client,
        &target.app_id,
        streamed,
        &since,
        until.as_ref(),
    )
    .await?
    .try_fold((0, None), |(invocations, cut), stored| {
        let invocations = invocations + usize::from(matches!(stored, Stored::Event(_)));
        ready(keep(stored, output).map(|held| (invocations, held.or(cut))))
    })
    .await
    .map(|(invocations, cut)| {
        if invocations == 0 {
            progress::note(&format!(
                "no invocations on channel {streamed} in that time"
            ));
        }
        if let Some(cut) = cut {
            progress::note(&truncation(&cut, &since));
        }
    });
    quiet(shown)
}

pub fn when(text: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(text)
        .map(|time| time.to_utc())
        .ok()
        .or_else(|| {
            humantime::parse_duration(text)
                .ok()
                .and_then(|span| TimeDelta::from_std(span).ok())
                .and_then(|span| Utc::now().checked_sub_signed(span))
        })
        .ok_or_else(|| "a duration such as 2h, or a time such as 2026-12-15T16:43:41Z".into())
}

async fn stored(
    client: &api::Client,
    app_id: &str,
    channel: &str,
    since: &DateTime<Utc>,
    until: Option<&DateTime<Utc>>,
) -> anyhow::Result<impl Stream<Item = anyhow::Result<Stored>> + use<>> {
    let response = tokio::time::timeout(
        HISTORY,
        client.functions_history(app_id, channel, since, until),
    )
    .await
    .unwrap_or_else(|_| {
        Err(anyhow!(
            "the channel's stored invocations didn't arrive within {} seconds",
            HISTORY.as_secs()
        ))
    })
    .map_err(|err| unread(err, channel))?;
    Ok(response
        .bytes_stream()
        .eventsource()
        .map_err(|err| {
            anyhow::Error::new(err).context("the channel's invocations stopped arriving")
        })
        .try_filter_map(|message| {
            ready(Ok(match message.event.as_str() {
                "truncated" => serde_json::from_str(&message.data)
                    .ok()
                    .map(Stored::Truncated),
                _ => decode(&message).map(Stored::Event),
            }))
        }))
}

fn keep(stored: Stored, output: Output) -> anyhow::Result<Option<Truncated>> {
    match (stored, output) {
        (Stored::Truncated(cut), Output::Text) => Ok(Some(cut)),
        (Stored::Event(event), output) => print(&event, output, moment).map(|()| None),
        (stored, Output::Json) => json(&stored).map(|()| None),
    }
}

fn truncation(cut: &Truncated, since: &DateTime<Utc>) -> String {
    format!(
        "only the newest {} invocations are shown: run again with --since {} --until {} to see the \
         ones before",
        cut.limit,
        since.to_rfc3339_opts(SecondsFormat::AutoSi, true),
        cut.until.to_rfc3339_opts(SecondsFormat::AutoSi, true)
    )
}

fn unread(err: anyhow::Error, channel: &str) -> anyhow::Error {
    if api::answered(&err, "service_unavailable") {
        anyhow!("Toaba can't read the channel's stored invocations right now, try again shortly")
    } else {
        explain(err, channel)
    }
}

/// A closed stdout, such as `| head -1` once it has its line, ends the command as done.
pub fn quiet(result: anyhow::Result<()>) -> anyhow::Result<()> {
    match result {
        Err(err)
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|err| err.kind() == ErrorKind::BrokenPipe) =>
        {
            Ok(())
        }
        result => result,
    }
}

pub fn idle(channel: &str, streamed: &str) -> String {
    let channels = if channel == streamed {
        channel.to_string()
    } else {
        format!("{channel} or {streamed}")
    };
    format!(
        "no invocations yet · invocations show here when a player on channel {channels} invokes a \
         function; set a player's channel in the dashboard"
    )
}

pub fn show(
    feed: Feed,
    channel: &str,
    listening: &str,
    idle: &str,
    output: Output,
) -> anyhow::Result<()> {
    let now = Utc::now();
    let tell = |text: &str| {
        progress::above(|| eprintln!("{}", note(&now, text, Stdio::Stderr)));
        Ok(())
    };
    match feed {
        Feed::Listening => tell(listening),
        Feed::Lost => tell(&format!(
            "the connection to channel {channel} dropped, reconnecting…"
        )),
        Feed::Back => tell(&format!("connected again to channel {channel}")),
        Feed::Idle => tell(idle),
        Feed::Event(event) => print(&event, output, clock),
    }
}

fn print(event: &Event, output: Output, stamp: Stamp) -> anyhow::Result<()> {
    match output {
        Output::Json => json(event),
        Output::Text => Ok(progress::above(|| out(&line(event, Stdio::Stdout, stamp)))?),
    }
}

fn json(value: &impl Serialize) -> anyhow::Result<()> {
    let json = serde_json::to_string(value)?;
    Ok(progress::above(|| out(&json))?)
}

pub fn out(line: &str) -> std::io::Result<()> {
    writeln!(std::io::stdout().lock(), "{line}")
}

pub fn feed<'a>(
    client: &'a api::Client,
    app_id: &'a str,
    channel: &'a str,
) -> impl Stream<Item = anyhow::Result<Feed>> + 'a {
    stream::unfold(Link::Start, move |link| step(client, app_id, channel, link))
        .flat_map(stream::iter)
}

pub fn hinted<'a>(
    feed: impl Stream<Item = anyhow::Result<Feed>> + 'a,
) -> impl Stream<Item = anyhow::Result<Feed>> + 'a {
    let idle = stream::once(tokio::time::sleep(IDLE)).map(|()| Ok(Feed::Idle));
    stream::select(feed, idle)
        .scan(false, |invoked, feed| {
            *invoked |= matches!(feed, Ok(Feed::Event(Event::Call(_))));
            let late = *invoked && matches!(feed, Ok(Feed::Idle));
            ready(Some((!late).then_some(feed)))
        })
        .filter_map(ready)
}

async fn step(
    client: &api::Client,
    app_id: &str,
    channel: &str,
    link: Link,
) -> Option<(Vec<anyhow::Result<Feed>>, Link)> {
    let opened =
        |events, feed: Option<Feed>| (feed.map(Ok).into_iter().collect(), Link::Open(events));
    let failed = |err| (vec![Err(explain(err, channel))], Link::Closed);
    let again = || within(reopen(client, app_id, channel));
    Some(match link {
        Link::Closed => return None,
        Link::Start => match within(open(client, app_id, channel)).await {
            Ok(events) => opened(events, Some(Feed::Listening)),
            Err(err) => failed(err),
        },
        Link::Open(mut events) => match events.next().await {
            Some(Ok(message)) => {
                let event = decode(&message).map(|event| Ok(Feed::Event(event)));
                (event.into_iter().collect(), Link::Open(events))
            }
            Some(Err(_)) => (vec![Ok(Feed::Lost)], Link::Retry),
            None => (Vec::new(), Link::Reopen),
        },
        Link::Reopen => match again().await {
            Ok(events) => opened(events, None),
            Err(err) if fatal(&err) => failed(err),
            Err(_) => (vec![Ok(Feed::Lost)], Link::Retry),
        },
        Link::Retry => match again.retry(backoff()).when(|err| !fatal(err)).await {
            Ok(events) => opened(events, Some(Feed::Back)),
            Err(err) => failed(err),
        },
    })
}

async fn open(client: &api::Client, app_id: &str, channel: &str) -> anyhow::Result<Events> {
    let response = client.functions_logs(app_id, channel).await?;
    Ok(response.bytes_stream().eventsource().boxed())
}

async fn reopen(client: &api::Client, app_id: &str, channel: &str) -> anyhow::Result<Events> {
    let mut response = client.functions_logs(app_id, channel).await?;
    let first = response
        .chunk()
        .await?
        .context("the stream closed as soon as it opened")?;
    Ok(stream::once(ready(Ok(first)))
        .chain(response.bytes_stream())
        .eventsource()
        .boxed())
}

async fn within<T>(work: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
    tokio::time::timeout(CONNECT, work)
        .await
        .unwrap_or_else(|_| {
            Err(anyhow!(
                "the stream didn't open within {} seconds",
                CONNECT.as_secs()
            ))
        })
}

fn backoff() -> ExponentialBuilder {
    ExponentialBuilder::default()
        .with_min_delay(BACKOFF)
        .with_max_delay(BACKOFF * 10)
        .without_max_times()
}

fn fatal(err: &anyhow::Error) -> bool {
    err.is::<api::Refused>()
        || err.downcast_ref::<api::Error>().is_some_and(|err| {
            err.status.is_client_error() && err.status != reqwest::StatusCode::TOO_MANY_REQUESTS
        })
}

fn explain(err: anyhow::Error, channel: &str) -> anyhow::Error {
    let busy = err
        .downcast_ref::<api::Error>()
        .is_some_and(|err| err.status == reqwest::StatusCode::TOO_MANY_REQUESTS);
    if busy {
        anyhow!("Toaba has as many log streams open as it serves for now, try again in a minute")
    } else {
        super::missing_channel(err, channel)
    }
}

fn decode(message: &eventsource_stream::Event) -> Option<Event> {
    match message.event.as_str() {
        "call" => serde_json::from_str(&message.data).ok().map(Event::Call),
        "log" => serde_json::from_str(&message.data).ok().map(Event::Log),
        _ => None,
    }
}

pub fn note(time: &DateTime<Utc>, text: &str, stream: Stdio) -> String {
    stream
        .on(theme::track())
        .apply_to(format!("{}  {text}", clock(time)))
        .to_string()
}

pub fn line(event: &Event, stream: Stdio, stamp: Stamp) -> String {
    match event {
        Event::Call(call) => {
            let error = call
                .error
                .as_deref()
                .map_or(String::new(), |error| format!("   {error}"));
            let manual = if call.manual {
                format!("   {}", stream.on(theme::track()).apply_to("manual"))
            } else {
                String::new()
            };
            format!(
                "{}{}   {:.0} ms{error}{manual}",
                lead(&stamp(&call.time), call.function.as_deref(), stream),
                status(call.status, stream),
                call.duration_ms
            )
        }
        Event::Log(log) => {
            let level = match log.level.as_str() {
                "warning" => format!("{}  ", stream.on(theme::warning()).apply_to("warning")),
                level @ ("error" | "critical") => {
                    format!("{}  ", stream.on(theme::failure()).apply_to(level))
                }
                _ => String::new(),
            };
            let mark = stream.on(theme::track()).apply_to("›").to_string();
            let at = stamp(&log.time);
            format!(
                "{}{}   {level}{}",
                lead(&at, log.function.as_deref(), stream),
                pad(&mark, 3),
                lines(log.message.trim_end(), at.len() + MESSAGE)
            )
        }
    }
}

fn lead(at: &str, function: Option<&str>, stream: Stdio) -> String {
    let name = stream
        .on(Style::new().bold())
        .apply_to(function.unwrap_or_default());
    format!(
        "{}  {}   ",
        stream.on(theme::track()).apply_to(at),
        pad(&name.to_string(), NAME)
    )
}

fn status(status: u16, stream: Stdio) -> String {
    let style = match status {
        400..=499 => theme::warning(),
        500.. => theme::failure(),
        _ => Style::new(),
    };
    stream.on(style).apply_to(status).to_string()
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;
    use serde_json::json;
    use wiremock::matchers::{header, method, path, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::testing::{target, unstyled};

    const CALL: &str = r#"{"time":"2026-12-14T12:04:52.123Z","request_id":"r1","function":"summon","status":200,"duration_ms":38.2,"error":null}"#;
    const LOG: &str = r#"{"time":"2026-12-14T12:04:52.101Z","level":"information","message":"pulled unit_017","function":"summon","request_id":"r1"}"#;

    fn time(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn call(function: Option<&str>, status: u16, error: Option<&str>) -> Event {
        Event::Call(Call {
            time: time("2026-12-14T12:05:10Z"),
            request_id: "r2".into(),
            function: function.map(Into::into),
            status,
            duration_ms: 12.4,
            error: error.map(Into::into),
            manual: false,
        })
    }

    fn log(level: &str, message: &str) -> Event {
        Event::Log(Log {
            time: time("2026-12-14T12:05:10Z"),
            level: level.into(),
            message: message.into(),
            function: Some("level_up".into()),
            request_id: Some("r2".into()),
        })
    }

    async fn events(chunks: Vec<Vec<u8>>) -> Vec<Event> {
        stream::iter(chunks.into_iter().map(Ok::<_, std::io::Error>))
            .eventsource()
            .filter_map(|message| ready(decode(&message.unwrap())))
            .collect()
            .await
    }

    #[tokio::test]
    async fn events_are_read_whole_however_the_bytes_arrive_and_take_nulls() {
        let null = r#"{"time":"2026-12-14T12:04:52Z","request_id":"r3\u001b[2J","function":null,"status":500,"duration_ms":0.4,"error":null}"#;
        let text = format!(
            ": ping\n\nevent: call\ndata: {CALL}\n\nevent: log\ndata: {}\n\n: ping\n\n\
             event: call\ndata: {null}\n\nevent: other\ndata: {{}}\n\nevent: call\ndata: no\n\n",
            LOG.replace("pulled unit_017", "pulled ユニット")
        );
        let whole = events(vec![text.clone().into_bytes()]).await;
        assert_eq!(whole.len(), 3);
        let Event::Log(log) = &whole[1] else {
            panic!("{whole:?}")
        };
        assert_eq!(log.message, "pulled ユニット");
        let Event::Call(null) = &whole[2] else {
            panic!("{whole:?}")
        };
        assert_eq!(
            (null.function.as_deref(), null.error.as_deref()),
            (None, None)
        );
        assert_eq!(null.request_id, "r3\u{fffd}[2J");
        for size in [1, 2, 3, 7, 64] {
            let chunks = text.as_bytes().chunks(size).map(<[u8]>::to_vec).collect();
            assert_eq!(events(chunks).await, whole, "{size}-byte chunks");
        }
    }

    #[test]
    fn invocations_show_their_status_duration_and_error() {
        let at = clock(&time("2026-12-14T12:05:10Z"));
        let line = |event: &Event| unstyled(&line(event, Stdio::Stdout, clock));
        assert_eq!(
            line(&call(Some("summon"), 200, None)),
            format!("{at}  summon             200   12 ms")
        );
        assert_eq!(
            line(&call(Some("level_up"), 409, Some("not_enough_gold"))),
            format!("{at}  level_up           409   12 ms   not_enough_gold")
        );
        assert_eq!(
            line(&call(None, 500, None)),
            format!("{at}                     500   12 ms")
        );
        assert_eq!(
            line(&call(Some("a_much_longer_function_name"), 200, None)),
            format!("{at}  a_much_longer_function_name   200   12 ms")
        );
        let Event::Call(mut manual) = call(Some("level_up"), 409, Some("not_enough_gold")) else {
            unreachable!()
        };
        manual.manual = true;
        assert_eq!(
            line(&Event::Call(manual)),
            format!("{at}  level_up           409   12 ms   not_enough_gold   manual")
        );
    }

    #[test]
    fn logs_carry_a_mark_a_level_from_warning_up_and_indent_their_other_lines() {
        let at = clock(&time("2026-12-14T12:05:10Z"));
        let line = |event: &Event| unstyled(&line(event, Stdio::Stdout, clock));
        assert_eq!(
            line(&log("information", "gold below cost")),
            format!("{at}  level_up           ›     gold below cost")
        );
        assert_eq!(
            line(&log("warning", "gold below cost")),
            format!("{at}  level_up           ›     warning  gold below cost")
        );
        let indent = " ".repeat(35);
        assert_eq!(
            line(&log(
                "critical",
                "Unhandled exception.\n   at Units.LevelUp()\n\u{1b}[2J\n"
            )),
            format!(
                "{at}  level_up           ›     critical  Unhandled exception.\n{indent}   at \
                 Units.LevelUp()\n{indent}\u{fffd}[2J"
            )
        );
    }

    #[test]
    fn history_lines_carry_the_date_and_keep_their_columns() {
        let at = moment(&time("2026-12-14T12:05:10Z"));
        assert_eq!(at.len(), "2026-12-14 12:05:10".len());
        let line = |event: &Event| unstyled(&line(event, Stdio::Stdout, moment));
        assert_eq!(
            line(&call(Some("summon"), 200, None)),
            format!("{at}  summon             200   12 ms")
        );
        let indent = " ".repeat(46);
        assert_eq!(
            line(&log("warning", "gold below cost\nretrying")),
            format!("{at}  level_up           ›     warning  gold below cost\n{indent}retrying")
        );
    }

    #[test]
    fn json_output_is_the_event_with_its_kind() {
        let event = Event::Log(serde_json::from_str(LOG).unwrap());
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            json!({
                "event": "log", "time": "2026-12-14T12:04:52.101Z", "level": "information",
                "message": "pulled unit_017", "function": "summon", "request_id": "r1",
            })
        );
        assert_eq!(
            serde_json::to_value(call(None, 200, None)).unwrap()["event"],
            "call"
        );
        let manual = CALL.replace(r#""error":null"#, r#""error":null,"manual":true"#);
        for (data, manual) in [(CALL, false), (manual.as_str(), true)] {
            let event = Event::Call(serde_json::from_str(data).unwrap());
            assert_eq!(
                serde_json::to_value(&event).unwrap(),
                json!({
                    "event": "call", "time": "2026-12-14T12:04:52.123Z", "request_id": "r1",
                    "function": "summon", "status": 200, "duration_ms": 38.2, "error": null,
                    "manual": manual,
                })
            );
        }
    }

    #[test]
    fn a_closed_stdout_ends_quietly() {
        let closed = std::io::Error::from(ErrorKind::BrokenPipe);
        assert!(quiet(Err(closed.into())).is_ok());
        assert!(quiet(Err(anyhow!("other"))).is_err());
    }

    async fn hints(fed: Vec<Feed>, within: Duration) -> Vec<Feed> {
        let fed = stream::iter(fed.into_iter().map(Ok)).chain(stream::pending());
        hinted(fed)
            .take_until(tokio::time::sleep(within))
            .map(Result::unwrap)
            .collect()
            .await
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_without_invocations_gives_one_hint_after_a_minute() {
        let logged = || Feed::Event(log("information", "ready"));
        let fed = || vec![Feed::Listening, logged()];
        let early = IDLE - Duration::from_secs(1);
        assert_eq!(hints(fed(), early).await, [Feed::Listening, logged()]);
        assert_eq!(
            hints(fed(), IDLE * 10).await,
            [Feed::Listening, logged(), Feed::Idle]
        );
        assert_eq!(
            idle("dev", "dev"),
            "no invocations yet · invocations show here when a player on channel dev invokes a \
             function; set a player's channel in the dashboard"
        );
        assert_eq!(
            idle("qa", "main"),
            "no invocations yet · invocations show here when a player on channel qa or main \
             invokes a function; set a player's channel in the dashboard"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_with_an_invocation_gives_no_hint() {
        let invoked = || Feed::Event(call(Some("summon"), 200, None));
        assert_eq!(
            hints(vec![Feed::Listening, invoked()], IDLE * 10).await,
            [Feed::Listening, invoked()]
        );
    }

    fn logs_path(channel: &str) -> String {
        format!("/v1/functions/apps/app_a/channels/{channel}/logs")
    }

    fn stream_of(body: &str) -> ResponseTemplate {
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(body)
    }

    #[tokio::test]
    async fn an_ended_stream_reopens_quietly_and_a_lost_one_says_when_it_is_back() {
        let server = MockServer::start().await;
        let answers = [
            stream_of(&format!("event: call\ndata: {CALL}\n\n")),
            stream_of(&format!(": ping\n\nevent: log\ndata: {LOG}\n\n")),
            ResponseTemplate::new(503).set_body_json(json!({ "error": "unavailable" })),
            stream_of(""),
            ResponseTemplate::new(429).set_body_json(json!({ "error": "too_many_streams" })),
            stream_of(&format!("event: call\ndata: {CALL}\n\n")),
        ];
        for answer in answers {
            Mock::given(method("GET"))
                .and(path(logs_path("beta")))
                .and(header("accept", "text/event-stream"))
                .and(query_param_is_missing("since"))
                .respond_with(answer)
                .up_to_n_times(1)
                .mount(&server)
                .await;
        }
        let target = target(&server).await;

        let fed: Vec<String> = feed(&target.client, "app_a", "beta")
            .take(6)
            .map(|feed| match feed.unwrap() {
                Feed::Event(Event::Call(call)) => format!("call {}", call.status),
                Feed::Event(Event::Log(log)) => format!("log {}", log.message),
                other => format!("{other:?}"),
            })
            .collect()
            .await;
        assert_eq!(
            fed,
            [
                "Listening",
                "call 200",
                "log pulled unit_017",
                "Lost",
                "Back",
                "call 200"
            ]
        );
    }

    #[tokio::test]
    async fn a_missing_channel_a_refused_login_or_a_full_house_ends_the_stream() {
        let server = MockServer::start().await;
        for (channel, status, code) in [
            ("qa", 404, "not_found"),
            ("beta", 401, "unauthenticated"),
            ("dev", 429, "too_many_streams"),
        ] {
            Mock::given(method("GET"))
                .and(path(logs_path(channel)))
                .respond_with(ResponseTemplate::new(status).set_body_json(json!({ "error": code })))
                .mount(&server)
                .await;
        }
        let target = target(&server).await;
        let client = &target.client;
        let ended = |channel| async move {
            let fed: Vec<_> = feed(client, "app_a", channel).collect().await;
            assert_eq!(fed.len(), 1);
            format!("{:#}", fed.into_iter().next().unwrap().unwrap_err())
        };

        assert_eq!(
            ended("qa").await,
            "channel qa does not exist: create it on the dashboard's Channels page"
        );
        assert_eq!(ended("beta").await, "the token was refused");
        assert!(ended("dev").await.contains("log streams"));
    }

    fn query(request: &wiremock::Request, key: &str) -> Option<String> {
        request
            .url
            .query_pairs()
            .find(|(asked, _)| asked == key)
            .map(|(_, value)| value.into_owned())
    }

    const SINCE: &str = "2026-12-15T14:43:41.500Z";
    const UNTIL: &str = "2026-12-15T16:43:41.623743Z";

    async fn history_of(server: &MockServer, answer: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path(logs_path("beta")))
            .and(header("accept", "text/event-stream"))
            .respond_with(answer)
            .mount(server)
            .await;
    }

    async fn stored_in(
        server: &MockServer,
        until: Option<DateTime<Utc>>,
    ) -> anyhow::Result<Vec<Stored>> {
        let target = target(server).await;
        stored(
            &target.client,
            "app_a",
            "beta",
            &time(SINCE),
            until.as_ref(),
        )
        .await?
        .try_collect()
        .await
    }

    #[test]
    fn since_and_until_take_a_span_ago_or_a_time() {
        let back = Utc::now() - when("2h").unwrap();
        assert!(
            (back - TimeDelta::hours(2)).abs() < TimeDelta::seconds(5),
            "{back}"
        );
        assert_eq!(when(UNTIL).unwrap(), time(UNTIL));
        assert_eq!(
            when("2026-12-15T17:43:41+01:00").unwrap(),
            time("2026-12-15T16:43:41Z")
        );
        for refused in ["soon", "", "-2h", "1000000000y", "2026-12-15"] {
            assert_eq!(
                when(refused).unwrap_err(),
                "a duration such as 2h, or a time such as 2026-12-15T16:43:41Z",
                "{refused}"
            );
        }
    }

    #[test]
    fn until_needs_since() {
        let alone = crate::Cli::try_parse_from([
            "toaba",
            "functions",
            "logs",
            "--channel",
            "dev",
            "--until",
            UNTIL,
        ])
        .err()
        .unwrap()
        .to_string();
        assert!(alone.contains("--since <TIME>"), "{alone}");
    }

    #[tokio::test]
    async fn history_asks_since_and_until_and_ends_with_the_answer() {
        let server = MockServer::start().await;
        let truncated = format!(r#"{{"limit":500,"until":"{UNTIL}"}}"#);
        history_of(
            &server,
            stream_of(&format!(
                "event: truncated\ndata: {truncated}\n\nevent: call\ndata: {CALL}\n\n\
                 event: log\ndata: {LOG}\n\nevent: call\ndata: {}\n\n",
                CALL.replace("summon", "level_up")
            )),
        )
        .await;

        let stored = stored_in(&server, Some(time(UNTIL))).await.unwrap();
        let shown: Vec<String> = stored
            .iter()
            .map(|stored| match stored {
                Stored::Event(Event::Call(call)) => {
                    format!("call {}", call.function.as_deref().unwrap())
                }
                Stored::Event(Event::Log(log)) => format!("log {}", log.message),
                Stored::Truncated(cut) => format!("truncated {} {}", cut.limit, cut.until),
            })
            .collect();
        assert_eq!(
            shown,
            [
                "truncated 500 2026-12-15 16:43:41.623743 UTC",
                "call summon",
                "log pulled unit_017",
                "call level_up"
            ]
        );
        let asked = server.received_requests().await.unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!(query(&asked[0], "since").as_deref(), Some(SINCE));
        assert_eq!(query(&asked[0], "until").as_deref(), Some(UNTIL));
    }

    #[test]
    fn a_truncated_history_names_the_run_that_shows_the_ones_before() {
        let cut = Truncated {
            limit: 500,
            until: time(UNTIL),
        };
        assert_eq!(
            truncation(&cut, &time(SINCE)),
            format!(
                "only the newest 500 invocations are shown: run again with --since {SINCE} \
                 --until {UNTIL} to see the ones before"
            )
        );
        assert_eq!(
            serde_json::to_string(&Stored::Truncated(cut)).unwrap(),
            format!(r#"{{"event":"truncated","limit":500,"until":"{UNTIL}"}}"#)
        );
        let call = Stored::Event(serde_json::from_str(CALL).map(Event::Call).unwrap());
        assert_eq!(serde_json::to_value(&call).unwrap()["event"], "call");
    }

    #[tokio::test]
    async fn an_empty_history_ends() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/functions/apps/app_a/channels/beta/deployment"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({ "error": "not_found" })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/iam/apps/app_a/channels"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "data": [{ "name": "beta" }] })),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(logs_path("main")))
            .and(query_param_is_missing("until"))
            .respond_with(stream_of(": ping\n\n"))
            .expect(2)
            .mount(&server)
            .await;

        let target = target(&server).await;
        for output in [Output::Text, Output::Json] {
            history(&target, "beta", time(SINCE), None, output)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn a_refused_until_or_an_unreadable_history_fails_once() {
        let server = MockServer::start().await;
        let refused = ResponseTemplate::new(400).set_body_json(json!({
            "error": "validation_failed",
            "errors": { "until": ["must be an RFC 3339 time"] }
        }));
        history_of(&server, refused).await;
        let err = stored_in(&server, Some(time(UNTIL))).await.unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "the API didn't accept it: until must be an RFC 3339 time"
        );

        let server = MockServer::start().await;
        let unavailable =
            ResponseTemplate::new(503).set_body_json(json!({ "error": "service_unavailable" }));
        history_of(&server, unavailable).await;
        let err = stored_in(&server, None).await.unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "Toaba can't read the channel's stored invocations right now, try again shortly"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}
