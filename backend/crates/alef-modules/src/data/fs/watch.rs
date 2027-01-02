// SPDX-License-Identifier: MIT OR Apache-2.0
//! `fs.watch`: what happens to a file or a folder, as a stream of events. The system tells in its
//! own way and often several times; the events of a short moment are put together and each is told
//! once. The watcher lives with the stream: when the page closes the stream or the document goes
//! away, the watch ends.
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use alef_core::{
    registry::{command::Reply, context::CallContext},
    session::streams::StreamWriter,
    AlefError, ErrorCode,
};
use notify::{
    event::{ModifyKind, RenameMode},
    Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
};
use tokio::sync::mpsc;

use super::{
    meta::{
        dto::{WatchEvent, WatchKind},
        fault::coded,
    },
    space::Place,
};
use crate::json;

/// Events of this long a moment are one batch.
const DEBOUNCE: Duration = Duration::from_millis(60);
/// What may wait for the stream to take it before events are given up.
const QUEUE: usize = 1024;
const ROOT_CHECK: Duration = Duration::from_secs(3);

/// What one system event says, in terms of the places the application knows.
fn told(place: &Place, event: &Event) -> Vec<WatchEvent> {
    let show = |path: &Path| {
        place
            .shown_path(path)
            .map(|p| p.to_string_lossy().into_owned())
    };
    let one = |kind: WatchKind, path: &PathBuf| {
        show(path).map(|path| WatchEvent {
            kind,
            path,
            to: None,
        })
    };
    match &event.kind {
        EventKind::Create(_) => event
            .paths
            .iter()
            .filter_map(|p| one(WatchKind::Create, p))
            .collect(),
        EventKind::Remove(_) => event
            .paths
            .iter()
            .filter_map(|p| one(WatchKind::Remove, p))
            .collect(),
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => match event.paths.as_slice() {
            [from, to] => match (show(from), show(to)) {
                (Some(path), Some(to)) => vec![WatchEvent {
                    kind: WatchKind::Rename,
                    path,
                    to: Some(to),
                }],
                (Some(path), None) => vec![WatchEvent {
                    kind: WatchKind::Remove,
                    path,
                    to: None,
                }],
                (None, Some(path)) => vec![WatchEvent {
                    kind: WatchKind::Create,
                    path,
                    to: None,
                }],
                (None, None) => Vec::new(),
            },
            _ => Vec::new(),
        },
        EventKind::Modify(ModifyKind::Name(RenameMode::From)) => event
            .paths
            .iter()
            .filter_map(|p| one(WatchKind::Rename, p))
            .collect(),
        EventKind::Modify(ModifyKind::Name(RenameMode::To)) => event
            .paths
            .iter()
            .filter_map(|p| one(WatchKind::Create, p))
            .collect(),
        EventKind::Modify(ModifyKind::Metadata(_)) => event
            .paths
            .iter()
            .filter_map(|p| one(WatchKind::Attrib, p))
            .collect(),
        EventKind::Modify(_) | EventKind::Any | EventKind::Other => event
            .paths
            .iter()
            .filter_map(|p| one(WatchKind::Modify, p))
            .collect(),
        EventKind::Access(_) => Vec::new(),
    }
}

/// Starts the watch of `place` and answers with the stream of its events.
pub(super) async fn start(
    ctx: &CallContext,
    place: Place,
    recursive: bool,
) -> Result<Reply, AlefError> {
    let (events, arrived) = mpsc::channel::<notify::Result<Event>>(QUEUE);
    let lost = Arc::new(AtomicBool::new(false));
    let marker = lost.clone();
    let target = place.clone();
    let mode = if recursive {
        RecursiveMode::Recursive
    } else {
        RecursiveMode::NonRecursive
    };
    let watched = super::blocking(move || {
        let mut watcher = RecommendedWatcher::new(
            move |event| {
                if events.try_send(event).is_err() {
                    marker.store(true, Ordering::SeqCst);
                }
            },
            Config::default(),
        )
        .map_err(|_| coded(ErrorCode::NotAvailable))?;
        target.prepare().map_err(super::meta::fault::fault)?;
        // What is not there is told as such, whatever the watcher of the platform says.
        std::fs::metadata(&target.real).map_err(super::meta::fault::fault)?;
        watcher
            .watch(&target.real, mode)
            .map_err(|error| match error.kind {
                notify::ErrorKind::PathNotFound => coded(ErrorCode::NotFound),
                notify::ErrorKind::MaxFilesWatch => coded(ErrorCode::Busy),
                _ => coded(ErrorCode::NotAvailable),
            })?;
        Ok(watcher)
    })
    .await?;
    let (writer, id) = ctx.streams().open_outgoing();
    // The stream owns the watcher; dropping the detached pump cancels it.
    tokio::spawn(async move {
        pump(writer, place, arrived, lost, watched).await;
    });
    json(&serde_json::json!({ "stream": id.0 }))
}

async fn pump<W: Send + 'static>(
    writer: StreamWriter,
    place: Place,
    arrived: mpsc::Receiver<notify::Result<Event>>,
    lost: Arc<AtomicBool>,
    watched: W,
) {
    pump_with_check(writer, place, arrived, lost, watched, ROOT_CHECK).await;
}

async fn pump_with_check<W: Send + 'static>(
    writer: StreamWriter,
    place: Place,
    mut arrived: mpsc::Receiver<notify::Result<Event>>,
    lost: Arc<AtomicBool>,
    watched: W,
    root_check: Duration,
) {
    let root = place.real.clone();
    let shown = place.shown.to_string_lossy().into_owned();
    let mut checks = tokio::time::interval_at(tokio::time::Instant::now() + root_check, root_check);
    checks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut writer = Some(writer);
    let run = async {
        while let Some(w) = writer.as_mut() {
            let first = tokio::select! {
                _ = w.closed() => break,
                _ = checks.tick() => {
                    let root = root.clone();
                    if !tokio::task::spawn_blocking(move || std::fs::metadata(&root).is_ok()).await.unwrap_or(false) {
                        if let Some(writer) = writer.take() {
                            writer.error(coded(ErrorCode::NotFound));
                        }
                        return;
                    }
                    continue;
                },
                event = arrived.recv() => match event {
                    Some(event) => event,
                    None => {
                        let root = root.clone();
                        if !tokio::task::spawn_blocking(move || std::fs::metadata(&root).is_ok()).await.unwrap_or(false) {
                            if let Some(writer) = writer.take() {
                                writer.error(coded(ErrorCode::NotFound));
                            }
                            return;
                        }
                        break;
                    }
                },
            };
            let mut batch = told_all(&place, [first], &shown);
            let moment = tokio::time::sleep(DEBOUNCE);
            tokio::pin!(moment);
            while let Some(w) = writer.as_mut() {
                tokio::select! {
                    _ = w.closed() => break,
                    () = &mut moment => break,
                    more = arrived.recv() => match more {
                        Some(event) => batch.extend(told_all(&place, [event], &shown)),
                        None => {
                            let root = root.clone();
                            if !tokio::task::spawn_blocking(move || std::fs::metadata(&root).is_ok()).await.unwrap_or(false) {
                                if let Some(w) = writer.take() {
                                    w.error(coded(ErrorCode::NotFound));
                                }
                                return;
                            }
                            break;
                        },
                    },
                }
            }
            let Some(w) = writer.as_mut() else {
                break;
            };
            for event in tidy(batch, lost.swap(false, Ordering::SeqCst), &shown) {
                if w.send_json(serde_json::to_value(&event).unwrap_or_default())
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
    };
    run.await;
    let _ = tokio::task::spawn_blocking(move || drop(watched)).await;
}

/// The events of a moment: each told once, and a call to look again when events were lost.
fn tidy(batch: Vec<WatchEvent>, lost: bool, shown: &str) -> Vec<WatchEvent> {
    let mut told: Vec<WatchEvent> = Vec::new();
    let mut last: HashMap<String, usize> = HashMap::new();
    let overflow = lost.then(|| WatchEvent {
        kind: WatchKind::Overflow,
        path: shown.to_owned(),
        to: None,
    });
    for event in batch.into_iter().chain(overflow) {
        if last
            .get(&event.path)
            .is_some_and(|index| told.get(*index) == Some(&event))
        {
            continue;
        }
        let idx = told.len();
        last.insert(event.path.clone(), idx);
        if let Some(to) = &event.to {
            last.insert(to.clone(), idx);
        }
        told.push(event);
    }
    told
}

fn told_all(
    place: &Place,
    events: impl IntoIterator<Item = notify::Result<Event>>,
    shown: &str,
) -> Vec<WatchEvent> {
    events
        .into_iter()
        .flat_map(|event| match event {
            Ok(event) if event.need_rescan() => vec![WatchEvent {
                kind: WatchKind::Overflow,
                path: shown.to_owned(),
                to: None,
            }],
            Ok(event) => told(place, &event),
            Err(_) => vec![WatchEvent {
                kind: WatchKind::Overflow,
                path: shown.to_owned(),
                to: None,
            }],
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use alef_core::protocol::frame::Frame;
    use notify::{
        event::{AccessKind, CreateKind, DataChange, Flag, MetadataKind, RemoveKind},
        Error as NotifyError,
    };

    use super::*;
    use std::{future::Future, thread::ThreadId};
    use tokio::sync::oneshot;

    struct DropSignalWatcher {
        watcher: Option<RecommendedWatcher>,
        dropped: Option<oneshot::Sender<ThreadId>>,
    }

    impl Drop for DropSignalWatcher {
        fn drop(&mut self) {
            drop(self.watcher.take());
            if let Some(dropped) = self.dropped.take() {
                let _ = dropped.send(std::thread::current().id());
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn idle_stream_close_releases_real_watcher_on_blocking_thread() {
        let dir = tempfile::tempdir().expect("create watch directory");
        let root = dir.path().to_path_buf();
        let (arrived_tx, arrived) = mpsc::channel(QUEUE);
        let watched_root = root.clone();
        let (dropped_tx, dropped_rx) = oneshot::channel();
        let watched = tokio::time::timeout(
            Duration::from_secs(10),
            super::super::blocking(move || {
                let mut watcher = RecommendedWatcher::new(
                    move |event| {
                        let _ = arrived_tx.try_send(event);
                    },
                    Config::default(),
                )
                .expect("create real watcher");
                watcher
                    .watch(&watched_root, RecursiveMode::NonRecursive)
                    .expect("watch directory");
                Ok(DropSignalWatcher {
                    watcher: Some(watcher),
                    dropped: Some(dropped_tx),
                })
            }),
        )
        .await
        .expect("setup completes")
        .expect("register real watcher");
        let place = Place::for_test(root.clone(), root, None);
        let hub = alef_core::session::streams::StreamHub::new(512, 256);
        let (writer, id) = hub.open_outgoing();
        let caller = std::thread::current().id();
        let (polled_tx, polled_rx) = oneshot::channel();
        let mut pump_task = tokio::spawn(async move {
            let mut future = Box::pin(pump(
                writer,
                place,
                arrived,
                Arc::new(AtomicBool::new(false)),
                watched,
            ));
            let mut signal = Some(polled_tx);
            std::future::poll_fn(|cx| {
                let result = future.as_mut().poll(cx);
                if result.is_pending() {
                    if let Some(tx) = signal.take() {
                        let _ = tx.send(());
                    }
                }
                result
            })
            .await
        });
        match tokio::time::timeout(Duration::from_secs(10), polled_rx).await {
            Ok(Ok(())) => {}
            _ => {
                pump_task.abort();
                let _ = pump_task.await;
                panic!("pump did not start");
            }
        }
        hub.close(id).expect("close stream");
        match tokio::time::timeout(Duration::from_secs(10), &mut pump_task).await {
            Ok(result) => result.expect("pump task succeeded"),
            Err(_) => {
                pump_task.abort();
                let _ = pump_task.await;
                panic!("pump did not stop");
            }
        }
        let drop_thread = tokio::time::timeout(Duration::from_secs(10), dropped_rx)
            .await
            .expect("watcher dropped")
            .expect("drop signal");
        assert_ne!(
            drop_thread, caller,
            "watcher must be destroyed off the async thread"
        );
    }

    fn event(kind: EventKind, paths: &[&Path]) -> Event {
        paths.iter().fold(Event::new(kind), |event, path| {
            event.add_path(path.to_path_buf())
        })
    }

    fn happened(kind: WatchKind, path: &Path, to: Option<&Path>) -> WatchEvent {
        WatchEvent {
            kind,
            path: path.to_string_lossy().into_owned(),
            to: to.map(|to| to.to_string_lossy().into_owned()),
        }
    }

    #[test]
    fn what_the_system_tells_is_told_in_the_names_of_the_application() {
        let base = std::env::temp_dir();
        let (shown, real) = (base.join("shown"), base.join("real"));
        let place = Place::for_test(shown.clone(), real.clone(), None);
        let (a, b) = (real.join("a.txt"), real.join("b.txt"));
        let (name_a, name_b) = (shown.join("a.txt"), shown.join("b.txt"));
        let rename = |mode| EventKind::Modify(ModifyKind::Name(mode));
        let cases = [
            (
                event(EventKind::Create(CreateKind::File), &[&a]),
                vec![happened(WatchKind::Create, &name_a, None)],
            ),
            (
                event(EventKind::Remove(RemoveKind::File), &[&a]),
                vec![happened(WatchKind::Remove, &name_a, None)],
            ),
            (
                event(
                    EventKind::Modify(ModifyKind::Data(DataChange::Content)),
                    &[&a],
                ),
                vec![happened(WatchKind::Modify, &name_a, None)],
            ),
            (
                event(
                    EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
                    &[&a],
                ),
                vec![happened(WatchKind::Attrib, &name_a, None)],
            ),
            (
                event(EventKind::Any, &[&a]),
                vec![happened(WatchKind::Modify, &name_a, None)],
            ),
            (
                event(rename(RenameMode::Both), &[&a, &b]),
                vec![happened(WatchKind::Rename, &name_a, Some(&name_b))],
            ),
            (
                event(rename(RenameMode::From), &[&a]),
                vec![happened(WatchKind::Rename, &name_a, None)],
            ),
            (
                event(rename(RenameMode::To), &[&b]),
                vec![happened(WatchKind::Create, &name_b, None)],
            ),
            (event(EventKind::Access(AccessKind::Any), &[&a]), Vec::new()),
        ];
        for (system, expected) in cases {
            assert_eq!(told(&place, &system), expected, "{:?}", system.kind);
        }
    }

    #[test]
    fn a_stand_in_tells_only_what_happens_inside_it() {
        let base = std::env::temp_dir();
        let (shown, real) = (base.join("shown"), base.join("real"));
        let place = Place::for_test(shown.clone(), real.clone(), Some(base.join("root")));
        let (inside, other) = (real.join("a.txt"), base.join("elsewhere").join("b.txt"));
        let both = EventKind::Modify(ModifyKind::Name(RenameMode::Both));
        let leaves = told(&place, &event(both, &[&inside, &other]));
        assert_eq!(
            leaves,
            vec![happened(WatchKind::Remove, &shown.join("a.txt"), None)]
        );
        let arrives = told(&place, &event(both, &[&other, &inside]));
        assert_eq!(
            arrives,
            vec![happened(WatchKind::Create, &shown.join("a.txt"), None)]
        );
        assert!(told(&place, &event(both, &[&other, &other])).is_empty());
        assert!(told(
            &place,
            &event(EventKind::Create(CreateKind::File), &[&other])
        )
        .is_empty());
    }

    #[test]
    fn a_real_place_tells_a_path_in_another_spelling_as_it_came() {
        let base = std::env::temp_dir();
        let place = Place::for_test(base.join("shown"), base.join("real"), None);
        let other = base.join("elsewhere").join("c.txt");
        let got = told(
            &place,
            &event(EventKind::Create(CreateKind::File), &[&other]),
        );
        assert_eq!(got, vec![happened(WatchKind::Create, &other, None)]);
    }

    #[test]
    fn tidy_preserves_create_remove_create_order() {
        let path = Path::new("a");
        let batch = vec![
            happened(WatchKind::Create, path, None),
            happened(WatchKind::Remove, path, None),
            happened(WatchKind::Create, path, None),
        ];
        assert_eq!(tidy(batch.clone(), false, "shown"), batch);
    }

    #[test]
    fn tidy_preserves_back_and_forth_rename_order() {
        let (a, b) = (Path::new("a"), Path::new("b"));
        let batch = vec![
            happened(WatchKind::Rename, a, Some(b)),
            happened(WatchKind::Rename, b, Some(a)),
            happened(WatchKind::Rename, a, Some(b)),
        ];
        assert_eq!(tidy(batch.clone(), false, "shown"), batch);
    }

    #[test]
    fn tidy_preserves_create_remove_order() {
        let path = Path::new("a");
        let batch = vec![
            happened(WatchKind::Create, path, None),
            happened(WatchKind::Remove, path, None),
        ];
        assert_eq!(tidy(batch.clone(), false, "shown"), batch);
    }

    #[test]
    fn tidy_collapses_adjacent_duplicates_only() {
        let path = Path::new("a");
        let first = happened(WatchKind::Create, path, None);
        let remove = happened(WatchKind::Remove, path, None);
        assert_eq!(
            tidy(
                vec![first.clone(), first.clone(), remove.clone(), first.clone()],
                false,
                "shown"
            ),
            vec![first.clone(), remove, first]
        );
    }

    #[test]
    fn told_all_turns_rescan_and_errors_into_overflow() {
        let root = PathBuf::from("root");
        let place = Place::for_test(root.clone(), root, None);
        let rescan = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        let events = told_all(
            &place,
            [Ok(rescan), Err(NotifyError::generic("overflow"))],
            "shown",
        );
        assert_eq!(
            events,
            vec![happened(WatchKind::Overflow, Path::new("shown"), None); 2]
        );
    }

    #[tokio::test]
    async fn missing_root_ends_stream_with_error() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let root = dir.path().to_path_buf();
        dir.close().expect("remove temp dir");
        let place = Place::for_test(root.clone(), root, None);
        let (_tx, arrived) = mpsc::channel(QUEUE);
        let hub = alef_core::session::streams::StreamHub::new(512, 256);
        let (writer, id) = hub.open_outgoing();
        let mut reader = hub.reader(id).expect("outgoing reader");
        tokio::spawn(pump_with_check(
            writer,
            place,
            arrived,
            Arc::new(AtomicBool::new(false)),
            (),
            Duration::from_millis(10),
        ));
        let result = tokio::time::timeout(Duration::from_secs(5), reader.next_frame()).await;
        // Not the `closed` a dropped writer leaves: the pump itself says the folder is gone.
        assert!(
            matches!(
                result,
                Ok(Some(Frame::Error(error))) if error.code == alef_core::ErrorCode::NotFound
            ),
            "stream should say that the folder is gone"
        );
    }

    #[test]
    fn the_events_of_a_moment_are_told_once_and_lost_events_call_to_look_again() {
        let base = std::env::temp_dir();
        let (a, b) = (base.join("a"), base.join("b"));
        let first = happened(WatchKind::Modify, &a, None);
        let second = happened(WatchKind::Create, &b, None);
        let batch = vec![first.clone(), second.clone(), first.clone()];
        assert_eq!(
            tidy(batch, false, "shown"),
            vec![first.clone(), second.clone()]
        );
        let overflow = WatchEvent {
            kind: WatchKind::Overflow,
            path: "shown".into(),
            to: None,
        };
        assert_eq!(
            tidy(vec![first.clone()], true, "shown"),
            vec![first, overflow.clone()]
        );
        assert_eq!(tidy(Vec::new(), true, "shown"), vec![overflow]);
        assert!(tidy(Vec::new(), false, "shown").is_empty());
    }
}
