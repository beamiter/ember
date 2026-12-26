# Scoped native publication feedback

Vendored from crates.io `wgpu-hal 30.0.1`; upstream licenses are retained.
Vulkan feature discovery/device enabling, swapchain present IDs and a
synchronous, thread-local observation scope are extended. The scope must enclose
exactly one native present. An exact `vkWaitForPresentKHR` success can advance an
X11 extended frame counter. A compositor scene acknowledgement is still required.
No queue/fence/timeout fallback fabricates presentation. Other backends and
drivers lacking the extensions return unknown. The optional bounded wait runs
only for requested evidence; latency/hardware coverage remain acceptance work.

## Linear DMA-BUF imports

The Vulkan device can import one non-disjoint file descriptor with explicit
plane layouts. Ember uses this for the optional direct NV12 decoder path.
The image must fit the exported allocation. On error before fd transfer,
Rust owns the fd. The existing import helper handles errors after transfer,
including memory type selection and failed binding. Keep the mutable view
list restricted to the plane formats for multi-planar DRM images
(VUID-VkImageCreateInfo-pNext-10062). The original single-plane entry point
retains its signature.
