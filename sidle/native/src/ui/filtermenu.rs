//! Filter & sort overlay — the strip's entry point.
//!
//! Two blocking sub-loops in the `ui/sortmenu.rs` / `ui/diag.rs` mold.

use crate::api::Book;
use crate::eink::buttons::PageButton;
use crate::eink::fb::{Framebuffer, MxcfbRect, WAVEFORM_MODE_DU, WAVEFORM_MODE_GC16};
use crate::eink::input::{Input, InputEvent};
use crate::eink::touch::TouchEvent;
use crate::orientation::Orientation;
use crate::ui::filter::{self, Facet, Filters};
use crate::ui::scale::Scale;
use crate::ui::sort::SortState;
use crate::ui::sortmenu;
use crate::ui::text::TextRenderer;

/// Design pixels at `scale::DESIGN_DPI`; every use goes through [`Scale`].
const STRIP_H: u32 = 120;
const MARGIN_X: u32 = 60;
/// Fixed-width left zones in the filter-menu and value-picker strips, each this
/// wide: the leave action (Done / Back) then a Clear action.
const ZONE_W: u32 = 200;
/// The floor a tap target never falls below, an ordinary rule, and the gap a
/// separator leaves at each end of the strip.
const ROW_FLOOR: u32 = 96;
const RULE: u32 = 2;
const RULE_INSET: u32 = 12;

fn row_h(xres: u32, lh: u32) -> u32 {
    (lh * 2).max(Scale::of_width(xres).u(ROW_FLOOR))
}
fn rows_top(lh: u32) -> u32 {
    lh * 3
}
fn strip_top(xres: u32, yres: u32) -> u32 {
    yres.saturating_sub(Scale::of_width(xres).u(STRIP_H))
}

/// The strip's three rules and two labelled zones, which both screens draw the
/// same way: `[ leave | second ]` and an empty nav region.
fn draw_strip(
    fb: &mut Framebuffer,
    renderer: &mut TextRenderer,
    leave: &str,
    second: &str,
) -> (u32, u32, i32) {
    let xres = fb.var.xres;
    let s = Scale::of_width(xres);
    let (strip_h, zone, rule, inset) = (s.u(STRIP_H), s.u(ZONE_W), s.u(RULE), s.u(RULE_INSET));
    let top = strip_top(xres, fb.var.yres);
    let rule_h = strip_h - inset * 2;
    fb.fill_rect(top, 0, xres, rule, 0x00);
    fb.fill_rect(top + rule, 0, xres, strip_h - rule, 0xFF);
    fb.fill_rect(top + inset, zone - rule, rule, rule_h, 0x00);
    fb.fill_rect(top + inset, zone * 2 - rule, rule, rule_h, 0x00);
    let baseline = (top + strip_h * 60 / 100) as i32;
    draw_centered_in(fb, renderer, leave, 0, zone, baseline);
    draw_centered_in(fb, renderer, second, zone, zone * 2, baseline);
    (zone, strip_h, baseline)
}
fn full_rect(fb: &Framebuffer) -> MxcfbRect {
    MxcfbRect {
        top: 0,
        left: 0,
        width: fb.var.xres,
        height: fb.var.yres,
    }
}
fn row_rect(top: u32, xres: u32, rh: u32) -> MxcfbRect {
    MxcfbRect {
        top,
        left: 0,
        width: xres,
        height: rh,
    }
}

/// Centered title in the top gap.
fn draw_title(fb: &mut Framebuffer, renderer: &mut TextRenderer, lh: u32, title: &str) {
    let tw = renderer.measure_width(title);
    let tx = ((fb.var.xres as i32 - tw as i32) / 2).max(0);
    renderer.draw(fb, tx, (lh * 2) as i32, title, false);
}

// ===========================================================================
// Menu (facet rows + Sort row + Done / Clear all)
// ===========================================================================

enum MenuTap {
    Facet(Facet),
    Sort,
    ClearAll,
    Done,
}

/// Menu rows: `Facet::ALL` then one Sort row.
fn menu_hit(tx: u32, ty: u32, xres: u32, yres: u32, lh: u32) -> Option<MenuTap> {
    let zone = Scale::of_width(xres).u(ZONE_W);
    if ty >= strip_top(xres, yres) {
        // Leave action (Done) leftmost — same ZONE_W slot as the gallery's Exit
        // and the value picker's Back; Clear all in the next zone. The rest of
        // the strip is empty (this menu has no page nav).
        if tx < zone {
            return Some(MenuTap::Done);
        }
        if tx < zone * 2 {
            return Some(MenuTap::ClearAll);
        }
        return None;
    }
    let rt = rows_top(lh);
    if ty < rt {
        return None;
    }
    let row = ((ty - rt) / row_h(xres, lh)) as usize;
    if row < Facet::ALL.len() {
        Some(MenuTap::Facet(Facet::ALL[row]))
    } else if row == Facet::ALL.len() {
        Some(MenuTap::Sort)
    } else {
        None
    }
}

fn render_menu(
    fb: &mut Framebuffer,
    renderer: &mut TextRenderer,
    filters: &Filters,
    sort: SortState,
    lh: u32,
) {
    let xres = fb.var.xres;
    let s = Scale::of_width(xres);
    let margin_x = s.u(MARGIN_X);
    fb.fill_rect(0, 0, xres, fb.var.yres, 0xFF);
    draw_title(fb, renderer, lh, "Filter & sort");

    let rh = row_h(xres, lh);
    for (i, facet) in Facet::ALL.iter().enumerate() {
        let row_top = rows_top(lh) + i as u32 * rh;
        let baseline = (row_top + rh * 60 / 100) as i32;
        let count = filters.count(*facet);
        let text = if count > 0 {
            format!("{}  ({})  >", facet.label(), count)
        } else {
            format!("{}  >", facet.label())
        };
        renderer.draw(fb, margin_x as i32, baseline, &text, false);
    }

    // Sort row, set off by a divider so it reads as separate from the facets.
    let sort_top = rows_top(lh) + Facet::ALL.len() as u32 * rh;
    fb.fill_rect(
        sort_top,
        margin_x,
        xres.saturating_sub(margin_x * 2),
        s.u(RULE),
        0x00,
    );
    let baseline = (sort_top + rh * 60 / 100) as i32;
    renderer.draw(
        fb,
        margin_x as i32,
        baseline,
        &format!("Sort:  {}", sort.header()),
        false,
    );

    // [ Done | Clear all ] strip — leave action leftmost, in the same ZONE_W slot
    // as the value picker's Back and the gallery's Exit; Clear all beside it. Two
    // zones, page-nav region left empty (the menu never pages).
    draw_strip(fb, renderer, "[ Done ]", "Clear all");
}

/// Draw `s` horizontally centered within `[x0, x1)`.
fn draw_centered_in(
    fb: &mut Framebuffer,
    renderer: &mut TextRenderer,
    s: &str,
    x0: u32,
    x1: u32,
    baseline: i32,
) {
    let w = renderer.measure_width(s);
    let span = x1.saturating_sub(x0);
    let x = x0 as i32 + ((span as i32 - w as i32) / 2).max(0);
    renderer.draw(fb, x, baseline, s, false);
}

/// Run the Filter & sort menu. Mutates `filters`/`sort` in place; the caller
/// snapshots them to decide whether to rebuild the view. `orient` is kept in
/// sync across nested overlays.
pub fn run(
    fb: &mut Framebuffer,
    input: &mut Input,
    renderer: &mut TextRenderer,
    all_books: &[Book],
    filters: &mut Filters,
    sort: &mut SortState,
    orient: &mut Orientation,
) -> anyhow::Result<()> {
    let lh = renderer.line_height().max(1);
    render_menu(fb, renderer, filters, *sort, lh);
    fb.send_update(full_rect(fb), WAVEFORM_MODE_GC16)?;

    loop {
        match input.next()? {
            InputEvent::Touch(TouchEvent::Up { x, y }) => {
                match menu_hit(x, y, fb.var.xres, fb.var.yres, lh) {
                    Some(MenuTap::Facet(f)) => {
                        value_picker(fb, input, renderer, all_books, filters, f, orient)?;
                        // The picker overwrote the screen; repaint the menu
                        // (the facet's count may have changed).
                        render_menu(fb, renderer, filters, *sort, lh);
                        fb.send_update(full_rect(fb), WAVEFORM_MODE_GC16)?;
                    }
                    Some(MenuTap::Sort) => {
                        *sort = sortmenu::run(fb, input, renderer, *sort, orient)?;
                        render_menu(fb, renderer, filters, *sort, lh);
                        fb.send_update(full_rect(fb), WAVEFORM_MODE_GC16)?;
                    }
                    Some(MenuTap::ClearAll) => {
                        filters.clear_all();
                        render_menu(fb, renderer, filters, *sort, lh);
                        fb.send_update(full_rect(fb), WAVEFORM_MODE_GC16)?;
                    }
                    Some(MenuTap::Done) => return Ok(()),
                    None => {}
                }
            }
            InputEvent::Touch(TouchEvent::Down { .. }) => {}
            InputEvent::Touch(TouchEvent::Screenshot) => {
                let _ = crate::eink::screenshot::capture(fb);
            }
            InputEvent::Page(_) => {}
            InputEvent::Tick => {
                let o = Orientation::detect();
                if o != *orient {
                    *orient = o;
                    input.set_orientation(o);
                    render_menu(fb, renderer, filters, *sort, lh);
                    fb.send_update(full_rect(fb), WAVEFORM_MODE_GC16)?;
                }
            }
        }
    }
}

// ===========================================================================
// Value picker (paged checklist for one facet)
// ===========================================================================

enum PickTap {
    Toggle(usize), // index into `options`
    Back,
    Clear,
    Prev,
    Next,
}

fn per_page(lh: u32, xres: u32, yres: u32) -> usize {
    (strip_top(xres, yres).saturating_sub(rows_top(lh)) / row_h(xres, lh)).max(1) as usize
}

fn n_pages(n_options: usize, per_page: usize) -> usize {
    n_options.div_ceil(per_page).max(1)
}

// Hit-test over geometry + paging state — the args are irreducible positional
// values; a struct would just relocate the list to the call site.
#[allow(clippy::too_many_arguments)]
fn pick_hit(
    tx: u32,
    ty: u32,
    xres: u32,
    yres: u32,
    lh: u32,
    page: usize,
    per_page: usize,
    n_options: usize,
    pages: usize,
) -> Option<PickTap> {
    let zone = Scale::of_width(xres).u(ZONE_W);
    if ty >= strip_top(xres, yres) {
        if tx < zone {
            return Some(PickTap::Back);
        }
        if tx < zone * 2 {
            return Some(PickTap::Clear);
        }
        if pages <= 1 {
            return None;
        }
        return Some(if tx < xres / 2 {
            PickTap::Prev
        } else {
            PickTap::Next
        });
    }
    let rt = rows_top(lh);
    if ty < rt {
        return None;
    }
    let slot = ((ty - rt) / row_h(xres, lh)) as usize;
    if slot >= per_page {
        return None;
    }
    let idx = page * per_page + slot;
    if idx < n_options {
        Some(PickTap::Toggle(idx))
    } else {
        None
    }
}

/// Text for one option row: `[x] value  (count)`.
fn row_text(filters: &Filters, facet: Facet, value: &str, count: usize) -> String {
    let mark = if filters.is_selected(facet, value) {
        "[x] "
    } else {
        "[ ] "
    };
    format!("{mark}{value}  ({count})")
}

#[allow(clippy::too_many_arguments)] // draw fn: positional geometry + paging args
fn render_pick_page(
    fb: &mut Framebuffer,
    renderer: &mut TextRenderer,
    filters: &Filters,
    facet: Facet,
    options: &[(String, usize)],
    page: usize,
    per_page: usize,
    pages: usize,
    lh: u32,
) {
    let xres = fb.var.xres;
    fb.fill_rect(0, 0, xres, fb.var.yres, 0xFF);
    let count = filters.count(facet);
    let title = if count > 0 {
        format!("{}  ({} selected)", facet.label(), count)
    } else {
        facet.label().to_string()
    };
    draw_title(fb, renderer, lh, &title);

    let s = Scale::of_width(xres);
    let margin_x = s.u(MARGIN_X);
    let rh = row_h(xres, lh);
    let start = page * per_page;
    let end = (start + per_page).min(options.len());
    for (slot, idx) in (start..end).enumerate() {
        let (value, c) = &options[idx];
        let row_top = rows_top(lh) + slot as u32 * rh;
        let baseline = (row_top + rh * 60 / 100) as i32;
        renderer.draw(
            fb,
            margin_x as i32,
            baseline,
            &row_text(filters, facet, value, *c),
            false,
        );
    }

    // [ Back | Clear | ← Prev  N/M  Next → ] strip.
    let (zone, _, baseline) = draw_strip(fb, renderer, "[ Back ]", "Clear");
    if pages > 1 {
        if page > 0 {
            renderer.draw(fb, zone as i32 * 2 + s.px(40), baseline, "← Prev", false);
        }
        let mid = format!("{} / {}", page + 1, pages);
        draw_centered_in(fb, renderer, &mid, zone * 2, xres, baseline);
        if page + 1 < pages {
            let next = "Next →";
            let nw = renderer.measure_width(next);
            renderer.draw(
                fb,
                xres as i32 - s.px(80) - nw as i32,
                baseline,
                next,
                false,
            );
        }
    }
}

/// Re-draw a single option row in place + DU refresh — a toggle shouldn't flash
/// the whole screen.
#[allow(clippy::too_many_arguments)] // draw fn: positional geometry + paging args
fn redraw_pick_row(
    fb: &mut Framebuffer,
    renderer: &mut TextRenderer,
    filters: &Filters,
    facet: Facet,
    options: &[(String, usize)],
    idx: usize,
    page: usize,
    per_page: usize,
    lh: u32,
) -> anyhow::Result<()> {
    let slot = idx - page * per_page;
    let rh = row_h(fb.var.xres, lh);
    let row_top = rows_top(lh) + slot as u32 * rh;
    fb.fill_rect(row_top, 0, fb.var.xres, rh, 0xFF);
    let (value, c) = &options[idx];
    let baseline = (row_top + rh * 60 / 100) as i32;
    renderer.draw(
        fb,
        Scale::of_width(fb.var.xres).u(MARGIN_X) as i32,
        baseline,
        &row_text(filters, facet, value, *c),
        false,
    );
    fb.send_update(row_rect(row_top, fb.var.xres, rh), WAVEFORM_MODE_DU)?;
    Ok(())
}

/// Paged checklist for one facet. Mutates `filters` in place.
fn value_picker(
    fb: &mut Framebuffer,
    input: &mut Input,
    renderer: &mut TextRenderer,
    all_books: &[Book],
    filters: &mut Filters,
    facet: Facet,
    orient: &mut Orientation,
) -> anyhow::Result<()> {
    let options = filter::facet_options(all_books, filters, facet);
    let lh = renderer.line_height().max(1);
    let pp = per_page(lh, fb.var.xres, fb.var.yres);
    let pages = n_pages(options.len(), pp);
    let mut page = 0usize;

    render_pick_page(fb, renderer, filters, facet, &options, page, pp, pages, lh);
    fb.send_update(full_rect(fb), WAVEFORM_MODE_GC16)?;

    loop {
        match input.next()? {
            InputEvent::Touch(TouchEvent::Up { x, y }) => {
                match pick_hit(
                    x,
                    y,
                    fb.var.xres,
                    fb.var.yres,
                    lh,
                    page,
                    pp,
                    options.len(),
                    pages,
                ) {
                    Some(PickTap::Toggle(idx)) => {
                        filters.toggle(facet, &options[idx].0);
                        redraw_pick_row(fb, renderer, filters, facet, &options, idx, page, pp, lh)?;
                    }
                    Some(PickTap::Clear) => {
                        filters.clear_facet(facet);
                        render_pick_page(
                            fb, renderer, filters, facet, &options, page, pp, pages, lh,
                        );
                        fb.send_update(full_rect(fb), WAVEFORM_MODE_GC16)?;
                    }
                    Some(PickTap::Prev) if page > 0 => {
                        page -= 1;
                        render_pick_page(
                            fb, renderer, filters, facet, &options, page, pp, pages, lh,
                        );
                        fb.send_update(full_rect(fb), WAVEFORM_MODE_GC16)?;
                    }
                    Some(PickTap::Next) if page + 1 < pages => {
                        page += 1;
                        render_pick_page(
                            fb, renderer, filters, facet, &options, page, pp, pages, lh,
                        );
                        fb.send_update(full_rect(fb), WAVEFORM_MODE_GC16)?;
                    }
                    Some(PickTap::Back) => return Ok(()),
                    // Prev at first page / Next at last page / no hit — nothing to do.
                    Some(PickTap::Prev | PickTap::Next) | None => {}
                }
            }
            InputEvent::Touch(TouchEvent::Down { .. }) => {}
            InputEvent::Touch(TouchEvent::Screenshot) => {
                let _ = crate::eink::screenshot::capture(fb);
            }
            InputEvent::Page(pb) => {
                let new_page = match pb {
                    PageButton::Prev => page.saturating_sub(1),
                    PageButton::Next => (page + 1).min(pages.saturating_sub(1)),
                };
                if new_page != page {
                    page = new_page;
                    render_pick_page(fb, renderer, filters, facet, &options, page, pp, pages, lh);
                    fb.send_update(full_rect(fb), WAVEFORM_MODE_GC16)?;
                }
            }
            InputEvent::Tick => {
                let o = Orientation::detect();
                if o != *orient {
                    *orient = o;
                    input.set_orientation(o);
                    render_pick_page(fb, renderer, filters, facet, &options, page, pp, pages, lh);
                    fb.send_update(full_rect(fb), WAVEFORM_MODE_GC16)?;
                }
            }
        }
    }
}
