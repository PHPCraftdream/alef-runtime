// SPDX-License-Identifier: MIT OR Apache-2.0
//! The Linux broker tray: an org.kde.StatusNotifierItem with a com.canonical.dbusmenu
//! of three fixed items with a separator, exported on the session bus and registered at
//! org.kde.StatusNotifierWatcher. A minimal standalone reimplementation of
//! `ui/integration/tray/linux` (whose backends are bound to the document `Owner`
//! and to per-window menu plans): no GTK, one static item, no re-registration.
//! Without a session bus or a watcher host `run` fails with `Unsupported` at once;
//! when the watcher disappears the loop reports an error.

use super::{pure, Prepared, Shutdown};
use crate::ui::integration::tray_pure;
use crossbeam_channel::{bounded, Select, TryRecvError};
use std::{
    io,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use zbus::{
    connection::Connection, object_server::ObjectServer, proxy, ObjectPath, OwnedVariant,
    Structure, Variant,
};

const ITEM_PATH: &str = "/org/alef/broker/StatusNotifierItem";
const MENU_PATH: &str = "/org/alef/broker/StatusNotifierItem/menu";
const POLL: Duration = Duration::from_secs(2);
const CLICKS: usize = 64;
/// dbusmenu id of the separator between Settings and Quit; never clickable.
const SEPARATOR_ITEM: i32 = 4;

/// How the worker obtains its session-bus connection; tests substitute a
/// connector that fails without a bus, so nothing waits on the real environment.
pub(crate) type Connector = fn() -> Result<Connection, zbus::Error>;

#[proxy(
    interface = "org.kde.StatusNotifierWatcher",
    default_service = "org.kde.StatusNotifierWatcher",
    default_path = "/StatusNotifierWatcher"
)]
trait Watcher {
    /// The SNI convention: the argument is the object path of the item.
    fn register_status_notifier_item(&self, service: &str) -> zbus::Result<()>;

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> zbus::Result<bool>;
}

/// Connects to the session bus and requires a watcher host, like the app tray.
fn connect() -> Result<Connection, zbus::Error> {
    zbus::block_on(async {
        let conn = Connection::session().await?;
        let watcher = WatcherProxy::new(&conn).await?;
        if !watcher.is_status_notifier_host_registered().await? {
            return Err(zbus::Error::Failure("no SNI host".into()));
        }
        Ok(conn)
    })
}

struct ItemState {
    tooltip: String,
    pixmap: (i32, i32, Vec<u8>),
    menu_path: ObjectPath<'static>,
}

struct ItemIface {
    state: Arc<Mutex<ItemState>>,
}

/// The menu labels in the configured language: Apps, Settings, Quit.
#[derive(Clone)]
struct Labels {
    apps: String,
    settings: String,
    quit: String,
}

struct MenuIface {
    clicks: crossbeam_channel::Sender<i32>,
    labels: Arc<Mutex<Labels>>,
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl ItemIface {
    #[zbus(property)]
    fn category(&self) -> &'static str {
        "ApplicationStatus"
    }

    #[zbus(property)]
    fn id(&self) -> &'static str {
        "alef-broker"
    }

    #[zbus(property)]
    fn status(&self) -> &'static str {
        "Active"
    }

    #[zbus(property)]
    fn icon_name(&self) -> &'static str {
        ""
    }

    /// `a(iiay)`: width, height and ARGB32 rows per the SNI spec.
    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        vec![self.state.lock().expect("item state").pixmap.clone()]
    }

    /// `(sa(iiay)ss)`: icon name, pixmaps, title and description.
    #[zbus(property)]
    fn tool_tip(&self) -> (String, Vec<(i32, i32, Vec<u8>)>, String, String) {
        let state = self.state.lock().expect("item state");
        (
            String::new(),
            vec![state.pixmap.clone()],
            state.tooltip.clone(),
            String::new(),
        )
    }

    #[zbus(property)]
    fn menu(&self) -> ObjectPath<'static> {
        self.state.lock().expect("item state").menu_path.clone()
    }

    fn activate(&self, _x: i32, _y: i32) {}

    fn context_menu(&self, _x: i32, _y: i32) {}

    fn secondary_activate(&self, _x: i32, _y: i32) {}

    fn scroll(&self, _delta: i32, _orientation: &str) {}
}

/// The dbusmenu layout wire type: `(ia{sv}av)`, children boxed in variants.
#[derive(serde::Serialize, zbus::Type)]
struct LayoutNode(
    i32,
    std::collections::HashMap<String, OwnedVariant>,
    Vec<OwnedVariant>,
);

fn owned(value: Variant<'static>) -> Result<OwnedVariant, zbus::Error> {
    OwnedVariant::try_from(value)
}

fn props(label: &str) -> std::collections::HashMap<String, OwnedVariant> {
    let mut map = std::collections::HashMap::new();
    let mut put = |key: &str, value: Variant<'static>| {
        if let Ok(value) = owned(value) {
            map.insert(key.to_owned(), value);
        }
    };
    put("label", Variant::from(label.to_owned()));
    put("enabled", Variant::from(true));
    put("visible", Variant::from(true));
    put("type", Variant::from("standard"));
    map
}

fn separator_props() -> std::collections::HashMap<String, OwnedVariant> {
    let mut map = std::collections::HashMap::new();
    if let Ok(value) = owned(Variant::from("separator".to_owned())) {
        map.insert("type".to_owned(), value);
    }
    map
}

fn leaf(id: i32, label: &str) -> Result<OwnedVariant, zbus::Error> {
    owned(Variant::from(Structure::from((
        id,
        props(label),
        Vec::<OwnedVariant>::new(),
    ))))
}

fn separator(id: i32) -> Result<OwnedVariant, zbus::Error> {
    owned(Variant::from(Structure::from((
        id,
        separator_props(),
        Vec::<OwnedVariant>::new(),
    ))))
}

fn layout(labels: &Labels) -> Result<LayoutNode, zbus::Error> {
    let show = leaf(pure::SHOW_APPS_ITEM, &labels.apps)?;
    let settings = leaf(pure::SHOW_SETTINGS_ITEM, &labels.settings)?;
    // The separator carries an id too (ids must be unique); it never clicks.
    let separator = separator(SEPARATOR_ITEM)?;
    let quit = leaf(pure::QUIT_ITEM, &labels.quit)?;
    Ok(LayoutNode(
        0,
        props(""),
        vec![show, settings, separator, quit],
    ))
}

fn failed(error: zbus::Error) -> zbus::fdo::Error {
    zbus::fdo::Error::Failed(error.to_string())
}

#[zbus::interface(name = "com.canonical.dbusmenu")]
impl MenuIface {
    fn get_layout(
        &self,
        parent_id: i32,
        _recursion_depth: i32,
        _property_names: Vec<String>,
    ) -> zbus::fdo::Result<(u32, LayoutNode)> {
        if parent_id != 0 {
            return Err(zbus::fdo::Error::Failed("no such menu id".into()));
        }
        let labels = self.labels.lock().expect("menu labels");
        Ok((1, layout(&labels).map_err(failed)?))
    }

    /// Per the dbusmenu spec: `(u revision, a(ia{sv}))`.
    fn get_group_properties(
        &self,
        ids: Vec<i32>,
        _property_names: Vec<String>,
    ) -> zbus::fdo::Result<(
        u32,
        Vec<(i32, std::collections::HashMap<String, OwnedVariant>)>,
    )> {
        let labels = self.labels.lock().expect("menu labels");
        let nodes = ids
            .iter()
            .filter(|id| {
                **id == pure::SHOW_APPS_ITEM
                    || **id == pure::SHOW_SETTINGS_ITEM
                    || **id == pure::QUIT_ITEM
            })
            .map(|id| {
                (
                    *id,
                    props(match *id {
                        pure::SHOW_APPS_ITEM => &labels.apps,
                        pure::SHOW_SETTINGS_ITEM => &labels.settings,
                        _ => &labels.quit,
                    }),
                )
            })
            .collect();
        Ok((1, nodes))
    }

    fn about_to_show(&self, _item_id: i32) -> bool {
        false // the layout is static
    }

    fn event(&self, item_id: i32, event_id: &str, _data: Variant<'_>, _timestamp: u32) {
        if event_id == "clicked" {
            let _ = self.clicks.send(item_id);
        }
    }

    fn event_group(&self, events: Vec<(i32, String, Variant<'_>, u32)>) -> Vec<i32> {
        events
            .iter()
            .filter(|(_, event_id, _, _)| event_id == "clicked")
            .map(|(item_id, _, _, _)| {
                let _ = self.clicks.send(*item_id);
                *item_id
            })
            .collect()
    }
}

fn to_io(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

fn unavailable(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("Broker tray is not available: {error}"),
    )
}

/// Exports the item and menu objects and registers the item at the watcher.
async fn export(
    conn: &Connection,
    clicks: crossbeam_channel::Sender<i32>,
    item_state: Arc<Mutex<ItemState>>,
    menu_labels: Arc<Mutex<Labels>>,
) -> io::Result<()> {
    let server: &ObjectServer = conn.object_server();
    let menu_path: ObjectPath<'static> =
        ObjectPath::try_from(format!("{ITEM_PATH}/menu")).map_err(to_io)?;
    server
        .at(ITEM_PATH, ItemIface { state: item_state })
        .await
        .map_err(to_io)?;
    server
        .at(
            menu_path.as_str(),
            MenuIface {
                clicks,
                labels: menu_labels,
            },
        )
        .await
        .map_err(to_io)?;
    let watcher = WatcherProxy::new(conn).await.map_err(to_io)?;
    watcher
        .register_status_notifier_item(ITEM_PATH)
        .await
        .map_err(unavailable)?;
    Ok(())
}

async fn watcher_alive(conn: &Connection) -> bool {
    match WatcherProxy::new(conn).await {
        Ok(watcher) => watcher.is_status_notifier_host_registered().await.is_ok(),
        Err(_) => false,
    }
}

async fn unexport(conn: &Connection) {
    let server: &ObjectServer = conn.object_server();
    let _ = server.remove::<ItemIface, _>(ITEM_PATH).await;
    let _ = server.remove::<MenuIface, _>(MENU_PATH).await;
}

pub(crate) fn run(prepared: Prepared, shutdown: Arc<Shutdown>) -> io::Result<()> {
    run_with(connect, prepared, shutdown)
}

/// The loop: export, register, then wait for exit or clicks, checking the watcher
/// on every poll tick. A lost watcher (or bus) ends `run` with an error; `exit()`
/// wakes the select immediately and closes the connection.
pub(crate) fn run_with(
    connect: Connector,
    prepared: Prepared,
    shutdown: Arc<Shutdown>,
) -> io::Result<()> {
    let conn =
        connect().map_err(|error| unavailable(format!("no session bus or SNI host: {error}")))?;
    let (clicks, received) = bounded::<i32>(CLICKS);
    let menu_path: ObjectPath<'static> =
        ObjectPath::try_from(format!("{ITEM_PATH}/menu")).map_err(to_io)?;
    let item_state = Arc::new(Mutex::new(ItemState {
        tooltip: prepared.tooltip.clone(),
        pixmap: {
            let width = i32::try_from(prepared.icon.width).map_err(io::Error::other)?;
            let height = i32::try_from(prepared.icon.height).map_err(io::Error::other)?;
            (width, height, tray_pure::argb32(&prepared.icon))
        },
        menu_path,
    }));
    let menu_labels = Arc::new(Mutex::new(Labels {
        apps: prepared.show_apps_label.clone(),
        settings: prepared.show_settings_label.clone(),
        quit: prepared.quit_label.clone(),
    }));
    if let Err(error) = zbus::block_on(export(
        &conn,
        clicks,
        Arc::clone(&item_state),
        Arc::clone(&menu_labels),
    )) {
        zbus::block_on(unexport(&conn));
        return Err(error);
    }
    // The handle wakes the select through this channel; arm it before waiting.
    let (wake_send, wake_recv) = bounded::<()>(1);
    shutdown.arm(Box::new(move || {
        let _ = wake_send.send(());
    }));
    let (relabel_send, relabel_recv) = bounded::<()>(1);
    shutdown.arm_relabel(Box::new(move || {
        let _ = relabel_send.send(());
    }));
    if let Some(next) = shutdown.take_labels() {
        item_state.lock().expect("item state").tooltip = next.tooltip;
        *menu_labels.lock().expect("menu labels") = Labels {
            apps: next.show_apps_label,
            settings: next.show_settings_label,
            quit: next.quit_label,
        };
    }
    if shutdown.requested() {
        zbus::block_on(unexport(&conn));
        return Ok(());
    }
    let mut next_check = Instant::now() + POLL;
    let result = loop {
        let mut select = Select::new();
        let _wake = select.recv(&wake_recv);
        let _relabel = select.recv(&relabel_recv);
        let _click = select.recv(&received);
        // Poll, never block forever: exit() and the watcher check stay live. Readiness only:
        // a selected operation dropped uncompleted panics.
        let _ = select.ready_timeout(POLL);
        let closed = loop {
            match received.try_recv() {
                Ok(item) => {
                    if let Some(command) = pure::command_item(item) {
                        let _ = prepared.commands.send(command);
                    }
                }
                Err(error) => break error == TryRecvError::Disconnected,
            }
        };
        if let Some(next) = shutdown.take_labels() {
            item_state.lock().expect("item state").tooltip = next.tooltip;
            *menu_labels.lock().expect("menu labels") = Labels {
                apps: next.show_apps_label,
                settings: next.show_settings_label,
                quit: next.quit_label,
            };
        }
        if shutdown.requested() {
            break Ok(());
        }
        if Instant::now() >= next_check {
            if !zbus::block_on(watcher_alive(&conn)) {
                break Err(unavailable("the StatusNotifierWatcher disappeared"));
            }
            next_check = Instant::now() + POLL;
        }
        if closed {
            break Err(to_io("menu event channel closed"));
        }
    };
    zbus::block_on(unexport(&conn));
    drop(conn); // closing the connection drops the bus objects
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::broker_tray::{Prepared, Shutdown};
    use crate::ui::integration::tray_pure::Icon;

    fn prepared() -> Prepared {
        let (commands, _received) = bounded(8);
        Prepared {
            icon: Icon {
                rgba: vec![0; 4],
                width: 1,
                height: 1,
            },
            tooltip: "Alef Broker".into(),
            show_apps_label: "Apps".into(),
            show_settings_label: "Settings".into(),
            quit_label: "Quit".into(),
            commands,
        }
    }

    #[test]
    fn no_bus_fails_immediately_with_unsupported() {
        fn no_bus() -> Result<Connection, zbus::Error> {
            Err(zbus::Error::Failure("no bus".into()))
        }
        let error = run_with(no_bus, prepared(), Arc::new(Shutdown::default()))
            .err()
            .expect("no bus must fail");
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(error.to_string().contains("no session bus"));
    }
}

#[cfg(test)]
#[path = "dbus_tests.rs"]
mod dbus_tests;
