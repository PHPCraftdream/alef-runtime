// SPDX-License-Identifier: MIT OR Apache-2.0
//! The broker tray over a real bus (CI: `dbus-run-session`, `--ignored dbus_`).
use super::{run, ITEM_PATH, MENU_PATH};
use crate::ui::broker_tray::{pure, BrokerTrayCommand, Prepared, Shutdown};
use crate::ui::integration::tray::fake_host::{within, Host, Layout, WAIT};
use crate::ui::integration::tray_pure::Icon;
use std::sync::{mpsc, Arc};
use zbus::Variant;

#[test]
#[ignore = "needs a private session bus"]
fn dbus_broker_tray_serves_its_host_until_it_leaves() {
    let host = Host::start();
    let (commands, received) = crossbeam_channel::bounded(8);
    let prepared = Prepared {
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
    };
    let (ended, result) = mpsc::channel();
    std::thread::spawn(move || ended.send(run(prepared, Arc::new(Shutdown::default()))));
    let (name, registered) = host.registration();
    assert_eq!(registered, ITEM_PATH);

    let dbusmenu = host.proxy(&name, MENU_PATH, "com.canonical.dbusmenu");
    let proxy = dbusmenu.clone();
    let (_, root) = within(async move {
        let request = (0i32, -1i32, Vec::<String>::new());
        proxy.call::<_, _, Layout>("GetLayout", &request).await
    })
    .expect("layout");
    assert_eq!(root.2.len(), 4);
    within(async move {
        let request = (pure::SHOW_APPS_ITEM, "clicked", Variant::from(0i32), 0u32);
        dbusmenu.call::<_, _, ()>("Event", &request).await
    })
    .expect("menu event");
    assert_eq!(received.recv_timeout(WAIT), Ok(BrokerTrayCommand::ShowApps));

    host.leave();
    let error = result
        .recv_timeout(WAIT)
        .expect("run ends")
        .expect_err("the watcher is gone");
    assert!(error.to_string().contains("disappeared"), "{error}");
}
