use super::*;
use crate::ipc::endpoint::{sddl_dacl, Endpoint};
use std::sync::mpsc::channel;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};

fn filetime_ticks(ft: &FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64
}

/// Current thread's kernel+user CPU time in milliseconds.
fn thread_cpu_ms() -> f64 {
    let mut creation = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exit = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut kernel = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut user = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let ok = unsafe {
        GetThreadTimes(
            GetCurrentThread(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    };
    assert!(ok != 0, "GetThreadTimes failed: {}", win_err());
    (filetime_ticks(&kernel) + filetime_ticks(&user)) as f64 / 10_000.0
}

/// Join `handle` with a 30 s deadline; panic with `what` on overrun.
fn join_bounded<T: Send + 'static>(what: &'static str, handle: JoinHandle<T>) -> T {
    let (tx, rx) = channel();
    thread::spawn(move || {
        let _ = tx.send(handle.join().expect("worker thread panicked"));
    });
    match rx.recv_timeout(Duration::from_secs(30)) {
        Ok(v) => v,
        Err(_) => panic!("test deadline exceeded: {what}"),
    }
}

/// Run `f` on another thread; panic with `what` if it exceeds 30 s.
fn bounded<T: Send + 'static>(what: &'static str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(Duration::from_secs(30)) {
        Ok(v) => v,
        Err(_) => panic!("test deadline exceeded: {what}"),
    }
}

#[test]
fn sddl_is_protected_user_only() {
    let sddl = sddl_dacl("S-1-5-21-1-2-3-1001");
    assert!(sddl.starts_with("D:P(A;;GA;;;S-1-"));
}

#[test]
fn current_sid_is_parseable() {
    let sid = current_user_sid().unwrap();
    assert!(crate::ipc::endpoint::is_valid_sid_string(&sid), "{sid}");
}

#[test]
fn bind_twice_denied_first_instance() {
    let ep = Endpoint::for_session(std::path::Path::new("unused"), "win-bind-test");
    let sid = current_user_sid().unwrap();
    let first = PipeListener::bind(&ep, &sid).unwrap();
    let err = PipeListener::bind(&ep, &sid).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
    drop(first);
}

#[test]
fn client_missing_pipe_is_not_found() {
    let ep = Endpoint::for_session(std::path::Path::new("unused"), "win-missing-test");
    let err = open_client(&ep.windows_pipe_wide(), Duration::from_millis(300), None).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotFound);
}

#[test]
fn stop_unblocks_pending_accept() {
    let ep = Endpoint::for_session(std::path::Path::new("unused"), "win-stop-test");
    let sid = current_user_sid().unwrap();
    let listener = PipeListener::bind(&ep, &sid).unwrap();
    thread::scope(|s| {
        let l = &listener;
        let (tx, rx) = channel();
        s.spawn(move || {
            let _ = tx.send(l.accept());
        });
        // The stop event is manual-reset: SetEvent works whether or not
        // the accept has entered its wait yet. No sleeps anywhere.
        listener.wake();
        let res = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("accept deadline after wake");
        // On stop the accept must fail, not return a connection.
        assert!(res.is_err(), "accept must fail after wake, not succeed");
    });
}

#[test]
fn accept_recovers_after_client_disconnects_before_connect() {
    let ep = Endpoint::for_session(std::path::Path::new("unused"), "win-accept-recover-test");
    let sid = current_user_sid().unwrap();
    let listener = PipeListener::bind(&ep, &sid).unwrap();

    // Client connects and vanishes before accept() runs: the listening
    // instance is broken (ConnectNamedPipe reports ERROR_NO_DATA).
    let raw =
        open_client(&ep.windows_pipe_wide(), Duration::from_secs(2), None).expect("client open");
    unsafe {
        CloseHandle(raw);
    }
    match listener.accept() {
        Err(e) => assert_eq!(
            e.kind(),
            ErrorKind::ConnectionReset,
            "vanished client must be reported as ConnectionReset: {e}"
        ),
        // A racing ERROR_PIPE_CONNECTED reports success; either way the
        // next accept must work.
        Ok(conn) => drop(conn),
    }

    // The broken instance was replaced: a real client is accepted next.
    thread::scope(|s| {
        let name = ep.windows_pipe_wide();
        let (release_tx, release_rx) = channel::<()>();
        let client = s.spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let handle = loop {
                match open_client(&name, Duration::from_millis(500), None) {
                    Ok(h) => break h,
                    Err(e) if e.kind() == ErrorKind::NotFound && Instant::now() < deadline => {
                        thread::yield_now();
                    }
                    Err(e) => panic!("client open failed: {e}"),
                }
            };
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
            unsafe {
                CloseHandle(handle);
            }
        });
        let accepted = listener.accept();
        let _ = release_tx.send(());
        client.join().expect("client thread");
        if let Err(e) = accepted {
            panic!("accept must recover after the broken instance: {e}");
        }
    });
}

#[test]
fn concurrent_read_and_write_do_not_block() {
    let ep = Endpoint::for_session(std::path::Path::new("unused"), "win-echo-test");
    let sid = current_user_sid().unwrap();
    let listener = PipeListener::bind(&ep, &sid).unwrap();
    // Echo server: read (with timeout) and write back.
    let server = thread::spawn(move || {
        let mut conn = listener.accept().expect("accept");
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut buf = [0u8; 64];
        let n = conn.read(&mut buf).expect("server read");
        conn.write_all(&buf[..n]).expect("server write");
    });
    let handle =
        open_client(&ep.windows_pipe_wide(), Duration::from_secs(5), None).expect("client open");
    let mut client = PipeConn::new(handle, false).expect("client conn");
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    client
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    // Read and write IN PARALLEL on the SAME connection from two threads
    // (safe: `read_some`/`write_some` take &self and use separate events
    // on the overlapped handle). This is the regression test for the
    // old design where one synchronous handle serialized the I/O.
    let (tx, rx) = channel();
    let start = Instant::now();
    thread::scope(|s| {
        let c = &client;
        s.spawn(move || {
            let mut b = [0u8; 4];
            let mut got = 0;
            while got < 4 {
                let n = c.read_some(&mut b[got..]).expect("client read");
                assert!(n > 0);
                got += n;
            }
            assert_eq!(&b, b"PING");
            let _ = tx.send(());
        });
        s.spawn(move || {
            let mut sent = 0;
            while sent < 4 {
                sent += c.write_some(b"PING").expect("client write");
            }
        });
    });
    rx.recv_timeout(Duration::from_secs(10))
        .expect("echo round-trip deadline");
    assert!(start.elapsed() < Duration::from_secs(10));
    join_bounded("echo server", server);
    drop(client);
}

#[test]
fn cancel_and_reap_preserves_already_completed_bytes() {
    let ep = Endpoint::for_session(std::path::Path::new("unused"), "win-m1-completed-test");
    let sid = current_user_sid().unwrap();
    let listener = PipeListener::bind(&ep, &sid).unwrap();
    let handle =
        open_client(&ep.windows_pipe_wide(), Duration::from_secs(2), None).expect("client open");
    let mut server = listener.accept().expect("accept");
    let client = PipeConn::new(handle, false).expect("client conn");
    server.write_all(b"READY").expect("server write");

    let mut buf = [0u8; 5];
    unsafe {
        ResetEvent(client.read_event);
    }
    let mut ovl = new_overlapped(client.read_event);
    // Invariant: client.handle is an overlapped connected pipe; ovl outlives the op.
    let ok = unsafe {
        ReadFile(
            client.handle,
            buf.as_mut_ptr(),
            buf.len() as u32,
            std::ptr::null_mut(),
            &mut ovl,
        )
    };
    assert!(
        ok != 0 || win_err().raw_os_error() == Some(ERROR_IO_PENDING as i32),
        "ReadFile failed: {}",
        win_err()
    );
    let w = unsafe { WaitForSingleObject(client.read_event, 5000) };
    assert_eq!(w, WAIT_OBJECT_0, "read must complete before cancellation");
    let got = cancel_and_reap(client.handle, &ovl).expect("must preserve completed bytes");
    assert_eq!(got, 5);
    assert_eq!(&buf[..5], b"READY");
}

#[test]
fn overlapped_read_timeout_returns_would_block_and_keeps_stream_usable() {
    let ep = Endpoint::for_session(std::path::Path::new("unused"), "win-m1-timeout-test");
    let sid = current_user_sid().unwrap();
    let listener = PipeListener::bind(&ep, &sid).unwrap();
    let handle =
        open_client(&ep.windows_pipe_wide(), Duration::from_secs(2), None).expect("client open");
    let mut server = listener.accept().expect("accept");
    let mut client = PipeConn::new(handle, false).expect("client conn");
    server
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let mut buf = [0u8; 8];
    let err = server.read(&mut buf).expect_err("read must time out");
    assert_eq!(err.kind(), ErrorKind::WouldBlock, "{err}");
    client.write_all(b"ok").expect("client write");
    server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let n = server.read(&mut buf).expect("second read");
    assert_eq!(n, 2);
    assert_eq!(&buf[..2], b"ok");
}

#[test]
fn open_client_waits_without_busy_spin_when_pipe_is_busy() {
    let ep = Endpoint::for_session(std::path::Path::new("unused"), "win-l6-busy-test");
    let sid = current_user_sid().unwrap();
    let listener = PipeListener::bind(&ep, &sid).unwrap();
    let name = ep.windows_pipe_wide();
    // Occupies the only listening instance: no accept() has run yet, so
    // every further CreateFileW fails with ERROR_PIPE_BUSY.
    let h1 = open_client(&name, Duration::from_secs(2), None).expect("first client");
    let cpu_before = thread_cpu_ms();
    thread::scope(|s| {
        let (tx, rx) = channel::<()>();
        let server = s.spawn(move || {
            thread::sleep(Duration::from_millis(80));
            let _conn = listener.accept().expect("accept first");
            let _ = rx.recv();
        });
        let h2 = open_client(&name, Duration::from_secs(5), None)
            .expect("second client after busy wait");
        let cpu_ms = thread_cpu_ms() - cpu_before;
        let _ = tx.send(());
        server.join().expect("server thread");
        unsafe {
            CloseHandle(h1);
            CloseHandle(h2);
        }
        assert!(
            cpu_ms < 30.0,
            "open_client must block in WaitNamedPipeW, not spin: burned {cpu_ms:.1} ms CPU"
        );
    });
}
