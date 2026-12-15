//! The owned-worker supervisor is event driven: with live workers and nothing
//! happening it performs no periodic scans, yet still notices exits and stops.

use ilium_platform::owned_worker::{
    spawn_owned, supervisor_pass_count, StopToken, WorkerExit, WorkerKind,
};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

/// The supervisor and its pass/visit counters are process-wide, and the test harness runs
/// tests in parallel threads: each test holds this lock so one test's spawns and exits
/// never count as another test's passes.
static SUPERVISOR_COUNTERS: Mutex<()> = Mutex::new(());

#[test]
fn idle_supervisor_does_not_poll_and_still_reacts() {
    let _serial = SUPERVISOR_COUNTERS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let root = StopToken::default();
    let (release, wait) = mpsc::channel::<()>();
    let blocked = spawn_owned(
        "idle-blocked",
        WorkerKind::Cooperative,
        StopToken::default(),
        || {},
        move |_| {
            let _ = wait.recv();
        },
    )
    .unwrap();
    let child = root.child();
    let (wake_sender, wake_receiver) = mpsc::channel::<()>();
    let parked = spawn_owned(
        "idle-parent-stop",
        WorkerKind::Cooperative,
        child,
        move || {
            let _ = wake_sender.send(());
        },
        move |stop| {
            while !stop.is_stopped() {
                let _ = wake_receiver.recv_timeout(Duration::from_secs(30));
            }
        },
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(100)); // settle startup scans
    let before = supervisor_pass_count();
    std::thread::sleep(Duration::from_millis(500));
    let idle_passes = supervisor_pass_count() - before;
    assert!(
        idle_passes <= 2,
        "idle supervisor scanned {idle_passes} times in 500 ms"
    );

    // Parent cancellation is noticed promptly without any ticket call.
    let started = Instant::now();
    let ticket = parked.ticket();
    root.stop();
    assert_eq!(
        ticket.join_until(Instant::now() + Duration::from_secs(2)),
        Ok(WorkerExit::Joined)
    );
    assert!(started.elapsed() < Duration::from_millis(500));

    // Natural body exit is noticed promptly.
    let ticket = blocked.ticket();
    let started = Instant::now();
    release.send(()).unwrap();
    assert_eq!(
        ticket.join_until(Instant::now() + Duration::from_secs(2)),
        Ok(WorkerExit::Joined)
    );
    assert!(started.elapsed() < Duration::from_millis(500));
    drop((blocked, parked));
}

#[test]
fn one_exit_among_many_workers_visits_few_entries() {
    let _serial = SUPERVISOR_COUNTERS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    use ilium_platform::owned_worker::supervisor_visit_count;
    let mut parked = Vec::new();
    let mut releases = Vec::new();
    for _ in 0..200 {
        let (release, wait) = mpsc::channel::<()>();
        releases.push(release);
        parked.push(
            spawn_owned(
                "visit-parked",
                WorkerKind::Cooperative,
                StopToken::default(),
                || {},
                move |_| {
                    let _ = wait.recv();
                },
            )
            .unwrap(),
        );
    }
    std::thread::sleep(Duration::from_millis(300)); // settle registration sweeps
    let ticket = parked[0].ticket();
    let before = supervisor_visit_count();
    releases[0].send(()).unwrap();
    assert_eq!(
        ticket.join_until(Instant::now() + Duration::from_secs(2)),
        Ok(WorkerExit::Joined)
    );
    let visited = supervisor_visit_count() - before;
    // Other test threads in this binary may add some sweeps; a full rescan of 200
    // entries per wake would exceed this bound by far.
    assert!(visited < 100, "one exit visited {visited} entries");
    drop((parked, releases));
}
