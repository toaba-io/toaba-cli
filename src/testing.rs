//! What command tests share.

use std::path::Path;

use wiremock::MockServer;

use crate::api;
use crate::target::Target;

pub const BEARER: &str = "Bearer toaba_pat_test";

pub async fn target(server: &MockServer) -> Target {
    Target {
        client: api::testing::client(server).await,
        app_id: "app_a".into(),
        app_name: "Space Shooter".into(),
    }
}

pub fn unstyled(text: &str) -> String {
    console::strip_ansi_codes(text).into_owned()
}

/// Writes each file under `root`, with the folders it needs.
pub fn put(root: &Path, files: &[(&str, &str)]) {
    for (path, content) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
}

pub fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(ToString::to_string).collect()
}
