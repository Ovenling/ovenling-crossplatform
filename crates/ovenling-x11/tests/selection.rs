#![cfg(target_os = "linux")]

use ovenling_x11::{
    Result,
    selection::{Owner, Reader, SelectionEvent},
};
use std::{
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

#[test]
#[ignore = "requires a disposable X11 display"]
fn simultaneous_transfers_and_replacement() -> Result<()> {
    let mut owner = Owner::clipboard()?;
    let bytes = Arc::<[u8]>::from(vec![123; 2_000_003]);
    owner.claim(vec![
        ("UTF8_STRING".into(), (&b"hi"[..]).into()),
        ("image/png".into(), bytes.clone()),
    ])?;
    let reader = Reader::clipboard()?;
    let job = thread::spawn(move || -> Result<()> {
        let r = Reader::clipboard()?;
        let mime = r.formats()?;
        assert_eq!(mime, ["UTF8_STRING", "image/png"]);
        assert_eq!(r.read("UTF8_STRING", 10, Duration::from_secs(1))?, b"hi");
        assert!(r.read("image/png", 123, Duration::from_secs(1)).is_err());
        assert_eq!(
            r.read("image/png", bytes.len(), Duration::from_secs(3))?,
            &*bytes
        );
        Ok(())
    });
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut sent = Vec::new();
    while !job.is_finished() && Instant::now() < deadline {
        while let Some(e) = owner.poll()? {
            if let SelectionEvent::Sent(n) = e {
                sent.push(n);
            }
        }
        thread::sleep(Duration::from_millis(1));
    }
    job.join().unwrap()?;
    assert_eq!(sent, [2, 2_000_003]);
    let mut other = Owner::clipboard()?;
    other.claim(vec![("UTF8_STRING".into(), (&b"bye"[..]).into())])?;
    assert_eq!(owner.poll()?, Some(SelectionEvent::Lost));
    owner.clear()?;
    assert!(reader.formats().is_err());
    assert!(Reader::clipboard().is_ok());
    other.clear()?;
    assert!(Reader::clipboard().is_err());
    let text = "Fresh bread 🍞 · Привет";
    ovenling_x11::selection::publish_text(text)?;
    for format in ["UTF8_STRING", "text/plain", "text/plain;charset=utf-8"] {
        assert_eq!(
            Reader::clipboard()?.read(format, 256, Duration::from_secs(1))?,
            text.as_bytes()
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires a disposable X11 display"]
fn publisher_drains_coalesced_commands_and_serves_incremental_data() -> Result<()> {
    use ovenling_x11::publisher::{self, Command, Status};
    use std::{
        io::Write,
        os::unix::net::UnixStream,
        sync::{atomic::AtomicBool, mpsc},
    };

    let (reader, mut wake) = UnixStream::pair()?;
    reader.set_nonblocking(true)?;
    let (tx, commands) = mpsc::channel();
    let (events, rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        publisher::run(
            &reader,
            &commands,
            &AtomicBool::new(false),
            |c| c,
            |e| {
                let _ = events.send(e);
            },
        )
    });
    let next = || rx.recv_timeout(Duration::from_secs(3));
    assert!(matches!(next()?, Status::Ready));
    for id in 0..150 {
        tx.send(Command::Cancel(id))?;
    }
    let bytes: Arc<[u8]> = vec![42; 2_000_003].into();
    tx.send(Command::Publish {
        id: 150,
        mime: "image/png".into(),
        bytes: bytes.clone(),
        token: (),
    })?;
    wake.write_all(&[1])?;
    for id in 0..150 {
        assert!(matches!(next()?, Status::Inactive(n) if n == id));
    }
    assert!(matches!(next()?, Status::Claimed(150, _, _)));
    assert_eq!(
        Reader::clipboard()?.read("image/png", bytes.len(), Duration::from_secs(3))?,
        &*bytes
    );
    assert!(matches!(next()?, Status::Sent(150, _, _)));
    tx.send(Command::Stop)?;
    wake.write_all(&[1])?;
    worker.join().unwrap()
}
