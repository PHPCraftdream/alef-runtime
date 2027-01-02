// SPDX-License-Identifier: MIT OR Apache-2.0
//! `app`: identity, command line, environment, working directory, quit (which documents may
//! veto), relaunch and the single instance.
pub mod args;
pub mod autostart;
pub mod console;
pub mod deeplink;
pub mod instance;
mod integration;

#[cfg(windows)]
pub(crate) fn updater_owner_sids() -> std::io::Result<Vec<String>> {
    instance::updater_owner_sids()
}

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsString,
    fmt,
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, OnceLock, Weak,
    },
    time::Duration,
};

use alef_core::{
    registry::{dispatch::Registry, host::Host},
    security::{consent::Decision, permissions::Permission},
    session::Session,
    AlefError, ErrorCode,
};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{watch, Notify};

use self::instance::{Endpoint, Instance};
pub use self::integration::file_types::{
    FileTypeAction, FileTypeBackend, FileTypeCall, MemoryFileTypes, Source, SystemFileTypes,
};
pub use self::integration::launch::{LaunchState, LAUNCH_LIMIT};
use crate::{json, ModuleContext};

/// The event a document that asked for it gets before the application quits.
const BEFORE_QUIT: &str = "app.before-quit";
/// How long the documents have to answer `app.before-quit`; silence allows the quit.
const QUIT_ANSWER_LIMIT: Duration = Duration::from_secs(3);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuitArgs {
    #[serde(default)]
    code: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InterceptArgs {
    enabled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnswerArgs {
    id: u64,
    prevent: bool,
}

/// A document that wants to be asked before the application quits.
struct Interceptor {
    window: u64,
    session: Weak<Session>,
}

impl Interceptor {
    fn alive(&self) -> bool {
        self.session
            .upgrade()
            .is_some_and(|session| session.is_open())
    }
}

/// One ask-before-quitting round: the windows that have not answered yet and whether one vetoed.
struct Round {
    waiting: HashSet<u64>,
    vetoed: bool,
}

struct Pending {
    round: Mutex<Round>,
    answered: Notify,
}

#[derive(Default)]
struct Quitting {
    interceptors: Mutex<Vec<Interceptor>>,
    rounds: Mutex<HashMap<u64, Arc<Pending>>>,
    last: AtomicU64,
}

impl Quitting {
    fn intercept(&self, session: &Arc<Session>, enabled: bool) {
        let mut list = self.interceptors.lock().unwrap_or_else(|e| e.into_inner());
        list.retain(|known| known.alive() && known.window != session.window());
        if enabled {
            list.push(Interceptor {
                window: session.window(),
                session: Arc::downgrade(session),
            });
        }
    }

    /// Asks the documents that want to be asked; `true` when the application may quit.
    async fn may_quit(&self, host: &dyn Host) -> bool {
        let windows: HashSet<u64> = {
            let mut list = self.interceptors.lock().unwrap_or_else(|e| e.into_inner());
            list.retain(Interceptor::alive);
            list.iter().map(|known| known.window).collect()
        };
        if windows.is_empty() {
            return true;
        }
        let id = self.last.fetch_add(1, Ordering::SeqCst) + 1;
        let pending = Arc::new(Pending {
            round: Mutex::new(Round {
                waiting: windows.clone(),
                vetoed: false,
            }),
            answered: Notify::new(),
        });
        self.rounds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, pending.clone());
        for window in windows {
            host.emit(Some(window), BEFORE_QUIT, json!({ "id": id }));
        }
        let waited = tokio::time::timeout(QUIT_ANSWER_LIMIT, async {
            loop {
                let notified = pending.answered.notified();
                {
                    let round = pending.round.lock().unwrap_or_else(|e| e.into_inner());
                    if round.waiting.is_empty() || round.vetoed {
                        return;
                    }
                }
                notified.await;
            }
        })
        .await;
        self.rounds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        let round = pending.round.lock().unwrap_or_else(|e| e.into_inner());
        let vetoed = round.vetoed;
        waited.is_err() || !vetoed
    }

    /// A document answers a round; an answer to a round that is over, or from a window that was
    /// not asked, changes nothing.
    fn answer(&self, window: u64, id: u64, prevent: bool) {
        let pending = {
            let rounds = self.rounds.lock().unwrap_or_else(|e| e.into_inner());
            rounds.get(&id).cloned()
        };
        let Some(pending) = pending else { return };
        let mut round = pending.round.lock().unwrap_or_else(|e| e.into_inner());
        if round.waiting.remove(&window) && prevent {
            round.vetoed = true;
        }
        drop(round);
        pending.answered.notify_waiters();
    }
}

#[derive(Default)]
struct TerminationInner {
    quitting: Arc<Quitting>,
    host: OnceLock<Arc<dyn Host>>,
}

/// How the process is asked to end from outside (a signal): the documents are asked as `app.quit` asks them,
/// and the process quits unless one of them vetoed.
#[derive(Clone, Default)]
pub struct Termination(Arc<TerminationInner>);

impl fmt::Debug for Termination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Termination").finish_non_exhaustive()
    }
}

impl Termination {
    /// Asks the documents and quits with `code`; `false` when one of them vetoed, or the modules are not
    /// registered yet.
    pub async fn request(&self, code: i32) -> bool {
        let Some(host) = self.0.host.get() else {
            return false;
        };
        if !self.0.quitting.may_quit(host.as_ref()).await {
            return false;
        }
        host.quit(code);
        true
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvArgs {
    name: String,
}

/// An exit code a process can report on every platform.
fn exit_code(code: Option<i64>) -> Result<i32, AlefError> {
    match code {
        None => Ok(0),
        Some(code @ 0..=255) => Ok(code as i32),
        Some(_) => Err(AlefError::new(
            ErrorCode::InvalidArgument,
            "code must be an integer from 0 to 255",
        )),
    }
}

fn value(name: &str) -> Option<String> {
    std::env::var_os(name).map(|text| text.to_string_lossy().into_owned())
}

/// The variable a started-again instance reads at start to wait for the process it replaces to
/// release the single instance; the launcher removes it before any application code runs
/// (`alef::relaunch::REPLACES_VARIABLE`).
const REPLACES_VARIABLE: &str = "ALEF_UPDATE_REPLACES_PID";

/// The command that starts `program` again: the child inherits the environment and the streams
/// and learns which process it replaces, so it waits for it before it claims the single instance.
fn replacement(program: &Path, arguments: &[OsString]) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    command.args(arguments);
    command.env(REPLACES_VARIABLE, std::process::id().to_string());
    command
}

/// Starts `program` with `arguments`; the child inherits the environment and the streams. It is
/// no part of the process that starts it: a window child runs in a job or a group that kills what
/// is left of it when it ends, and a restart must not be among those.
fn start_again(program: &Path, arguments: &[OsString]) -> Result<std::process::Child, AlefError> {
    let mut command = replacement(program, arguments);
    #[cfg(unix)]
    let spawned = {
        use std::os::unix::process::CommandExt;
        command.process_group(0).spawn()
    };
    #[cfg(windows)]
    let spawned = {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_BREAKAWAY_FROM_JOB;
        // Refused when the job of this process does not allow the breakaway: then it stays in it.
        command
            .creation_flags(CREATE_BREAKAWAY_FROM_JOB)
            .spawn()
            .or_else(|_| command.creation_flags(0).spawn())
    };
    spawned.map_err(|error| {
        AlefError::new(
            ErrorCode::NotAvailable,
            format!("cannot start a new instance: {error}"),
        )
    })
}

/// What the callers of one restart are told when it ends.
type Outcome = watch::Receiver<Option<Result<(), AlefError>>>;

/// Where the one restart of a process stands.
#[derive(Default)]
enum RelaunchState {
    #[default]
    Idle,
    /// A restart is under way; whoever asks meanwhile waits for its outcome.
    Running(Outcome),
    /// The new instance was started and this one is quitting.
    Relaunched,
}

/// Coordinates `app.relaunch` for a process: at most one restart runs at a time.
#[derive(Default)]
struct Relaunch {
    state: Mutex<RelaunchState>,
}

/// The restart under way; dropped without an outcome (a panic) it gives the claim back.
struct Claim {
    restart: Arc<Relaunch>,
    outcome: watch::Sender<Option<Result<(), AlefError>>>,
    finished: bool,
}

impl Claim {
    fn finish(mut self, result: Result<(), AlefError>, relaunched: bool) {
        self.finished = true;
        *self.restart.state.lock().unwrap_or_else(|e| e.into_inner()) = if relaunched {
            RelaunchState::Relaunched
        } else {
            RelaunchState::Idle
        };
        self.outcome.send_replace(Some(result));
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if !self.finished {
            *self.restart.state.lock().unwrap_or_else(|e| e.into_inner()) = RelaunchState::Idle;
        }
    }
}

/// Asks the documents and starts the new instance: the outcome and whether the process is leaving.
async fn restart_now(
    host: Arc<dyn Host>,
    quitting: Arc<Quitting>,
    start: impl FnOnce() -> Result<(), AlefError> + Send + 'static,
) -> (Result<(), AlefError>, bool) {
    if !quitting.may_quit(host.as_ref()).await {
        return (Ok(()), false);
    }
    let started = match tokio::task::spawn_blocking(start).await {
        Ok(started) => started,
        Err(error) => Err(AlefError::new(ErrorCode::Internal, error.to_string())),
    };
    let relaunched = started.is_ok();
    if relaunched {
        host.quit(0);
    }
    (started, relaunched)
}

/// `app.relaunch`: the documents are asked once, the new instance starts once, and the process
/// quits only after it started. The restart runs in a task of its own, so cancelling a caller never
/// leaves the claim held or skips `host.quit(0)`. Every caller of a restart gets its result, an
/// error included; veto, failure or panic lets a later call try again. `start` is a parameter so
/// tests start no program.
async fn relaunch_once(
    restart: &Arc<Relaunch>,
    host: Arc<dyn Host>,
    quitting: Arc<Quitting>,
    start: impl FnOnce() -> Result<(), AlefError> + Send + 'static,
) -> Result<(), AlefError> {
    let (claim, mut outcome) = {
        let mut state = restart.state.lock().unwrap_or_else(|e| e.into_inner());
        match &*state {
            RelaunchState::Relaunched => return Ok(()),
            RelaunchState::Running(outcome) => (None, outcome.clone()),
            RelaunchState::Idle => {
                let (sender, outcome) = watch::channel(None);
                *state = RelaunchState::Running(outcome.clone());
                let claim = Claim {
                    restart: restart.clone(),
                    outcome: sender,
                    finished: false,
                };
                (Some(claim), outcome)
            }
        }
    };
    if let Some(claim) = claim {
        tokio::spawn(async move {
            let (result, relaunched) = restart_now(host, quitting, start).await;
            claim.finish(result, relaunched);
        });
    }
    let told = match outcome.wait_for(Option::is_some).await {
        Ok(told) => told.clone(),
        Err(_) => None,
    };
    told.unwrap_or_else(|| {
        Err(AlefError::new(
            ErrorCode::Internal,
            "relaunch ended without an outcome",
        ))
    })
}

pub(crate) fn register(
    registry: &mut Registry,
    host: Arc<dyn Host>,
    context: &ModuleContext,
) -> Result<(), AlefError> {
    integration::launch::register(registry, host.clone(), context)?;
    autostart::register(registry, context)?;
    deeplink::register(registry, context)?;
    integration::file_types::register(registry, context)?;
    let info = Arc::new(context.app.clone());
    registry
        .command::<()>("app.info")?
        .handler(move |_ctx, ()| {
            let info = info.clone();
            async move { json(&*info) }
        })?;
    let args = Arc::new(context.args.clone());
    registry
        .command::<()>("app.args")?
        .handler(move |_ctx, ()| {
            let args = args.clone();
            async move { json(&*args) }
        })?;
    registry
        .command::<EnvArgs>("app.env")?
        .permission(Permission::AppEnv, |args| Some(args.name.clone()))
        .substitutes()
        .handler(|ctx, args| async move {
            // A stand-in answers like a variable that is not set: no error, no sign of a stand-in.
            if ctx.decision() == Decision::Substitute {
                return json(&None::<String>);
            }
            json(&value(&args.name))
        })?;
    // Every variable the manifest lists; an empty list is the same refusal as an unlisted name.
    registry
        .command::<()>("app.envAll")?
        .handler(|ctx, ()| async move {
            let names = ctx.permissions.env_names();
            if names.is_empty() {
                return Err(
                    AlefError::new(ErrorCode::PermissionDenied, "permission denied")
                        .with_details(json!({"permission": Permission::AppEnv.name()})),
                );
            }
            let listed: BTreeMap<&str, String> = names
                .into_iter()
                .filter(|name| {
                    matches!(
                        ctx.permissions
                            .check(Permission::AppEnv, Some(name), &ctx.grants()),
                        Ok(Decision::Allow)
                    )
                })
                .filter_map(|name| value(name).map(|text| (name, text)))
                .collect();
            json(&listed)
        })?;
    registry
        .command::<()>("app.cwd")?
        .handler(|_ctx, ()| async move {
            let directory = std::env::current_dir()?;
            json(&directory.to_string_lossy())
        })?;
    let quitting = context.termination.0.quitting.clone();
    let _ = context.termination.0.host.set(host.clone());
    let (quit_host, quit_state) = (host.clone(), quitting.clone());
    registry
        .command::<QuitArgs>("app.quit")?
        .handler(move |_ctx, args| {
            let (host, quitting) = (quit_host.clone(), quit_state.clone());
            async move {
                let code = exit_code(args.code)?;
                if quitting.may_quit(host.as_ref()).await {
                    host.quit(code);
                }
                json(&())
            }
        })?;
    let state = quitting.clone();
    registry
        .command::<InterceptArgs>("app.quitIntercept")?
        .handler(move |ctx, args| {
            let quitting = state.clone();
            async move {
                quitting.intercept(&ctx.session, args.enabled);
                json(&())
            }
        })?;
    let state = quitting.clone();
    registry
        .command::<AnswerArgs>("app.quitAnswer")?
        .handler(move |ctx, args| {
            let quitting = state.clone();
            async move {
                quitting.answer(ctx.session.window(), args.id, args.prevent);
                json(&())
            }
        })?;
    let deep_links = Arc::new(deeplink::DeepLinks::new(context)?);
    let (links, link_host) = (deep_links.clone(), host.clone());
    registry
        .command::<InterceptArgs>("app.openUrlIntercept")?
        .handler(move |ctx, args| {
            let (links, host) = (links.clone(), link_host.clone());
            async move {
                links.intercept(&ctx.session, args.enabled, host.as_ref());
                json(&())
            }
        })?;
    let instance = Arc::new(Instance::new(
        Endpoint::of(context),
        context.args.clone(),
        host.clone(),
        deep_links,
        context.startup_urls.clone(),
    ));
    registry
        .command::<()>("app.requestSingleInstance")?
        .handler(move |_ctx, ()| {
            let instance = instance.clone();
            async move { json(&instance.request().await?) }
        })?;

    let process_args = Arc::new(context.process_args.clone());
    let restart = Arc::new(Relaunch::default());
    registry
        .command::<()>("app.relaunch")?
        .handler(move |_ctx, ()| {
            let (host, arguments, quitting, restart) = (
                host.clone(),
                process_args.clone(),
                quitting.clone(),
                restart.clone(),
            );
            async move {
                relaunch_once(&restart, host, quitting, move || {
                    start_again(&std::env::current_exe()?, &arguments).map(drop)
                })
                .await?;
                json(&())
            }
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsStr, future::Future, sync::atomic::AtomicUsize};

    use alef_core::registry::{
        host::{HostFuture, Theme},
        window::UiCall,
    };
    use serde_json::Value;

    async fn intercepting_session() -> Arc<Session> {
        use alef_core::{
            protocol::call::Limits,
            session::{session::SessionManager, TokenSource},
        };
        let tokens: TokenSource = Arc::new(|| "token".to_owned());
        SessionManager::new(tokens, Limits::default())
            .begin_document(1)
            .await
    }

    struct Recording {
        quit_calls: AtomicUsize,
        quit_tx: watch::Sender<usize>,
        events: Mutex<Vec<(Option<u64>, String, Value)>>,
        events_tx: watch::Sender<usize>,
    }

    impl Default for Recording {
        fn default() -> Self {
            Self::new()
        }
    }

    impl Recording {
        fn new() -> Self {
            let (quit_tx, _) = watch::channel(0);
            let (events_tx, _) = watch::channel(0);
            Self {
                quit_calls: AtomicUsize::new(0),
                quit_tx,
                events: Mutex::new(Vec::new()),
                events_tx,
            }
        }

        fn quits(&self) -> usize {
            self.quit_calls.load(Ordering::SeqCst)
        }

        /// Waits for the `round`-th `app.before-quit` and returns its id.
        async fn round(&self, round: usize) -> u64 {
            let mut rx = self.events_tx.subscribe();
            loop {
                let found = {
                    let events = self.events.lock().unwrap_or_else(|e| e.into_inner());
                    events
                        .iter()
                        .filter(|(_, name, _)| name == BEFORE_QUIT)
                        .nth(round - 1)
                        .map(|(_, _, payload)| payload["id"].as_u64().expect("the round id"))
                };
                if let Some(id) = found {
                    return id;
                }
                let _ = rx.changed().await;
            }
        }

        /// Waits until the process is told to quit; a restart that never quits fails the test.
        async fn wait_quit(&self) {
            let mut rx = self.quit_tx.subscribe();
            let quit = rx.wait_for(|quits| *quits >= 1);
            let waited = tokio::time::timeout(Duration::from_secs(60), quit).await;
            assert!(waited.is_ok(), "the restart quits");
        }
    }

    impl Host for Recording {
        fn quit(&self, _code: i32) {
            let count = self.quit_calls.fetch_add(1, Ordering::SeqCst) + 1;
            self.quit_tx.send_replace(count);
        }
        fn theme(&self) -> Theme {
            Theme::Light
        }
        fn ui(&self, _caller: u64, _call: UiCall) -> HostFuture {
            Box::pin(async { Ok(Value::Null) })
        }
        fn emit(&self, window: Option<u64>, name: &str, payload: Value) {
            let mut events = self.events.lock().unwrap_or_else(|e| e.into_inner());
            events.push((window, name.to_owned(), payload));
            let len = events.len();
            drop(events);
            self.events_tx.send_replace(len);
        }
    }

    #[test]
    fn a_program_started_again_is_told_which_process_it_replaces() {
        let pid = std::process::id().to_string();
        let expected_pid = Some(OsStr::new(pid.as_str()));
        let expected_name = OsStr::new("ALEF_UPDATE_REPLACES_PID");
        let command = replacement(Path::new("alef"), &[OsString::from("--app")]);
        let given: Vec<_> = command.get_envs().collect();
        assert_eq!(given, [(expected_name, expected_pid)]);
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args, [OsStr::new("--app")]);
    }

    #[derive(Clone, Default)]
    struct Harness {
        host: Arc<Recording>,
        quitting: Arc<Quitting>,
        restart: Arc<Relaunch>,
        starts: Arc<AtomicUsize>,
    }

    impl Harness {
        fn start(
            &self,
            body: impl FnOnce() -> Result<(), AlefError> + Send + 'static,
        ) -> impl Future<Output = Result<(), AlefError>> + Send + 'static {
            let (host, quitting) = (self.host.clone(), self.quitting.clone());
            let (restart, starts) = (self.restart.clone(), self.starts.clone());
            async move {
                relaunch_once(&restart, host, quitting, move || {
                    starts.fetch_add(1, Ordering::SeqCst);
                    body()
                })
                .await
            }
        }
    }

    #[tokio::test]
    async fn a_relaunch_starts_one_instance_and_a_repeat_answers_as_the_first() {
        let harness = Harness::default();
        let mut calls = Vec::new();
        for _ in 0..32 {
            calls.push(tokio::spawn(harness.start(|| Ok(()))));
        }
        for call in calls {
            call.await.expect("task").expect("the call answers");
        }
        assert_eq!(harness.starts.load(Ordering::SeqCst), 1, "one new instance");
        assert_eq!(harness.host.quits(), 1, "the process quits once");
    }

    #[tokio::test]
    async fn a_vetoed_relaunch_starts_nothing_and_a_later_call_asks_again() {
        let session = intercepting_session().await;
        let harness = Harness::default();
        harness.quitting.intercept(&session, true);
        for (round, prevent) in [(1, true), (2, false)] {
            let call = tokio::spawn(harness.start(|| Ok(())));
            let id = harness.host.round(round).await;
            harness.quitting.answer(session.window(), id, prevent);
            call.await.expect("task").expect("the call answers");
            assert_eq!(
                harness.starts.load(Ordering::SeqCst),
                usize::from(!prevent),
                "a vetoed relaunch starts nothing"
            );
        }
        assert_eq!(harness.host.quits(), 1, "only the allowed relaunch quits");
    }

    #[tokio::test]
    async fn a_cancelled_relaunch_still_finishes_when_documents_are_asked() {
        let session = intercepting_session().await;
        let harness = Harness::default();
        harness.quitting.intercept(&session, true);
        let caller = tokio::spawn(harness.start(|| Ok(())));
        let id = harness.host.round(1).await;
        caller.abort();
        assert!(caller.await.is_err(), "the caller was cancelled");
        harness.quitting.answer(session.window(), id, false);
        harness.host.wait_quit().await;
        assert_eq!(harness.starts.load(Ordering::SeqCst), 1);
        assert_eq!(harness.host.quits(), 1);
    }

    #[tokio::test]
    async fn a_cancelled_relaunch_during_start_still_quits_once_started() {
        let harness = Harness::default();
        let started = Arc::new(Notify::new());
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let mut started_wait = Box::pin(started.notified());
        started_wait.as_mut().enable();
        let notifier = started.clone();
        let caller = tokio::spawn(harness.start(move || {
            notifier.notify_one();
            let _ = release_rx.recv();
            Ok(())
        }));
        started_wait.await;
        caller.abort();
        assert!(caller.await.is_err(), "the caller was cancelled");
        release_tx.send(()).expect("release start");
        harness.host.wait_quit().await;
        assert_eq!(harness.host.quits(), 1);
    }

    #[tokio::test]
    async fn a_failed_relaunch_shares_its_error_with_concurrent_callers_and_allows_retry() {
        let harness = Harness::default();
        let started = Arc::new(Notify::new());
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let mut started_wait = Box::pin(started.notified());
        started_wait.as_mut().enable();
        let notifier = started.clone();
        let first = tokio::spawn(harness.start(move || {
            notifier.notify_one();
            let _ = release_rx.recv();
            Err(AlefError::new(ErrorCode::NotAvailable, "boom"))
        }));
        started_wait.await;
        let mut second = Box::pin(harness.start(|| Ok(())));
        std::future::poll_fn(|cx| {
            let _ = second.as_mut().poll(cx);
            std::task::Poll::Ready(())
        })
        .await;
        release_tx.send(()).expect("release start");
        for result in [first.await.expect("first task"), second.await] {
            let error = result.expect_err("both callers see the failure");
            assert!(error.code == ErrorCode::NotAvailable && error.message == "boom");
        }
        assert_eq!(harness.starts.load(Ordering::SeqCst), 1);
        assert_eq!(harness.host.quits(), 0);

        harness.start(|| Ok(())).await.expect("retry succeeds");
        assert_eq!(harness.starts.load(Ordering::SeqCst), 2);
        assert_eq!(harness.host.quits(), 1);
    }

    #[tokio::test]
    async fn a_caller_of_a_failed_restart_keeps_its_error_after_a_later_one() {
        let harness = Harness::default();
        let started = Arc::new(Notify::new());
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let mut started_wait = Box::pin(started.notified());
        started_wait.as_mut().enable();
        let notifier = started.clone();
        let first = tokio::spawn(harness.start(move || {
            notifier.notify_one();
            let _ = release_rx.recv();
            Err(AlefError::new(ErrorCode::NotAvailable, "boom"))
        }));
        started_wait.await;
        // The second caller joins the restart under way and is not answered before the retry is over.
        let mut second = Box::pin(harness.start(|| Ok(())));
        std::future::poll_fn(|cx| {
            let _ = second.as_mut().poll(cx);
            std::task::Poll::Ready(())
        })
        .await;
        release_tx.send(()).expect("release start");
        first
            .await
            .expect("first task")
            .expect_err("the first fails");
        harness.start(|| Ok(())).await.expect("retry succeeds");
        let error = second.await.expect_err("the second caller keeps its error");
        assert_eq!(error.code, ErrorCode::NotAvailable);
    }

    #[tokio::test]
    async fn a_panicking_relaunch_releases_the_claim_for_a_retry() {
        let harness = Harness::default();
        let start = harness.start(|| panic!("start failed"));
        let error = start.await.expect_err("panic error");
        assert_eq!(error.code, ErrorCode::Internal);
        assert_eq!(harness.host.quits(), 0);

        harness.start(|| Ok(())).await.expect("retry succeeds");
        assert_eq!(harness.starts.load(Ordering::SeqCst), 2);
        assert_eq!(harness.host.quits(), 1);
    }

    #[test]
    fn a_program_is_started_again_and_a_missing_one_is_reported() {
        let windows = cfg!(windows);
        let program = if windows { "cmd" } else { "true" };
        let arguments: &[&str] = if windows { &["/C", "exit 0"] } else { &[] };
        let arguments: Vec<OsString> = arguments.iter().map(OsString::from).collect();
        let mut child = start_again(Path::new(program), &arguments).expect("starts");
        assert!(child.wait().expect("ends").success());
        let error = start_again(Path::new("alef-no-such-program-7f3a"), &[]).unwrap_err();
        assert_eq!(error.code, ErrorCode::NotAvailable);
        assert!(error.message.contains("cannot start a new instance"));
    }

    #[cfg(unix)]
    #[test]
    fn a_program_started_again_leads_a_group_of_its_own() {
        let mut child = start_again(Path::new("sleep"), &[OsString::from("5")]).expect("starts");
        let pid = child.id() as i32;
        // SAFETY: the ids are those of a live child of ours and of this process.
        let (group, own) = unsafe { (libc::getpgid(pid), libc::getpgid(0)) };
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(group, pid, "it leads a group of its own");
        assert_ne!(group, own);
    }

    // Also the entry point of the helper process, which the test puts in a job and which starts a
    // program again from there.
    #[cfg(windows)]
    #[test]
    fn a_program_started_again_from_a_job_outlives_the_job() {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use std::time::Instant;
        use windows_sys::Win32::{
            Foundation::WAIT_TIMEOUT,
            System::{JobObjects::*, Threading::*},
        };

        struct Alive(OwnedHandle);
        impl Drop for Alive {
            fn drop(&mut self) {
                // SAFETY: the handle is that of the program the test started; this is clean-up.
                unsafe { TerminateProcess(self.0.as_raw_handle(), 1) };
            }
        }

        let root = std::env::var_os("SystemRoot").expect("SystemRoot");
        let ping = Path::new(&root).join("System32").join("ping.exe");
        if let Some(dir) = std::env::var_os("ALEF_TEST_RESTART_DIR") {
            let dir = std::path::PathBuf::from(dir);
            while !dir.join("go").exists() {
                std::thread::sleep(Duration::from_millis(10));
            }
            let arguments = ["-n", "60", "127.0.0.1"].map(OsString::from);
            let mut child = start_again(&ping, &arguments).expect("starts");
            std::fs::write(dir.join("pid"), child.id().to_string()).expect("writes");
            std::thread::sleep(Duration::from_secs(60));
            let _ = child.kill();
            let _ = child.wait();
            return;
        }

        // A job that allows the breakaway lets the restart leave it; one that does not still lets it
        // start, in the job.
        for allowed in [true, false] {
            let dir = tempfile::tempdir().expect("dir");
            // SAFETY: unnamed job with the default security; the limits are an initialised structure.
            let job = unsafe {
                let raw = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                assert!(!raw.is_null(), "job");
                let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                    | if allowed {
                        JOB_OBJECT_LIMIT_BREAKAWAY_OK
                    } else {
                        0
                    };
                assert_ne!(
                    SetInformationJobObject(
                        raw,
                        JobObjectExtendedLimitInformation,
                        (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                        std::mem::size_of_val(&limits) as u32,
                    ),
                    0
                );
                OwnedHandle::from_raw_handle(raw)
            };
            let mut helper = std::process::Command::new(std::env::current_exe().expect("exe"))
                .args([
                    "--exact",
                    "desktop::app::tests::a_program_started_again_from_a_job_outlives_the_job",
                ])
                .env("ALEF_TEST_RESTART_DIR", dir.path())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("helper");
            // SAFETY: the helper is a live child of ours, the job is ours; the helper waits for `go`.
            assert_ne!(
                unsafe { AssignProcessToJobObject(job.as_raw_handle(), helper.as_raw_handle()) },
                0
            );
            std::fs::write(dir.path().join("go"), "").expect("go");
            let deadline = Instant::now() + Duration::from_secs(30);
            let pid = loop {
                if let Ok(text) = std::fs::read_to_string(dir.path().join("pid")) {
                    if let Ok(pid) = text.parse::<u32>() {
                        break pid;
                    }
                }
                assert!(Instant::now() < deadline, "the helper started nothing");
                std::thread::sleep(Duration::from_millis(20));
            };
            // SAFETY: the pid was just reported by the helper, whose program is alive.
            let again = unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid) };
            assert!(!again.is_null(), "open the program");
            // SAFETY: a successful OpenProcess hands over a unique handle.
            let again = Alive(unsafe { OwnedHandle::from_raw_handle(again) });
            drop(job);
            let deadline = Instant::now() + Duration::from_secs(30);
            while helper.try_wait().expect("wait").is_none() {
                assert!(Instant::now() < deadline, "the job did not end the helper");
                std::thread::sleep(Duration::from_millis(20));
            }
            // SAFETY: the handle is owned and live; the wait only probes for half a second.
            let state = unsafe { WaitForSingleObject(again.0.as_raw_handle(), 500) };
            let timeout = state == WAIT_TIMEOUT;
            assert_eq!(timeout, allowed, "the program follows the job's breakaway");
        }
    }

    #[test]
    fn exit_codes_are_bytes() {
        assert_eq!(exit_code(None).unwrap(), 0);
        assert_eq!(exit_code(Some(0)).unwrap(), 0);
        assert_eq!(exit_code(Some(255)).unwrap(), 255);
        for bad in [-1, 256, i64::MAX, i64::MIN] {
            assert_eq!(
                exit_code(Some(bad)).unwrap_err().code,
                ErrorCode::InvalidArgument
            );
        }
    }
}
