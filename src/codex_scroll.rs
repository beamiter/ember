//! Display-only interpolation of verified fullscreen Codex row translations.
use crate::terminal::TerminalCell;
use std::sync::Arc;
#[path = "codex_preview/motion.rs"]
mod motion;
type Grid = Arc<Vec<Vec<TerminalCell>>>;
#[derive(Default)]
pub(crate) struct Motion {
    owner: Option<(usize, usize, usize, u32, u32, u32)>,
    before: Option<Grid>,
    text: String,
    deadline: f64,
    direction: i32,
    travel: Option<motion::Travel<Grid>>,
}
pub(crate) struct Slice {
    pub grid: Grid,
    pub columns: std::ops::Range<usize>,
    pub top: f32,
    pub bottom: f32,
    pub offset: f32,
}
impl Motion {
    pub fn active(&self, now: f64) -> bool {
        self.owner.is_some() && now <= self.deadline
    }
    pub fn reset(&mut self) {
        *self = Self::default();
    }
    pub fn present(
        &mut self,
        owner: (usize, usize, usize, u32, u32, u32),
        grid: Grid,
        now: f64,
        wheel: f32,
        line: f32,
    ) -> Option<Vec<Slice>> {
        if self.owner != Some(owner) {
            self.reset();
            self.owner = Some(owner);
        }
        let time = (now * 1_000_000.) as i64;
        if wheel != 0. {
            self.direction = wheel.signum() as i32;
            self.deadline = now + 0.18;
        }
        // Animation-only frames share the exact same immutable grid.
        if !self
            .before
            .as_ref()
            .is_some_and(|prev| Arc::ptr_eq(prev, &grid))
        {
            let mut text = String::with_capacity(owner.1.saturating_mul(owner.2));
            for (i, row) in grid.iter().enumerate() {
                if i > 0 {
                    text.push('\n');
                }
                text.extend(row.iter().map(|cell| cell.character));
            }
            if text != self.text {
                let prior = self.before.take();
                let old = std::mem::replace(&mut self.text, text);
                let travel = self.travel.take();
                if now <= self.deadline {
                    if let (Some(prior), Some((shift, columns))) = (
                        prior,
                        motion::detect_columns(&old, &self.text, self.direction, |_| 1),
                    ) {
                        self.travel = Some(motion::Travel::advance(
                            travel,
                            motion::Band {
                                columns,
                                top: (shift.band.start as f32 * line).round() as i32,
                                bottom: (shift.band.end as f32 * line).round() as i32,
                            },
                            (shift.rows as f32 * line).round() as i32,
                            time,
                            prior,
                        ));
                        self.deadline = now + 0.11;
                    }
                }
            }
        }
        self.before = Some(grid.clone());
        let travel = self.travel.as_ref()?;
        let lag = travel.remaining(time).round() as f32;
        if lag == 0. || now > self.deadline {
            self.travel = None;
            return None;
        }
        let top = travel.band.top as f32;
        let bottom = travel.band.bottom as f32;
        let columns = travel.band.columns.range(owner.2);
        let mut slices = vec![
            Slice {
                grid: grid.clone(),
                columns: 0..owner.2,
                top: 0.,
                bottom: top,
                offset: 0.,
            },
            Slice {
                grid: grid.clone(),
                columns: 0..owner.2,
                top: bottom,
                bottom: owner.1 as f32 * line,
                offset: 0.,
            },
        ];
        // A split adds just one stationary draw. Share the current grid
        // and keep the separator outside the vertically translated slices.
        if columns.len() != owner.2 {
            let fixed = if columns.start == 0 {
                columns.end..owner.2
            } else {
                0..columns.start
            };
            slices.push(Slice {
                grid: grid.clone(),
                columns: fixed,
                top,
                bottom,
                offset: 0.,
            });
        }
        let mut offset = -lag.clamp(top - bottom, bottom - top);
        slices.push(Slice {
            grid,
            columns: columns.clone(),
            top: top + offset.max(0.),
            bottom: bottom + offset.min(0.),
            offset,
        });
        for (delta, edge) in &travel.edges {
            let next = offset + *delta as f32;
            let (lo, hi) = if offset < 0. {
                (bottom + offset, bottom + next.min(0.))
            } else {
                (top + next.max(0.), top + offset)
            };
            slices.push(Slice {
                grid: edge.clone(),
                columns: columns.clone(),
                top: lo,
                bottom: hi,
                offset: next,
            });
            if next.signum() != offset.signum() {
                break;
            }
            offset = next;
        }
        Some(slices)
    }
}
