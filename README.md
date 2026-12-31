# ovenling-crossplatform

Shared desktop integration for Ovenling. Applications select the backend for
the current session and own their UI, shortcuts, lifecycle and storage policy.
Use target-specific dependencies in the application manifest.

## Common resources

The root crate keeps display dependencies optional. A process-wide image
budget uses cloneable allocation leases so clipboard ownership, retained
images and pending exports share the same limit. Event notifiers wake the
application after workers enqueue results.

| Feature | Purpose |
|---|---|
| `clipboard` | Linux PNG selection service on X11, Wayland data control or core data devices. The caller chooses the display and the initial retry policy. |
| `logind` | Linux session lock and sleep events with a bounded delay inhibitor and an explicit acknowledgement from the application. |
| `software-painter` | Premultiplied BGRA rasterizer for egui 0.33. The caller can retain texture updates for CPU fallback. |

## ovenling-wayland

Use this crate to open a Wayland display with a deadline, wait for registry
barriers or dispatch one event-loop iteration. Cancellation and timeout cover
the entire setup, including connections that never answer. The application
owns its event queues, protocol objects and window roles. Only arm the
shutdown watchdog on a dedicated connection.

## ovenling-windows

The base crate provides the Windows session ID for per-login sockets. Enable
only the optional facilities needed by the caller.

| Feature | Purpose |
|---|---|
| `launcher` | Start a resident executable by its absolute path without inheriting caller handles. |
| `registry` | Manage current-user browser host manifests while preserving other registrations. |
| `layered` | Own and present a top-down BGRA bitmap for transparent software-rendered windows. |
| `composition` | Retain a DirectComposition target and visual until surface teardown. |
| `dx12-27` | D3D12 adapter, presentation and texture handling for egui 0.33 with wgpu 27. |
| `dx12-30` | D3D12 device sharing and per-window presentation for egui 0.37 with wgpu 30. Requires Rust 1.95 or newer. |

Each app enables the renderer matching its egui version. Both request only
Direct3D 12 and prefer hardware adapters. A software DX12 adapter requires
an explicit opt-in. Device loss and exhausted retry budgets return control
to the app's CPU renderer. The caller keeps product-specific drawing, such
as desktop texture copies and radial menu positioning.

## ovenling-x11

The native X11 crate uses the authenticated display connection. All rectangles
are physical pixels relative to the current X screen. It provides

- RandR monitors with Xinerama and root-window fallbacks, plus EWMH window queries
- borderless surfaces with ARGB or shaped input and bounded image presentation
- root capture into caller-owned RGBA buffers, with optional XFixes cursor blending
- keyboard mapping, clipboard selections with incremental transfer and XDND
- a clipboard publisher that carries an application-owned lease while serving data

Use the native Wayland backend when the desktop is running Wayland and also
exports a display for XWayland. Global keyboard shortcuts live in
`ovenling-hotkeys`.

## Checks

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-features --all-targets --locked -- -D warnings
cargo test --workspace --all-features --locked
```

Run the same checks on Windows to exercise the native APIs. The registry
test creates and removes a unique test key under the current user. A cross
build can check both renderer interfaces with
`cargo check -p ovenling-windows --all-features --target x86_64-pc-windows-gnu`.

Run the ignored X11 integration tests only on a disposable, authenticated
display. They move the pointer, send button events and replace the clipboard.
For example, with Xvfb and xauth installed, run

```sh
xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp' \
    cargo test -p ovenling-x11 --tests --locked -- --ignored --test-threads=1
```

To check composited transparency, start Picom on that private display and run
the desktop test there with `OV_PICOM=1`.
