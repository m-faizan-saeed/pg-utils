//! Tuple-alignment helpers for the "Auto-Optimize Alignment" button.
//!
//! PostgreSQL aligns every fixed-width value in a heap tuple to its type's
//! `typalign` (1, 2, 4 or 8 bytes). A `boolean` followed by a `bigint` wastes
//! 7 bytes of padding per row. Ordering fixed-width columns from the widest
//! alignment to the narrowest, followed by variable-length columns (which use
//! unaligned 1-byte headers when short), removes most of that padding.

use crate::model::{ColumnInfo, TableMetadata};

/// Byte alignment of a `pg_type.typalign` code.
pub fn alignment_bytes(typalign: char) -> usize {
    match typalign {
        'd' => 8,
        'i' => 4,
        's' => 2,
        _ => 1,
    }
}

/// Assumed width of a variable-length value when the table has no statistics.
const DEFAULT_VARLENA_WIDTH: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RowLayout {
    /// Bytes of actual column data (estimated for variable-length columns).
    pub data_bytes: usize,
    /// Bytes lost to alignment padding.
    pub padding_bytes: usize,
    /// `true` when some variable-length widths were guessed.
    pub estimated: bool,
}

/// Estimate per-row data and padding size for columns stored in the given
/// order, assuming no NULLs (NULL values take no space and no padding).
pub fn estimate_layout<'a>(columns: impl IntoIterator<Item = &'a ColumnInfo>) -> RowLayout {
    let mut layout = RowLayout::default();
    let mut offset = 0usize;
    for col in columns {
        if !col.is_stored() {
            continue;
        }
        let (width, align) = if col.type_len > 0 {
            (col.type_len as usize, alignment_bytes(col.type_align))
        } else if col.type_len == -1 {
            let width = match col.avg_width {
                Some(w) if w > 0 => w as usize,
                _ => {
                    layout.estimated = true;
                    DEFAULT_VARLENA_WIDTH
                }
            };
            // Short varlenas (< 127 bytes incl. 1-byte header) are stored
            // unaligned; longer ones get a 4-byte header and full alignment.
            if width < 127 {
                (width, 1)
            } else {
                (width, alignment_bytes(col.type_align))
            }
        } else {
            // cstring (-2): unaligned, variable
            layout.estimated = true;
            (
                col.avg_width.unwrap_or(DEFAULT_VARLENA_WIDTH as i32).max(1) as usize,
                1,
            )
        };
        let aligned = offset.div_ceil(align) * align;
        layout.padding_bytes += aligned - offset;
        layout.data_bytes += width;
        offset = aligned + width;
    }
    layout
}

/// Layout of `meta` with columns stored in `order`.
pub fn layout_for_order(meta: &TableMetadata, order: &[usize]) -> RowLayout {
    estimate_layout(order.iter().filter_map(|&i| meta.columns.get(i)))
}

/// Sort group: fixed-width by alignment (widest first), then variable-length,
/// then virtual generated columns (not stored at all).
fn group(col: &ColumnInfo) -> u8 {
    if !col.is_stored() {
        return 5;
    }
    if col.type_len > 0 {
        match alignment_bytes(col.type_align) {
            8 => 0,
            4 => 1,
            2 => 2,
            _ => 3,
        }
    } else {
        4
    }
}

/// Column order that minimizes alignment padding. Stable: columns in the same
/// group keep their current relative order, so repeated clicks are no-ops.
pub fn optimized_order(meta: &TableMetadata, current: &[usize]) -> Vec<usize> {
    let mut order = current.to_vec();
    order.sort_by_key(|&i| {
        let c = &meta.columns[i];
        let fixed_len = if c.type_len > 0 { c.type_len } else { 0 };
        (group(c), std::cmp::Reverse(fixed_len))
    });
    order
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{GeneratedColumn, GeneratedKind};

    fn table() -> TableMetadata {
        let mut t = TableMetadata::empty("public", "t");
        t.columns = vec![
            ColumnInfo::simple(1, "flag", "boolean"),
            ColumnInfo::simple(2, "id", "bigint"),
            ColumnInfo::simple(3, "name", "text"),
            ColumnInfo::simple(4, "qty", "integer"),
            ColumnInfo::simple(5, "small", "smallint"),
            ColumnInfo::simple(6, "uid", "uuid"),
            ColumnInfo::simple(7, "ts", "timestamp with time zone"),
        ];
        t
    }

    #[test]
    fn padding_of_bool_then_bigint() {
        let t = table();
        // flag(1) + 7 pad + id(8)
        let l = layout_for_order(&t, &[0, 1]);
        assert_eq!(l.padding_bytes, 7);
        assert_eq!(l.data_bytes, 9);
        let l = layout_for_order(&t, &[1, 0]);
        assert_eq!(l.padding_bytes, 0);
    }

    #[test]
    fn optimized_order_groups_by_alignment() {
        let t = table();
        let order = optimized_order(&t, &[0, 1, 2, 3, 4, 5, 6]);
        let names: Vec<_> = order.iter().map(|&i| t.columns[i].name.as_str()).collect();
        assert_eq!(names, ["id", "ts", "qty", "small", "uid", "flag", "name"]);
        assert_eq!(layout_for_order(&t, &order).padding_bytes, 0);
        assert!(
            layout_for_order(&t, &[0, 1, 2, 3, 4, 5, 6]).padding_bytes
                > layout_for_order(&t, &order).padding_bytes
        );
    }

    #[test]
    fn optimizing_twice_is_stable() {
        let t = table();
        let once = optimized_order(&t, &[6, 5, 4, 3, 2, 1, 0]);
        assert_eq!(optimized_order(&t, &once), once);
    }

    #[test]
    fn virtual_columns_take_no_space() {
        let mut t = table();
        t.columns[0].generated = Some(GeneratedColumn {
            kind: GeneratedKind::Virtual,
            expression: "true".into(),
        });
        let l = layout_for_order(&t, &[0, 1]);
        assert_eq!(l.padding_bytes, 0);
        assert_eq!(l.data_bytes, 8);
        let order = optimized_order(&t, &[0, 1, 2]);
        assert_eq!(*order.last().unwrap(), 0);
    }
}
