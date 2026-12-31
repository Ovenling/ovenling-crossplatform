#![cfg(target_os = "linux")]

use ovenling_x11::{
    Desktop, Rect, Result, Surface,
    dnd::{DragEvent, DropEvent, Source, Target},
    x11rb::{
        connection::Connection,
        protocol::{xproto::*, xtest::ConnectionExt as _},
    },
};
use std::{
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

#[test]
#[ignore = "requires disposable X11 with XTEST"]
fn drag_across_connections_with_preview_and_real_button() -> Result<()> {
    let d = Desktop::connect()?;
    let window = Surface::new(
        &d,
        Rect {
            x: 100,
            y: 130,
            width: 240,
            height: 200,
        },
        "receiver",
        "Drag destination",
        false,
    )?;
    let mut target = Target::attach(window.id)?;
    window.show()?;
    d.warp_pointer(0u32, d.root, 0, 0, 0, 0, 15, 35)?;
    d.xtest_fake_input(BUTTON_PRESS_EVENT, 1, 0, d.root, 0, 0, 0)?
        .check()?;
    let bytes = Arc::<[u8]>::from(vec![191; 600_000]);
    let mut drag = Source::start(vec![
        ("image/png".into(), bytes.clone()),
        ("text/plain".into(), Arc::from(&b"hi"[..])),
        ("a".into(), Arc::from([])),
        ("b".into(), Arc::from([])),
    ])?;
    drag.preview(8, 8, &[255; 8 * 8 * 4])?;
    d.warp_pointer(0u32, d.root, 0, 0, 0, 0, 119, 158)?;
    d.flush()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut read = None;
    let mut released = false;
    loop {
        assert!(Instant::now() < deadline);
        match drag.tick()? {
            DragEvent::Released => released = true,
            DragEvent::Finished(success) => {
                assert!(success);
                break;
            }
            _ => {}
        }
        while let Some(event) = target.poll(|types| types.len() == 4 && types[0] == "image/png")? {
            match event {
                DropEvent::Hover(p) => {
                    assert_eq!(p, [19, 28]);
                    d.xtest_fake_input(BUTTON_RELEASE_EVENT, 1, 0, d.root, 0, 0, 0)?
                        .check()?;
                }
                DropEvent::Drop(transfer) => {
                    assert_eq!(transfer.point, [19, 28]);
                    let bytes = bytes.clone();
                    read = Some(thread::spawn(move || -> Result<()> {
                        assert_eq!(
                            &*bytes,
                            transfer.reader()?.read(
                                "image/png",
                                bytes.len(),
                                Duration::from_secs(3)
                            )?
                        );
                        transfer.finish(true)
                    }));
                }
                DropEvent::Leave => panic!("unexpected drag leave"),
            }
        }
        thread::sleep(Duration::from_millis(2));
    }
    assert!(released);
    read.unwrap().join().unwrap()?;
    Ok(())
}
