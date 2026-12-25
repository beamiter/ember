//! Import a single-plane linear AR24 or AB24 surface. Never reinterpret NV12, tiled
//! storage, a foreign adapter's surfaces, or an unrecognized plane layout.
use ash::{ext, vk};
use egui_wgpu::RenderState;
use gstreamer as gst;
use gstreamer_allocators::DmaBufMemory;
use gstreamer_video::{VideoCropMeta, VideoFormat, VideoInfoDmaDrm, VideoMeta};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::Arc;
use wgpu::{hal::api::Vulkan, TextureUses};

// DMA-DRM fourcc names list the most significant component first. On
// little-endian hosts AR24 stores BGRA bytes, AB24 stores RGBA bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Format {
    Ar24,
    Ab24,
}

impl Format {
    pub(super) fn fourcc(self) -> &'static str {
        match self {
            Self::Ar24 => "AR24",
            Self::Ab24 => "AB24",
        }
    }

    fn vk(self) -> vk::Format {
        match self {
            Self::Ar24 => vk::Format::B8G8R8A8_UNORM,
            Self::Ab24 => vk::Format::R8G8B8A8_UNORM,
        }
    }

    fn texture(self) -> wgpu::TextureFormat {
        match self {
            Self::Ar24 => wgpu::TextureFormat::Bgra8Unorm,
            Self::Ab24 => wgpu::TextureFormat::Rgba8Unorm,
        }
    }

    fn video(self) -> VideoFormat {
        match self {
            Self::Ar24 => VideoFormat::Bgra,
            Self::Ab24 => VideoFormat::Rgba,
        }
    }
}

pub(super) struct Capabilities {
    pub(super) node: (u32, u32),
    pub(super) formats: Vec<Format>,
}

const EXTERNAL: wgpu::Features = wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF;

/// Called only after egui has selected an adapter for the actual window.
/// Never replace that adapter, even when a different GPU supports VA.
pub(super) fn open_device(
    adapter: &wgpu::Adapter,
    base: &wgpu::DeviceDescriptor<'_>,
) -> Option<(wgpu::Device, wgpu::Queue)> {
    let info = adapter.get_info();
    if info.backend != wgpu::Backend::Vulkan
        || info.device_type == wgpu::DeviceType::Cpu
        || !adapter.features().contains(EXTERNAL)
    {
        return None;
    }
    let mut desc = base.clone();
    desc.required_features |= EXTERNAL;
    if !desc.required_limits.check_limits(&adapter.limits()) {
        return None;
    }
    // SAFETY: We use the adapter's own instance, only append extensions
    // advertised by that physical device and pass the exact HAL features,
    // limits and memory hints to create_device_from_hal on the same adapter.
    let opened = unsafe {
        let raw = adapter.as_hal::<Vulkan>()?;
        let available = raw
            .shared_instance()
            .raw_instance()
            .enumerate_device_extension_properties(raw.raw_physical_device())
            .ok()?;
        let required = [
            ext::queue_family_foreign::NAME,
            ext::physical_device_drm::NAME,
        ];
        for name in required {
            if !available
                .iter()
                .any(|e| e.extension_name_as_c_str().ok() == Some(name))
            {
                return None;
            }
        }
        raw.open_with_callback(
            desc.required_features,
            &desc.required_limits,
            &desc.memory_hints,
            Some(Box::new(move |args| {
                for ext in required {
                    if !args.extensions.contains(&ext) {
                        args.extensions.push(ext);
                    }
                }
            })),
        )
        .ok()?
    };
    unsafe { adapter.create_device_from_hal::<Vulkan>(opened, &desc) }.ok()
}

pub(super) fn compatible_device(device: &wgpu::Device, size: (u32, u32)) -> Option<Capabilities> {
    if cfg!(target_endian = "big") {
        return None;
    }
    // SAFETY: All Vulkan queries use the instance owning this physical device.
    // The chained structs live through each query. No external handles escape.
    unsafe {
        let raw = device.as_hal::<Vulkan>()?;
        for required in [
            ext::queue_family_foreign::NAME,
            ext::physical_device_drm::NAME,
        ] {
            if !raw.enabled_device_extensions().contains(&required) {
                return None;
            }
        }
        let instance = raw.shared_instance().raw_instance();
        let physical = raw.raw_physical_device();
        if instance
            .get_physical_device_properties(physical)
            .api_version
            < vk::API_VERSION_1_1
        {
            return None;
        }
        let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
        instance.get_physical_device_properties2(
            physical,
            &mut vk::PhysicalDeviceProperties2::default().push_next(&mut drm),
        );
        if drm.has_render != vk::TRUE {
            return None;
        }

        // Check the exact VkFormat, linear modifier and output dimensions for
        // every format offered to VA before claiming the compressed stream.
        let formats: Vec<_> = [Format::Ar24, Format::Ab24]
            .into_iter()
            .filter_map(|format| {
                let mut modifier = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
                    .drm_format_modifier(0)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE);
                let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default()
                    .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
                let query = vk::PhysicalDeviceImageFormatInfo2::default()
                    .format(format.vk())
                    .ty(vk::ImageType::TYPE_2D)
                    .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                    .usage(vk::ImageUsageFlags::SAMPLED)
                    .push_next(&mut modifier)
                    .push_next(&mut external);
                let mut flags = vk::ExternalImageFormatProperties::default();
                let mut result = vk::ImageFormatProperties2::default().push_next(&mut flags);
                instance
                    .get_physical_device_image_format_properties2(physical, &query, &mut result)
                    .ok()?;
                let limit = result.image_format_properties.max_extent;
                if size.0 > limit.width
                    || size.1 > limit.height
                    || !flags
                        .external_memory_properties
                        .external_memory_features
                        .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
                {
                    return None;
                }
                // A sampleable modifier need not support egui's linear filtering.
                let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
                instance.get_physical_device_format_properties2(
                    physical,
                    format.vk(),
                    &mut vk::FormatProperties2::default().push_next(&mut list),
                );
                let mut props = vec![
                    vk::DrmFormatModifierPropertiesEXT::default();
                    list.drm_format_modifier_count as usize
                ];
                list.p_drm_format_modifier_properties = props.as_mut_ptr();
                instance.get_physical_device_format_properties2(
                    physical,
                    format.vk(),
                    &mut vk::FormatProperties2::default().push_next(&mut list),
                );
                if !props.iter().any(sampleable_linear) {
                    return None;
                }
                Some(format)
            })
            .collect();
        if formats.is_empty() {
            return None;
        }
        Some(Capabilities {
            node: (
                drm.render_major.try_into().ok()?,
                drm.render_minor.try_into().ok()?,
            ),
            formats,
        })
    }
}

fn sampleable_linear(p: &vk::DrmFormatModifierPropertiesEXT) -> bool {
    p.drm_format_modifier == 0
        && p.drm_format_modifier_plane_count == 1
        && p.drm_format_modifier_tiling_features.contains(
            vk::FormatFeatureFlags::SAMPLED_IMAGE
                | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR,
        )
}

fn layout(size: (u32, u32), stride: i32, bytes: usize) -> Option<u64> {
    let pitch = u32::try_from(stride).ok()?;
    if size.0 == 0
        || size.1 == 0
        || pitch % 4 != 0
        || pitch < size.0.checked_mul(4)?
        || (pitch as usize).checked_mul(size.1 as usize)? > bytes
    {
        return None;
    }
    Some(pitch.into())
}

fn negotiated_format(
    caps: &gst::CapsRef,
    size: (u32, u32),
    supported: &[Format],
) -> Option<Format> {
    if !caps.is_fixed() || !gstreamer_video::is_dma_drm_caps(caps) {
        return None;
    }
    let info = VideoInfoDmaDrm::from_caps(caps).ok()?;
    if info.modifier() != 0 || (info.width(), info.height()) != size {
        return None;
    }
    supported
        .iter()
        .copied()
        .find(|f| info.fourcc().to_le_bytes() == f.fourcc().as_bytes())
}

pub(in super::super) struct Lease {
    pub(in super::super) texture: wgpu::Texture,
    sample: gst::Sample,
    device: wgpu::Device,
    queue: wgpu::Queue,
    image: vk::Image,
    slot: Arc<()>,
}

impl Lease {
    pub(super) fn belongs_to(&self, state: &RenderState) -> bool {
        self.device == state.device
    }

    pub(super) fn import(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        sample: gst::Sample,
        size: (u32, u32),
        slot: Arc<()>,
        supported: &[Format],
    ) -> Option<Self> {
        let format = negotiated_format(sample.caps()?, size, supported)?;
        let buffer = sample.buffer()?;
        let meta = buffer.meta::<VideoMeta>()?;
        if buffer.n_memory() != 1
            || meta.n_planes() != 1
            || (meta.width(), meta.height()) != size
            || meta.offset() != [0]
            || (meta.format() != VideoFormat::DmaDrm && meta.format() != format.video())
            || buffer
                .meta::<VideoCropMeta>()
                .is_some_and(|crop| crop.rect() != (0, 0, size.0, size.1))
        {
            return None;
        }
        let storage = buffer
            .peek_memory(0)
            .downcast_memory_ref::<DmaBufMemory>()?;
        if storage.offset() != 0 || storage.fd() < 0 {
            return None;
        }
        let pitch = layout(size, meta.stride()[0], storage.size())?;
        // SAFETY: The sample owns the memory for this whole scope. Only a
        // duplicated fd is passed to Vulkan. POLLIN on a DMA-BUF signals all
        // outstanding implicit writers; never wait for a fence in the UI.
        let fd = unsafe { BorrowedFd::borrow_raw(storage.fd()) }
            .try_clone_to_owned()
            .ok()?;
        let mut fence = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut fence, 1, 100) } != 1 || fence.revents != libc::POLLIN {
            return None;
        }
        let desc = wgpu::TextureDescriptor {
            label: Some("VA DMA-BUF"),
            size: wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: format.texture(),
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        };
        let hal = wgpu::hal::TextureDescriptor {
            label: desc.label,
            size: desc.size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: desc.dimension,
            format: format.texture(),
            usage: TextureUses::RESOURCE,
            memory_flags: wgpu::hal::MemoryFlags::empty(),
            view_formats: vec![],
        };
        // SAFETY: The fixed VA pipeline produced a single, linear, full-size
        // BGRA or RGBA plane on this render node. The HAL and public descriptors match.
        // Acquire foreign ownership before the queue samples the image. WGPU
        // tracks RESOURCE, so it never discards the producer's contents.
        let imported = unsafe {
            device
                .as_hal::<Vulkan>()?
                .texture_from_dmabuf_fd(fd, &hal, 0, pitch, 0)
                .ok()?
        };
        let image = unsafe { imported.raw_handle() };
        if barrier(device, queue, image, true).is_none() {
            // SAFETY: The acquire encoder was never submitted and this HAL
            // texture has not been wrapped, so no GPU or WGPU user exists.
            use wgpu::hal::Device as _;
            unsafe { device.as_hal::<Vulkan>()?.destroy_texture(imported) };
            return None;
        }
        let texture = unsafe {
            device.create_texture_from_hal::<Vulkan>(imported, &desc, TextureUses::RESOURCE)
        };
        Some(Self {
            texture,
            sample,
            device: device.clone(),
            queue: queue.clone(),
            image,
            slot,
        })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // The cache retires bindings only after their last drawing pass.
        // The VA buffer cannot be recycled until the GPU finishes sampling
        // and transfers ownership back to the producer's queue.
        let _ = barrier(&self.device, &self.queue, self.image, false);
        let keep = (self.sample.clone(), self.texture.clone(), self.slot.clone());
        self.queue.on_submitted_work_done(move || drop(keep));
    }
}

fn barrier(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    image: vk::Image,
    acquire: bool,
) -> Option<()> {
    let mut encoder = device.create_command_encoder(&Default::default());
    // SAFETY: Record only in this device's active encoder. The caller owns
    // the imported image through completion, and only read-only sampling is
    // permitted between the paired foreign→Vulkan→foreign ownership changes.
    unsafe {
        let raw = device.as_hal::<Vulkan>()?;
        let family = raw.queue_family_index();
        let foreign = vk::QUEUE_FAMILY_FOREIGN_EXT;
        let sample = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
        let general = vk::ImageLayout::GENERAL;
        let read = vk::AccessFlags::SHADER_READ;
        let empty = vk::AccessFlags::empty();
        let change = vk::ImageMemoryBarrier::default()
            .image(image)
            .subresource_range(
                vk::ImageSubresourceRange::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .level_count(1)
                    .layer_count(1),
            )
            .src_queue_family_index(if acquire { foreign } else { family })
            .dst_queue_family_index(if acquire { family } else { foreign })
            .old_layout(if acquire { general } else { sample })
            .new_layout(if acquire { sample } else { general })
            .src_access_mask(if acquire { empty } else { read })
            .dst_access_mask(if acquire { read } else { empty });
        encoder.as_hal_mut::<Vulkan, _, _>(|cmd| {
            raw.raw_device().cmd_pipeline_barrier(
                cmd?.raw_handle(),
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[change],
            );
            Some(())
        })?;
    }
    queue.submit([encoder.finish()]);
    Some(())
}

#[test]
fn import_requires_a_single_linear_filterable_plane() {
    let mut property = vk::DrmFormatModifierPropertiesEXT::default()
        .drm_format_modifier_plane_count(1)
        .drm_format_modifier_tiling_features(vk::FormatFeatureFlags::SAMPLED_IMAGE);
    assert!(!sampleable_linear(&property));
    property.drm_format_modifier_tiling_features |=
        vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR;
    assert!(sampleable_linear(&property));
    assert!(!sampleable_linear(
        &property.drm_format_modifier_plane_count(2)
    ));
    assert!(!sampleable_linear(&property.drm_format_modifier(1)));
}

#[test]
fn requires_exact_linear_format_supported_by_the_selected_device() {
    gst::init().unwrap();
    let caps = |format| {
        format!("video/x-raw(memory:DMABuf), format=DMA_DRM, drm-format={format}, width=320, height=180")
            .parse::<gst::Caps>()
            .unwrap()
    };
    let size = (320, 180);
    let formats = [Format::Ar24, Format::Ab24];
    for format in formats {
        let c = caps(format.fourcc());
        assert_eq!(negotiated_format(&c, size, &formats), Some(format));
        assert_eq!(negotiated_format(&c, (320, 181), &formats), None);
        assert_eq!(negotiated_format(&c, size, &[]), None);
    }
    assert_eq!(
        negotiated_format(&caps("AB24"), size, &[Format::Ar24]),
        None
    );
    assert_eq!(Format::Ar24.texture(), wgpu::TextureFormat::Bgra8Unorm);
    assert_eq!(Format::Ab24.texture(), wgpu::TextureFormat::Rgba8Unorm);
    assert_eq!(Format::Ar24.video(), VideoFormat::Bgra);
    assert_eq!(Format::Ab24.video(), VideoFormat::Rgba);
    for incompatible in [
        "NV12",
        "XR24",
        "AR24:0x0100000000000002",
        "AB24:0x0100000000000002",
    ] {
        assert_eq!(negotiated_format(&caps(incompatible), size, &formats), None);
    }
    let cpu: gst::Caps = "video/x-raw, format=BGRA, width=320, height=180"
        .parse()
        .unwrap();
    assert_eq!(negotiated_format(&cpu, size, &formats), None);
}

#[test]
fn verifies_pitch_bounds_padding_and_allocation() {
    assert_eq!(layout((320, 180), 1344, 1344 * 180), Some(1344));
    for pitch in [-1280, 0, 1276, 1281] {
        assert_eq!(layout((320, 180), pitch, 1344 * 180), None);
    }
    assert_eq!(layout((320, 180), 1344, 1344 * 180 - 1), None);
    assert_eq!(layout((u32::MAX, 1), 1280, 1280), None);
}

/// Exercise the real surface-aware adapter request, including the normal
/// request_device fallback when a native device factory declines the adapter.
#[cfg(test)]
#[test]
#[ignore = "requires an X11 display and a surface-capable WGPU adapter"]
fn native_device_decline_preserves_the_surface_adapter() {
    use egui_wgpu::{WgpuConfiguration, WgpuSetupCreateNew};
    use winit::{event_loop::EventLoop, platform::x11::EventLoopBuilderExtX11, window::Window};

    static SELECTED: std::sync::Mutex<Option<wgpu::Adapter>> = std::sync::Mutex::new(None);
    let events = EventLoop::builder()
        .with_x11()
        .with_any_thread(true)
        .build()
        .unwrap();
    #[allow(deprecated)]
    let window = events
        .create_window(Window::default_attributes().with_visible(false))
        .unwrap();
    let instance = wgpu::Instance::default();
    let surface = instance.create_surface(window).unwrap();
    let mut setup = WgpuSetupCreateNew::without_display_handle();
    setup.native_device_factory = Some(|adapter, desc| {
        if adapter.get_info().device_type == wgpu::DeviceType::Cpu {
            assert!(open_device(adapter, desc).is_none());
        }
        assert!(SELECTED.lock().unwrap().replace(adapter.clone()).is_none());
        None
    });
    let config = WgpuConfiguration {
        wgpu_setup: setup.into(),
        ..Default::default()
    };
    let state = pollster::block_on(RenderState::create(
        &config,
        &instance,
        Some(&surface),
        Default::default(),
    ))
    .unwrap();
    assert_eq!(SELECTED.lock().unwrap().take().unwrap(), state.adapter);
    assert!(state.adapter.is_surface_supported(&surface));
    assert!(surface
        .get_capabilities(&state.adapter)
        .formats
        .contains(&state.target_format));
}
