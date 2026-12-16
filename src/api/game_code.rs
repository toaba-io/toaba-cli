//! An app's game data and the code generated from it, read with its publishable key as game
//! clients read.

use anyhow::{Context as _, bail};
use chrono::{DateTime, Utc};
use reqwest::header::LOCATION;
use reqwest::{Method, Response};
use serde::{Deserialize, Serialize};

use super::{Client, DOWNLOAD_TIMEOUT, Data, TIMEOUT};
use crate::target::is_slug;

impl Client {
    /// The bookmark the channel serves.
    pub async fn served_deploy(
        &self,
        app_id: &str,
        channel: &str,
    ) -> anyhow::Result<GameDataBookmark> {
        let path = format!("/v1/game_data/apps/{app_id}/channels/{channel}");
        let channel: ServedBookmark = self.get(&path).await?;
        checked(channel.bookmark, &path)
    }

    pub async fn bookmark(&self, app_id: &str, bookmark: &str) -> anyhow::Result<GameDataBookmark> {
        let path = format!("/v1/game_data/apps/{app_id}/bookmarks/{bookmark}");
        checked(self.get(&path).await?, &path)
    }

    /// The answer holding a game data file's bytes. Its route redirects to the stored file, which
    /// is asked for without the key: object storage may refuse a signed URL that comes with
    /// another credential.
    pub async fn game_data_file(&self, app_id: &str, sha256: &str) -> anyhow::Result<Response> {
        let path = format!("/v1/game_data/apps/{app_id}/files/{sha256}");
        let request = self.request(Method::GET, &path, &[], "*/*").await?;
        let answer = self.reach(request, TIMEOUT).await?;
        if !answer.status().is_redirection() {
            return Err(self.refusal(answer).await);
        }
        let location = answer
            .headers()
            .get(LOCATION)
            .and_then(|location| location.to_str().ok())
            .and_then(|location| answer.url().join(location).ok())
            .with_context(|| format!("the API's answer to {path} wasn't what the CLI expects"))?;
        let stored = self
            .http
            .get(location)
            .timeout(DOWNLOAD_TIMEOUT)
            .send()
            .await
            .with_context(|| format!("couldn't download game data file {sha256}"))?;
        if !stored.status().is_success() {
            bail!(
                "couldn't download game data file {sha256}: the storage answered {}",
                stored.status()
            );
        }
        Ok(stored)
    }

    /// The code generated from the bookmark's deploy, for `target` in `format`, in `namespace`.
    pub async fn game_code(
        &self,
        app_id: &str,
        bookmark: &str,
        target: &str,
        format: u32,
        namespace: &str,
    ) -> anyhow::Result<GameCode> {
        let path = format!("/v1/game_code/apps/{app_id}/bookmarks/{bookmark}/code");
        let format = format.to_string();
        let query = [
            ("target", target),
            ("format", format.as_str()),
            ("namespace", namespace),
        ];
        Ok(self.get_whole::<Data<GameCode>>(&path, &query).await?.data)
    }
}

#[derive(Deserialize)]
struct ServedBookmark {
    bookmark: GameDataBookmark,
}

/// What a bookmark serves: a deploy, named by its manifest.
#[derive(Debug, Deserialize)]
pub struct GameDataBookmark {
    pub id: String,
    pub manifest: GameDataFile,
}

#[derive(Debug, Deserialize)]
pub struct GameDataFile {
    pub sha256: String,
}

fn checked(bookmark: GameDataBookmark, path: &str) -> anyhow::Result<GameDataBookmark> {
    if !is_slug(&bookmark.id) || !is_sha256(&bookmark.manifest.sha256) {
        bail!("the API's answer to {path} wasn't what the CLI expects");
    }
    Ok(bookmark)
}

pub fn is_sha256(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// The code generated from a bookmark's deploy.
#[derive(Debug, Deserialize)]
pub struct GameCode {
    pub target: String,
    pub format: u32,
    pub bookmark: String,
    pub definitions_sha256: String,
    pub files: Vec<CodeFile>,
    pub deploy_time: Option<DateTime<Utc>>,
    pub summary: CodeSummary,
}

/// The types the generated code holds, as the generated file's `// Summary: ` line names them.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct CodeSummary {
    pub types: Vec<CodeType>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct CodeType {
    pub name: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ownable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counters: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct CodeFile {
    /// Relative to the folder the code is written to, with `/` between names.
    pub path: String,
    pub content: String,
}
