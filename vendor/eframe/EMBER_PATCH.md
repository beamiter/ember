# Pinned eframe native-key hook

Upstream: emilk/egui, crates/eframe at revision 4c1f2fae95475a40e524884ebb298bcb1714b08e, version 0.36.1.
Official crates.io archive SHA256: 2afc0cbcdb6896b7bfb1dbbebaf7b9af9635ff38fd01e89bdd0174c1717b1857. This matches the original Ember lockfile and verified archive.

All 35 original files (538,493 content bytes) are preserved. Apache-2.0 and MIT licenses were retrieved from the exact upstream revision because the published archive omits the root license files. UPSTREAM_INTEGRITY.json records every original and local file hash.

## Local change

A default-false App::on_native_key_event callback runs at the shared native conversion boundary. Glow and Wgpu pass the application and viewport to that boundary. The callback exposes winit physical identity and synthetic-event metadata before egui-winit merges Enter and NumpadEnter. Non-key events and default implementations retain their existing behavior. No changes were made to egui, winit, platform code, or graphics logic.

The Ember consumer is root-window-only. It filters confirmation-owned Enter presses and forwards every release so egui cannot retain a stale logical pressed state. Overlapping physical Enter keys join the same owned gesture. Synthetic pressed snapshots populate passive held-key identity and join any existing owned gesture, without becoming a fresh action. Synthetic releases cannot clear ownership. If a real key-up is lost while unfocused, that physical key remains conservatively owned until its real release is observed, potentially requiring a harmless press/release cycle of the same key. There is no timing heuristic or global input capture.

## Validation scope and maintenance

Ember adopts this bounded native-key hook for its Linux X11 and Wayland targets. Both native renderers compile with X11-only and Wayland-only feature combinations; actual X11 Glow and Wgpu recorder tests exercise the hook. Real Wayland and native IME validation are unavailable in this cloud because creating AF_UNIX sockets returns EPERM. Actual egui Text/Paste/IME commit regressions are tested separately. Windows/macOS receive source-level compatibility review only, with no compile/runtime claim. The hook is excluded on wasm; the web implementation is unchanged.

Dependency/source/license policy and RustSec checks pass. Both the patched lockfile and the pre-vendor registry lockfile were audited so the path override cannot hide eframe's upstream advisory identity. No advisory exceptions were added; the existing ttf-parser unmaintained-notice exception is unchanged.

Future eframe updates must rebase or remove this documented small patch. Vendoring introduces a maintenance obligation despite the small functional delta. Preserve the checksum, both licenses, integrity manifest, and paired-renderer regression gates during upgrades.

## Eva native presentation boundary addition

`App::on_native_frame_presented(viewport, pass)` is default no-op and native-only.
Glow calls it after a successful `swap_buffers`; WGPU calls it only when the
vendored egui-wgpu Painter confirms an actual `Queue::present` for this viewport.
Skipped/error frames do not acknowledge retirement. Ember uses this to prove a
cleared buffer reached the native submission boundary, not compositor scanout.
The original native-key hook and web path are unchanged. Integrity hashes were
updated for these scoped changes. Full Linux Ember cargo check passed for both
compiled renderer paths; prior keyboard runtime results above are historical,
not new Eva migration/physical visibility evidence.

## Native keyboard input batches

Glow and WGPU deliver the converter's ordered physical key events through
`App::raw_input_hook_with_keyboard`. The offsets
include any raw input prepended by eframe. Logic-only ticks carry their
raw input to the next UI pass. Native annotations describe the visible
batch that produced them. Apps using the earlier keypad hook still
receive their press annotations for the keypad.

## Wayland background processing and shutdown

Ember uses the native logic timer to handle phone requests on the owner
thread when a covered surface stops receiving frame callbacks. The existing
timer hooks span both native renderers, the integration and the winit event
loop. The local file hashes in `UPSTREAM_INTEGRITY.json` include these hooks.

On Linux, `Frame::exit_native_loop` asks the current winit event loop to
exit from a native callback. Ember uses it for an explicit process signal on
Wayland after checking editor state, close confirmations and companion
withdrawal. Winit still invokes the normal save and destruction path.
Phone requests cannot set the process shutdown flag.

## Retained frame for software OpenGL

The native Glow backend adds an opt-in `App::cache_glow_frame` hook.
Ember enables it on recognized Linux software adapters. Set
`EMBER_DISABLE_GLOW_DAMAGE=1` at launch for the original full redraw path.
An app opting in must draw solely through egui. Each visible frame still
runs the normal UI pass, handles platform output, presents the entire window
and services screenshots. On an eligible pass the painter restores the
unchanged pixels from a private RGBA8 framebuffer. It replays the entire
stack in order within the changed triangles' bounding rectangle on the
original back buffer, so the pixels under a removed glyph and any translucent
layers are recomposited with the original blending precision. It copies the
new rectangle back into the cache on the GPU before the swap. There is no
front-buffer capture or CPU readback.

The cache retains at most one surface of up to 4096 × 2160 pixels and
16 MiB of vertex/index storage. Size changes reallocate the surface.
Changes in scale, clear color, texture contents, callbacks, user textures,
multiple viewports and hidden passes invalidate the previous drawing.
Embedded GL, multisampling, unsupported color formats and allocation or
blit failures use the original renderer. Enable
`RUST_LOG=ember_glow_damage=trace` to inspect scissor dimensions. An empty
scissor means the new frame reused all cached pixels before the blit.
