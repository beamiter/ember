//! Underlines for the CPU painter. The pattern is anchored to the cell
//! edges, so a change of text color or a blank cannot shift its phase.
use crate::terminal::UnderlineStyle;

/// Emit (horizontal offset, offset from the normal underline, length).
/// Wide cells use two periods, including under double-width spaces.
pub(crate) fn segments(
    style: UnderlineStyle,
    width: f32,
    wide: bool,
    mut emit: impl FnMut(f32, f32, f32),
) {
    use UnderlineStyle::*;
    let periods = if wide { 2 } else { 1 };
    match style {
        None => (),
        Single => emit(0.0, 0.0, width),
        Double => {
            emit(0.0, -2.0, width);
            emit(0.0, 0.0, width);
        }
        Curly => {
            let step = width / (periods * 4) as f32;
            for i in 0..periods * 4 {
                emit(i as f32 * step, [0.0, -1.0, 0.0, 1.0][i % 4], step);
            }
        }
        Dotted | Dashed => {
            let count = periods * if style == Dotted { 4 } else { 2 };
            let step = width / count as f32;
            for i in 0..count {
                emit(i as f32 * step, 0.0, 0.5 * step);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use UnderlineStyle::*;

    #[test]
    fn styles_are_distinct_and_never_draw_outside_their_columns() {
        let spans = |style, wide| {
            let mut out = Vec::new();
            let width = if wide { 17.0 } else { 8.5 };
            segments(style, width, wide, |x, y, w| {
                assert!(x >= 0.0 && w > 0.0 && x + w <= width);
                assert!((-2.0..=1.0).contains(&y));
                out.push((x, y, w));
            });
            out
        };
        assert!(spans(None, false).is_empty());
        assert_eq!(spans(Single, true), [(0.0, 0.0, 17.0)]);
        assert_eq!(spans(Double, false), [(0.0, -2.0, 8.5), (0.0, 0.0, 8.5)]);
        assert_eq!(spans(Dotted, false).len(), 4);
        assert_eq!(spans(Dashed, false).len(), 2);
        let wave = spans(Curly, false);
        assert_eq!(
            wave.iter().map(|p| p.1).collect::<Vec<_>>(),
            [0., -1., 0., 1.]
        );
        for style in [Curly, Dotted, Dashed] {
            let narrow = spans(style, false);
            let wide = spans(style, true);
            assert_eq!(narrow, wide[..narrow.len()]);
            assert!(narrow
                .iter()
                .zip(&wide[narrow.len()..])
                .all(|(&(x, y, w), &r)| r == (x + 8.5, y, w)));
        }
    }
}
