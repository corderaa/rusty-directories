#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn right(self) -> f64 {
        self.x + self.width
    }

    pub fn bottom(self) -> f64 {
        self.y + self.height
    }

    fn is_valid(self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width > 0.0
            && self.height > 0.0
            && (self.x + self.width).is_finite()
            && (self.y + self.height).is_finite()
            && (self.width * self.height).is_finite()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WeightedItem {
    pub id: usize,
    pub value: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutItem {
    pub id: usize,
    pub rect: Rect,
}

pub fn squarify(items: &[WeightedItem], bounds: Rect) -> Vec<LayoutItem> {
    if !bounds.is_valid() {
        return Vec::new();
    }
    let mut valid = items
        .iter()
        .copied()
        .filter(|item| item.value.is_finite() && item.value > 0.0)
        .collect::<Vec<_>>();
    if valid.is_empty() {
        return Vec::new();
    }

    valid.sort_by(|a, b| b.value.total_cmp(&a.value));
    let max_value = valid[0].value;
    let scaled_total = valid.iter().map(|item| item.value / max_value).sum::<f64>();
    let total_area = bounds.width * bounds.height;
    let areas = valid
        .iter()
        .map(|item| total_area * (item.value / max_value) / scaled_total)
        .collect::<Vec<_>>();
    let mut output = Vec::with_capacity(valid.len());
    let mut remaining = bounds;
    let mut next = 0;

    while next < valid.len() && remaining.is_valid() {
        let short_side = remaining.width.min(remaining.height);
        let mut row = vec![next];
        let mut row_area = areas[next];
        next += 1;
        while next < valid.len() {
            let candidate_area = row_area + areas[next];
            let mut candidate_row = row.clone();
            candidate_row.push(next);
            if worst_aspect(&candidate_row, candidate_area, short_side, &areas)
                <= worst_aspect(&row, row_area, short_side, &areas)
            {
                row.push(next);
                row_area = candidate_area;
                next += 1;
            } else {
                break;
            }
        }
        place_row(&row, row_area, &areas, &valid, &mut remaining, &mut output);
    }
    output
}

fn worst_aspect(row: &[usize], row_area: f64, short_side: f64, areas: &[f64]) -> f64 {
    let max_area = row
        .iter()
        .map(|&index| areas[index])
        .fold(0.0_f64, f64::max);
    let min_area = row
        .iter()
        .map(|&index| areas[index])
        .fold(f64::INFINITY, f64::min);
    if min_area <= 0.0 || short_side <= 0.0 || row_area <= 0.0 {
        return f64::INFINITY;
    }
    let side_squared = short_side * short_side;
    (side_squared * max_area / (row_area * row_area))
        .max((row_area * row_area) / (side_squared * min_area))
}

fn place_row(
    row: &[usize],
    row_area: f64,
    areas: &[f64],
    items: &[WeightedItem],
    remaining: &mut Rect,
    output: &mut Vec<LayoutItem>,
) {
    if remaining.width >= remaining.height {
        let strip_width = (row_area / remaining.height).min(remaining.width);
        let mut y = remaining.y;
        for &index in row {
            let height = areas[index] / strip_width;
            output.push(LayoutItem {
                id: items[index].id,
                rect: Rect {
                    x: remaining.x,
                    y,
                    width: strip_width,
                    height,
                },
            });
            y += height;
        }
        remaining.x += strip_width;
        remaining.width = (remaining.width - strip_width).max(0.0);
    } else {
        let strip_height = (row_area / remaining.width).min(remaining.height);
        let mut x = remaining.x;
        for &index in row {
            let width = areas[index] / strip_height;
            output.push(LayoutItem {
                id: items[index].id,
                rect: Rect {
                    x,
                    y: remaining.y,
                    width,
                    height: strip_height,
                },
            });
            x += width;
        }
        remaining.y += strip_height;
        remaining.height = (remaining.height - strip_height).max(0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square() -> Rect {
        Rect {
            x: 10.0,
            y: 20.0,
            width: 100.0,
            height: 100.0,
        }
    }

    #[test]
    fn preserves_proportional_area_and_identity() {
        let layout = squarify(
            &[
                WeightedItem { id: 8, value: 1.0 },
                WeightedItem { id: 3, value: 3.0 },
            ],
            square(),
        );
        assert_eq!(layout.len(), 2);
        assert_eq!(layout[0].id, 3);
        let areas = layout
            .iter()
            .map(|item| item.rect.width * item.rect.height)
            .collect::<Vec<_>>();
        assert!((areas[0] / areas[1] - 3.0).abs() < 1e-10);
        assert!((areas.iter().sum::<f64>() - 10_000.0).abs() < 1e-8);
    }

    #[test]
    fn rectangles_stay_within_bounds_and_do_not_overlap() {
        let bounds = square();
        let layout = squarify(
            &(1..=25)
                .map(|id| WeightedItem {
                    id,
                    value: id as f64,
                })
                .collect::<Vec<_>>(),
            bounds,
        );
        assert_eq!(layout.len(), 25);
        for item in &layout {
            assert!(item.rect.x >= bounds.x - 1e-9);
            assert!(item.rect.y >= bounds.y - 1e-9);
            assert!(item.rect.right() <= bounds.right() + 1e-8);
            assert!(item.rect.bottom() <= bounds.bottom() + 1e-8);
        }
        for (index, a) in layout.iter().enumerate() {
            for b in &layout[index + 1..] {
                let overlap_width = a.rect.right().min(b.rect.right()) - a.rect.x.max(b.rect.x);
                let overlap_height = a.rect.bottom().min(b.rect.bottom()) - a.rect.y.max(b.rect.y);
                assert!(overlap_width <= 1e-8 || overlap_height <= 1e-8);
            }
        }
    }

    #[test]
    fn favors_compact_aspect_ratios_for_balanced_weights() {
        let layout = squarify(
            &(0..100)
                .map(|id| WeightedItem { id, value: 1.0 })
                .collect::<Vec<_>>(),
            square(),
        );
        let worst_ratio = layout
            .iter()
            .map(|item| {
                item.rect.width.max(item.rect.height) / item.rect.width.min(item.rect.height)
            })
            .fold(0.0_f64, f64::max);
        assert!(worst_ratio < 5.0, "worst aspect ratio was {worst_ratio}");
    }

    #[test]
    fn omits_invalid_values_and_invalid_bounds() {
        let items = [
            WeightedItem {
                id: 1,
                value: f64::NAN,
            },
            WeightedItem {
                id: 2,
                value: f64::INFINITY,
            },
            WeightedItem { id: 3, value: 0.0 },
            WeightedItem { id: 4, value: -1.0 },
            WeightedItem { id: 5, value: 2.0 },
        ];
        let layout = squarify(&items, square());
        assert_eq!(layout.iter().map(|item| item.id).collect::<Vec<_>>(), [5]);
        assert!(squarify(
            &items,
            Rect {
                width: 0.0,
                ..square()
            }
        )
        .is_empty());
        assert!(squarify(
            &items,
            Rect {
                x: f64::INFINITY,
                ..square()
            }
        )
        .is_empty());
    }

    #[test]
    fn empty_items_produce_no_rectangles() {
        assert!(squarify(&[], square()).is_empty());
    }
}
