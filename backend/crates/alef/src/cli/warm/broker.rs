// SPDX-License-Identifier: MIT OR Apache-2.0
//! `alef broker` (docs/stages/m11-warm-start.md, «Архитектура реализации»):
//! the constant per-user process. The main thread owns the tray (or waits
//! for the stop signal without one); a worker thread drives the [`Broker`]
//! pump loop and the shutdown, and the IPC server runs on its own thread.
//! The tray is relabelled when the stored interface language changes (polled
//! by the tray dispatcher); an admin shutdown or a tray quit ends the run.
//! One broker per session: a second start reports "already running" and
//! exits successfully.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use alef_broker::broker::{Broker, ProcessSpawner};
use alef_broker::ipc::server::{ExpectedIdentity, Handler, Server};
use alef_broker::ipc::token::load_or_create_token;
use alef_broker::ipc::ReplyTo;
use alef_broker::pool::{Jitter, PoolConfig, SystemClock};
use alef_broker::protocol::message::{ClientMsg, OsBytes};
use alef_broker::protocol::warm::{decode_warm_admin_msg, WarmAdminMsg};
use alef_core::security::permissions::language::{Language, SettingsStore};
use alef_runtime::{
    BrokerTray, BrokerTrayCommand, BrokerTrayConfig, BrokerTrayHandle, BrokerTrayLabels,
};

use super::control::spawn_detached;
use super::endpoint::endpoint;
use crate::cli::failure::Failure;

/// How often the pool is looked after: a spare that died before it connected is noticed, and a slot
/// whose pause is over is refilled.
const PUMP_INTERVAL: Duration = Duration::from_millis(500);

type AppBroker = Broker<ProcessSpawner, SystemClock, NoJitter>;

/// Deterministic jitter: the wiring provides one; none is fine.
struct NoJitter;
impl Jitter for NoJitter {
    fn fraction(&mut self) -> f64 {
        0.0
    }
}

/// Admin shutdown arrives through `on_raw_frame`; the broker's own handler
/// answers it, this wrapper only tells the pump loop to finish the process.
struct BrokerHandler {
    broker: Arc<AppBroker>,
    stop: Sender<()>,
    /// Set with `stop` on an admin shutdown; tells the tray loop that this
    /// exit is a quit, not a language change.
    quit: Arc<AtomicBool>,
}

impl Handler for BrokerHandler {
    fn on_message(&self, conn: &mut dyn ReplyTo, msg: ClientMsg) {
        self.broker.on_message(conn, msg)
    }

    fn on_raw_frame(&self, conn: &mut dyn ReplyTo, conn_id: u64, body: &[u8]) -> io::Result<()> {
        let is_shutdown = matches!(decode_warm_admin_msg(body), Ok(WarmAdminMsg::Shutdown(_)));
        // Answer the admin request (writing Ack) before signalling shutdown.
        let res = self.broker.on_raw_frame(conn, conn_id, body);
        if is_shutdown {
            // Set `quit` before `stop` so the main thread never misses a shutdown.
            self.quit.store(true, Ordering::SeqCst);
            let _ = self.stop.send(());
        }
        res
    }

    fn keeps(&self, conn_id: u64) -> bool {
        self.broker.keeps(conn_id)
    }

    fn closed(&self, conn_id: u64) {
        self.broker.closed(conn_id)
    }
}

/// The tray strings of one language.
struct TrayLabels {
    tooltip: &'static str,
    apps: &'static str,
    settings: &'static str,
    quit: &'static str,
}

fn tray_labels(language: Language) -> TrayLabels {
    TrayLabels {
        tooltip: language.tray_tooltip(),
        apps: language.tray_apps(),
        settings: language.tray_settings(),
        quit: language.tray_quit(),
    }
}

/// Runs the broker; blocks the caller until the tray quits or an admin
/// shutdown arrives. The socket file is removed when the server is dropped.
pub(crate) fn run_broker(no_tray: bool) -> Result<u8, Failure> {
    let exe = std::env::current_exe()
        .map_err(|e| Failure::Runtime(format!("current executable: {e}")))?;
    let Some(ep) = endpoint() else {
        return Err(Failure::Runtime(
            "WARM_UNAVAILABLE: the broker entry point does not fit the system limits; \
             warm start is unavailable on this system"
                .to_owned(),
        ));
    };
    // One broker per session: an answer means one is already there.
    if super::control::broker_is_running() {
        println!("already running");
        return Ok(0);
    }
    #[cfg(unix)]
    let socket_path = ep.unix_socket.clone();
    let (token, _) =
        load_or_create_token(&ep).map_err(|e| Failure::Runtime(format!("broker token: {e}")))?;
    let server = Arc::new(
        Server::bind(&ep).map_err(|e| Failure::Runtime(format!("WARM_BIND_FAILED: {e}")))?,
    );
    let version = env!("CARGO_PKG_VERSION").to_owned();
    let identity = ExpectedIdentity {
        build: version.clone(),
        alef_home: std::env::var_os("ALEF_HOME").map(|v| OsBytes::from_os_string(&v)),
        alef_app_home: std::env::var_os("ALEF_APP_HOME").map(|v| OsBytes::from_os_string(&v)),
    };
    let broker: Arc<AppBroker> = Arc::new(Broker::new(
        // The windowless slot is off in this version: the measured gain was
        // ≈ 5–16 ms (docs, «Замер холодного запуска»).
        PoolConfig {
            level: alef_broker::pool::Level::Full,
            windowless: false,
            ..PoolConfig::default()
        },
        ProcessSpawner::new(exe.clone(), Vec::new(), ep),
        SystemClock::new(),
        NoJitter,
        version,
    ));
    // `ALEF_WARM_LOG=<file>`: one line per spawn and per exit of a spare (with what it wrote), so
    // a spare that died at once shows up in the file with its exit.
    let log_path = std::env::var_os("ALEF_WARM_LOG").map(std::path::PathBuf::from);
    if let Some(path) = log_path {
        broker.set_debug(Arc::new(move |line: &str| {
            use std::io::Write;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
            {
                let _ = writeln!(file, "{line}");
            }
        }));
    }
    let (stop_tx, stop_rx) = channel::<()>();
    let (done_tx, done_rx) = channel::<()>();
    let quit = Arc::new(AtomicBool::new(false));

    // The IPC server: one endpoint serves clients, spares and the admin.
    let server_thread = {
        let server = Arc::clone(&server);
        let token = Arc::new(token);
        let server_stop = stop_tx.clone();
        let handler = Arc::new(BrokerHandler {
            broker: Arc::clone(&broker),
            stop: stop_tx.clone(),
            quit: Arc::clone(&quit),
        });
        std::thread::Builder::new()
            .name("broker-ipc".into())
            .spawn(move || {
                if server.serve(token, Some(identity), handler).is_err() {
                    let _ = server_stop.send(());
                }
            })
            .map_err(|e| Failure::Runtime(format!("broker thread: {e}")))?
    };

    // The tray is created on the main thread and relabelled when the language
    // changes; the command channel and the shared handle cell outlive any
    // single tray instance.
    let tray_available = !no_tray;
    let (commands, tray_rx) = crossbeam_channel::bounded::<BrokerTrayCommand>(16);
    let tray_handle: Arc<Mutex<Option<BrokerTrayHandle>>> = Arc::new(Mutex::new(None));
    let language = if tray_available {
        SettingsStore::new(alef_launch::consent::runtime_home()).language()
    } else {
        Language::English
    };
    if tray_available {
        // The tray commands: Apps, Settings and Quit.
        let dispatcher_exe = exe.clone();
        let dispatcher_stop = stop_tx.clone();
        let dispatcher_quit = Arc::clone(&quit);
        let dispatcher_tray = Arc::clone(&tray_handle);
        let _ = std::thread::Builder::new()
            .name("broker-tray".into())
            .spawn(move || {
                // The language the tray on the main thread was built with.
                let mut built = language;
                loop {
                    match tray_rx.recv_timeout(Duration::from_secs(2)) {
                        Ok(command) => match command {
                            BrokerTrayCommand::ShowApps => {
                                // The broker's own trusted list: argv array,
                                // no shell, detached from this process.
                                let _ = spawn_detached(&dispatcher_exe, &["apps", "--ui"]);
                            }
                            BrokerTrayCommand::ShowSettings => {
                                let _ = spawn_detached(&dispatcher_exe, &["settings", "--ui"]);
                            }
                            BrokerTrayCommand::Quit => {
                                dispatcher_quit.store(true, Ordering::SeqCst);
                                let _ = dispatcher_stop.send(());
                                break;
                            }
                        },
                        // Poll the stored language; a change relabels the
                        // live tray in place.
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                            let current =
                                SettingsStore::new(alef_launch::consent::runtime_home()).language();
                            if current != built {
                                let guard =
                                    dispatcher_tray.lock().unwrap_or_else(|e| e.into_inner());
                                if let Some(handle) = guard.as_ref() {
                                    let next = tray_labels(current);
                                    handle.relabel(BrokerTrayLabels {
                                        tooltip: next.tooltip.to_owned(),
                                        show_apps_label: next.apps.to_owned(),
                                        show_settings_label: next.settings.to_owned(),
                                        quit_label: next.quit.to_owned(),
                                    });
                                }
                                built = current;
                            }
                        }
                        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                    }
                }
            });
    }

    // The pump loop looks after the pool every `PUMP_INTERVAL`. After the
    // stop: the pool shutdown (running applications are untouched), then
    // the server, and the tray goes away with it.
    let worker = {
        let broker = Arc::clone(&broker);
        let server = Arc::clone(&server);
        let worker_tray = Arc::clone(&tray_handle);
        let worker_quit = Arc::clone(&quit);
        std::thread::Builder::new()
            .name("broker-pump".into())
            .spawn(move || {
                loop {
                    broker.pump();
                    match stop_rx.recv_timeout(PUMP_INTERVAL) {
                        Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                        Err(RecvTimeoutError::Timeout) => {}
                    }
                }
                broker.shutdown();
                worker_quit.store(true, Ordering::SeqCst);
                server.stop();
                if let Some(handle) = worker_tray
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                {
                    handle.exit();
                }
                let _ = done_tx.send(());
            })
            .map_err(|e| Failure::Runtime(format!("broker thread: {e}")))?
    };

    // The main thread: the tray blocks here until quit or an admin shutdown,
    // or the process waits quietly without one.
    if tray_available {
        let labels = tray_labels(language);
        let config = BrokerTrayConfig {
            icon_png: crate::cli::DEFAULT_ICON.to_vec(),
            tooltip: labels.tooltip.to_owned(),
            show_apps_label: labels.apps.to_owned(),
            show_settings_label: labels.settings.to_owned(),
            quit_label: labels.quit.to_owned(),
            commands,
        };
        match BrokerTray::new(config) {
            Ok(tray) => {
                {
                    let mut guard = tray_handle.lock().unwrap_or_else(|e| e.into_inner());
                    *guard = Some(tray.handle());
                }
                // Close the startup race: shutdown may have arrived before
                // `tray_handle` was populated.
                if !quit.load(Ordering::SeqCst) {
                    if let Err(error) = tray.run() {
                        eprintln!(
                            "alef: the tray is unavailable ({error}); waiting for `alef warm stop`"
                        );
                    }
                }
                let _ = done_rx.recv();
            }
            // Creation failure (an invalid icon, say) is not a language
            // issue: give up instead of spinning.
            Err(error) => {
                eprintln!("alef: the tray is unavailable ({error}); waiting for `alef warm stop`");
                let _ = done_rx.recv();
            }
        }
    } else {
        if no_tray {
            eprintln!("alef: the tray is disabled with --no-tray; waiting for `alef warm stop`");
        }
        let _ = done_rx.recv();
    }
    let _ = stop_tx.send(());
    let _ = worker.join();
    let _ = server_thread.join();
    drop(server);
    // A connection thread that outlives the stop keeps the listener (and its unlink on drop)
    // alive past the end of the process: the socket file goes here, by name.
    #[cfg(unix)]
    let _ = std::fs::remove_file(&socket_path);
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alef_broker::ipc::Endpoint;
    use alef_broker::protocol::message::BrokerMsg;
    use alef_broker::protocol::warm::{encode_warm_admin_msg, AdminShutdown, WarmAdminMsg};

    struct MockReply {
        quit: Arc<AtomicBool>,
        acked: bool,
    }

    impl ReplyTo for MockReply {
        fn send(&mut self, _msg: &BrokerMsg) -> io::Result<()> {
            Ok(())
        }

        fn send_raw(&mut self, _body: &[u8]) -> io::Result<()> {
            assert!(!self.quit.load(Ordering::SeqCst));
            self.acked = true;
            Ok(())
        }
    }

    #[test]
    fn admin_shutdown_writes_ack_and_sets_quit_before_stop() {
        let dir = tempfile::tempdir().unwrap();
        let ep = Endpoint::for_session(dir.path(), "admin-shutdown-test");
        let broker = Arc::new(Broker::new(
            PoolConfig::default(),
            ProcessSpawner::new(std::path::PathBuf::from("unused"), Vec::new(), ep),
            SystemClock::new(),
            NoJitter,
            "test".into(),
        ));
        let (stop_tx, stop_rx) = channel::<()>();
        let quit = Arc::new(AtomicBool::new(false));
        let handler = BrokerHandler {
            broker,
            stop: stop_tx,
            quit: Arc::clone(&quit),
        };
        let body = encode_warm_admin_msg(&WarmAdminMsg::Shutdown(AdminShutdown)).unwrap();
        let mut reply = MockReply {
            quit: Arc::clone(&quit),
            acked: false,
        };
        handler.on_raw_frame(&mut reply, 1, &body).unwrap();
        assert!(reply.acked);
        assert!(quit.load(Ordering::SeqCst));
        assert!(stop_rx.try_recv().is_ok());
    }
}
