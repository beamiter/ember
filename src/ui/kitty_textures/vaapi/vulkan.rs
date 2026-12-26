//! Import linear AR24, AB24 or explicitly negotiated two-plane NV12 on the
//! same render node. Never reinterpret tiled or unrecognized storage.
use ash::{ext, vk};
use egui_wgpu::RenderState;
use gstreamer as gst;
use gstreamer_allocators::DmaBufMemory;
use gstreamer_video::{VideoCropMeta, VideoFormat, VideoInfoDmaDrm, VideoMeta};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::{Arc, LazyLock};
use wgpu::{hal::api::Vulkan, TextureUses};

// DMA-DRM fourcc names list the most significant component first. On
// little-endian hosts AR24 stores BGRA bytes, AB24 stores RGBA bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Format {
    Ar24,
    Ab24,
    Nv12,
}

impl Format {
    pub(super) fn fourcc(self) -> &'static str {
        match self {
            Self::Ar24 => "AR24",
            Self::Ab24 => "AB24",
            Self::Nv12 => "NV12",
        }
    }

    fn vk(self) -> vk::Format {
        match self {
            Self::Ar24 => vk::Format::B8G8R8A8_UNORM,
            Self::Ab24 => vk::Format::R8G8B8A8_UNORM,
            Self::Nv12 => vk::Format::G8_B8R8_2PLANE_420_UNORM,
        }
    }

    fn texture(self) -> wgpu::TextureFormat {
        match self {
            Self::Ar24 => wgpu::TextureFormat::Bgra8Unorm,
            Self::Ab24 => wgpu::TextureFormat::Rgba8Unorm,
            Self::Nv12 => wgpu::TextureFormat::NV12,
        }
    }

    fn video(self) -> VideoFormat {
        match self {
            Self::Ar24 => VideoFormat::Bgra,
            Self::Ab24 => VideoFormat::Rgba,
            Self::Nv12 => VideoFormat::Nv12,
        }
    }
}

pub(super) struct Capabilities {
    pub(super) node: (u32, u32),
    pub(super) formats: Vec<Format>,
    pub(super) direct_nv12: bool,
}

const EXTERNAL: wgpu::Features = wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF;

/// Called only after egui has selected an adapter for the actual window.
/// Never replace that adapter, even when a different GPU supports VA.
pub(super) fn open_device(
    adapter: &wgpu::Adapter,
    base: &wgpu::DeviceDescriptor<'_>,
) -> Option<(wgpu::Device, wgpu::Queue)> {
    if super::direct_requested()
        && adapter
            .features()
            .contains(wgpu::Features::TEXTURE_FORMAT_NV12)
    {
        let mut direct = base.clone();
        direct.required_features |= wgpu::Features::TEXTURE_FORMAT_NV12;
        if let Some(opened) = try_open(adapter, &direct) {
            return Some(opened);
        }
    }
    try_open(adapter, base)
}

fn try_open(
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
        let version = instance
            .get_physical_device_properties(physical)
            .api_version;
        if version < vk::API_VERSION_1_1 {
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
        let mut formats: Vec<_> = [Format::Ar24, Format::Ab24, Format::Nv12]
            .into_iter()
            .filter_map(|format| {
                let direct = format == Format::Nv12;
                if direct
                    && (!super::direct_requested()
                        || !device
                            .features()
                            .contains(wgpu::Features::TEXTURE_FORMAT_NV12)
                        || version < vk::API_VERSION_1_2
                        || size.0 % 2 != 0
                        || size.1 % 2 != 0)
                {
                    return None;
                }
                let mut modifier = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
                    .drm_format_modifier(0)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE);
                let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default()
                    .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
                let mut query = vk::PhysicalDeviceImageFormatInfo2::default()
                    .format(format.vk())
                    .ty(vk::ImageType::TYPE_2D)
                    .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                    .usage(vk::ImageUsageFlags::SAMPLED)
                    .push_next(&mut modifier)
                    .push_next(&mut external);
                // Match the HAL's mutable, non-disjoint image and its complete
                // view format list, including both aspect-specific views.
                let views = [vk::Format::R8_UNORM, vk::Format::R8G8_UNORM];
                let mut view_list = vk::ImageFormatListCreateInfo::default().view_formats(&views);
                if direct {
                    query = query
                        .flags(
                            vk::ImageCreateFlags::MUTABLE_FORMAT
                                | vk::ImageCreateFlags::EXTENDED_USAGE,
                        )
                        .push_next(&mut view_list);
                }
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
                if !filterable(instance, physical, format.vk(), if direct { 2 } else { 1 })
                    || (direct && !views.iter().all(|v| filterable(instance, physical, *v, 1)))
                {
                    return None;
                }
                Some(format)
            })
            .collect();
        let direct_nv12 = formats.contains(&Format::Nv12);
        formats.retain(|format| *format != Format::Nv12);
        if formats.is_empty() && !direct_nv12 {
            return None;
        }
        Some(Capabilities {
            node: (
                drm.render_major.try_into().ok()?,
                drm.render_minor.try_into().ok()?,
            ),
            formats,
            direct_nv12,
        })
    }
}

// Image views need their own modifier-specific sampling features, even
// when the parent multi-planar format itself is filterable.
unsafe fn filterable(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    format: vk::Format,
    planes: u32,
) -> bool {
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
    // SAFETY: queried on the instance owning physical; both output chains
    // and the second call's preallocated property list outlive the calls.
    unsafe {
        instance.get_physical_device_format_properties2(
            physical,
            format,
            &mut vk::FormatProperties2::default().push_next(&mut list),
        );
        if list.drm_format_modifier_count == 0 {
            return false;
        }
        let mut props = vec![
            vk::DrmFormatModifierPropertiesEXT::default();
            list.drm_format_modifier_count as usize
        ];
        list.p_drm_format_modifier_properties = props.as_mut_ptr();
        instance.get_physical_device_format_properties2(
            physical,
            format,
            &mut vk::FormatProperties2::default().push_next(&mut list),
        );
        props.iter().any(|p| sampleable_linear(p, planes))
    }
}

fn sampleable_linear(p: &vk::DrmFormatModifierPropertiesEXT, planes: u32) -> bool {
    p.drm_format_modifier == 0
        && p.drm_format_modifier_plane_count == planes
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

fn nv12_layout(
    (width, height): (u32, u32),
    offsets: &[usize],
    strides: &[i32],
    bytes: usize,
) -> Option<[vk::SubresourceLayout; 2]> {
    let [0, uv] = *offsets else { return None };
    let [y_stride, uv_stride] = *strides else {
        return None;
    };
    let width = width as usize;
    let height = height as usize;
    let y = usize::try_from(y_stride).ok()?;
    let c = usize::try_from(uv_stride).ok()?;
    if width == 0
        || height == 0
        || width % 2 != 0
        || height % 2 != 0
        || y < width
        || c < width
        || c % 2 != 0
        || uv % 2 != 0
        || y.checked_mul(height)? > uv
        || uv.checked_add(c.checked_mul(height / 2)?)? > bytes
    {
        return None;
    }
    Some([
        vk::SubresourceLayout::default().row_pitch(y as u64),
        vk::SubresourceLayout::default()
            .offset(uv as u64)
            .row_pitch(c as u64),
    ])
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
struct Color {
    bt709: bool,
    cosited_left: bool,
}

fn nv12_color(caps: &gst::CapsRef) -> Option<Color> {
    let video = caps.structure(0)?;
    if video.get::<&str>("interlace-mode").ok()? != "progressive" {
        return None;
    }
    let bt709 = match video.get::<&str>("colorimetry").ok()? {
        "bt709" => true,
        "bt601" => false,
        _ => return None,
    };
    let cosited_left = match video.get::<&str>("chroma-site").ok()? {
        "mpeg2" => true,
        "jpeg" => false,
        _ => return None,
    };
    Some(Color {
        bt709,
        cosited_left,
    })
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

// dup() produces a new descriptor number for the same underlying buffer.
// Never acquire foreign ownership twice, including during asynchronous release.
type Identity = (u64, u64);
static ACTIVE: LazyLock<parking_lot::Mutex<std::collections::HashSet<Identity>>> =
    LazyLock::new(Default::default);
struct Reservation(Identity);

impl Reservation {
    fn claim(file: &std::fs::Metadata) -> Option<Arc<Self>> {
        use std::os::unix::fs::MetadataExt;
        let key = (file.dev(), file.ino());
        ACTIVE.lock().insert(key).then(|| Arc::new(Self(key)))
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        ACTIVE.lock().remove(&self.0);
    }
}

pub(in super::super) struct Lease {
    pub(in super::super) texture: wgpu::Texture,
    color: Option<Color>,
    sample: gst::Sample,
    device: wgpu::Device,
    queue: wgpu::Queue,
    image: vk::Image,
    slot: Arc<()>,
    reservation: Arc<Reservation>,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum ImportError {
    Pending,
    AlreadyAcquired,
    Caps,
    Layout,
    Storage,
    Fence,
    Device,
    Import,
    Acquire,
}

// POLLIN on a DMA-BUF means all outstanding implicit writers are done.
// A slow producer is not an invalid surface. Check the playback lifetime
// and drain newer samples between bounded waits on the decoder worker.
fn producer_ready(fd: BorrowedFd<'_>, direct: bool) -> Result<(), ImportError> {
    // Direct decoder surfaces may also carry read fences for reference
    // pictures. Wait for all currently attached fences in that case.
    let events = if direct { libc::POLLOUT } else { libc::POLLIN };
    let mut fence = libc::pollfd {
        fd: fd.as_raw_fd(),
        events,
        revents: 0,
    };
    // SAFETY: one initialized pollfd, borrowed descriptor valid throughout.
    match unsafe { libc::poll(&mut fence, 1, 8) } {
        1 if fence.revents == events => Ok(()),
        0 => Err(ImportError::Pending),
        -1 if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {
            Err(ImportError::Pending)
        }
        _ => Err(ImportError::Fence),
    }
}

impl Lease {
    pub(in super::super) fn bind(&self, state: &RenderState) -> egui::TextureId {
        let Some(color) = self.color else {
            return state.renderer.write().register_native_texture(
                &state.device,
                &self.texture.create_view(&Default::default()),
                wgpu::FilterMode::Linear,
            );
        };
        let view = |aspect| {
            self.texture.create_view(&wgpu::TextureViewDescriptor {
                aspect,
                ..Default::default()
            })
        };
        state.renderer.write().register_nv12(
            &state.device,
            &view(wgpu::TextureAspect::Plane0),
            &view(wgpu::TextureAspect::Plane1),
            color.bt709,
            color.cosited_left,
        )
    }

    pub(super) fn belongs_to(&self, state: &RenderState) -> bool {
        self.device == state.device
    }

    pub(super) fn import(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        sample: &gst::Sample,
        size: (u32, u32),
        slot: Arc<()>,
        supported: &[Format],
    ) -> Result<Self, ImportError> {
        let caps = sample.caps().ok_or(ImportError::Caps)?;
        let format = negotiated_format(caps, size, supported).ok_or(ImportError::Caps)?;
        let color = if format == Format::Nv12 {
            Some(nv12_color(caps).ok_or(ImportError::Caps)?)
        } else {
            None
        };
        let buffer = sample.buffer().ok_or(ImportError::Storage)?;
        let meta = buffer.meta::<VideoMeta>().ok_or(ImportError::Layout)?;
        if buffer.n_memory() != 1
            || meta.n_planes() != if color.is_some() { 2 } else { 1 }
            || (meta.width(), meta.height()) != size
            || meta.offset().first() != Some(&0)
            || (meta.format() != VideoFormat::DmaDrm && meta.format() != format.video())
            || buffer
                .meta::<VideoCropMeta>()
                .is_some_and(|crop| crop.rect() != (0, 0, size.0, size.1))
        {
            return Err(ImportError::Layout);
        }
        let storage = buffer
            .peek_memory(0)
            .downcast_memory_ref::<DmaBufMemory>()
            .ok_or(ImportError::Storage)?;
        if storage.offset() != 0 || storage.fd() < 0 {
            return Err(ImportError::Storage);
        }
        // SAFETY: The sample owns the memory for this whole scope. Only a
        // duplicated fd is passed to Vulkan once the producer is ready.
        let fd = unsafe { BorrowedFd::borrow_raw(storage.fd()) };
        producer_ready(fd, color.is_some())?;
        let fd = fd.try_clone_to_owned().map_err(|_| ImportError::Storage)?;
        let file = std::fs::File::from(fd);
        let metadata = file.metadata().map_err(|_| ImportError::Storage)?;
        let allocation = metadata.len();
        if storage.size() as u64 > allocation {
            return Err(ImportError::Storage);
        }
        let reservation = Reservation::claim(&metadata).ok_or(ImportError::AlreadyAcquired)?;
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
        let mut hal = wgpu::hal::TextureDescriptor {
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
        let imported = {
            // SAFETY: on the same render node with an explicit linear modifier.
            // The VA sample pins this one allocation until the queue releases it.
            let raw = unsafe { device.as_hal::<Vulkan>() }.ok_or(ImportError::Device)?;
            if color.is_some() {
                let planes = nv12_layout(size, meta.offset(), meta.stride(), storage.size())
                    .ok_or(ImportError::Layout)?;
                // The public descriptor uses NV12's implicit plane views. The
                // HAL needs the explicit mutable-format list for DRM tiling.
                hal.view_formats =
                    vec![wgpu::TextureFormat::R8Unorm, wgpu::TextureFormat::Rg8Unorm];
                // SAFETY: one fd, two disjoint byte ranges, matching format
                // list and plane count, no Vulkan DISJOINT allocation flag.
                unsafe { raw.texture_from_dmabuf_planes(file.into(), &hal, 0, &planes, allocation) }
            } else {
                let pitch =
                    layout(size, meta.stride()[0], storage.size()).ok_or(ImportError::Layout)?;
                // SAFETY: one validated, full-size BGRA or RGBA plane.
                let plane = vk::SubresourceLayout::default().row_pitch(pitch);
                unsafe {
                    raw.texture_from_dmabuf_planes(file.into(), &hal, 0, &[plane], allocation)
                }
            }
            .map_err(|_| ImportError::Import)?
        };
        let image = unsafe { imported.raw_handle() };
        if barrier(device, queue, image, true).is_none() {
            // SAFETY: The acquire encoder was never submitted and this HAL
            // texture has not been wrapped, so no GPU or WGPU user exists.
            use wgpu::hal::Device as _;
            unsafe {
                device
                    .as_hal::<Vulkan>()
                    .ok_or(ImportError::Device)?
                    .destroy_texture(imported)
            };
            return Err(ImportError::Acquire);
        }
        let texture = unsafe {
            device.create_texture_from_hal::<Vulkan>(imported, &desc, TextureUses::RESOURCE)
        };
        Ok(Self {
            texture,
            color,
            sample: sample.clone(),
            device: device.clone(),
            queue: queue.clone(),
            image,
            slot,
            reservation,
        })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // The cache retires bindings only after their last drawing pass.
        // The VA buffer cannot be recycled until the GPU finishes sampling
        // and transfers ownership back to the producer's queue.
        if barrier(&self.device, &self.queue, self.image, false).is_none() {
            log::warn!("VA Vulkan DMA-BUF release barrier unavailable");
        }
        let keep = (
            self.sample.clone(),
            self.texture.clone(),
            self.slot.clone(),
            self.reservation.clone(),
        );
        self.queue.on_submitted_work_done(move || {
            drop(keep);
            log::trace!("VA Vulkan DMA-BUF lease retired after queue completion");
        });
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
fn duplicate_fds_cannot_reacquire_a_surface_before_queue_completion() {
    use std::os::fd::OwnedFd;
    let (reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
    let reader = std::fs::File::from(OwnedFd::from(reader));
    let duplicate = reader.try_clone().unwrap();
    let other = std::fs::File::from(OwnedFd::from(writer));
    let active = Reservation::claim(&reader.metadata().unwrap()).unwrap();
    let in_flight = active.clone();
    drop(active);
    assert!(Reservation::claim(&duplicate.metadata().unwrap()).is_none());
    assert!(Reservation::claim(&other.metadata().unwrap()).is_some());
    drop(in_flight);
    assert!(Reservation::claim(&duplicate.metadata().unwrap()).is_some());
}

#[test]
fn producer_timeout_can_be_retried_but_a_failed_descriptor_is_rejected() {
    use std::io::Write;
    use std::os::{fd::AsFd, unix::net::UnixStream};

    let (reader, mut writer) = UnixStream::pair().unwrap();
    assert_eq!(
        producer_ready(reader.as_fd(), false),
        Err(ImportError::Pending)
    );
    assert_eq!(producer_ready(reader.as_fd(), true), Ok(()));
    writer.write_all(&[1]).unwrap();
    assert_eq!(producer_ready(reader.as_fd(), false), Ok(()));
    drop(writer);
    assert_eq!(
        producer_ready(reader.as_fd(), false),
        Err(ImportError::Fence)
    );
}

#[test]
fn import_requires_a_single_linear_filterable_plane() {
    let mut property = vk::DrmFormatModifierPropertiesEXT::default()
        .drm_format_modifier_plane_count(1)
        .drm_format_modifier_tiling_features(vk::FormatFeatureFlags::SAMPLED_IMAGE);
    assert!(!sampleable_linear(&property, 1));
    property.drm_format_modifier_tiling_features |=
        vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR;
    assert!(sampleable_linear(&property, 1));
    assert!(!sampleable_linear(&property, 2));
    let nv12 = property.drm_format_modifier_plane_count(2);
    assert!(sampleable_linear(&nv12, 2));
    assert!(!sampleable_linear(&nv12, 1));
    assert!(!sampleable_linear(&nv12.drm_format_modifier(1), 2));
    assert!(!sampleable_linear(&property.drm_format_modifier(1), 1));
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
    let window = Arc::new(window);
    let instance = wgpu::Instance::default();
    let surface = instance.create_surface(window.clone()).unwrap();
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
    drop(surface);
    verify_surface_submission(window, state);
}

// Reuse the same X11 event loop and adapter. The texture deliberately has no
// COPY_DST usage. A software adapter suffices to check the native draw gate.
#[cfg(test)]
fn verify_surface_submission(window: Arc<winit::window::Window>, state: RenderState) {
    use egui::{epaint::ClippedPrimitive, Color32, Mesh, Rect, ViewportId};
    use egui_wgpu::{winit::Painter, WgpuConfiguration, WgpuSetupExisting};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let root = ViewportId::ROOT;
    let other = ViewportId::from_hash_of("observer");
    let config = WgpuConfiguration {
        wgpu_setup: WgpuSetupExisting {
            instance: state.instance,
            adapter: state.adapter,
            device: state.device,
            queue: state.queue,
        }
        .into(),
        ..Default::default()
    };
    let mut painter = pollster::block_on(Painter::new(
        Default::default(),
        config,
        false,
        Default::default(),
    ));
    pollster::block_on(painter.set_window(root, Some(window.clone()))).unwrap();
    let state = painter.render_state().unwrap();
    let texture = state.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("test video submission"),
        size: wgpu::Extent3d {
            width: 8,
            height: 8,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let view = texture.create_view(&Default::default());
    let counter = Arc::new(AtomicUsize::new(0));
    let register = |owner| {
        let mut renderer = state.renderer.write();
        let id = renderer.register_native_texture(&state.device, &view, wgpu::FilterMode::Linear);
        renderer.track_video_submission(id, owner, counter.clone());
        id
    };
    let id = register(root);
    let foreign = register(other);
    let replaced = register(root);
    state
        .renderer
        .write()
        .update_egui_texture_from_wgpu_texture(
            &state.device,
            &view,
            wgpu::FilterMode::Linear,
            replaced,
        );
    let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(8., 8.));
    let draw = |texture_id, clip_rect| {
        let mut mesh = Mesh::with_texture(texture_id);
        mesh.add_rect_with_uv(
            rect,
            Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)),
            Color32::WHITE,
        );
        ClippedPrimitive {
            clip_rect,
            primitive: egui::epaint::Primitive::Mesh(mesh),
        }
    };
    // No compressed frames: a real poster draw can warm the stream layer,
    // but cannot acknowledge the software player's first picture.
    use super::super::{tests::unopened_audio_stream, Cache, Key, WindowStreamAudio};
    let image = unopened_audio_stream();
    let raster = image.playback.as_ref().unwrap().raster();
    drop(jterm_core::inline_media::take_stream_input(raster).unwrap());
    let mut cache = Cache {
        provider: Some(Arc::new(|_, _, _| None)),
        stream_audio: Some(WindowStreamAudio::default()),
        ..Default::default()
    };
    let poster = cache
        .for_paint(&Default::default(), &image, rect, rect, 1., Some(&state))
        .unwrap();
    let key = Key::for_scale(&image, 1., 2048).unwrap();
    let first = cache.first_submission(key, &state).unwrap().clone();
    let mut paint = |viewport, jobs: &[ClippedPrimitive]| {
        painter.paint_and_update_textures(
            viewport,
            1.,
            [0.; 4],
            jobs,
            &mut Default::default(),
            Vec::new(),
            &window,
        );
        painter.last_presented_viewport()
    };
    assert_eq!(paint(root, &[draw(poster.id, rect)]), Some(root));
    assert_eq!(first.load(Ordering::Acquire), 0, "transparent poster");
    let picture = cache.upload(&image, key, &state, 1, &image.data);
    assert_eq!(picture, poster.id, "same persistent texture");
    assert!(Arc::ptr_eq(
        &first,
        cache.first_submission(key, &state).unwrap()
    ));
    state
        .renderer
        .write()
        .track_video_submission(picture, root, first.clone());
    assert_eq!(paint(other, &[draw(foreign, rect)]), None, "no surface");
    assert_eq!(first.load(Ordering::Acquire), 0);
    assert_eq!(paint(root, &[draw(picture, rect)]), Some(root));
    assert_eq!(first.load(Ordering::Acquire), 1);
    let clipped = Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::ZERO);
    assert_eq!(
        paint(
            root,
            &[draw(id, clipped), draw(foreign, rect), draw(replaced, rect)]
        ),
        Some(root)
    );
    assert_eq!(counter.load(Ordering::Acquire), 0);
    for _ in 0..2 {
        assert_eq!(paint(root, &[draw(id, rect), draw(id, rect)]), Some(root));
        assert_eq!(counter.load(Ordering::Acquire), 1);
    }
    for id in [id, foreign, replaced] {
        state.renderer.write().free_texture(&id);
    }
    assert_eq!(Arc::strong_count(&counter), 1);
}

#[test]
fn nv12_requires_declared_sdr_color_and_chroma_site() {
    gst::init().unwrap();
    let parse = |tail: &str| {
        let caps = format!(
            "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=NV12,width=320,height=180,{tail}"
        )
        .parse::<gst::Caps>()
        .unwrap();
        assert_eq!(
            negotiated_format(&caps, (320, 180), &[Format::Nv12]),
            Some(Format::Nv12)
        );
        nv12_color(&caps)
    };
    for (matrix, site, bt709, cosited_left) in [
        ("bt601", "jpeg", false, false),
        ("bt709", "mpeg2", true, true),
    ] {
        let value = parse(&format!(
            "interlace-mode=progressive,colorimetry={matrix},chroma-site={site}"
        ));
        assert_eq!(
            value,
            Some(Color {
                bt709,
                cosited_left
            })
        );
    }
    for tail in [
        "interlace-mode=progressive",
        "interlace-mode=progressive,colorimetry=bt709",
        "interlace-mode=interleaved,colorimetry=bt709,chroma-site=mpeg2",
        "interlace-mode=progressive,colorimetry=bt2020,chroma-site=mpeg2",
        "interlace-mode=progressive,colorimetry=bt601,chroma-site=dv",
    ] {
        assert_eq!(parse(tail), None);
    }
}

#[test]
fn nv12_requires_two_non_overlapping_full_linear_planes() {
    let size = (320, 180);
    let y = 384 * 192;
    let bytes = y + 384 * 90;
    let planes = nv12_layout(size, &[0, y], &[384, 384], bytes).unwrap();
    assert_eq!(planes[0].row_pitch, 384);
    assert_eq!(planes[1].offset, y as u64);
    for (size, offset, pitch, available) in [
        ((319, 180), y, 384, bytes),
        ((320, 179), y, 384, bytes),
        (size, y - 1, 384, bytes),
        (size, 384 * 179, 384, bytes),
        (size, usize::MAX - 1, 384, usize::MAX),
        (size, y, -384, bytes),
        (size, y, 319, bytes),
        (size, y, 384, bytes - 1),
    ] {
        assert!(nv12_layout(size, &[0, offset], &[384, pitch], available).is_none());
    }
    assert!(nv12_layout(size, &[0], &[384], bytes).is_none());
    assert!(nv12_layout(size, &[4, y], &[384, 384], bytes).is_none());
}

/// Exercise the same two plane views and final draw shader with known bytes
/// on any WGPU adapter. No VA decoder or external-memory import is implied.
#[test]
#[ignore = "requires a WGPU adapter"]
fn nv12_shader_pixels_and_following_rgba_draw() {
    use egui::{
        epaint::{ClippedPrimitive, Primitive},
        Color32, Mesh, Rect,
    };
    use egui_wgpu::{Renderer, RendererOptions, ScreenDescriptor};
    use wgpu::{TextureFormat as F, TextureUsages as U};
    let state = pollster::block_on(RenderState::create(
        &Default::default(),
        &wgpu::Instance::default(),
        None,
        Default::default(),
    ))
    .unwrap();
    let (device, queue) = (&state.device, &state.queue);
    let make = |width, height, format, usage| {
        device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage,
            view_formats: &[],
        })
    };
    let plane = |side, format, row, data: &[u8]| {
        let texture = make(side, side, format, U::TEXTURE_BINDING | U::COPY_DST);
        queue.write_texture(
            texture.as_image_copy(),
            data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: None,
            },
            texture.size(),
        );
        texture.create_view(&Default::default())
    };
    let white = plane(1, F::Rgba8Unorm, 4, &[255; 4]);
    for format in [F::Rgba8Unorm, F::Rgba8UnormSrgb] {
        let mut renderer = Renderer::new(device, format, RendererOptions::PREDICTABLE);
        let screen = ScreenDescriptor {
            size_in_pixels: [8, 2],
            pixels_per_point: 1.0,
        };
        let output = make(8, 2, format, U::RENDER_ATTACHMENT | U::COPY_SRC);
        let plain = renderer.register_native_texture(device, &white, wgpu::FilterMode::Linear);
        let mut jobs = Vec::new();
        for (i, (luma, uv, bt709)) in [
            (81, [90, 240], false),
            (32, [240, 118], true),
            (126, [128, 128], false),
            (0, [0, 0], false),
        ]
        .into_iter()
        .enumerate()
        {
            let id = if i == 3 {
                plain
            } else {
                renderer.register_nv12(
                    device,
                    &plane(2, F::R8Unorm, 2, &[luma; 4]),
                    &plane(1, F::Rg8Unorm, 2, &uv),
                    bt709,
                    bt709,
                )
            };
            let mut mesh = Mesh::with_texture(id);
            let rect = Rect::from_min_size(egui::pos2(i as f32 * 2., 0.), egui::vec2(2., 2.));
            mesh.add_rect_with_uv(
                rect,
                Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)),
                Color32::WHITE,
            );
            jobs.push(ClippedPrimitive {
                clip_rect: rect,
                primitive: Primitive::Mesh(mesh),
            });
        }
        let mut encoder = device.create_command_encoder(&Default::default());
        let commands = renderer.update_buffers(device, queue, &mut encoder, &jobs, &screen);
        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &output.create_view(&Default::default()),
                        resolve_target: None,
                        depth_slice: None,
                        ops: Default::default(),
                    })],
                    ..Default::default()
                })
                .forget_lifetime();
            renderer.render(&mut pass, &jobs, &screen);
        }
        let bytes = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 512,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            output.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &bytes,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(256),
                    rows_per_image: None,
                },
            },
            output.size(),
        );
        let submission = queue.submit(commands.into_iter().chain([encoder.finish()]));
        bytes.map_async(wgpu::MapMode::Read, .., |r| r.unwrap());
        device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(std::time::Duration::from_secs(10)),
            })
            .unwrap();
        let pixels = bytes.slice(..).get_mapped_range().unwrap();
        for row in pixels.chunks_exact(256) {
            for (i, pixel) in row[..32].chunks_exact(4).enumerate() {
                let expected = [
                    [254u8, 0, 0, 255],
                    [0, 0, 255, 255],
                    [128, 128, 128, 255],
                    [255; 4],
                ][i / 2];
                assert!(
                    pixel.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 2),
                    "{format:?} x={i} {pixel:?} != {expected:?}"
                );
            }
        }
        eprintln!(
            "{:?} on {:?}: {:?} red, blue, gray, white",
            format,
            state.adapter.get_info().name,
            &pixels[..32]
        );
    }
}
