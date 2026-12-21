//! Display-only interpolation of verified fullscreen Codex row translations.
use crate::terminal::TerminalCell;
use smallvec::{smallvec, SmallVec};
use std::sync::Arc;
#[path = "codex_preview/motion.rs"]
mod motion;
type Grid = Arc<Vec<Vec<TerminalCell>>>;
#[derive(Default)]
pub(crate) struct Motion {
    owner: Option<(usize, usize, usize, u32, u32, u32)>,
    before: Option<Grid>,
    text: String,
    scratch: String,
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
        self.owner = None;
        self.before = None;
        self.text.clear();
        self.scratch.clear();
        self.travel = None;
        self.deadline = 0.;
        self.direction = 0;
    }
    pub fn present(
        &mut self,
        owner: (usize, usize, usize, u32, u32, u32),
        grid: Grid,
        now: f64,
        wheel: f32,
        line: f32,
    ) -> Option<SmallVec<[Slice; 8]>> {
        if self.owner != Some(owner) {
            self.reset();
            self.owner = Some(owner);
        }
        if wheel == 0. && !self.active(now) {
            self.reset();
            return None;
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
            self.scratch.clear();
            let text = &mut self.scratch;
            for (i, row) in grid.iter().enumerate() {
                if i > 0 {
                    text.push('\n');
                }
                text.extend(row.iter().map(|cell| cell.character));
            }
            if *text != self.text {
                let prior = self.before.take();
                std::mem::swap(&mut self.text, &mut self.scratch);
                let old = &self.scratch;
                let travel = self.travel.take();
                if now <= self.deadline {
                    if let (Some(prior), Some((shift, columns))) = (
                        prior,
                        motion::detect_columns(old, &self.text, self.direction, |s| {
                            s.chars().count()
                        }),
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
        let mut slices = smallvec![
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
        // Both neighbors remain fixed when the conversation sits between
        // Command Center and a file. Keep both separators on the live grid.
        for fixed in [0..columns.start, columns.end..owner.2] {
            if fixed.is_empty() {
                continue;
            }
            slices.push(Slice {
                grid: grid.clone(),
                columns: fixed,
                top,
                bottom,
                offset: 0.,
            });
        }
        let offset = -lag.clamp(top - bottom, bottom - top);
        slices.push(Slice {
            grid,
            columns: columns.clone(),
            top: top + offset.max(0.),
            bottom: bottom + offset.min(0.),
            offset,
        });
        let (lo, hi) = if offset < 0. {
            (bottom + offset, bottom)
        } else {
            (top, top + offset)
        };
        slices.push(Slice {
            grid: travel.old.clone(),
            columns,
            top: lo,
            bottom: hi,
            offset: offset + travel.delta as f32,
        });
        Some(slices)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn grid(text: &str) -> Grid {
        Arc::new(
            text.lines()
                .map(|r| {
                    r.chars()
                        .map(|character| TerminalCell {
                            character,
                            ..Default::default()
                        })
                        .collect()
                })
                .collect(),
        )
    }
    #[test]
    fn middle_scroll_keeps_both_live_neighbors_and_dividers() {
        let screen = |chat: &str| {
            let mut text = String::from("Command Center│chat    │ file ×");
            for c in chat.chars() {
                text.push_str(&format!("\nproject       │{c}       │ code  "));
            }
            grid(&text)
        };
        let owner = (
            1,
            7,
            31,
            20f32.to_bits(),
            310f32.to_bits(),
            140f32.to_bits(),
        );
        let mut motion = Motion::default();
        let new = screen("xabcde");
        assert!(motion
            .present(owner, screen("abcdef"), 1., 1., 20.)
            .is_none());
        let slices = motion.present(owner, new.clone(), 1.02, 0., 20.).unwrap();
        assert!(!slices.spilled());
        for neighbor in [0..15, 23..31] {
            assert!(slices
                .iter()
                .any(|s| s.columns == neighbor && s.offset == 0. && Arc::ptr_eq(&s.grid, &new)));
        }
        assert!(slices
            .iter()
            .filter(|s| s.offset != 0.)
            .all(|s| s.columns == (15..23)));
    }

    #[test]
    fn idle_and_cancel_release_frames_but_reuse_text_storage() {
        let owner = (
            1,
            10,
            20,
            20f32.to_bits(),
            400f32.to_bits(),
            200f32.to_bits(),
        );
        let a = grid("prompt\na\nb\nc\nd\ne\nf\n\n› draft\nstatus");
        let b = grid("prompt\nx\na\nb\nc\nd\ne\n\n› draft\nstatus");
        let mut motion = Motion::default();
        assert!(motion.present(owner, a.clone(), 1., 1., 20.).is_none());
        let slices = motion.present(owner, b.clone(), 1.02, 0., 20.).unwrap();
        assert!(!slices.spilled());
        assert!(slices.iter().all(|s| s.columns.end <= owner.2));
        let capacity = motion.text.capacity() + motion.scratch.capacity();
        drop(slices);
        assert!(motion.present(owner, b.clone(), 2., 0., 20.).is_none());
        assert!(motion.before.is_none() && motion.travel.is_none());
        assert_eq!(motion.text.capacity() + motion.scratch.capacity(), capacity);
        assert!(motion.present(owner, a, 3., 1., 20.).is_none());
        motion.reset();
        assert!(motion.present(owner, b, 3.01, 0., 20.).is_none());
    }
}
