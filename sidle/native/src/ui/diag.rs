//! Boot-failure Diagnostics screen.

use crate::api::SidleError;
use crate::config::ServerConfig;
use crate::eink::fb::{Framebuffer, MxcfbRect, WAVEFORM_MODE_GC16};
use crate::eink::input::{Input, InputEvent};
use crate::eink::touch::TouchEvent;
use crate::ui::scale::Scale;
use crate::ui::text::TextRenderer;

/// What the user chose on the Diagnostics screen.
pub enum Action {
    /// Re-run `list_books` — the server may now be reachable.
    Retry,
    /// Leave the picker, back to the home screen.
    Exit,
}

/// Bottom button row height. Taller than `pager`'s 80px strip — it holds
/// only two zones (no page nav), and a boot-failure screen wants a
/// generous, hard-to-miss target.
const BTN_H: u32 = 120;
/// Left inset for the info block, and the per-side margin used to bound
/// the wrapped Last/Hint rows.
const MARGIN_X: u32 = 60;

fn btn_top(xres: u32, yres: u32) -> u32 {
    yres.saturating_sub(Scale::of_width(xres).u(BTN_H))
}

/// Map a tap to a button.
pub fn hit(tx: u32, ty: u32, xres: u32, yres: u32) -> Option<Action> {
    if ty < btn_top(xres, yres) {
        return None;
    }
    if tx < xres / 2 {
        Some(Action::Exit)
    } else {
        Some(Action::Retry)
    }
}

/// First 8 chars of the token, with a trailing `…` only when there's more
/// hidden — never the full bearer secret.
fn token_prefix(token: &str) -> String {
    let head = &token[..8.min(token.len())];
    if token.len() > 8 {
        format!("{head}…")
    } else {
        head.to_string()
    }
}

/// The `Last` (what failed) and `Hint` (what to do) rows for an error.
/// Token-mismatch's hint is the actionable one: Retry alone won't fix a
/// stale token — only re-deploying via the desktop app will.
fn rows_for(cfg: &ServerConfig, err: &SidleError) -> (String, String) {
    match err {
        SidleError::TokenMismatch => (
            "token rejected (401/403)".to_string(),
            "Plug Kindle into sidle, click Update on Kindle".to_string(),
        ),
        SidleError::Other(e) => (
            format!("{e:#}"),
            format!("Is sidle running on {}:{}?", cfg.host, cfg.port),
        ),
    }
}

/// Draw a single left-aligned line at the running `y` cursor, advancing
/// `y` by one line height. Baseline ≈ 80% down the line box (above the
/// descender), matching the ratio `pager`/grid placeholders use.
fn draw_line(
    fb: &mut Framebuffer,
    renderer: &mut TextRenderer,
    x: i32,
    y: &mut u32,
    lh: u32,
    s: &str,
) {
    let baseline = (*y + lh * 80 / 100) as i32;
    renderer.draw(fb, x, baseline, s, false);
    *y += lh;
}

/// White-fill the panel, paint the info block + button row, then a single
/// full-screen GC16 refresh so the screen lands clean (no DU ghosting
/// from whatever was there before).
fn draw(
    fb: &mut Framebuffer,
    renderer: &mut TextRenderer,
    cfg: &ServerConfig,
    err: &SidleError,
) -> anyhow::Result<()> {
    fb.fill_rect(0, 0, fb.var.xres, fb.var.yres, 0xFF);

    let lh = renderer.line_height().max(1);
    let margin_x = Scale::of_width(fb.var.xres).u(MARGIN_X);
    let left = margin_x as i32;
    let max_w = fb.var.xres.saturating_sub(margin_x * 2);
    let mut y = lh * 3; // a little headroom from the top edge

    draw_line(fb, renderer, left, &mut y, lh, "Can't reach sidle server");
    y += lh; // blank spacer under the title

    let host = format!("Host:   {}:{}", cfg.host, cfg.port);
    draw_line(fb, renderer, left, &mut y, lh, &host);
    let token = format!("Token:  {}", token_prefix(&cfg.token));
    draw_line(fb, renderer, left, &mut y, lh, &token);

    let (last, hint) = rows_for(cfg, err);
    // Error chains can be long — wrap to width and clamp so the panel
    // never overflows into the button row.
    let last = format!("Last:   {last}");
    for line in renderer.wrap_and_clamp(&last, max_w, 4) {
        draw_line(fb, renderer, left, &mut y, lh, &line);
    }
    let hint = format!("Hint:   {hint}");
    for line in renderer.wrap_and_clamp(&hint, max_w, 3) {
        draw_line(fb, renderer, left, &mut y, lh, &line);
    }

    draw_buttons(fb, renderer);

    fb.send_update(
        MxcfbRect {
            top: 0,
            left: 0,
            width: fb.var.xres,
            height: fb.var.yres,
        },
        WAVEFORM_MODE_GC16,
    )?;
    Ok(())
}

/// Two-zone button row at the bottom: `[ Exit ]` left half, `[ Retry ]`
/// right half, a 2px top divider + a vertical mid divider in `pager`'s
/// style.
fn draw_buttons(fb: &mut Framebuffer, renderer: &mut TextRenderer) {
    let xres = fb.var.xres;
    let s = Scale::of_width(xres);
    let (btn_h, rule, inset) = (s.u(BTN_H), s.u(2), s.u(12));
    let top = btn_top(xres, fb.var.yres);
    let mid = xres / 2;

    fb.fill_rect(top, 0, xres, rule, 0x00); // top divider
    fb.fill_rect(top + rule, 0, xres, btn_h - rule, 0xFF); // white body
    // mid divider
    fb.fill_rect(
        top + inset,
        mid.saturating_sub(rule / 2),
        rule,
        btn_h - inset * 2,
        0x00,
    );

    let baseline = (top + btn_h * 60 / 100) as i32;
    // Exit (leave) in the left half — leftmost, matching every other screen.
    let exit = "[ Exit ]";
    let ew = renderer.measure_width(exit);
    let ex = ((mid as i32 - ew as i32) / 2).max(0);
    renderer.draw(fb, ex, baseline, exit, false);

    // Retry in the right half.
    let retry = "[ Retry ]";
    let rw = renderer.measure_width(retry);
    let rx = (mid as i32 + (mid as i32 - rw as i32) / 2).max(mid as i32);
    renderer.draw(fb, rx, baseline, retry, false);
}

/// Draw the panel for `err`, then block until the user taps Retry or
/// Exit. Called fresh on every failed `list_books` attempt, so the "Last"
/// row always reflects the latest error across retries.
pub fn run(
    fb: &mut Framebuffer,
    input: &mut Input,
    renderer: &mut TextRenderer,
    cfg: &ServerConfig,
    err: &SidleError,
) -> anyhow::Result<Action> {
    draw(fb, renderer, cfg, err)?;
    loop {
        match input.next()? {
            // Act on finger-up, like `pager`.
            InputEvent::Touch(TouchEvent::Up { x, y }) => {
                if let Some(action) = hit(x, y, fb.var.xres, fb.var.yres) {
                    return Ok(action);
                }
            }
            // Finger-down: no press feedback for v1 (keep it minimal).
            InputEvent::Touch(TouchEvent::Down { .. }) => {}
            InputEvent::Touch(TouchEvent::Screenshot) => {
                let _ = crate::eink::screenshot::capture(fb);
            }
            // Page buttons do nothing here, but they're grabbed by `Input`
            // so they can't reach the framework and repaint over us.
            InputEvent::Page(_) => {}
            // Idle tick — the diag panel is transient; ignore rotation here.
            InputEvent::Tick => {}
        }
    }
}
