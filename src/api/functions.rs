use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use reqwest::Method;
use serde::{Deserialize, Serialize};

use super::{
    Client, Data, Error, RETRY_DELAY, answered, decode, gateway_failed, plain, plain_opt, resent,
};

const INVOKE_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 130 });

const STILL_RUNNING_POLLS: usize = 26;

impl Client {
    pub async fn upload_bundle(
        &self,
        app_id: &str,
        channel: &str,
        zip: Vec<u8>,
    ) -> anyhow::Result<Started> {
        self.put_zip(&format!("{}/bundle", channel_path(app_id, channel)), zip)
            .await
    }

    pub async fn functions_deployment(
        &self,
        app_id: &str,
        channel: &str,
    ) -> anyhow::Result<Option<FunctionsDeployment>> {
        let path = format!("{}/deployment", channel_path(app_id, channel));
        match self.get(&path).await {
            Err(err) if answered(&err, "not_found") => Ok(None),
            read => read.map(Some),
        }
    }

    pub async fn deploy_stored_bundle(
        &self,
        app_id: &str,
        channel: &str,
        bundle_sha256: &str,
        from_channel: Option<&str>,
    ) -> anyhow::Result<Started> {
        let path = format!("{}/deployment", channel_path(app_id, channel));
        let body = StoredBundle {
            bundle_sha256,
            from_channel,
        };
        self.put(&path, &body).await
    }

    pub async fn functions_logs(
        &self,
        app_id: &str,
        channel: &str,
    ) -> anyhow::Result<reqwest::Response> {
        self.open_stream(&format!("{}/logs", channel_path(app_id, channel)), &[])
            .await
    }

    pub async fn functions_history(
        &self,
        app_id: &str,
        channel: &str,
        since: &DateTime<Utc>,
        until: Option<&DateTime<Utc>>,
    ) -> anyhow::Result<reqwest::Response> {
        let exact = |time: &DateTime<Utc>| time.to_rfc3339_opts(SecondsFormat::AutoSi, true);
        let since = exact(since);
        let until = until.map(exact);
        let mut query = vec![("since", since.as_str())];
        if let Some(until) = &until {
            query.push(("until", until));
        }
        self.open_stream(&format!("{}/logs", channel_path(app_id, channel)), &query)
            .await
    }

    pub async fn invoke_function(
        &self,
        app_id: &str,
        channel: &str,
        invocation: &InvokeFunction,
    ) -> anyhow::Result<FunctionInvocation> {
        let path = format!("{}/invocations", channel_path(app_id, channel));
        let mut answer = self.invoke_once(&path, invocation).await?;
        for _ in 0..STILL_RUNNING_POLLS {
            if !answer.still_running() {
                break;
            }
            tokio::time::sleep(RETRY_DELAY * 5).await;
            answer = self.invoke_once(&path, invocation).await?;
        }
        Ok(answer)
    }

    async fn invoke_once(
        &self,
        path: &str,
        invocation: &InvokeFunction,
    ) -> anyhow::Result<FunctionInvocation> {
        let send = || {
            self.send_keyed(
                Method::POST,
                path,
                &[],
                Some(invocation),
                None,
                INVOKE_TIMEOUT,
            )
        };
        let response = resent(send, gateway_failed).await?;
        Ok(decode::<Data<FunctionInvocation>>(response, path)
            .await?
            .data)
    }

    pub async fn delete_functions_deployment(
        &self,
        app_id: &str,
        channel: &str,
    ) -> anyhow::Result<()> {
        let path = format!("{}/deployment", channel_path(app_id, channel));
        self.send(reqwest::Method::DELETE, &path, &[], None::<&()>)
            .await?;
        Ok(())
    }
}

fn channel_path(app_id: &str, channel: &str) -> String {
    format!("/v1/functions/apps/{app_id}/channels/{channel}")
}

pub fn may_have_run(err: &anyhow::Error) -> bool {
    match (
        err.downcast_ref::<Error>(),
        err.downcast_ref::<reqwest::Error>(),
    ) {
        (Some(answer), _) => answer.status.is_server_error(),
        (None, Some(err)) => !err.is_connect(),
        (None, None) => false,
    }
}

#[derive(Serialize)]
pub struct InvokeFunction {
    pub player_id: String,
    pub function: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    pub idempotency_key: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct FunctionInvocation {
    #[serde(deserialize_with = "plain")]
    pub request_id: String,
    pub status: u16,
    #[serde(deserialize_with = "plain_opt")]
    pub error: Option<String>,
    pub duration_ms: f64,
    pub content_type: Option<String>,
    pub body: String,
    pub state_changed: Option<Vec<String>>,
    pub idempotency_key: String,
    pub logs: Option<Vec<LogLine>>,
}

impl FunctionInvocation {
    pub fn still_running(&self) -> bool {
        self.error.as_deref() == Some("idempotency_key_in_use")
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct LogLine {
    pub time: DateTime<Utc>,
    pub level: String,
    pub message: String,
}

#[derive(Serialize)]
struct StoredBundle<'a> {
    bundle_sha256: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    from_channel: Option<&'a str>,
}

#[derive(Debug, Deserialize)]
pub struct Started {
    pub bundle_sha256: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct FunctionsDeployment {
    pub serving: Option<Deployment>,
    pub previous: Option<Deployment>,
    pub latest: Deployment,
    pub instances: u32,
    pub limits: FunctionsLimits,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Deployment {
    pub id: String,
    pub bundle_sha256: String,
    pub state: String,
    pub message: Option<String>,
    pub functions: Vec<String>,
    pub deployed_by: Actor,
    pub create_time: DateTime<Utc>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Actor {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct FunctionsLimits {
    pub request_timeout_seconds: u32,
    pub memory_bytes: u64,
    pub cpu_cores: f64,
    pub max_instances: u32,
}

#[derive(Debug, PartialEq, Deserialize, Serialize)]
pub struct Call {
    pub time: DateTime<Utc>,
    #[serde(deserialize_with = "plain")]
    pub request_id: String,
    #[serde(deserialize_with = "plain_opt")]
    pub function: Option<String>,
    pub status: u16,
    pub duration_ms: f64,
    #[serde(deserialize_with = "plain_opt")]
    pub error: Option<String>,
    #[serde(default)]
    pub manual: bool,
}

#[derive(Debug, PartialEq, Deserialize, Serialize)]
pub struct Log {
    pub time: DateTime<Utc>,
    pub level: String,
    pub message: String,
    #[serde(deserialize_with = "plain_opt")]
    pub function: Option<String>,
    #[serde(default, deserialize_with = "plain_opt")]
    pub request_id: Option<String>,
}
