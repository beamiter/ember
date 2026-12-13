use bytemuck::{Pod, Zeroable};
use std::sync::Arc;

/// Per-cell instance data for GPU rendering.
/// Empty cells on a transparent background need no instance.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct CellInstance {
    /// Grid column
    pub col: u32,
    /// Grid row
    pub row: u32,
    /// Atlas UV: left
    pub glyph_u0: f32,
    /// Atlas UV: top
    pub glyph_v0: f32,
    /// Atlas UV: right
    pub glyph_u1: f32,
    /// Atlas UV: bottom
    pub glyph_v1: f32,
    /// Foreground color RGBA (sRGB)
    pub fg_color: [u8; 4],
    /// Background color RGBA (sRGB)
    pub bg_color: [u8; 4],
    /// Bit flags:
    ///   bit 0: has_glyph (character is not space)
    ///   bit 1: wide (CJK double-width)
    ///   bits 2-4: underline style (0=none, 1=single, 2=double, 3=curly, 4=dotted, 5=dashed)
    ///   bit 5: strikethrough
    ///   bit 6: color glyph
    ///   bit 7: overline
    pub flags: u32,
    /// Horizontal offset within cell for glyph centering (physical pixels)
    pub glyph_offset_x: f32,
    /// Vertical offset from the shared row origin (physical pixels)
    pub glyph_offset_y: f32,
    pub _pad: u32,
}

impl CellInstance {
    pub const FLAG_HAS_GLYPH: u32 = 1;
    pub const FLAG_WIDE: u32 = 2;
    // Documents the flags bit layout shared with the shader; not all are read from Rust.
    #[allow(dead_code)]
    pub const UNDERLINE_SHIFT: u32 = 2;
    pub const UNDERLINE_MASK: u32 = 0b111 << 2; // bits 2-4
    pub const UNDERLINE_SINGLE: u32 = 1 << 2;
    pub const UNDERLINE_DOUBLE: u32 = 2 << 2;
    pub const UNDERLINE_CURLY: u32 = 3 << 2;
    pub const UNDERLINE_DOTTED: u32 = 4 << 2;
    pub const UNDERLINE_DASHED: u32 = 5 << 2;
    pub const FLAG_STRIKETHROUGH: u32 = 32; // bit 5
    pub const FLAG_COLOR_GLYPH: u32 = 64; // bit 6
    pub const FLAG_OVERLINE: u32 = 128; // bit 7

    #[inline]
    pub fn paints(flags: u32, transparent_background: bool) -> bool {
        let ink = Self::FLAG_HAS_GLYPH
            | Self::UNDERLINE_MASK
            | Self::FLAG_STRIKETHROUGH
            | Self::FLAG_OVERLINE;
        !transparent_background || flags & ink != 0
    }

    pub fn vertex_buffer_layout() -> wgpu::VertexBufferLayout<'static> {
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<CellInstance>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &[
                // col_row: vec2<u32> at location 0
                wgpu::VertexAttribute {
                    format: wgpu::VertexFormat::Uint32x2,
                    offset: 0,
                    shader_location: 0,
                },
                // glyph_uv0: vec2<f32> at location 1
                wgpu::VertexAttribute {
                    format: wgpu::VertexFormat::Float32x2,
                    offset: 8,
                    shader_location: 1,
                },
                // glyph_uv1: vec2<f32> at location 2
                wgpu::VertexAttribute {
                    format: wgpu::VertexFormat::Float32x2,
                    offset: 16,
                    shader_location: 2,
                },
                // fg_color: vec4<u8norm> at location 3
                wgpu::VertexAttribute {
                    format: wgpu::VertexFormat::Unorm8x4,
                    offset: 24,
                    shader_location: 3,
                },
                // bg_color: vec4<u8norm> at location 4
                wgpu::VertexAttribute {
                    format: wgpu::VertexFormat::Unorm8x4,
                    offset: 28,
                    shader_location: 4,
                },
                // flags: u32 at location 5
                wgpu::VertexAttribute {
                    format: wgpu::VertexFormat::Uint32,
                    offset: 32,
                    shader_location: 5,
                },
                // glyph_offset: vec2<f32> at location 6
                wgpu::VertexAttribute {
                    format: wgpu::VertexFormat::Float32x2,
                    offset: 36,
                    shader_location: 6,
                },
            ],
        }
    }
}

/// Uniform data passed to the shader each frame.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct GridUniforms {
    /// Viewport (content_rect) width in physical pixels
    pub viewport_width: f32,
    /// Viewport (content_rect) height in physical pixels
    pub viewport_height: f32,
    /// Cell width in physical pixels
    pub cell_width: f32,
    /// Cell height in physical pixels
    pub cell_height: f32,
    /// Atlas texture width in pixels
    pub atlas_width: f32,
    /// Atlas texture height in pixels
    pub atlas_height: f32,
    /// 0.0 = background pass, 1.0 = foreground pass
    pub render_phase: f32,
    /// Sub-line pixel offset for smooth scrolling
    pub scroll_pixel_offset: f32,
    /// First fixed Chat composer row, or -1 when the full surface flows.
    pub fixed_start_row: f32,
    pub fixed_pixel_offset: f32,
    /// Rounded viewport origin in framebuffer pixels (for fragment coordinates).
    pub viewport_origin: [f32; 2],
}

/// A dense sequence of paintable instances, indexed by physical grid row.
/// The previous frame may still own the three Arcs while the next is built.
#[derive(Default)]
pub(crate) struct InstanceRows {
    pub instances: Arc<Vec<CellInstance>>,
    pub offsets: Arc<Vec<usize>>,
    pub counts: Arc<Vec<usize>>,
    scratch: Vec<CellInstance>,
}

impl InstanceRows {
    /// Build each changed row once. Equal-length edits patch in place.
    /// After a length change, move the suffix in one pass, reusing clean
    /// rows without reshaping them. The returned dirty spans cover every
    /// instance whose GPU address may have changed.
    pub fn update(
        &mut self,
        dirty: &mut [bool],
        mut build: impl FnMut(&mut Vec<CellInstance>, usize),
    ) {
        let data = Arc::make_mut(&mut self.instances);
        if dirty.iter().all(|&changed| changed) {
            let offsets = Arc::make_mut(&mut self.offsets);
            let counts = Arc::make_mut(&mut self.counts);
            offsets.clear();
            counts.clear();
            data.clear();
            for row in 0..dirty.len() {
                let offset = data.len();
                build(data, row);
                offsets.push(offset);
                counts.push(data.len() - offset);
            }
            return;
        }

        debug_assert_eq!(self.counts.len(), dirty.len());
        let mut moved_from = None;
        let scratch = &mut self.scratch;
        scratch.clear();
        for (row, changed) in dirty.iter_mut().enumerate() {
            if !*changed && moved_from.is_none() {
                continue;
            }
            let offset = self.offsets[row];
            let count = self.counts[row];
            let start = scratch.len();
            if *changed {
                build(scratch, row);
            } else {
                scratch.extend_from_slice(&data[offset..offset + count]);
            }
            let built = scratch.len() - start;
            if moved_from.is_none() && built == count {
                data[offset..offset + count].copy_from_slice(scratch);
                scratch.clear();
                continue;
            }
            let base = *moved_from.get_or_insert(offset);
            Arc::make_mut(&mut self.offsets)[row] = base + start;
            Arc::make_mut(&mut self.counts)[row] = built;
            *changed = true;
        }
        if let Some(base) = moved_from {
            data.truncate(base);
            data.extend_from_slice(scratch);
            scratch.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use CellInstance as Cell;

    #[test]
    fn only_empty_transparent_instances_can_be_omitted() {
        for flags in 0..=255 {
            assert!(Cell::paints(flags, false));
            let ink = flags & (1 | 28 | 32 | 128) != 0;
            assert_eq!(Cell::paints(flags, true), ink, "{flags:#010b}");
        }
    }

    #[test]
    fn sparse_edits_match_complete_rebuild_and_repair_shifted_upload_ranges() {
        let mut cache = InstanceRows::default();
        let mut expected = [const { Vec::new() }; 5];
        let mut gpu = Vec::<u32>::new();
        // Each shape describes five row lengths in 0..=3. Test all possible
        // dirty masks, including simultaneous insertion and deletion.
        for shape in 0u32..1024 {
            for mask in 0..32 {
                let mut dirty: [bool; 5] =
                    std::array::from_fn(|r| cache.counts.is_empty() || mask & (1 << r) != 0);
                let initial = dirty;
                let held = Arc::clone(&cache.instances);
                let before: Vec<_> = held.iter().map(|instance| instance.col).collect();
                let mut calls = [0; 5];
                cache.update(&mut dirty, |out, row| {
                    calls[row] += 1;
                    expected[row].clear();
                    let width = (shape >> (row * 2)) & 3;
                    for col in 0..width {
                        let value = (shape << 12) | (mask << 7) | (row as u32 * 4 + col);
                        expected[row].push(value);
                        out.push(Cell {
                            row: row as u32,
                            col: value,
                            ..Cell::zeroed()
                        });
                    }
                });
                assert!(held.iter().map(|cell| cell.col).eq(before));
                let mut end = 0;
                gpu.resize(cache.instances.len(), u32::MAX);
                for row in 0..expected.len() {
                    assert_eq!(calls[row], i32::from(initial[row]));
                    assert_eq!(cache.offsets[row], end);
                    assert_eq!(cache.counts[row], expected[row].len());
                    let begin = end;
                    end += cache.counts[row];
                    for (slot, instance) in
                        gpu[begin..end].iter_mut().zip(&cache.instances[begin..end])
                    {
                        assert_eq!(instance.row, row as u32);
                        if dirty[row] {
                            *slot = instance.col;
                        }
                    }
                    assert_eq!(gpu[begin..end], expected[row]);
                }
                assert_eq!(end, cache.instances.len());
                assert!(cache
                    .instances
                    .iter()
                    .map(|cell| cell.col)
                    .eq(gpu.iter().copied()));
            }
        }
    }
}
