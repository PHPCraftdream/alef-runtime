// SPDX-License-Identifier: MIT OR Apache-2.0
//! Session-owned context menus. Permission checks and all filesystem/platform work happen on the
//! blocking pool; menu resources are reserved before platform allocation.
#[cfg(all(not(windows), not(target_os = "macos")))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(all(not(windows), not(target_os = "macos")))]
use linux as catalog;
#[cfg(target_os = "macos")]
use macos as catalog;
#[cfg(windows)]
mod catalog {
    use alef_core::{AlefError, ErrorCode};
    use std::path::Path;
    pub(super) fn open_with_apps(_: &Path) -> Vec<(String, String)> {
        Vec::new()
    }
    pub(super) fn launch_with(_: &Path, _: &str) -> Result<(), AlefError> {
        Err(AlefError::new(
            ErrorCode::NotFound,
            "Open With is unavailable on Windows fallback",
        ))
    }
}
mod rules;
#[cfg(windows)]
mod windows;
use super::{existing, ShellBackend};
use alef_core::{
    ids::{ResourceId, SessionId},
    registry::{command::Reply, dispatch::Registry},
    security::{
        consent::Decision,
        permissions::{Permission, Reach},
    },
    AlefError, ErrorCode,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    future::Future,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
};

const MAX_OPEN_MENUS_PER_SESSION: usize = 16;

#[derive(Debug, Clone, serde::Serialize)]
pub struct ContextMenuItem {
    pub id: String,
    pub label: String,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub separator: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submenu: Option<Vec<ContextMenuItem>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<Vec<u8>>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenArgs {
    paths: Vec<String>,
    extended: Option<bool>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InvokeArgs {
    handle: u64,
    id: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CloseArgs {
    handle: u64,
}
enum Backend {
    #[cfg(windows)]
    Windows(Arc<windows::StaMenu>),
    Fallback(Arc<dyn ShellBackend>),
}
struct State {
    closed: bool,
    substituted: bool,
    entries: Vec<PathBuf>,
    paths: Vec<PathBuf>,
    originals: Vec<String>,
    items: Vec<ContextMenuItem>,
    backend: Option<Backend>,
    slot: Option<MenuSlot>,
}
type OpenMenuCounts = Arc<Mutex<HashMap<SessionId, usize>>>;
/// Holds one session's open-menu slot and releases it exactly once, however the menu ends.
struct MenuSlot {
    counts: OpenMenuCounts,
    session: SessionId,
}
impl Drop for MenuSlot {
    fn drop(&mut self) {
        let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        match counts.get_mut(&self.session) {
            Some(open) if *open <= 1 => {
                counts.remove(&self.session);
            }
            Some(open) => *open -= 1,
            None => {}
        }
    }
}
#[derive(Clone)]
struct MenuResource(Arc<Mutex<State>>);
impl MenuResource {
    fn close_now(&self) {
        let (backend, slot) = {
            let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
            s.closed = true;
            (s.backend.take(), s.slot.take())
        };
        drop(backend);
        // Releasing the slot outside the state lock decrements the session's open-menu count once.
        drop(slot);
    }
}
impl alef_core::session::Resource for MenuResource {
    fn close(self: Box<Self>) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let this = *self;
        Box::pin(async move {
            let _ = tokio::task::spawn_blocking(move || this.close_now()).await;
        })
    }
}

fn denied() -> AlefError {
    AlefError::new(
        ErrorCode::PermissionDenied,
        "shell.contextMenu permission denied",
    )
}
fn authorized(
    ctx: &alef_core::registry::context::CallContext,
    paths: &[String],
) -> Result<(Vec<PathBuf>, Vec<PathBuf>, bool), AlefError> {
    let mut substituted =
        ctx.permissions
            .check(Permission::ShellContextMenu, None, &ctx.grants())?
            == Decision::Substitute;
    let mut entries = Vec::with_capacity(paths.len());
    let mut targets = Vec::with_capacity(paths.len());
    for path in paths {
        let entry = ctx.permissions.authorize_at(
            Permission::FsRead,
            Some(path),
            &ctx.grants(),
            Reach::Entry,
        )?;
        let entry_path = entry.path;
        if entry.decision == Decision::Substitute {
            substituted = true;
        }
        entries.push(entry_path.clone());
        let target = match ctx
            .permissions
            .authorize(Permission::FsRead, Some(path), &ctx.grants())
        {
            Ok((resolved, decision)) => {
                if decision == Decision::Substitute {
                    substituted = true;
                }
                if decision != Decision::Substitute {
                    existing(&resolved)?;
                }
                resolved
            }
            Err(_)
                if fs::symlink_metadata(&entry_path).is_ok()
                    && matches!(fs::metadata(&entry_path), Err(e) if e.kind() == std::io::ErrorKind::NotFound) =>
            {
                // A dangling link has no reachable target, yet it still exists as an entry.
                existing(&entry_path)?;
                entry_path
            }
            Err(err) => return Err(err),
        };
        targets.push(target);
    }
    if entries.is_empty() {
        return Err(AlefError::new(
            ErrorCode::InvalidArgument,
            "context menu requires at least one path",
        ));
    }
    rules::same_parent(&entries)?;
    Ok((entries, targets, substituted))
}

type MenuOpener = Arc<
    dyn Fn(
            &[PathBuf],
            Arc<dyn ShellBackend>,
            bool,
        ) -> Result<(Vec<ContextMenuItem>, Option<Backend>), AlefError>
        + Send
        + Sync,
>;

fn open_items(
    paths: &[PathBuf],
    shell: Arc<dyn ShellBackend>,
    extended: bool,
) -> Result<(Vec<ContextMenuItem>, Option<Backend>), AlefError> {
    #[cfg(windows)]
    {
        let _ = shell;
        let (menu, items) = windows::StaMenu::open(paths, extended)?;
        Ok((items, Some(Backend::Windows(Arc::new(menu)))))
    }
    #[cfg(not(windows))]
    {
        let _ = extended;
        let items = fallback_items_with(shell.as_ref(), &catalog::open_with_apps, paths);
        Ok((items, Some(Backend::Fallback(shell))))
    }
}
fn plain(id: &str, label: &str) -> ContextMenuItem {
    ContextMenuItem {
        id: id.into(),
        label: label.into(),
        enabled: true,
        checked: None,
        default: None,
        separator: None,
        submenu: None,
        icon: None,
    }
}
fn fallback_items_with(
    shell: &dyn ShellBackend,
    catalog: &dyn Fn(&Path) -> Vec<(String, String)>,
    paths: &[PathBuf],
) -> Vec<ContextMenuItem> {
    let _ = shell;
    let mut items = vec![ContextMenuItem {
        enabled: paths.first().is_some(),
        default: Some(true),
        ..plain("open", "Open")
    }];
    if let Some(path) = paths.first() {
        let apps = catalog(path);
        if !apps.is_empty() {
            items.push(ContextMenuItem {
                submenu: Some(
                    apps.into_iter()
                        .map(|(id, name)| ContextMenuItem {
                            label: format!("Open With ▸ {name}"),
                            ..plain(&format!("open-with:{id}"), "")
                        })
                        .collect(),
                ),
                ..plain("open-with", "Open With ▸")
            })
        }
    }
    items.push(plain(
        "reveal",
        if cfg!(target_os = "macos") {
            "Show in Finder"
        } else {
            "Show in Folder"
        },
    ));
    items.push(ContextMenuItem {
        separator: Some(true),
        ..plain("", "")
    });
    items.push(plain("trash", "Move to Trash"));
    items
}

fn validate_in(
    items: &[ContextMenuItem],
    id: &str,
    inherited_enabled: bool,
) -> Option<(bool, bool)> {
    items.iter().find_map(|item| {
        let enabled = inherited_enabled && item.enabled;
        if item.id == id {
            return Some((
                enabled,
                item.separator == Some(true) || item.submenu.is_some(),
            ));
        }
        item.submenu
            .as_deref()
            .and_then(|children| validate_in(children, id, enabled))
    })
}
fn validate_item(items: &[ContextMenuItem], id: &str) -> Result<(), AlefError> {
    let (enabled, nonleaf) = validate_in(items, id, true)
        .ok_or_else(|| AlefError::new(ErrorCode::InvalidArgument, "unknown menu item id"))?;
    if !enabled || nonleaf {
        return Err(AlefError::new(
            ErrorCode::PermissionDenied,
            "context menu item is not actionable",
        ));
    }
    Ok(())
}
fn invocation_closed() -> AlefError {
    AlefError::new(
        ErrorCode::Closed,
        "session closed during context menu invocation",
    )
}
#[cfg(any(windows, test))]
fn is_delete_verb(verb: Option<&str>) -> bool {
    verb.is_some_and(|v| {
        v.eq_ignore_ascii_case("delete")
            || v.eq_ignore_ascii_case("deleteall")
            || v.eq_ignore_ascii_case("trash")
            || v.eq_ignore_ascii_case("recycle")
            || v.eq_ignore_ascii_case("cut")
            || v.eq_ignore_ascii_case("movetotrash")
    })
}
fn invoke_state(
    state: Arc<Mutex<State>>,
    id: String,
    permissions: Arc<alef_core::security::permissions::PermissionSet>,
    grants: Arc<alef_core::security::permissions::Grants>,
    is_active: impl Fn() -> bool,
) -> Result<(), AlefError> {
    if !is_active() {
        return Err(invocation_closed());
    }
    let s = state.lock().unwrap_or_else(|e| e.into_inner());
    if !is_active() {
        return Err(invocation_closed());
    }
    if s.closed {
        return Err(AlefError::new(ErrorCode::NotFound, "context menu closed"));
    }
    let originals = s.originals.clone();
    let permission_decision = permissions.check(Permission::ShellContextMenu, None, &grants)?;
    if permission_decision != Decision::Allow {
        return Err(denied());
    }
    if s.substituted {
        return Err(denied());
    }
    let spec = rules::parse_id(&id)?;
    validate_item(&s.items, &id)?;
    let entries = s.entries.clone();
    let paths = s.paths.clone();
    // Removing acts on the entries, so a dangling link needs no target; the rest act on the targets.
    let removes = match &spec {
        rules::InvokeSpec::Fallback("trash") => true,
        #[cfg(windows)]
        rules::InvokeSpec::WindowsOffset(offset) => matches!(&s.backend,
            Some(Backend::Windows(menu)) if is_delete_verb(menu.verb(*offset).as_deref())),
        _ => false,
    };
    if removes {
        authorized_from(&permissions, &grants, &entries, true, Reach::Entry)?;
        for entry in &entries {
            permissions.check_tree(Permission::FsWrite, entry)?;
        }
    } else {
        authorized_from(&permissions, &grants, &paths, false, Reach::Through)?;
    }
    let check_paths = paths
        .iter()
        .cloned()
        .chain(originals.iter().map(PathBuf::from))
        .collect::<Vec<_>>();
    if !is_active() {
        return Err(invocation_closed());
    }
    match s
        .backend
        .as_ref()
        .ok_or_else(|| AlefError::new(ErrorCode::NotFound, "context menu closed"))?
    {
        #[cfg(windows)]
        Backend::Windows(menu) => {
            if let rules::InvokeSpec::WindowsOffset(offset) = spec {
                menu.invoke(offset, &check_paths, permissions.context_menu_runas())
            } else {
                Err(AlefError::new(
                    ErrorCode::InvalidArgument,
                    "invalid Windows command",
                ))
            }
        }
        Backend::Fallback(shell) => match spec {
            rules::InvokeSpec::Fallback("open") => {
                rules::verb_refused("open", &check_paths, false)?;
                paths.iter().try_for_each(|p| shell.open_path(p))
            }
            rules::InvokeSpec::Fallback("reveal") => shell.show_in_folder(&paths[0]),
            rules::InvokeSpec::Fallback("trash") => entries.iter().try_for_each(|p| shell.trash(p)),
            rules::InvokeSpec::OpenWith(app) => {
                rules::verb_refused("open-with", &check_paths, false)?;
                paths.iter().try_for_each(|p| catalog::launch_with(p, &app))
            }
            _ => Err(AlefError::new(
                ErrorCode::InvalidArgument,
                "unknown menu item id",
            )),
        },
    }
}
fn authorized_from(
    p: &alef_core::security::permissions::PermissionSet,
    g: &alef_core::security::permissions::Grants,
    paths: &[PathBuf],
    write: bool,
    reach: Reach,
) -> Result<(), AlefError> {
    p.check(Permission::ShellContextMenu, None, g)?;
    for path in paths {
        let rechecked = p.authorize_at(
            if write {
                Permission::FsWrite
            } else {
                Permission::FsRead
            },
            Some(&path.to_string_lossy()),
            g,
            reach,
        )?;
        if rechecked.path != *path {
            return Err(denied());
        }
        if rechecked.decision != Decision::Allow {
            return Err(denied());
        }
        existing(path)?;
    }
    Ok(())
}

pub(crate) fn register(
    registry: &mut Registry,
    shell: Arc<dyn ShellBackend>,
) -> Result<(), AlefError> {
    let permission_executor = Arc::new(alef_core::session::executor::BlockingExecutor::new(
        NonZeroUsize::new(64).unwrap(),
    ));
    let work_executor = Arc::new(alef_core::session::executor::BlockingExecutor::new(
        NonZeroUsize::new(64).unwrap(),
    ));
    register_with(
        registry,
        shell,
        Arc::new(open_items),
        permission_executor,
        work_executor,
    )
}

fn register_with(
    registry: &mut Registry,
    shell: Arc<dyn ShellBackend>,
    opener: MenuOpener,
    permission_executor: Arc<alef_core::session::executor::BlockingExecutor>,
    work_executor: Arc<alef_core::session::executor::BlockingExecutor>,
) -> Result<(), AlefError> {
    let open_executor = work_executor.clone();
    let open_counts: OpenMenuCounts = Arc::new(Mutex::new(HashMap::new()));
    registry
        .command::<OpenArgs>("shell.contextMenu")?
        .handler(move |ctx, args| {
            let opener = opener.clone();
            let permission_executor = permission_executor.clone();
            let work_executor = open_executor.clone();
            let shell = shell.clone();
            let open_counts = open_counts.clone();
            async move {
                let transaction = tokio::spawn(async move {
                    let paths = args.paths.clone();
                    let originals = args.paths;
                    let extended = args.extended.unwrap_or(false);
                    let session_id = ctx.session.id();
                    let slot = {
                        let mut counts =
                            open_counts.lock().unwrap_or_else(|e| e.into_inner());
                        let count = counts.entry(session_id).or_insert(0);
                        if *count >= MAX_OPEN_MENUS_PER_SESSION {
                            return Err(AlefError::new(
                                ErrorCode::Busy,
                                "shell.contextMenu: too many open menus in this session",
                            ));
                        }
                        *count += 1;
                        MenuSlot {
                            counts: open_counts.clone(),
                            session: session_id,
                        }
                    };
                    let state = Arc::new(Mutex::new(State {
                        closed: false,
                        substituted: false,
                        entries: Vec::new(),
                        paths: Vec::new(),
                        originals: Vec::new(),
                        items: Vec::new(),
                        backend: None,
                        slot: Some(slot),
                    }));
                    let handle = ctx
                        .resources()
                        .insert(Box::new(MenuResource(state.clone())))?;

                    // This transaction survives caller cancellation; on success the resource remains session-owned.
                    let result = async {
                        let ctx2 = ctx.clone();
                        let (entries, canonical, substituted) = permission_executor
                            .submit(move || authorized(&ctx2, &paths))?
                            .result()
                            .await??;
                        let work_state = state.clone();
                        let session = ctx.session.clone();
                        let items = work_executor
                            .submit(move || {
                                if !session.is_open() {
                                    return Err(AlefError::new(
                                        ErrorCode::Closed,
                                        "session closed during menu creation",
                                    ));
                                }
                                if work_state.lock().unwrap_or_else(|e| e.into_inner()).closed {
                                    return Err(AlefError::new(
                                        ErrorCode::Closed,
                                        "menu closed during creation",
                                    ));
                                }
                                let (items, backend) = if substituted {
                                    (Vec::new(), None)
                                } else {
                                    opener(&entries, shell, extended)?
                                };
                                let mut state =
                                    work_state.lock().unwrap_or_else(|e| e.into_inner());
                                if state.closed || !session.is_open() {
                                    drop(state);
                                    drop(backend);
                                    return Err(AlefError::new(
                                        ErrorCode::Closed,
                                        "menu closed during creation",
                                    ));
                                }
                                state.entries = entries;
                                state.paths = canonical;
                                state.originals = originals;
                                state.items = items.clone();
                                state.backend = backend;
                                state.substituted = substituted;
                                Ok(items)
                            })?
                            .result()
                            .await??;
                        if !ctx.session.is_open() {
                            return Err(AlefError::new(
                                ErrorCode::Closed,
                                "session closed during menu creation",
                            ));
                        }
                        Ok(items)
                    }
                    .await;
                    if result.is_err() {
                        let _ = ctx.resources().remove(handle);
                    }
                    result.map(|items| Reply::Json(json!({"handle":handle.0,"items":items})))
                });
                transaction
                    .await
                    .map_err(|e| AlefError::new(ErrorCode::Internal, e.to_string()))?
            }
        })?;
    let invoke_executor = work_executor.clone();
    registry
        .command::<InvokeArgs>("shell.contextMenu.invoke")?
        .handler(move |ctx, args| {
            let work_executor = invoke_executor.clone();
            async move {
                let menu = ctx
                    .resources()
                    .with_as::<MenuResource, _>(ResourceId(args.handle), Clone::clone)?;
                let p = ctx.permissions.clone();
                let g = ctx.grants();
                let session = ctx.session.clone();
                let cancel = ctx.cancel().clone();
                work_executor
                    .submit(move || {
                        invoke_state(menu.0, args.id, p, g, move || {
                            session.is_open() && !cancel.is_cancelled()
                        })
                    })?
                    .result()
                    .await??;
                Ok(Reply::Json(Value::Null))
            }
        })?;
    registry
        .command::<CloseArgs>("shell.contextMenu.close")?
        .handler(|ctx, args| async move {
            let menu = ctx
                .resources()
                .with_as::<MenuResource, _>(ResourceId(args.handle), Clone::clone)?;
            let copy = menu.clone();
            tokio::task::spawn_blocking(move || copy.close_now())
                .await
                .map_err(|e| AlefError::new(ErrorCode::Internal, e.to_string()))?;
            ctx.resources().remove(ResourceId(args.handle))?;
            Ok(Reply::Json(Value::Null))
        })?;
    Ok(())
}

#[cfg(test)]
#[path = "registry_tests.rs"]
mod registry_tests;
#[cfg(test)]
#[path = "tests.rs"]
mod tests;

#[cfg(test)]
mod open_menu_limit_tests {
    use super::tests::{permissions, Fake};
    use super::*;
    use alef_core::{
        protocol::Limits,
        registry::{command::Reply, context::CallContext, dispatch::Registry},
        session::{executor::BlockingExecutor, SessionManager, TokenSource},
    };
    use std::{
        num::NonZeroUsize,
        time::Duration,
    };

    fn opener() -> MenuOpener {
        Arc::new(|_, shell, _| {
            Ok((
                fallback_items_with(shell.as_ref(), &|_| Vec::new(), &[PathBuf::from("x.txt")]),
                Some(Backend::Fallback(shell)),
            ))
        })
    }
    fn handle(reply: Reply) -> u64 {
        match reply {
            Reply::Json(value) => value["handle"].as_u64().expect("menu handle"),
            _ => panic!("expected JSON response"),
        }
    }
    async fn open(registry: &Registry, ctx: &CallContext, file: &PathBuf) -> Result<u64, AlefError> {
        registry
            .dispatch("shell.contextMenu", ctx.clone(), json!({"paths": [file]}))
            .await
            .map(handle)
    }

    #[tokio::test]
    async fn open_menus_are_limited_per_session_and_released_on_close() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("note.txt");
        std::fs::write(&file, b"").unwrap();
        let mut registry = Registry::default();
        register_with(
            &mut registry,
            Arc::new(Fake::default()),
            opener(),
            Arc::new(BlockingExecutor::new(NonZeroUsize::new(64).unwrap())),
            Arc::new(BlockingExecutor::new(NonZeroUsize::new(64).unwrap())),
        )
        .unwrap();
        let manager = SessionManager::new(
            Arc::new(|| "limit-test-session".into()) as TokenSource,
            Limits::default(),
        );
        let first = tokio::time::timeout(Duration::from_secs(10), manager.begin_document(1))
            .await
            .unwrap();
        let second = tokio::time::timeout(Duration::from_secs(10), manager.begin_document(2))
            .await
            .unwrap();
        let ctx = CallContext::new(first, permissions(root.path(), true, true, true));
        let other = CallContext::new(second, permissions(root.path(), true, true, true));
        let mut handles = Vec::new();
        for _ in 0..MAX_OPEN_MENUS_PER_SESSION {
            handles.push(open(&registry, &ctx, &file).await.unwrap());
        }
        let err = open(&registry, &ctx, &file).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Busy);
        assert_eq!(
            err.message,
            "shell.contextMenu: too many open menus in this session"
        );
        assert_eq!(ctx.resources().len(), MAX_OPEN_MENUS_PER_SESSION);
        // Another session keeps its own quota and is not blocked by the first session's menus.
        let other_handle = open(&registry, &other, &file).await.unwrap();
        registry
            .dispatch(
                "shell.contextMenu.close",
                other.clone(),
                json!({"handle": other_handle}),
            )
            .await
            .unwrap();
        // Closing one menu frees one slot in the first session.
        registry
            .dispatch(
                "shell.contextMenu.close",
                ctx.clone(),
                json!({"handle": handles[0]}),
            )
            .await
            .unwrap();
        assert_eq!(ctx.resources().len(), MAX_OPEN_MENUS_PER_SESSION - 1);
        let replacement = open(&registry, &ctx, &file).await.unwrap();
        handles[0] = replacement;
        for menu in handles {
            registry
                .dispatch(
                    "shell.contextMenu.close",
                    ctx.clone(),
                    json!({"handle": menu}),
                )
                .await
                .unwrap();
        }
        assert_eq!(ctx.resources().len(), 0);
    }
}
