//! The code generated from an app's game data, read with its publishable key as game clients read.

use anyhow::bail;
use serde::Deserialize;

use super::{Client, Data};
use crate::target::is_slug;

impl Client {
    /// The bookmark the channel serves.
    pub async fn served_bookmark(&self, app_id: &str, channel: &str) -> anyhow::Result<String> {
        let path = format!("/v1/game_data/apps/{app_id}/channels/{channel}");
        let channel: Channel = self.get(&path).await?;
        if !is_slug(&channel.bookmark.id) {
            bail!("the API's answer to {path} wasn't what the CLI expects");
        }
        Ok(channel.bookmark.id)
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
struct Channel {
    bookmark: Bookmark,
}

#[derive(Deserialize)]
struct Bookmark {
    id: String,
}

/// The code generated from a bookmark's deploy.
#[derive(Debug, Deserialize)]
pub struct GameCode {
    pub target: String,
    pub format: u32,
    pub bookmark: String,
    pub definitions_sha256: String,
    pub files: Vec<CodeFile>,
}

#[derive(Debug, Deserialize)]
pub struct CodeFile {
    /// Relative to the folder the code is written to, with `/` between names.
    pub path: String,
    pub content: String,
}
