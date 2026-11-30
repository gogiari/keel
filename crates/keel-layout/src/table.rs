use crate::{KeelLayoutTree, resolve_stylo_calc_value};
use keel_dom::{Dom, NodeId, NodeKind};
use style::values::computed::BorderCollapse;
use style::values::specified::box_::DisplayInside;
use taffy::prelude::*;
use taffy::{
    LayoutInput, LayoutOutput, LayoutPartialTree, MaybeResolve, Point, RequestedAxis,
    ResolveOrZero, RunMode, SizingMode,
};

pub(crate) fn is_table_element(dom: &Dom, id: NodeId) -> bool {
    let Some(node) = dom.nodes.get(id) else {
        return false;
    };
    if node.taffy_style.display == Display::None {
        return false;
    }
    node.computed_values()
        .is_some_and(|cv| cv.get_box().display.inside() == DisplayInside::Table)
}

#[derive(Clone, Debug)]
struct TableCellInfo {
    node_id: NodeId,
    col_start: usize,
    col_span: usize,
    explicit_px: Option<f32>,
    explicit_pct: Option<f32>,
}

#[derive(Clone, Debug)]
struct TableRowInfo {
    node_id: NodeId,
    cells: Vec<TableCellInfo>,
}

#[derive(Clone, Debug)]
struct TableSectionInfo {
    /// `Some(id)` for `<thead>`, `<tbody>`, `<tfoot>`, or `None` for direct `<tr>` children.
    node_id: Option<NodeId>,
    rows: Vec<TableRowInfo>,
}

fn display_inside(dom: &Dom, id: NodeId) -> Option<DisplayInside> {
    let node = dom.nodes.get(id)?;
    if node.taffy_style.display == Display::None {
        return None;
    }
    node.computed_values().map(|cv| cv.get_box().display.inside())
}

fn parse_colspan(dom: &Dom, id: NodeId) -> usize {
    dom.get_attribute(id, "colspan")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n >= 1)
        .unwrap_or(1)
        .min(1000)
}

fn collect_row_cells(dom: &Dom, tr_id: NodeId) -> Vec<TableCellInfo> {
    let mut cells = Vec::new();
    let mut col_cursor = 0usize;
    let children = dom.nodes[tr_id].children.clone();
    for c in children {
        let Some(node) = dom.nodes.get(c) else {
            continue;
        };
        if !matches!(node.kind, NodeKind::Element(_)) || node.taffy_style.display == Display::None {
            continue;
        }
        let is_cell = display_inside(dom, c) == Some(DisplayInside::TableCell)
            || node
                .as_element()
                .is_some_and(|el| matches!(el.raw_tag.as_str(), "td" | "th"));
        if !is_cell {
            continue;
        }
        let span = parse_colspan(dom, c);
        let w = node.taffy_style.size.width;
        let explicit_px = if !w.is_auto() {
            let resolved_0 = w.maybe_resolve(0.0, resolve_stylo_calc_value);
            let resolved_100 = w.maybe_resolve(100.0, resolve_stylo_calc_value);
            match (resolved_0, resolved_100) {
                (Some(a), Some(b)) if (a - b).abs() < 1e-3 => Some(a.max(0.0)),
                _ => None,
            }
        } else {
            None
        };
        let explicit_pct = if explicit_px.is_none() && !w.is_auto() {
            let resolved_100 = w.maybe_resolve(100.0, resolve_stylo_calc_value);
            let resolved_0 = w.maybe_resolve(0.0, resolve_stylo_calc_value);
            match (resolved_0, resolved_100) {
                (Some(a), Some(b)) if (b - a).abs() > 1e-3 => Some(((b - a) / 100.0).clamp(0.0, 1.0)),
                _ => None,
            }
        } else {
            None
        };
        cells.push(TableCellInfo {
            node_id: c,
            col_start: col_cursor,
            col_span: span,
            explicit_px,
            explicit_pct,
        });
        col_cursor += span;
    }
    cells
}

fn collect_rows_in_section(dom: &Dom, section_id: NodeId) -> Vec<TableRowInfo> {
    let mut rows = Vec::new();
    let children = dom.nodes[section_id].children.clone();
    for c in children {
        let Some(node) = dom.nodes.get(c) else {
            continue;
        };
        if !matches!(node.kind, NodeKind::Element(_)) || node.taffy_style.display == Display::None {
            continue;
        }
        let is_row = display_inside(dom, c) == Some(DisplayInside::TableRow)
            || node.as_element().is_some_and(|el| el.raw_tag == "tr");
        if is_row {
            let cells = collect_row_cells(dom, c);
            rows.push(TableRowInfo { node_id: c, cells });
        }
    }
    rows
}

fn collect_table_sections(dom: &Dom, table_id: NodeId) -> (Vec<TableSectionInfo>, usize) {
    let mut header_groups = Vec::new();
    let mut body_groups = Vec::new();
    let mut footer_groups = Vec::new();
    let mut loose_rows = Vec::new();

    let children = dom.nodes[table_id].children.clone();
    for c in children {
        let Some(node) = dom.nodes.get(c) else {
            continue;
        };
        if !matches!(node.kind, NodeKind::Element(_)) || node.taffy_style.display == Display::None {
            continue;
        }
        match display_inside(dom, c) {
            Some(DisplayInside::TableHeaderGroup) => {
                if !loose_rows.is_empty() {
                    body_groups.push(TableSectionInfo {
                        node_id: None,
                        rows: std::mem::take(&mut loose_rows),
                    });
                }
                let rows = collect_rows_in_section(dom, c);
                header_groups.push(TableSectionInfo {
                    node_id: Some(c),
                    rows,
                });
            }
            Some(DisplayInside::TableRowGroup) => {
                if !loose_rows.is_empty() {
                    body_groups.push(TableSectionInfo {
                        node_id: None,
                        rows: std::mem::take(&mut loose_rows),
                    });
                }
                let rows = collect_rows_in_section(dom, c);
                body_groups.push(TableSectionInfo {
                    node_id: Some(c),
                    rows,
                });
            }
            Some(DisplayInside::TableFooterGroup) => {
                if !loose_rows.is_empty() {
                    body_groups.push(TableSectionInfo {
                        node_id: None,
                        rows: std::mem::take(&mut loose_rows),
                    });
                }
                let rows = collect_rows_in_section(dom, c);
                footer_groups.push(TableSectionInfo {
                    node_id: Some(c),
                    rows,
                });
            }
            Some(DisplayInside::TableRow) => {
                let cells = collect_row_cells(dom, c);
                loose_rows.push(TableRowInfo { node_id: c, cells });
            }
            _ => {}
        }
    }
    if !loose_rows.is_empty() {
        body_groups.push(TableSectionInfo {
            node_id: None,
            rows: loose_rows,
        });
    }

    let mut sections = Vec::with_capacity(
        header_groups.len() + body_groups.len() + footer_groups.len(),
    );
    sections.extend(header_groups);
    sections.extend(body_groups);
    sections.extend(footer_groups);

    let mut num_cols = 0usize;
    for sec in &sections {
        for row in &sec.rows {
            for cell in &row.cells {
                num_cols = num_cols.max(cell.col_start + cell.col_span);
            }
        }
    }
    (sections, num_cols)
}

fn table_border_spacing(dom: &Dom, table_id: NodeId) -> (f32, f32) {
    let Some(cv) = dom.nodes[table_id].computed_values() else {
        return (0.0, 0.0);
    };
    let tbl = cv.get_inherited_table();
    if tbl.border_collapse == BorderCollapse::Collapse {
        return (0.0, 0.0);
    }
    let bs = &tbl.border_spacing.0;
    (bs.width.0.px().max(0.0), bs.height.0.px().max(0.0))
}

fn resolve_lp_rect(rect: taffy::Rect<LengthPercentage>, basis: Option<f32>) -> taffy::Rect<f32> {
    let b = basis.unwrap_or(0.0);
    taffy::Rect {
        left: rect.left.resolve_or_zero(Some(b), resolve_stylo_calc_value),
        right: rect.right.resolve_or_zero(Some(b), resolve_stylo_calc_value),
        top: rect.top.resolve_or_zero(Some(b), resolve_stylo_calc_value),
        bottom: rect.bottom.resolve_or_zero(Some(b), resolve_stylo_calc_value),
    }
}

pub(crate) fn compute_table_layout(
    tree: &mut KeelLayoutTree<'_>,
    table_node_id: taffy::NodeId,
    inputs: LayoutInput,
) -> LayoutOutput {
    let table_id = usize::from(table_node_id);
    let table_style = tree.dom.nodes[table_id].taffy_style.clone();
    let (sections, num_cols) = collect_table_sections(tree.dom, table_id);
    let (bs_h, bs_v) = table_border_spacing(tree.dom, table_id);

    let parent_w = inputs.parent_size.width;
    let parent_h = inputs.parent_size.height;
    let table_pad = resolve_lp_rect(table_style.padding, parent_w);
    let table_bdr = resolve_lp_rect(table_style.border, parent_w);
    let table_pad_bdr_h = table_pad.left + table_pad.right + table_bdr.left + table_bdr.right;
    let table_pad_bdr_v = table_pad.top + table_pad.bottom + table_bdr.top + table_bdr.bottom;

    if num_cols == 0 {
        let w = inputs
            .known_dimensions
            .width
            .or_else(|| table_style.size.width.maybe_resolve(parent_w, resolve_stylo_calc_value))
            .unwrap_or(table_pad_bdr_h)
            .max(table_pad_bdr_h);
        let h = inputs
            .known_dimensions
            .height
            .or_else(|| table_style.size.height.maybe_resolve(parent_h, resolve_stylo_calc_value))
            .unwrap_or(table_pad_bdr_v)
            .max(table_pad_bdr_v);
        return LayoutOutput::from_outer_size(Size {
            width: w,
            height: h,
        });
    }

    // 1. Measure intrinsic min-content and max-content widths for each column.
    let mut col_min = vec![0.0f32; num_cols];
    let mut col_max = vec![0.0f32; num_cols];
    let mut col_pct = vec![0.0f32; num_cols];

    let probe_cell = |tree: &mut KeelLayoutTree<'_>, cell_id: NodeId, avail_w: AvailableSpace| -> f32 {
        let out = tree.compute_child_layout(
            taffy::NodeId::from(cell_id),
            LayoutInput {
                run_mode: RunMode::ComputeSize,
                sizing_mode: SizingMode::ContentSize,
                axis: RequestedAxis::Horizontal,
                known_dimensions: Size::NONE,
                known_dimensions_are_definite: Size {
                    width: false,
                    height: false,
                },
                parent_size: Size::NONE,
                available_space: Size {
                    width: avail_w,
                    height: AvailableSpace::MaxContent,
                },
                vertical_margins_are_collapsible: Line::FALSE,
            },
        );
        out.size.width.max(0.0)
    };

    // Single-column cells first.
    for sec in &sections {
        for row in &sec.rows {
            for cell in &row.cells {
                if cell.col_span != 1 {
                    continue;
                }
                let col = cell.col_start;
                let mut min_w = probe_cell(tree, cell.node_id, AvailableSpace::MinContent);
                let mut max_w = probe_cell(tree, cell.node_id, AvailableSpace::MaxContent);
                if let Some(px) = cell.explicit_px {
                    min_w = min_w.max(px);
                    max_w = max_w.max(px);
                }
                if let Some(pct) = cell.explicit_pct {
                    col_pct[col] = col_pct[col].max(pct);
                }
                col_min[col] = col_min[col].max(min_w);
                col_max[col] = col_max[col].max(max_w.max(min_w));
            }
        }
    }

    // Multi-column (colspan > 1) cells: distribute excess across spanned columns.
    for sec in &sections {
        for row in &sec.rows {
            for cell in &row.cells {
                if cell.col_span <= 1 {
                    continue;
                }
                let start = cell.col_start;
                let end = (start + cell.col_span).min(num_cols);
                let span_count = end - start;
                if span_count == 0 {
                    continue;
                }
                let inner_bs = bs_h * (span_count.saturating_sub(1)) as f32;
                let mut min_w = (probe_cell(tree, cell.node_id, AvailableSpace::MinContent) - inner_bs).max(0.0);
                let mut max_w = (probe_cell(tree, cell.node_id, AvailableSpace::MaxContent) - inner_bs).max(0.0);
                if let Some(px) = cell.explicit_px {
                    min_w = min_w.max((px - inner_bs).max(0.0));
                    max_w = max_w.max((px - inner_bs).max(0.0));
                }
                let cur_min: f32 = col_min[start..end].iter().sum();
                if min_w > cur_min {
                    let extra = (min_w - cur_min) / span_count as f32;
                    for c in start..end {
                        col_min[c] += extra;
                        col_max[c] = col_max[c].max(col_min[c]);
                    }
                }
                let cur_max: f32 = col_max[start..end].iter().sum();
                if max_w > cur_max {
                    let extra = (max_w - cur_max) / span_count as f32;
                    for c in start..end {
                        col_max[c] += extra;
                    }
                }
            }
        }
    }

    // 2. Resolve table outer width & distribute column widths.
    let h_spacing = bs_h * (num_cols + 1) as f32;
    let sum_min: f32 = col_min.iter().sum();
    let sum_max: f32 = col_max.iter().sum();
    let min_table_w = sum_min + h_spacing + table_pad_bdr_h;
    let max_table_w = sum_max + h_spacing + table_pad_bdr_h;

    let style_w = table_style.size.width.maybe_resolve(parent_w, resolve_stylo_calc_value);
    let min_style_w = table_style
        .min_size
        .width
        .maybe_resolve(parent_w, resolve_stylo_calc_value);
    let max_style_w = table_style
        .max_size
        .width
        .maybe_resolve(parent_w, resolve_stylo_calc_value);

    let mut table_outer_w = if let Some(kw) = inputs.known_dimensions.width {
        kw.max(min_table_w)
    } else if let Some(sw) = style_w {
        sw.max(min_table_w)
    } else {
        match inputs.available_space.width {
            AvailableSpace::MinContent => min_table_w,
            AvailableSpace::MaxContent => max_table_w,
            AvailableSpace::Definite(avail) => max_table_w.min(avail).max(min_table_w),
        }
    };
    if let Some(max_w) = max_style_w {
        table_outer_w = table_outer_w.min(max_w.max(min_table_w));
    }
    if let Some(min_w) = min_style_w {
        table_outer_w = table_outer_w.max(min_w);
    }

    let table_inner_w = (table_outer_w - table_pad_bdr_h).max(0.0);
    let avail_cols_w = (table_inner_w - h_spacing).max(0.0);

    let mut col_w = vec![0.0f32; num_cols];
    // Apply percentage column widths as target floors when specified.
    let mut target_max = col_max.clone();
    for c in 0..num_cols {
        if col_pct[c] > 0.0 {
            target_max[c] = target_max[c].max(avail_cols_w * col_pct[c]);
        }
    }
    let sum_target_max: f32 = target_max.iter().sum();

    if avail_cols_w <= sum_min || num_cols == 0 {
        if sum_min > 0.0 {
            let scale = (avail_cols_w / sum_min).min(1.0);
            for c in 0..num_cols {
                col_w[c] = col_min[c] * scale;
            }
        }
    } else if avail_cols_w <= sum_target_max && sum_target_max > sum_min {
        let t = (avail_cols_w - sum_min) / (sum_target_max - sum_min);
        for c in 0..num_cols {
            col_w[c] = col_min[c] + t * (target_max[c] - col_min[c]).max(0.0);
        }
    } else if sum_target_max > 0.0 {
        // Table is wider than sum of column max-content widths (e.g. `width: 100%`):
        // distribute extra space proportionally to column max widths (matches Blink/Chrome).
        let scale = avail_cols_w / sum_target_max;
        for c in 0..num_cols {
            col_w[c] = target_max[c] * scale;
        }
    } else {
        let each = avail_cols_w / num_cols as f32;
        col_w.fill(each);
    }

    // Precompute x-offset for each column (relative to row origin).
    let mut col_x = vec![0.0f32; num_cols];
    let mut cx = bs_h;
    for c in 0..num_cols {
        col_x[c] = cx;
        cx += col_w[c] + bs_h;
    }

    // 3. Lay out sections, rows, and cells.
    let mut cur_y = table_pad.top + table_bdr.top + bs_v;
    let perform = inputs.run_mode == RunMode::PerformLayout;
    let mut all_oof_candidates = taffy::OofCandidates::new();

    for sec in &sections {
        let section_start_y = cur_y;
        let section_x = table_pad.left + table_bdr.left;
        let mut row_count_in_sec = 0usize;

        for row in &sec.rows {
            row_count_in_sec += 1;
            let row_y = cur_y;

            // Pass A: measure natural height of every cell at its assigned column width.
            let mut natural_heights = Vec::with_capacity(row.cells.len());
            let mut row_h = tree.dom.nodes[row.node_id]
                .taffy_style
                .size
                .height
                .maybe_resolve(parent_h, resolve_stylo_calc_value)
                .unwrap_or(0.0);

            for cell in &row.cells {
                let end = (cell.col_start + cell.col_span).min(num_cols);
                let span_w: f32 = col_w[cell.col_start..end].iter().sum::<f32>()
                    + bs_h * (end - cell.col_start).saturating_sub(1) as f32;
                let out = tree.compute_child_layout(
                    taffy::NodeId::from(cell.node_id),
                    LayoutInput {
                        run_mode: RunMode::ComputeSize,
                        sizing_mode: SizingMode::InherentSize,
                        axis: RequestedAxis::Both,
                        known_dimensions: Size {
                            width: Some(span_w),
                            height: None,
                        },
                        known_dimensions_are_definite: Size {
                            width: true,
                            height: false,
                        },
                        parent_size: Size {
                            width: Some(table_inner_w),
                            height: parent_h,
                        },
                        available_space: Size {
                            width: AvailableSpace::Definite(span_w),
                            height: AvailableSpace::MaxContent,
                        },
                        vertical_margins_are_collapsible: Line::FALSE,
                    },
                );
                let ch = out.size.height.max(0.0);
                natural_heights.push((span_w, ch));
                row_h = row_h.max(ch);
            }

            // Pass B: perform final layout of every cell at `(span_w, row_h)`.
            if perform {
                for (cell, &(span_w, nat_h)) in row.cells.iter().zip(natural_heights.iter()) {
                    let cell_tid = taffy::NodeId::from(cell.node_id);
                    let mut cell_out = tree.compute_child_layout(
                        cell_tid,
                        LayoutInput {
                            run_mode: RunMode::PerformLayout,
                            sizing_mode: SizingMode::InherentSize,
                            axis: RequestedAxis::Both,
                            known_dimensions: Size {
                                width: Some(span_w),
                                height: Some(row_h),
                            },
                            known_dimensions_are_definite: Size {
                                width: true,
                                height: true,
                            },
                            parent_size: Size {
                                width: Some(table_inner_w),
                                height: Some(row_h),
                            },
                            available_space: Size {
                                width: AvailableSpace::Definite(span_w),
                                height: AvailableSpace::Definite(row_h),
                            },
                            vertical_margins_are_collapsible: Line::FALSE,
                        },
                    );
                    if !cell_out.oof_candidates.is_empty() {
                        cell_out.oof_candidates.translate(Point {
                            x: col_x[cell.col_start],
                            y: row_y,
                        });
                        all_oof_candidates.append(&mut cell_out.oof_candidates);
                    }

                    let cell_style = tree.dom.nodes[cell.node_id].taffy_style.clone();
                    let mut cell_pad = resolve_lp_rect(cell_style.padding, Some(table_inner_w));
                    let cell_bdr = resolve_lp_rect(cell_style.border, Some(table_inner_w));
                    // CSS table-cell defaults to vertical-align: middle.
                    let extra_v = (row_h - nat_h).max(0.0);
                    if extra_v > 0.5 {
                        cell_pad.top += extra_v * 0.5;
                    }
                    let cell_layout = taffy::Layout {
                        order: 0,
                        location: Point {
                            x: col_x[cell.col_start],
                            y: 0.0,
                        },
                        size: Size {
                            width: span_w,
                            height: row_h,
                        },
                        scrollable_overflow_rect: cell_out.scrollable_overflow_rect,
                        padding: cell_pad,
                        border: cell_bdr,
                        ..taffy::Layout::new()
                    };
                    tree.set_unrounded_layout(cell_tid, &cell_layout);
                }

                // Position `<tr>` relative to its section (`<thead>`/`<tbody>`/`<tfoot>`) or `<table>`.
                let tr_loc = if sec.node_id.is_some() {
                    Point {
                        x: 0.0,
                        y: row_y - section_start_y,
                    }
                } else {
                    Point {
                        x: section_x,
                        y: row_y,
                    }
                };
                tree.dom.nodes[row.node_id].unrounded_layout = taffy::Layout {
                    order: 0,
                    location: tr_loc,
                    size: Size {
                        width: table_inner_w,
                        height: row_h,
                    },
                    ..taffy::Layout::new()
                };
            }

            cur_y += row_h + bs_v;
        }

        if perform
            && let Some(sec_id) = sec.node_id
        {
            let sec_h = if row_count_in_sec > 0 {
                (cur_y - section_start_y - bs_v).max(0.0)
            } else {
                0.0
            };
            tree.dom.nodes[sec_id].unrounded_layout = taffy::Layout {
                order: 0,
                location: Point {
                    x: section_x,
                    y: section_start_y,
                },
                size: Size {
                    width: table_inner_w,
                    height: sec_h,
                },
                ..taffy::Layout::new()
            };
        }
    }

    let content_h = (cur_y - table_pad.top - table_bdr.top).max(0.0);
    let mut table_outer_h = content_h + table_pad_bdr_v;
    if let Some(kh) = inputs.known_dimensions.height {
        table_outer_h = table_outer_h.max(kh);
    } else if let Some(sh) = table_style.size.height.maybe_resolve(parent_h, resolve_stylo_calc_value) {
        table_outer_h = table_outer_h.max(sh);
    }

    let mut out = LayoutOutput::from_outer_size(Size {
        width: table_outer_w,
        height: table_outer_h,
    });
    if perform {
        out.oof_candidates = all_oof_candidates;
        out.oof_positioning_area = Some(taffy::OofPositioningArea {
            offset: Point {
                x: table_bdr.left,
                y: table_bdr.top,
            },
            size: Size {
                width: (table_outer_w - table_bdr.left - table_bdr.right).max(0.0),
                height: (table_outer_h - table_bdr.top - table_bdr.bottom).max(0.0),
            },
        });
    }
    out
}
