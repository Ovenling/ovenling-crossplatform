#![cfg(target_os = "linux")]

use ovenling_x11::{
    Desktop, Rect, Result, Surface,
    x11rb::{connection::Connection, protocol::xproto::*},
};

#[test]
#[ignore = "requires a disposable X11 display"]
fn native_overlay_capture_and_click_through() -> Result<()> {
    let d = Desktop::connect()?;
    let rect = Rect {
        x: 64,
        y: 64,
        width: 96,
        height: 48,
    };
    assert!(d.monitors()?.iter().any(|m| m.rect.contains(90, 90)));
    let mut win = Surface::new(&d, rect, "example", "Overlay test", true)?;
    let buffer = [0u8, 0, 255, 255].repeat(96 * 48);
    assert!(win.present(&buffer[..300]).is_err());
    win.present(&buffer)?;
    win.show()?;
    d.warp_pointer(0u32, d.root, 0, 0, 0, 0, 80, 80)?;
    d.flush()?;
    assert_eq!(d.pointer()?.child, win.id);
    assert_eq!(d.window_info(win.id)?.rect, rect);
    assert!(d.capture(rect, false, 200).is_err());
    let mut cancelled = vec![0; 96 * 48 * 4];
    assert!(
        d.capture_into(rect, false, &mut cancelled, || true)
            .is_err()
    );
    assert!(cancelled.iter().all(|c| *c == 0));
    if std::env::var_os("OV_PICOM").is_some() {
        assert!(win.composited());
        std::thread::sleep(std::time::Duration::from_millis(120));
    }
    let rgb = d.capture(rect, false, 8192)?;
    assert_eq!(rgb.len(), 96 * 48 * 4);
    assert_eq!(&rgb[0..4], &[255, 0, 0, 255]);
    assert_ne!(rgb, d.capture(rect, true, 8192)?);
    win.input(Some(&[]))?;
    assert_ne!(d.pointer()?.child, win.id);
    win.input(Some(&[Rectangle {
        x: 0,
        y: 0,
        width: 24,
        height: 24,
    }]))?;
    assert_eq!(d.pointer()?.child, win.id);
    win.configure(Rect { x: 210, ..rect })?;
    assert_ne!(d.pointer()?.child, win.id);
    win.input(None)?;
    win.hide()?;
    assert_eq!(
        d.get_window_attributes(win.id)?.reply()?.map_state,
        MapState::UNMAPPED
    );
    Ok(())
}
