// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests of the standing spare: it waits as long as it has to, and one that goes away is replaced.

use super::*;

/// A spare silent for many idle timeouts still takes a launch, and its `Started` is still read.
#[test]
fn a_waiting_spare_outlives_the_idle_timeout() {
    let idle = Duration::from_millis(200);
    let (spawner, h) = harness_with_idle("spare-waits", pool_cfg(), idle);
    h.broker.pump();
    let ids = wait_ids(&h.rx, 2);
    let win = ids[0];
    let mut spare = connect_spare(&h.ep, WireKind::Windowed, win, spawner.proc_of(win).pid);
    spare_ready(&h, &mut spare);
    // Time itself is under test here: there is no event to wait for.
    std::thread::sleep(idle * 5);

    let mut client = connect(&h.ep);
    client.send(&ClientMsg::Launch(launch("r1"))).unwrap();
    assert!(matches!(recv_spare(&mut spare), BrokerToSpare::Assign(_)));
    spare_started(&mut spare);
    assert!(matches!(recv_broker(&mut client), BrokerMsg::Accepted(_)));
    spawner.proc_of(win).exit_with(0);
    h.stop();
}

/// A spare whose connection ends is retired at once and another one is started.
#[test]
fn a_spare_that_goes_away_is_replaced() {
    let (spawner, h) = harness("spare-gone", pool_cfg());
    h.broker.pump();
    let ids = wait_ids(&h.rx, 2);
    let win = ids[0];
    let mut spare = connect_spare(&h.ep, WireKind::Windowed, win, spawner.proc_of(win).pid);
    spare_ready(&h, &mut spare);
    drop(spare);

    let deadline = Instant::now() + DEADLINE;
    while !spawner.proc_of(win).killed.load(Ordering::SeqCst) {
        assert!(
            Instant::now() < deadline,
            "the broker kept a spare that is gone"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    h.clock.advance(Duration::from_secs(10));
    h.broker.pump();
    let replacement = wait_ids(&h.rx, 1);
    assert_ne!(replacement[0], win);
    h.stop();
}

/// The replacement may be ready before the taken spare reports `Started`: it stays ready.
#[test]
fn a_ready_replacement_stays_ready_when_the_taken_spare_starts() {
    let (spawner, h) = harness("spare-replacement-first", pool_cfg());
    h.broker.pump();
    let ids = wait_ids(&h.rx, 2);
    let win = ids[0];
    let mut spare = connect_spare(&h.ep, WireKind::Windowed, win, spawner.proc_of(win).pid);
    spare_ready(&h, &mut spare);

    let mut client = connect(&h.ep);
    client.send(&ClientMsg::Launch(launch("r1"))).unwrap();
    assert!(matches!(recv_spare(&mut spare), BrokerToSpare::Assign(_)));
    let next = wait_ids(&h.rx, 1)[0];
    let mut replacement = connect_spare(&h.ep, WireKind::Windowed, next, spawner.proc_of(next).pid);
    spare_ready(&h, &mut replacement);
    spare_started(&mut spare);
    assert!(matches!(recv_broker(&mut client), BrokerMsg::Accepted(_)));
    assert_eq!(ready_slots(&h), 1);
    spawner.proc_of(win).exit_with(0);
    h.stop();
}
