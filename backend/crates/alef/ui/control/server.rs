// SPDX-License-Identifier: MIT OR Apache-2.0
//! The side of the application: answers the calls of `alef control` while the windows are open.
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::thread::JoinHandle;

use alef_broker::ipc::{
    load_or_create_token, token::load_existing_token, Client, Endpoint, Handler, ReplyTo, Server,
};
use alef_broker::protocol::{frame::MAX_FRAME_LEN, message::ClientMsg};
use alef_modules::data::log::LogStore;
use alef_runtime::RuntimeHandle;
use tokio::runtime::Handle;

use super::{endpoint, log, Answer, Request};

struct Calls {
    app: RuntimeHandle,
    runtime: Handle,
    log: LogStore,
}

impl Calls {
    fn answer(&self, body: &[u8]) -> Answer {
        let request: Request = match serde_json::from_slice(body) {
            Ok(request) => request,
            Err(error) => return Answer::Error(format!("malformed call: {error}")),
        };
        // A connection has a thread of its own: it may wait.
        let result = match request {
            Request::Window { label, call } => self
                .runtime
                .block_on(self.app.control(label, call))
                .map_err(|error| error.to_string()),
            Request::Log { limit, level } => log::read(&self.log, limit, level),
        };
        result.map_or_else(Answer::Error, Answer::Value)
    }
}

impl Handler for Calls {
    fn on_message(&self, _: &mut dyn ReplyTo, _: ClientMsg) {}

    fn on_raw_frame(&self, conn: &mut dyn ReplyTo, _: u64, body: &[u8]) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(&self.answer(body))?;
        if bytes.len() > MAX_FRAME_LEN as usize {
            bytes = serde_json::to_vec(&Answer::Error("the answer is over 1 MiB".to_owned()))?;
        }
        conn.send_raw(&bytes)
    }

    /// The client ends the connection: closing it first could take an unread answer away.
    fn keeps(&self, _: u64) -> bool {
        true
    }
}

/// The open channel; it closes when dropped.
pub struct ControlServer {
    server: Arc<Server>,
    accepting: Option<JoinHandle<()>>,
    endpoint: Endpoint,
}

impl ControlServer {
    /// Fails when an application with this name is already running.
    pub fn start(
        base: &Path,
        name: &str,
        app: RuntimeHandle,
        runtime: Handle,
        app_data: &Path,
    ) -> io::Result<Self> {
        let log = LogStore::new(app_data).map_err(io::Error::other)?;
        let endpoint = endpoint(base, name);
        // A Unix socket is taken over from whoever listens on it, so an answer is asked for first.
        let taken = load_existing_token(&endpoint)
            .is_ok_and(|token| Client::connect(&endpoint, &token).is_ok());
        if taken {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "an application with this name is running",
            ));
        }
        let (token, _) = load_or_create_token(&endpoint)?;
        let server = Arc::new(Server::bind(&endpoint)?);
        let accepting = {
            let (server, calls) = (Arc::clone(&server), Arc::new(Calls { app, runtime, log }));
            std::thread::Builder::new()
                .name("control-ipc".into())
                .spawn(move || server.run(Arc::new(token), None, calls))?
        };
        Ok(Self {
            server,
            accepting: Some(accepting),
            endpoint,
        })
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.server.stop();
        if let Some(accepting) = self.accepting.take() {
            let _ = accepting.join();
        }
        // The answer to `close` is still on its way.
        self.server.join();
        #[cfg(windows)]
        if let Ok(token) = alef_broker::ipc::token::windows_token_path(&self.endpoint) {
            let _ = std::fs::remove_file(&token);
            let _ = token.parent().map(std::fs::remove_dir);
        }
        #[cfg(unix)]
        {
            let _ = std::fs::remove_file(alef_broker::ipc::token::unix_token_path(&self.endpoint));
            let _ = std::fs::remove_file(&self.endpoint.unix_socket);
        }
    }
}
