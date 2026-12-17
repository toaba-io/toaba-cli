//! An app's game data and the code generated from it, read with the developer's login.

use anyhow::{Context as _, bail};
use chrono::{DateTime, Utc};
use reqwest::header::LOCATION;
use reqwest::{Method, Response};
use serde::{Deserialize, Serialize};

use super::{Client, DOWNLOAD_TIMEOUT, Data, TIMEOUT};
use crate::target::is_slug;

impl Client {
    /// The bookmark the channel serves, none while it serves nothing.
    pub async fn channel_bookmark(
        &self,
        app_id: &str,
        channel: &str,
    ) -> anyhow::Result<Option<String>> {
        let path = format!("/v1/game_data/apps/{app_id}/channels/{channel}");
        let found: GameDataChannel = self.get(&path).await?;
        match found.effective_bookmark {
            Some(bookmark) if !is_slug(&bookmark) => bail!(unexpected(&path)),
            effective => Ok(effective),
        }
    }

    /// The deploy the bookmark serves, none while it serves nothing.
    pub async fn bookmark(
        &self,
        app_id: &str,
        bookmark: &str,
    ) -> anyhow::Result<Option<GameDataBookmark>> {
        let path = format!("/v1/game_data/apps/{app_id}/bookmarks/{bookmark}");
        let found: BookmarkResource = self.get(&path).await?;
        found
            .manifest
            .map(|manifest| {
                checked(
                    GameDataBookmark {
                        id: found.id,
                        manifest,
                    },
                    &path,
                )
            })
            .transpose()
    }

    /// The answer holding a game data file's bytes. Its route redirects to the stored file, which
    /// is asked for without the token: object storage may refuse a signed URL that comes with
    /// another credential.
    pub async fn game_data_file(&self, app_id: &str, sha256: &str) -> anyhow::Result<Response> {
        let path = format!("/v1/game_data/apps/{app_id}/files/{sha256}");
        let answer = super::waited(|| async {
            let request = self.request(Method::GET, &path, &[], "*/*").await?;
            let answer = self.reach(request, TIMEOUT).await?;
            if answer.status().is_redirection() {
                Ok(answer)
            } else {
                Err(self.refusal(answer).await)
            }
        })
        .await?;
        let location = answer
            .headers()
            .get(LOCATION)
            .and_then(|location| location.to_str().ok())
            .and_then(|location| answer.url().join(location).ok())
            .with_context(|| unexpected(&path))?;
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
struct GameDataChannel {
    effective_bookmark: Option<String>,
}

#[derive(Deserialize)]
struct BookmarkResource {
    id: String,
    manifest: Option<GameDataFile>,
}

fn unexpected(path: &str) -> String {
    format!("the API's answer to {path} wasn't what the CLI expects")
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
        bail!(unexpected(path));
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
