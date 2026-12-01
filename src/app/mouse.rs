use crate::terminal::{DisplayPoint, ProjectedViewport, PtyWindowPixels, TerminalState};
use eframe::egui;
use jterm_engine::mouse::MousePosition;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PixelViewport {
    generation: u64,
    size: PtyWindowPixels,
}

impl PixelViewport {
    fn for_terminal(terminal: &TerminalState) -> Option<Self> {
        let size = terminal.pty_window_pixels?;
        let generation = terminal.alternate_scroll_generation()?;
        (size.grid == terminal.get_dimensions()
            && size.pixels.0 != 0
            && size.pixels.1 != 0
            && terminal.projection_unavailable().is_none())
        .then_some(Self { generation, size })
    }

    pub(crate) fn position_at(
        self,
        pointer: egui::Pos2,
        rect: egui::Rect,
        cell_size: egui::Vec2,
        pixels_per_point: f32,
        viewport: &ProjectedViewport,
    ) -> Option<MousePosition> {
        if !rect.is_finite()
            || !rect.contains(pointer)
            || !cell_size.is_finite()
            || cell_size.x <= 0.0
            || cell_size.y <= 0.0
            || !pixels_per_point.is_finite()
            || pixels_per_point <= 0.0
        {
            return None;
        }
        // Keep the native pointer displacement before division. Published
        // integer extents are rounded bounds, not a continuous renderer scale.
        let dx = f64::from(pointer.x) - f64::from(rect.left());
        let dy = f64::from(pointer.y) - f64::from(rect.top());
        let cell_width = f64::from(cell_size.x);
        let cell_height = f64::from(cell_size.y);
        let x = dx / cell_width;
        let y = dy / cell_height;
        let (screen_col, screen_row) = (x as usize, y as usize);
        let (row, col) = viewport.application_cell(DisplayPoint::new(screen_row, screen_col))?;
        let (cols, rows) = self.size.grid;
        if col >= cols || row >= rows {
            return None;
        }
        let scale = f64::from(pixels_per_point);
        let physical = |cell: usize, delta: f64, pitch: f64, screen_cell: usize, pixels: u16| {
            let within_cell = delta - screen_cell as f64 * pitch;
            let pixel = (cell as f64 * pitch + within_cell) * scale;
            (pixel.floor() as u32).min(u32::from(pixels - 1))
        };
        Some(MousePosition::Pixel {
            x: physical(col, dx, cell_width, screen_col, self.size.pixels.0),
            y: physical(row, dy, cell_height, screen_row, self.size.pixels.1),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MouseReportSpace {
    Cells,
    Pixels(Option<PixelViewport>),
}

impl MouseReportSpace {
    pub(crate) fn for_terminal(terminal: &TerminalState) -> Self {
        if terminal.vt.protocol.modes().contains(&1016) {
            Self::Pixels(PixelViewport::for_terminal(terminal))
        } else {
            Self::Cells
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct MouseMotion {
    space: MouseReportSpace,
    position: MousePosition,
    button: u8,
}

impl MouseMotion {
    pub(crate) fn new(space: MouseReportSpace, position: MousePosition, button: u8) -> Self {
        Self {
            space,
            position,
            button: if space == MouseReportSpace::Cells {
                0
            } else {
                button
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::HistoryProjection;

    #[test]
    fn pixel_mouse_preserves_distinct_offsets_within_one_cell() {
        let mut terminal = TerminalState::new(3, 2);
        terminal.enable_pixel_mouse();
        terminal.process_input(b"\x1b[?1002;1016h");
        terminal.install_pty_window_pixels(Some(PtyWindowPixels {
            grid: (3, 2),
            pixels: (49, 31),
        }));
        let space = MouseReportSpace::for_terminal(&terminal);
        let MouseReportSpace::Pixels(Some(pixels)) = space else {
            panic!("expected measured pixel coordinates");
        };
        let viewport = terminal.projected_viewport(HistoryProjection::identity(), false);
        let origin = egui::pos2(10.0, 20.0);
        let cell = egui::vec2(16.0, 18.0);
        let rect = egui::Rect::from_min_size(origin, egui::vec2(cell.x * 3.0, cell.y * 2.0));
        let position =
            |x, y| pixels.position_at(origin + egui::vec2(x, y), rect, cell, 1.0, &viewport);
        let first = position(18.0, 27.0).unwrap();
        let next = position(24.0, 27.0).unwrap();
        assert_eq!(first, MousePosition::Pixel { x: 18, y: 27 });
        assert_eq!(next, MousePosition::Pixel { x: 24, y: 27 });
        assert_ne!(
            MouseMotion::new(space, first, 32),
            MouseMotion::new(space, next, 32)
        );
        assert!(position(-1.0, 27.0).is_none());
        assert!(position(48.0, 27.0).is_none());
    }

    #[test]
    fn pixel_mouse_epoch_retires_positions_on_same_grid_rescale_and_mode_aba() {
        let mut terminal = TerminalState::new(12, 8);
        terminal.enable_pixel_mouse();
        terminal.process_input(b"\x1b[?1002;1016h");
        assert_eq!(
            MouseReportSpace::for_terminal(&terminal),
            MouseReportSpace::Pixels(None)
        );
        let geometry = PtyWindowPixels {
            grid: (12, 8),
            pixels: (120, 144),
        };
        terminal.install_pty_window_pixels(Some(geometry));
        let initial = MouseReportSpace::for_terminal(&terminal);
        terminal.install_pty_window_pixels(Some(geometry));
        assert_eq!(MouseReportSpace::for_terminal(&terminal), initial);
        terminal.install_pty_window_pixels(Some(PtyWindowPixels {
            pixels: (240, 288),
            ..geometry
        }));
        terminal.install_pty_window_pixels(Some(geometry));
        let rescaled = MouseReportSpace::for_terminal(&terminal);
        assert_ne!(rescaled, initial);
        terminal.process_input(b"\x1b[?1006h");
        assert_eq!(
            MouseReportSpace::for_terminal(&terminal),
            MouseReportSpace::Cells
        );
        terminal.process_input(b"\x1b[?1016h");
        assert_ne!(MouseReportSpace::for_terminal(&terminal), rescaled);
        terminal.process_input(b"\x1bc");
        assert_eq!(
            MouseReportSpace::for_terminal(&terminal),
            MouseReportSpace::Cells
        );
        terminal.process_input(b"\x1b[?1002;1016h");
        assert!(matches!(
            MouseReportSpace::for_terminal(&terminal),
            MouseReportSpace::Pixels(Some(_))
        ));
    }

    fn measured_terminal(
        grid: (usize, usize),
        extent: (u16, u16),
    ) -> (TerminalState, PixelViewport) {
        let mut terminal = TerminalState::new(grid.0, grid.1);
        terminal.enable_pixel_mouse();
        terminal.process_input(b"\x1b[?1002;1016h");
        terminal.install_pty_window_pixels(Some(PtyWindowPixels {
            grid,
            pixels: extent,
        }));
        let pixels = PixelViewport::for_terminal(&terminal).unwrap();
        (terminal, pixels)
    }

    #[test]
    fn native_adjacent_device_pixels_do_not_rescale_by_rounded_grid_extent() {
        let (mut terminal, pixels) = measured_terminal((52, 20), (532, 480));
        let viewport = terminal.projected_viewport(HistoryProjection::identity(), false);
        let cell = egui::vec2(17.0 * 1233.0 / 2048.0, 24.0);
        let rect =
            egui::Rect::from_min_size(egui::pos2(533.0, 246.0), egui::vec2(cell.x * 52.0, 480.0));
        for delta in 0..200 {
            assert_eq!(
                pixels.position_at(
                    egui::pos2(533.0 + delta as f32, 256.0),
                    rect,
                    cell,
                    1.0,
                    &viewport
                ),
                Some(MousePosition::Pixel { x: delta, y: 10 })
            );
        }
    }

    #[test]
    fn fractional_origin_and_subpixel_points_stay_below_their_true_pixel_boundary() {
        let (mut terminal, pixels) = measured_terminal((52, 20), (532, 480));
        let viewport = terminal.projected_viewport(HistoryProjection::identity(), false);
        let cell = egui::vec2(17.0 * 1233.0 / 2048.0, 24.0);
        let rect =
            egui::Rect::from_min_size(egui::pos2(533.25, 246.0), egui::vec2(cell.x * 52.0, 480.0));
        for (x, expected) in [
            (533.5, 0),
            (533.999, 0),
            (534.249, 0),
            (534.251, 1),
            (535.25, 2),
        ] {
            assert_eq!(
                pixels.position_at(egui::pos2(x, 246.0), rect, cell, 1.0, &viewport),
                Some(MousePosition::Pixel { x: expected, y: 0 })
            );
        }
    }

    #[test]
    fn physical_gpu_pitch_converted_to_logical_uses_context_scale_exactly_once() {
        let (mut terminal, pixels) = measured_terminal((52, 20), (663, 600));
        let viewport = terminal.projected_viewport(HistoryProjection::identity(), false);
        let cell = egui::vec2(12.75 / 1.25, 30.0 / 1.25);
        let rect = egui::Rect::from_min_size(
            egui::pos2(533.0, 246.0),
            egui::vec2(cell.x * 52.0, cell.y * 20.0),
        );
        assert_eq!(
            pixels.position_at(egui::pos2(535.0, 250.0), rect, cell, 1.25, &viewport),
            Some(MousePosition::Pixel { x: 2, y: 5 })
        );
    }

    #[test]
    fn port_or_synthetic_reported_extent_caps_without_inventing_scale() {
        let cell = egui::vec2(17.0 * 1233.0 / 2048.0, 24.0);
        let rect =
            egui::Rect::from_min_size(egui::pos2(533.0, 246.0), egui::vec2(cell.x * 52.0, 480.0));
        for (extent, expected) in [((65535, 65535), (1, 1)), ((1, 1), (0, 0))] {
            let (mut terminal, pixels) = measured_terminal((52, 20), extent);
            let viewport = terminal.projected_viewport(HistoryProjection::identity(), false);
            assert_eq!(
                pixels.position_at(egui::pos2(534.0, 247.0), rect, cell, 1.0, &viewport),
                Some(MousePosition::Pixel {
                    x: expected.0,
                    y: expected.1
                })
            );
        }
    }

    #[test]
    fn invalid_context_scale_is_not_inferred_from_measured_pty_size() {
        let (mut terminal, pixels) = measured_terminal((52, 20), (532, 480));
        let viewport = terminal.projected_viewport(HistoryProjection::identity(), false);
        let cell = egui::vec2(10.2, 24.0);
        let rect = egui::Rect::from_min_size(egui::pos2(533.0, 246.0), egui::vec2(532.0, 480.0));
        for scale in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            assert!(pixels
                .position_at(egui::pos2(534.0, 247.0), rect, cell, scale, &viewport)
                .is_none());
        }
    }
}
