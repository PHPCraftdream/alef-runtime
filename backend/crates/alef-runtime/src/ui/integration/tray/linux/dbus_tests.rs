// SPDX-License-Identifier: MIT OR Apache-2.0
//! The app tray over a real bus (CI: `dbus-run-session`, `--ignored dbus_`).
use super::super::fake_host::{within, Host, Layout, WAIT};
use super::super::Call;
use super::{run, Command, Event};
use crate::ui::integration::tray_pure::TrayMenu;
use alef_core::registry::window::menu::MenuItem;
use futures_util::StreamExt;
use std::sync::{atomic::AtomicBool, Arc};
use zbus::Variant;

fn menu(label: &str) -> TrayMenu {
    TrayMenu::build(&[MenuItem {
        kind: None,
        id: Some("show".into()),
        label: Some(label.into()),
        role: None,
        enabled: None,
        checked: None,
        accelerator: None,
        items: None,
    }])
    .expect("menu")
}

#[test]
#[ignore = "needs a private session bus"]
fn dbus_app_tray_serves_its_host() {
    let host = Host::start();
    let (calls, incoming) = crossbeam_channel::bounded::<Call>(8);
    let (events, received) = crossbeam_channel::bounded::<Event>(16);
    let worker =
        std::thread::spawn(move || run(incoming, events, Arc::new(AtomicBool::new(false))));
    let ask = |command| {
        let (reply, answers) = crossbeam_channel::bounded(1);
        calls.send(Call { command, reply }).expect("worker alive");
        answers.recv_timeout(WAIT).expect("worker answers")
    };
    let path = "/StatusNotifierItem/test".to_owned();
    ask(Command::Create {
        path: path.clone(),
        id: "test".into(),
        pixmap: (1, 1, vec![0; 4]),
        tooltip: "tip".into(),
        menu: menu("one"),
    })
    .expect("create");
    let (name, registered) = host.registration();
    assert_eq!(registered, path);

    // The worker is idle from here on: zbus has to serve the objects without it.
    let item = host.proxy(&name, &path, "org.kde.StatusNotifierItem");
    let proxy = item.clone();
    let id = within(async move { proxy.get_property::<String>("Id").await });
    assert_eq!(id.expect("Id"), "test");
    within(async move { item.call::<_, _, ()>("Activate", &(0i32, 0i32)).await }).expect("click");
    assert!(matches!(
        received.recv_timeout(WAIT),
        Ok(Event::Tray { button: "left", .. })
    ));

    let menu_path = format!("{path}/menu");
    let dbusmenu = host.proxy(&name, &menu_path, "com.canonical.dbusmenu");
    let layout = |proxy: zbus::Proxy<'static>| {
        within(async move {
            let request = (0i32, -1i32, Vec::<String>::new());
            proxy.call::<_, _, Layout>("GetLayout", &request).await
        })
    };
    let (revision, root) = layout(dbusmenu.clone()).expect("layout");
    assert_eq!((revision, root.0, root.2.len()), (1, 0, 1));
    let proxy = dbusmenu.clone();
    within(async move {
        let request = (1i32, "clicked", Variant::from(0i32), 0u32);
        proxy.call::<_, _, ()>("Event", &request).await
    })
    .expect("menu event");
    assert!(matches!(
        received.recv_timeout(WAIT),
        Ok(Event::Menu { item: 1, .. })
    ));

    let proxy = dbusmenu.clone();
    let mut updates =
        within(async move { proxy.receive_signal("LayoutUpdated").await }).expect("subscribe");
    ask(Command::SetMenu {
        path: path.clone(),
        menu: menu("two"),
    })
    .expect("set menu");
    let update = within(async move { updates.next().await }).expect("signal");
    let update = update.body().deserialize::<(u32, i32)>().expect("body");
    assert_eq!(update, (2, 0));

    ask(Command::Destroy { path }).expect("destroy");
    assert!(layout(dbusmenu).is_err(), "the menu left the bus");
    drop(calls);
    worker.join().expect("worker");
}
