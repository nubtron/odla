//! A stand-in extension that answers sign-ins from a socket, so that
//! `scripts/check-mcp.sh` can try one as a browser on another computer
//! would be carried. Only in a debug build, and only with the socket named.

use std::path::PathBuf;
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use super::{Extension, Host, Loader};
use crate::mcp::auth::McpSignIn;

pub(super) const NAME: &str = "answered-sign-in";

pub(super) fn load(_loader: &Loader) -> anyhow::Result<Option<Arc<dyn Extension>>> {
    Ok(std::env::var_os("ODLA_TEST_SIGN_IN_SOCKET")
        .filter(|socket| !socket.is_empty())
        .map(|socket| Arc::new(Answered(PathBuf::from(socket))) as Arc<dyn Extension>))
}

struct Answered(PathBuf);

impl Extension for Answered {
    fn name(&self) -> &'static str {
        NAME
    }

    fn mcp_sign_in(&self, sign_in: &mut McpSignIn, host: &Host) {
        let Some(answer) = sign_in.answer() else { return };
        let page = sign_in.page().to_owned();
        let socket = self.0.clone();
        host.spawn(async move {
            let Ok(mut stream) = UnixStream::connect(socket).await else { return };
            if stream.write_all(format!("{page}\n").as_bytes()).await.is_err() {
                return;
            }
            let mut line = String::new();
            if BufReader::new(&mut stream).read_line(&mut line).await.is_ok() && !line.trim().is_empty() {
                let _ = answer.send(line.trim().to_owned());
            }
        });
    }
}
