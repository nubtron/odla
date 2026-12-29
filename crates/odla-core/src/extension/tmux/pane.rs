use base64::prelude::{BASE64_URL_SAFE_NO_PAD, Engine};
use serde_json::json;

use crate::paths;
use super::{SessionLocation, tmux};

const RESUME: &str = "@odla_session_resurrect_v1";

pub(super) async fn remember(pane: &str, session: Option<&SessionLocation>) -> anyhow::Result<()> {
    let Some(SessionLocation { id, file, cwd }) = session else {
        return tmux(&["set", "-pu", "-t", pane, RESUME]).await.map(drop);
    };
    let file = if let Ok(file) = tokio::fs::canonicalize(file).await {
        file
    } else {
        let home = paths::home();
        if let (Ok(home_path), Ok(relative)) = (tokio::fs::canonicalize(&home).await, file.strip_prefix(&home)) {
            home_path.join(relative)
        } else {
            file.clone()
        }
    };
    let marker = json!({"version": 1, "sessionId": id, "sessionFile": file, "cwd": cwd});
    let marker = BASE64_URL_SAFE_NO_PAD.encode(marker.to_string());
    tmux(&["set", "-p", "-t", pane, RESUME, &marker]).await.map(drop)
}

pub(super) async fn previous_session(pane: &str) -> Option<SessionLocation> {
    let format = format!("#{{{RESUME}}}");
    let text = tmux(&["display-message", "-p", "-t", pane, &format]).await.ok()?;
    marker(&text)
}

fn marker(text: &str) -> Option<SessionLocation> {
    let decoded = BASE64_URL_SAFE_NO_PAD.decode(text.trim()).ok()?;
    let marker: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    (marker["version"].as_u64() == Some(1)).then_some(())?;
    Some(SessionLocation {
        id: marker["sessionId"].as_str()?.into(),
        file: marker["sessionFile"].as_str()?.into(),
        cwd: marker["cwd"].as_str()?.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn a_marker_names_a_session_and_its_directory() {
        let good = BASE64_URL_SAFE_NO_PAD.encode(r#"{"version":1,"sessionId":"x","sessionFile":"/sessions/x.jsonl","cwd":"/p"}"#);
        let decoded = marker(&good).unwrap();
        assert_eq!((decoded.id.as_str(), decoded.file.as_path(), decoded.cwd.as_path()), ("x", Path::new("/sessions/x.jsonl"), Path::new("/p")));
        assert!(marker("not base64").is_none());
    }
}
