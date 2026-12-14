use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{Client, answered, plain, plain_opt};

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
        self.open_stream(&format!("{}/logs", channel_path(app_id, channel)))
            .await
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
