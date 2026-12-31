use super::*;
use std::{
    io::{Read, Write},
    net::Shutdown,
    os::unix::net::UnixListener,
    path::{Path, PathBuf},
    process::{Command as ProcessCommand, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

fn isolated(name: &str, test: impl FnOnce(&Path)) {
    if std::env::var("OVENLING_RECOVERY_CHILD").as_deref() == Ok(name) {
        test(Path::new(&std::env::var("WAYLAND_DISPLAY").unwrap()));
        return;
    }
    let directory = std::env::temp_dir().join(format!(
        "ovenling-clipboard-recovery-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    std::fs::create_dir(&directory).unwrap();
    let result = ProcessCommand::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env("OVENLING_RECOVERY_CHILD", name)
        .env("WAYLAND_DISPLAY", directory.join("wayland-test"))
        .env("XDG_RUNTIME_DIR", &directory)
        .env_remove("WAYLAND_SOCKET")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    std::fs::remove_dir_all(directory).unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "clipboard condition timed out");
        thread::sleep(Duration::from_millis(5));
    }
}

/// A real, private Wayland transport advertising a keyboard/pointer seat and
/// the core clipboard protocol. No host compositor or clipboard is accessed.
struct Compositor {
    socket: PathBuf,
    accepted: Receiver<UnixStream>,
    thread: Option<JoinHandle<()>>,
}

impl Compositor {
    fn start(socket: &Path) -> Self {
        let listener = UnixListener::bind(socket).unwrap();
        let (sender, accepted) = mpsc::sync_channel(1);
        let thread = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            drop(listener);
            sender.send(stream.try_clone().unwrap()).unwrap();
            loop {
                let mut header = [0_u8; 8];
                if stream.read_exact(&mut header).is_err() {
                    break;
                }
                let object = u32::from_ne_bytes(header[..4].try_into().unwrap());
                let word = u32::from_ne_bytes(header[4..].try_into().unwrap());
                let opcode = word & 0xffff;
                let size = (word >> 16) as usize;
                let mut body = vec![0_u8; size - 8];
                if stream.read_exact(&mut body).is_err() {
                    break;
                }
                if object == 1 && opcode == 1 {
                    let registry = u32::from_ne_bytes(body[..4].try_into().unwrap());
                    if global(&mut stream, registry, 1, "wl_seat", 1).is_err()
                        || global(&mut stream, registry, 2, "wl_data_device_manager", 3).is_err()
                    {
                        break;
                    }
                } else if object == 1 && opcode == 0 {
                    let callback = u32::from_ne_bytes(body[..4].try_into().unwrap());
                    if event(&mut stream, callback, 0, &1_u32.to_ne_bytes()).is_err()
                        || event(&mut stream, 1, 1, &callback.to_ne_bytes()).is_err()
                    {
                        break;
                    }
                } else if opcode == 0 && body.len() >= 16 {
                    let length = u32::from_ne_bytes(body[4..8].try_into().unwrap()) as usize;
                    if body.get(8..8 + length) == Some(b"wl_seat\0") {
                        let id = u32::from_ne_bytes(body[body.len() - 4..].try_into().unwrap());
                        if event(&mut stream, id, 0, &3_u32.to_ne_bytes()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Self {
            socket: socket.to_owned(),
            accepted,
            thread: Some(thread),
        }
    }
}

impl Drop for Compositor {
    fn drop(&mut self) {
        // Also release accept if a failing test never connected.
        let _wake = UnixStream::connect(&self.socket);
        if let Ok(stream) = self.accepted.recv_timeout(Duration::from_secs(1)) {
            let _ = stream.shutdown(Shutdown::Both);
        }
        self.thread.take().unwrap().join().unwrap();
    }
}

fn event(stream: &mut UnixStream, object: u32, opcode: u32, body: &[u8]) -> std::io::Result<()> {
    stream.write_all(&object.to_ne_bytes())?;
    stream.write_all(&(((u32::try_from(body.len()).unwrap() + 8) << 16) | opcode).to_ne_bytes())?;
    stream.write_all(body)
}

fn global(
    stream: &mut UnixStream,
    registry: u32,
    name: u32,
    interface: &str,
    version: u32,
) -> std::io::Result<()> {
    let mut body = name.to_ne_bytes().to_vec();
    body.extend_from_slice(&(u32::try_from(interface.len()).unwrap() + 1).to_ne_bytes());
    body.extend_from_slice(interface.as_bytes());
    body.push(0);
    while !body.len().is_multiple_of(4) {
        body.push(0);
    }
    body.extend_from_slice(&version.to_ne_bytes());
    event(stream, registry, 0, &body)
}

#[test]
fn startup_failure_recovers_when_compositor_appears() {
    isolated(
        "clipboard::recovery_tests::startup_failure_recovers_when_compositor_appears",
        |socket| {
            let service = ClipboardService::spawn(ClipboardServiceConfig {
                retry_startup: true,
                ..ClipboardServiceConfig::default()
            })
            .unwrap();
            wait_until(|| service.status().last_failure.is_some());
            assert_eq!(
                service.status().last_failure,
                Some(ClipboardFailure::Connect)
            );
            assert!(
                !service.is_finished(),
                "startup failure must remain recoverable"
            );
            assert_ne!(service.status().lifecycle, ClipboardLifecycle::Failed);
            assert!(
                service
                    .claim_png(Arc::from(b"do-not-replay".as_slice()))
                    .is_err()
            );
            let compositor = Compositor::start(socket);
            wait_until(|| service.status().lifecycle == ClipboardLifecycle::Ready);
            assert!(service.status().ever_ready);
            assert_eq!(
                service.status().backend,
                Some(ClipboardBackend::CoreDataDevice)
            );
            assert_eq!(service.status().last_failure, None);
            assert!(!service.status().claimed);
            assert!(!service.is_finished());
            service.shutdown().unwrap();
            drop(compositor);
        },
    );
}

#[test]
fn shutdown_succeeds_after_retry_worker_observes_stop() {
    isolated(
        "clipboard::recovery_tests::shutdown_succeeds_after_retry_worker_observes_stop",
        |_| {
            let service = ClipboardService::spawn(ClipboardServiceConfig {
                retry_startup: true,
                ..ClipboardServiceConfig::default()
            })
            .unwrap();
            wait_until(|| service.status().lifecycle == ClipboardLifecycle::Retrying);

            // Force the worker to observe shutdown before the owner sends its wakeup.
            service.stop.store(true, Ordering::Release);
            wait_until(|| service.thread.as_ref().unwrap().is_finished());
            assert_eq!(service.status().lifecycle, ClipboardLifecycle::Stopped);
            service.shutdown().unwrap();
        },
    );
}

#[test]
fn disconnect_after_ready_remains_terminal() {
    isolated(
        "clipboard::recovery_tests::disconnect_after_ready_remains_terminal",
        |socket| {
            let compositor = Compositor::start(socket);
            let service = ClipboardService::spawn(ClipboardServiceConfig {
                retry_startup: true,
                ..ClipboardServiceConfig::default()
            })
            .unwrap();
            wait_until(|| service.status().lifecycle == ClipboardLifecycle::Ready);
            drop(compositor);
            wait_until(|| service.is_finished());
            assert!(service.status().ever_ready);
            assert_eq!(service.status().lifecycle, ClipboardLifecycle::Failed);
            assert!(service.status().last_failure.is_some());
        },
    );
}

#[test]
fn startup_backoff_caps_without_overflow() {
    let mut delay = CLIPBOARD_INITIAL_RETRY_DELAY;
    for seconds in [1, 2, 4, 8, 16, 30, 30, 30] {
        assert_eq!(delay, Duration::from_secs(seconds));
        delay = next_startup_retry_delay(delay);
    }
    assert_eq!(
        next_startup_retry_delay(Duration::MAX),
        Duration::from_secs(30)
    );
}

#[test]
fn retry_wait_rejects_stale_copy_and_shutdown_interrupts_long_backoff() {
    let (events, receive_events) = mpsc::sync_channel(4);
    let reports = ReportSink {
        events,
        status: Arc::new(Mutex::new(ClipboardStatus::default())),
        notifier: EventNotifier::default(),
    };
    reports.startup_retrying(ClipboardFailure::Registry);
    let (commands, receiver) = mpsc::sync_channel(2);
    let budget = ImageMemoryBudget::new(3);
    let reservation = budget.try_reserve(3).unwrap();
    let start = Instant::now();
    let worker = thread::spawn(move || {
        wait_for_startup_retry(
            &receiver,
            &reports,
            &AtomicBool::new(false),
            ClipboardFailure::Registry,
            Duration::from_secs(30),
        )
    });
    commands
        .send(Command::ClaimPng {
            payload: OwnedPayload {
                request_id: 41,
                bytes: Arc::from(b"png".as_slice()),
                reservation,
            },
        })
        .unwrap();
    assert!(matches!(
        receive_events.recv_timeout(Duration::from_secs(1)).unwrap(),
        ClipboardEvent::Failure {
            request_id: None,
            ..
        }
    ));
    assert!(matches!(
        receive_events.recv_timeout(Duration::from_secs(1)).unwrap(),
        ClipboardEvent::Failure {
            request_id: Some(41),
            failure: ClipboardFailure::Registry,
            ..
        }
    ));
    commands.send(Command::Shutdown).unwrap();
    assert!(!worker.join().unwrap());
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(budget.in_use(), 0);
}

#[test]
fn copy_submission_is_atomic_with_startup_recovery() {
    let (events, receive_events) = mpsc::sync_channel(4);
    let status = Arc::new(Mutex::new(ClipboardStatus::default()));
    let reports = ReportSink {
        events,
        status: Arc::clone(&status),
        notifier: EventNotifier::default(),
    };
    let (commands, receiver) = mpsc::sync_channel(1);
    let budget = ImageMemoryBudget::new(3);
    let reservation = budget.try_reserve(3).unwrap();
    let request = submit_clipboard_claim(&status, || {
        let contender_status = Arc::clone(&status);
        let transition_blocked = thread::spawn(move || {
            matches!(
                contender_status.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            )
        })
        .join()
        .unwrap();
        assert!(
            transition_blocked,
            "startup failure must not race between checking and queueing a Copy"
        );
        commands
            .try_send(Command::ClaimPng {
                payload: OwnedPayload {
                    request_id: 41,
                    bytes: Arc::from(b"png".as_slice()),
                    reservation,
                },
            })
            .unwrap();
        Ok(41)
    })
    .unwrap();
    assert_eq!(request, 41);
    reports.startup_retrying(ClipboardFailure::Connect);
    fail_unprocessed_commands(&receiver, &reports, ClipboardFailure::Connect);
    assert!(receiver.try_recv().is_err());
    assert!(matches!(
        receive_events.try_recv().unwrap(),
        ClipboardEvent::Failure {
            request_id: None,
            ..
        }
    ));
    assert!(matches!(
        receive_events.try_recv().unwrap(),
        ClipboardEvent::Failure {
            request_id: Some(41),
            failure: ClipboardFailure::Connect,
            ..
        }
    ));
    assert_eq!(budget.in_use(), 0);
    let mut enqueued = false;
    assert!(matches!(
        submit_clipboard_claim(&status, || {
            enqueued = true;
            Ok(42)
        }),
        Err(ClipboardServiceError::StartupRetrying)
    ));
    assert!(!enqueued);
}

#[test]
fn startup_failure_without_retry_is_terminal() {
    isolated(
        "clipboard::recovery_tests::startup_failure_without_retry_is_terminal",
        |_| {
            let service = ClipboardService::spawn(ClipboardServiceConfig::default()).unwrap();
            wait_until(|| service.is_finished());
            assert!(!service.status().ever_ready);
            assert_eq!(service.status().lifecycle, ClipboardLifecycle::Failed);
            assert_eq!(
                service.status().last_failure,
                Some(ClipboardFailure::Connect)
            );
        },
    );
}
