// SPDX-License-Identifier: MIT OR Apache-2.0
//! A stand-in org.kde.StatusNotifierWatcher and client, for tests on a private session bus.
use std::{collections::HashMap, future::Future, sync::mpsc, time::Duration};
use zbus::{connection::Connection, message::Header, OwnedVariant, Proxy};

pub(crate) const WAIT: Duration = Duration::from_secs(10);
const WATCHER: &str = "org.kde.StatusNotifierWatcher";
/// The reply of `GetLayout`: revision and the root node.
pub(crate) type Layout = (u32, (i32, HashMap<String, OwnedVariant>, Vec<OwnedVariant>));

/// `block_on` with a bound: a service that stopped answering fails the test, not hangs it.
pub(crate) fn within<T: Send + 'static>(future: impl Future<Output = T> + Send + 'static) -> T {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || sender.send(zbus::block_on(future)));
    receiver.recv_timeout(WAIT).expect("D-Bus answered in time")
}

struct Watcher(mpsc::Sender<(String, String)>);

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    fn register_status_notifier_item(&self, service: &str, #[zbus(header)] header: Header<'_>) {
        let sender = header.sender().map(ToString::to_string).unwrap_or_default();
        let _ = self.0.send((sender, service.to_owned()));
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }
}

pub(crate) struct Host {
    conn: Connection,
    registered: mpsc::Receiver<(String, String)>,
}

impl Host {
    pub(crate) fn start() -> Self {
        let (sender, registered) = mpsc::channel();
        let conn = within(async move {
            let conn = Connection::session().await?;
            conn.object_server()
                .at("/StatusNotifierWatcher", Watcher(sender))
                .await?;
            conn.request_name(WATCHER).await?;
            Ok::<_, zbus::Error>(conn)
        })
        .expect("a private session bus without a watcher");
        Self { conn, registered }
    }

    /// The bus name and object path of the next registered item.
    pub(crate) fn registration(&self) -> (String, String) {
        self.registered
            .recv_timeout(WAIT)
            .expect("the item registers")
    }

    pub(crate) fn proxy(&self, name: &str, path: &str, interface: &str) -> Proxy<'static> {
        let conn = self.conn.clone();
        let (name, path, interface) = (name.to_owned(), path.to_owned(), interface.to_owned());
        within(async move { Proxy::new(&conn, name, path, interface).await }).expect("proxy")
    }

    /// The watcher leaves the bus.
    pub(crate) fn leave(&self) {
        let conn = self.conn.clone();
        within(async move { conn.release_name(WATCHER).await }).expect("release");
    }
}
