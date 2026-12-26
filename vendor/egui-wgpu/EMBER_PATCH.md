# Native presentation evidence hook

Upstream `egui-wgpu` 0.36.2, exact version from Ember's prior lockfile.
Official crate archive SHA-256:
`5cef1f6d1bba40b09a4d0d62cb822b81030922cfbf65c5373398c3a3caafc5bd`.
Upstream source revision `49682f8baa058bf49e011035cfbd6e825f88a5ef`, `crates/egui-wgpu`.
MIT and Apache licenses fetched from this exact upstream revision.

The winit Painter clears `last_presented_viewport` before
painting, sets it immediately after `queue.present(output_frame)` and exposes a
read-only getter. All early-return, invisible, surface-lost and failed paths
therefore leave no success evidence. The patched eframe calls its default-no-op
`App::on_native_frame_presented` only when that getter matches the viewport.
Glow calls the same hook only after successful `swap_buffers`.

This proves a native buffer submission boundary, NOT actual compositor scanout,
physical monitor visibility, or frozen-window safety on every WM. The shared
protocol capability is NativePresented, never CompositorPresented. A blocked or
missing renderer must withhold proof. Rebase this narrow patch when upgrading
upstream, preserving the early-return invariant and both renderer hooks.

## Optional Linux device creation

With the `vaapi-dmabuf` feature, `WgpuSetupCreateNew::native_device_factory`
can open a device on the adapter that egui selected for the window surface.
This lets Ember request the Vulkan extensions needed for DMA-BUF ownership
transfers while preserving display compatibility on multi-GPU systems.
An absent factory or a `None` result uses the normal `request_device` path
with the original descriptor. The field and hook compile only on Linux with
this feature. Existing devices and adapter selection are unchanged.

On upgrades, exercise the surface-compatible fallback from Ember under X11
and check the optional hardware path on a matching VA and Vulkan render node.

With the same Linux feature, register_nv12 accepts a pair of filterable
R8 and RG8 views. The final paint uses the native texture sampler and a
second bind group for chroma and colorimetry. It resets the pipeline before
the following mesh. Exercise the red, blue, gray and ordinary RGBA readback
test on both gamma and sRGB framebuffers.

Each VA texture can register a one-shot owning viewport and submission
counter. Record only nonempty indexed draws that pass the scissor and
binding checks. Acknowledge after Queue::present, once per registered
texture. Replacing or freeing the binding cancels a pending registration.
An offscreen render or another viewport cannot start the video clock.

## Software adapter drawing

For CPU adapters on a gamma framebuffer, use the interpolated vertex color
directly when every UV is WHITE_UV in the default atlas. Text, mixed meshes,
images and user textures retain the sampled path and the original blend state.

Ember may also flatten a stable, opaque terminal landscape using CachedLayer.
Keep this call on the UI thread before the frame upload and outside renderer
locks. The offscreen pass submits its own buffers, holds a weak registration
until the backdrop changes and never generates a presentation event. Animated
foreground, cursor, terminal text and selections remain separate. Recheck
pixel alignment, clipping, channel order, resize invalidation and texture
release when rebasing this modification.

## Stream playback on software GL

During active inline playback, the winit painter can reuse one background
across frames. It rasterizes the identical leading managed meshes from
consecutive passes to a single-sample texture. It draws that texture at
pixel coordinates and continues at the first changed mesh, user texture
or callback in original order. An animated overlay can change without
invalidating a stable background. A shift in the boundary repopulates
the layer before use. A
fresh drawable is fully painted on every frame. Video uploads, callbacks and
the publication hooks stay on their original paths.

A pass-local texture hint ties this optimization to the active viewport and
video. The renderer tracks all managed texture changes. Only opt in when
managed pixels are updated through the renderer. Changes to the device,
viewport, clear color, scale, format or dimensions force a full redraw.
Clips, vertices, indices and texture IDs must match throughout the prefix. The snapshot is limited to 2 MiB and 2048
jobs, with at most 2,097,152 pixels of RGBA or BGRA storage. Screenshots,
explicit native feedback, depth or MSAA, unsupported formats, oversized
passes and non-CPU GL adapters use the ordinary renderer.

Run `cargo test -p egui-wgpu --lib --locked stream_layer` from Ember and
compare Xvfb screenshots for matching video frame IDs on llvmpipe.
