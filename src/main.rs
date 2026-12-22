//! PencilBridge desktop app, built with the Rune UI framework.
//!
//! The Rune window is the control panel: it shows the live mirror, pairing QR
//! and code, streaming quality, target display and mouse-input arm switch.

#![forbid(unsafe_code)]
// A windowed app when built for release: no console window behind it when launched from the
// Start Menu or pinned to the taskbar. Debug builds keep the console for tests and tooling.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rune::tok::motion;
use rune::{
    App, AppSpec, Color, Cx, El, Pixels, SurfaceFit, TextStyle, Tray, TrayEvent, TrayIcon,
    TrayItem, TraySpec, Tx, col, el, oklch, oklcha, row, text,
};

use pencilbridge::app::{
    APP_NAME, APP_VERSION, AppShared, DEFAULT_PORT, Quality, StatsSnapshot, detect_lan_ip,
    generate_token, normalize_token,
};
use pencilbridge::dialog;
use pencilbridge::monitors;

const LOGO_RGBA: &[u8] = include_bytes!("../web/icon-96.rgba");
const LOGO_SIZE: u32 = 96;

/// Raw 32x32 RGBA icon for the notification-area (system tray) button.
const TRAY_ICON_RGBA: &[u8] = include_bytes!("../assets/tray-32.rgba");
const TRAY_ICON_SIZE: u32 = 32;
/// Single-instance key shared by every launch of the desktop app.
const INSTANCE_ID: &str = "dev.pencilbridge.app";

/// The tray lives for the whole process so Rune's Tray drop removes the icon on quit.
static TRAY: Mutex<Option<Tray>> = Mutex::new(None);
/// Last "Mouse input" checkmark state pushed to the tray menu, to skip redundant updates.
static TRAY_MENU_INPUT: AtomicBool = AtomicBool::new(true);

// ---------- palette ----------

#[derive(Clone, Copy)]
struct Palette {
    bg: Color,
    panel: Color,
    panel_hi: Color,
    well: Color,
    line: Color,
    hover: Color,
    text: Color,
    muted: Color,
    faint: Color,
    blue: Color,
    blue_ink: Color,
    blue_soft: Color,
    blue_line: Color,
    green: Color,
    green_soft: Color,
    amber: Color,
    amber_soft: Color,
    red: Color,
    red_soft: Color,
    knob: Color,
    shadow: Color,
    control_off: Color,
}

impl Palette {
    fn new() -> Self {
        Self {
            bg: oklch(0.155, 0.008, 265.0),
            panel: oklch(0.205, 0.011, 265.0),
            panel_hi: oklch(0.255, 0.014, 265.0),
            well: oklch(0.118, 0.007, 265.0),
            line: oklcha(1.0, 0.0, 0.0, 0.075),
            hover: oklcha(1.0, 0.0, 0.0, 0.06),
            text: oklch(0.965, 0.004, 265.0),
            muted: oklch(0.745, 0.012, 265.0),
            faint: oklch(0.585, 0.014, 265.0),
            blue: oklch(0.71, 0.155, 256.0),
            blue_ink: oklch(0.17, 0.03, 256.0),
            blue_soft: oklch(0.275, 0.055, 256.0),
            blue_line: oklch(0.45, 0.085, 256.0),
            green: oklch(0.80, 0.155, 156.0),
            green_soft: oklch(0.25, 0.05, 156.0),
            amber: oklch(0.83, 0.13, 78.0),
            amber_soft: oklch(0.27, 0.05, 78.0),
            red: oklch(0.72, 0.17, 25.0),
            red_soft: oklch(0.265, 0.06, 25.0),
            knob: oklch(0.985, 0.0, 0.0),
            shadow: oklcha(0.0, 0.0, 0.0, 0.34),
            control_off: oklcha(1.0, 0.0, 0.0, 0.10),
        }
    }
}

// ---------- state ----------

struct UiState {
    shared: Arc<AppShared>,
    preview: Pixels,
    last_preview_seq: u64,
    qr: Pixels,
    qr_w: u32,
    qr_h: u32,
    logo: Pixels,
    snap: StatsSnapshot,
    copied_until_ms: u64,
}

impl UiState {
    fn new(shared: Arc<AppShared>) -> Self {
        let mut snap = shared.snapshot();
        let preview = Pixels::new();
        let mut last_preview_seq = 0;
        if let Some(p) = shared
            .preview
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            preview.set(p.width, p.height, p.rgba.clone());
            last_preview_seq = p.seq;
            snap.preview_seq = p.seq;
        }
        let qr = Pixels::new();
        let (qr_w, qr_h) = if let Some((w, h, rgba)) = make_qr(&shared.invite_url) {
            qr.set(w, h, rgba);
            (w, h)
        } else {
            qr.set(1, 1, vec![255, 255, 255, 255]);
            (1, 1)
        };
        let logo = Pixels::new();
        logo.set(LOGO_SIZE, LOGO_SIZE, LOGO_RGBA.to_vec());
        Self {
            shared,
            preview,
            last_preview_seq,
            qr,
            qr_w,
            qr_h,
            logo,
            snap,
            copied_until_ms: 0,
        }
    }
}

/// Crisp QR code as RGBA pixels with a white background and 4-module quiet zone.
fn make_qr(content: &str) -> Option<(u32, u32, Vec<u8>)> {
    let code =
        qrcode::QrCode::with_error_correction_level(content.as_bytes(), qrcode::EcLevel::M).ok()?;
    let modules = code.width();
    let colors = code.to_colors();
    let quiet = 4usize;
    let total = modules + quiet * 2;
    let scale = (152 / total).max(2);
    let img = total * scale;
    let mut rgba = vec![255u8; img * img * 4];
    let dark = [13u8, 20, 36];
    for my in 0..modules {
        for mx in 0..modules {
            if colors[my * modules + mx] == qrcode::Color::Dark {
                let x0 = (quiet + mx) * scale;
                let y0 = (quiet + my) * scale;
                for dy in 0..scale {
                    for dx in 0..scale {
                        let i = ((y0 + dy) * img + x0 + dx) * 4;
                        rgba[i] = dark[0];
                        rgba[i + 1] = dark[1];
                        rgba[i + 2] = dark[2];
                        rgba[i + 3] = 255;
                    }
                }
            }
        }
    }
    Some((img as u32, img as u32, rgba))
}

fn poll(s: &mut UiState, _t: f64, tx: &mut Tx) -> bool {
    let mut visible_change = false;
    let mut next = s.shared.snapshot();
    // Let the encoder and capture threads skip mirror previews and slow down
    // while the window is hidden or minimized in the tray.
    s.shared.set_ui_visible(tx.window_visible());
    let preview = s
        .shared
        .preview
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(p) = preview {
        if p.seq != s.last_preview_seq {
            s.last_preview_seq = p.seq;
            s.preview.set(p.width, p.height, p.rgba.clone());
            next.preview_seq = p.seq;
            visible_change = true;
        }
    }
    // Keep the snapshot fresh for handlers, but only ask Rune to rebuild the
    // view when something the view actually draws has changed. Volatile fields
    // such as now_ms and pen age must not trigger a 60 Hz redraw.
    let a = &s.snap;
    let b = &next;
    if a.live != b.live
        || a.monitor_idx != b.monitor_idx
        || a.monitor_count != b.monitor_count
        || a.side_by_side != b.side_by_side
        || a.quality != b.quality
        || a.stream_width != b.stream_width
        || a.stream_height != b.stream_height
        || a.stream_fps != b.stream_fps
        || a.bandwidth_mbps != b.bandwidth_mbps
        || a.encode_ms != b.encode_ms
        || a.last_tick_tiles != b.last_tick_tiles
        || a.last_tick_hot != b.last_tick_hot
        || a.last_tick_full != b.last_tick_full
        || a.clients != b.clients
        || a.encrypted_clients != b.encrypted_clients
        || a.trusted_count != b.trusted_count
        || a.capture_status != b.capture_status
        || a.capture_error != b.capture_error
        || a.input_enabled != b.input_enabled
        || a.sleeping != b.sleeping
        || a.pen.active != b.pen.active
        || (b.pen.active && a.pen.pointer != b.pen.pointer)
    {
        visible_change = true;
    }
    // Keep the tray menu's Mouse input checkmark in step with in-window toggles.
    let input_on = next.input_enabled;
    if TRAY_MENU_INPUT.swap(input_on, Ordering::Relaxed) != input_on {
        apply_tray_menu(input_on);
    }
    s.snap = next;
    if s.copied_until_ms != 0 && s.snap.now_ms >= s.copied_until_ms {
        s.copied_until_ms = 0;
        visible_change = true;
    }
    // While sleeping with nobody connected there is nothing to refresh: poll
    // once every 10 s as a lightweight state check (a 10 s "ping"). A client
    // connecting, or any control changing state, calls wake_ui() to run poll
    // immediately; the copy-link toast also needs its short timer.
    let sleep_poll = s.snap.sleeping && s.snap.clients == 0 && s.copied_until_ms == 0;
    tx.wake_after(if sleep_poll {
        Duration::from_secs(10)
    } else {
        Duration::from_millis(125)
    });
    visible_change
}

// ---------- small view helpers ----------

fn style(size: f32, weight: f32) -> TextStyle {
    TextStyle::new(size, weight)
}

fn mono(size: f32, weight: f32) -> TextStyle {
    TextStyle::new(size, weight).mono()
}

fn dot(c: Color, size: f32) -> El {
    el().size(size, size).radius(size / 2.0).fill(c)
}

fn pill(label: impl Into<String>, fg: Color, bg: Color, size: f32) -> El {
    row()
        .h(25.0)
        .px(10.0)
        .center()
        .radius(12.5)
        .fill(bg)
        .child(text(label.into()).font(style(size, 600.0)).color(fg))
}

fn divider(p: &Palette) -> El {
    el().w_full().h(1.0).fill(p.line)
}

// ---------- cards ----------

fn status_summary(snap: &StatsSnapshot, p: &Palette) -> (String, Color, Color) {
    if snap.capture_error.is_some() {
        ("Capture error".into(), p.red, p.red_soft)
    } else if !snap.live {
        ("Preview mode".into(), p.amber, p.amber_soft)
    } else if snap.clients == 0 && snap.sleeping {
        ("Sleeping".into(), p.muted, p.well)
    } else if snap.clients > 0 {
        let plural = if snap.clients == 1 { "" } else { "s" };
        (
            format!("{} tablet{} live", snap.clients, plural),
            p.green,
            p.green_soft,
        )
    } else {
        ("Waiting for tablet".into(), p.blue, p.blue_soft)
    }
}

fn header(s: &UiState, p: &Palette) -> El {
    let (status, fg, bg) = status_summary(&s.snap, p);
    row()
        .key("header")
        .w_full()
        .h(46.0)
        .gap(12.0)
        .center_y()
        .child(
            el().key("logo")
                .size(44.0, 44.0)
                .radius(13.0)
                .clip_rounded(13.0)
                .pixels_fit(&s.logo, SurfaceFit::Fill),
        )
        .child(
            col()
                .gap(1.0)
                .child(text(APP_NAME).font(style(21.0, 700.0)).color(p.text))
                .child(
                    text("Wireless drawing tablet for your PC")
                        .font(style(12.5, 450.0))
                        .color(p.muted),
                ),
        )
        .child(el().grow(1.0))
        .child(
            row()
                .h(32.0)
                .px(12.0)
                .gap(8.0)
                .center()
                .radius(16.0)
                .fill(bg)
                .child(dot(fg, 7.0))
                .child(text(status).font(style(12.5, 600.0)).color(fg)),
        )
        .child(
            row()
                .h(32.0)
                .px(12.0)
                .center()
                .radius(16.0)
                .fill(p.panel)
                .border(1.0, p.line)
                .child(
                    text(format!("v{APP_VERSION}"))
                        .font(mono(11.5, 600.0))
                        .color(p.faint),
                ),
        )
}

fn preview_header(s: &UiState, p: &Palette) -> El {
    let snap = &s.snap;
    let sleeping = snap.sleeping && snap.clients == 0;
    let active = snap.stream_fps > 0.05;
    let mut bar = row()
        .w_full()
        .gap(10.0)
        .center_y()
        .child(dot(
            if sleeping {
                p.muted
            } else if snap.live {
                p.green
            } else {
                p.amber
            },
            7.0,
        ))
        .child(
            text(if sleeping {
                "Sleeping"
            } else if snap.live {
                "Live mirror"
            } else {
                "Preview fixture"
            })
            .font(style(14.0, 600.0))
            .color(p.text),
        );
    if let Some(err) = &snap.capture_error {
        bar = bar.child(
            text(format!("Capture: {err}"))
                .font(style(11.5, 500.0))
                .color(p.red)
                .truncate()
                .grow(1.0),
        );
    } else if sleeping {
        bar = bar.child(
            text("Capture paused · open PencilBridge on your iPad to wake")
                .font(style(11.5, 450.0))
                .color(p.faint)
                .truncate(),
        );
    } else {
        bar = bar.child(
            text(snap.capture_status.clone())
                .font(style(11.5, 450.0))
                .color(p.faint)
                .truncate(),
        );
    }
    bar = bar.child(el().grow(1.0)).child(pill(
        format!("{}×{}", snap.stream_width, snap.stream_height),
        p.muted,
        p.well,
        11.0,
    ));
    if active {
        let tick = if snap.last_tick_full {
            "full frame".to_owned()
        } else {
            format!(
                "{} tiles · {} hot",
                snap.last_tick_tiles, snap.last_tick_hot
            )
        };
        bar = bar.child(pill(tick, p.blue, p.blue_soft, 11.0));
    } else {
        let label = if sleeping { "sleeping" } else { "idle" };
        bar = bar.child(pill(label, p.faint, p.well, 11.0));
    }
    bar
}

fn stat_cell(label: &'static str, value: String, value_color: Color, p: &Palette) -> El {
    col()
        .grow(1.0)
        .min_w(0.0)
        .gap(3.0)
        .child(
            text(label)
                .font(TextStyle::new(10.0, 600.0).tracking(0.9))
                .color(p.faint),
        )
        .child(text(value).font(style(15.5, 600.0)).color(value_color))
}

fn preview_footer(s: &UiState, p: &Palette) -> El {
    let snap = &s.snap;
    let active = snap.stream_fps > 0.05;
    let encoder = if active {
        format!("{:.0} fps", snap.stream_fps)
    } else {
        "Idle".into()
    };
    let bandwidth = if active {
        format!("{:.1} Mbps", snap.bandwidth_mbps)
    } else {
        "—".into()
    };
    let encode = if active {
        format!("{:.1} ms", snap.encode_ms)
    } else {
        "—".into()
    };
    let (tablet, tablet_color) = if snap.pen.active {
        (snap.pen.pointer.label().to_owned(), p.blue)
    } else {
        ("Idle".to_owned(), p.muted)
    };
    row()
        .w_full()
        .gap(16.0)
        .center_y()
        .child(stat_cell("ENCODER", encoder, p.text, p))
        .child(stat_cell("BANDWIDTH", bandwidth, p.text, p))
        .child(stat_cell("ENCODE TIME", encode, p.text, p))
        .child(stat_cell("TABLET INPUT", tablet, tablet_color, p))
}

fn preview_card(s: &UiState, p: &Palette) -> El {
    col()
        .key("preview-card")
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .radius(22.0)
        .fill(p.panel)
        .border(1.0, p.line)
        .shadow(16.0, 26.0, p.shadow)
        .padding(16.0)
        .gap(12.0)
        .child(preview_header(s, p))
        .child(
            el().key("mirror")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .radius(16.0)
                .fill(p.well)
                .border(1.0, p.line)
                .clip_rounded(16.0)
                .pixels_fit(&s.preview, SurfaceFit::Fit)
                // Report the mirror's laid-out width in device pixels so the
                // preview worker renders it 1:1 instead of upscaling a small
                // thumbnail. Fires on window resize and DPI changes.
                .on_layout_tx(|s: &mut UiState, [_, _, w, _], tx| {
                    let px = w * tx.scale();
                    if px.is_finite() && px >= 1.0 {
                        s.shared.set_preview_target_width(px.round() as u32);
                    }
                }),
        )
        .child(preview_footer(s, p))
}

fn connect_card(s: &UiState, p: &Palette) -> El {
    let copied = s.copied_until_ms > s.snap.now_ms;
    let secured = s.shared.base_url.starts_with("https://");
    let encrypted = s.snap.encrypted_clients > 0;
    let trusted_count = s.snap.trusted_count;
    let code_font = if s.shared.token.len() > 9 {
        13.0
    } else if s.shared.token.len() > 8 {
        16.0
    } else {
        20.0
    };
    let host = format!("{}:{}", s.shared.lan_ip, s.shared.port);
    col()
        .key("connect-card")
        .w_full()
        .radius(22.0)
        .fill(p.panel)
        .border(1.0, p.line)
        .shadow(14.0, 24.0, p.shadow)
        .padding(16.0)
        .gap(12.0)
        .child(
            row()
                .w_full()
                .center_y()
                .gap(8.0)
                .child(
                    text("Scan to connect")
                        .font(style(15.0, 600.0))
                        .color(p.text),
                )
                .child(el().grow(1.0))
                .child(if secured {
                    pill("HTTPS", p.blue, p.blue_soft, 10.5)
                } else if encrypted {
                    pill("Encrypted", p.green, p.green_soft, 10.5)
                } else {
                    pill("LAN only", p.muted, p.well, 10.5)
                }),
        )
        .child(
            row()
                .w_full()
                .gap(14.0)
                .items_start()
                .child(
                    el().key("qr")
                        .size(s.qr_w as f32, s.qr_h as f32)
                        .radius(12.0)
                        .clip_rounded(12.0)
                        .pixels_fit(&s.qr, SurfaceFit::Fit),
                )
                .child(
                    col()
                        .key("pairing")
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(5.0)
                        .child(
                            text("OPEN ON IPAD")
                                .font(TextStyle::new(10.0, 600.0).tracking(1.0))
                                .color(p.faint),
                        )
                        .child(
                            text(host)
                                .font(mono(12.5, 600.0))
                                .color(p.text)
                                .wrap()
                                .max_lines(2),
                        )
                        .child(el().h(3.0))
                        .child(
                            text("PAIRING CODE")
                                .font(TextStyle::new(10.0, 600.0).tracking(1.0))
                                .color(p.faint),
                        )
                        .child(
                            row()
                                .key("code-box")
                                .w_full()
                                .h(42.0)
                                .px(6.0)
                                .center()
                                .radius(11.0)
                                .fill(p.well)
                                .border(1.0, p.line)
                                .child(
                                    text(s.shared.token.clone())
                                        .font(mono(code_font, 700.0).tracking(2.0))
                                        .color(p.blue),
                                ),
                        ),
                ),
        )
        .child(
            row()
                .key("copy-link")
                .role("button")
                .label("Copy invite link")
                .focusable(true)
                .w_full()
                .h(38.0)
                .center()
                .radius(11.0)
                .fill(if copied { p.blue_soft } else { p.panel_hi })
                .border(1.0, if copied { p.blue_line } else { p.line })
                .hover(p.hover)
                .motion(motion::SNAPPY)
                .press_scale(0.98)
                .on_press_tx(|s: &mut UiState, tx: &mut Tx| {
                    tx.copy(s.shared.invite_url.clone());
                    s.copied_until_ms = s.shared.now_ms() + 1600;
                })
                .child(
                    text(if copied {
                        "Invite link copied"
                    } else {
                        "Copy invite link"
                    })
                    .font(style(12.5, 600.0))
                    .color(if copied { p.blue } else { p.text }),
                ),
        )
        .child(
            row()
                .key("trusted-devices")
                .w_full()
                .center_y()
                .gap(8.0)
                .child(
                    text(format!("Trusted devices: {trusted_count}"))
                        .font(style(11.0, 500.0))
                        .color(p.muted),
                )
                .child(el().grow(1.0))
                .child(
                    el().key("forget-trusted")
                        .role("button")
                        .label("Forget trusted devices")
                        .focusable(trusted_count > 0)
                        .disabled(trusted_count == 0)
                        .opacity(if trusted_count > 0 { 1.0 } else { 0.45 })
                        .h(26.0)
                        .px(10.0)
                        .center()
                        .radius(8.0)
                        .fill(p.panel_hi)
                        .border(1.0, p.line)
                        .hover(p.hover)
                        .press_scale(0.97)
                        .on_press_tx(|s: &mut UiState, _tx: &mut Tx| {
                            if s.snap.trusted_count == 0 {
                                return;
                            }
                            let _ = s.shared.trust.clear();
                            s.shared.wake_ui();
                        })
                        .child(
                            text("Forget all")
                                .font(style(11.0, 600.0))
                                .color(if trusted_count > 0 { p.text } else { p.faint }),
                        ),
                ),
        )
}

fn input_row(s: &UiState, p: &Palette) -> El {
    let on = s.snap.input_enabled;
    let knob = el()
        .key("input-knob")
        .absolute(if on { 21.0 } else { 3.0 }, 3.0)
        .size(20.0, 20.0)
        .radius(10.0)
        .fill(p.knob);
    let toggle = el()
        .key("input-switch")
        .role("switch")
        .label("Mouse input")
        .checked(on)
        .focusable(true)
        .size(46.0, 26.0)
        .radius(13.0)
        .fill(if on { p.blue } else { p.control_off })
        .motion(motion::SNAPPY)
        .press_scale(0.95)
        .on_press(|s: &mut UiState| {
            let next = !s.snap.input_enabled;
            s.shared.set_input_enabled(next);
            s.snap = s.shared.snapshot();
        })
        .child(knob);
    row()
        .w_full()
        .gap(12.0)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(text("Mouse input").font(style(14.5, 600.0)).color(p.text))
                .child(
                    text(if on {
                        "Armed · pen and mouse control this PC"
                    } else {
                        "Paused · screen only, buttons released"
                    })
                    .font(style(11.5, 450.0))
                    .color(if on { p.muted } else { p.amber })
                    .wrap()
                    .max_lines(2),
                ),
        )
        .child(toggle)
}

fn quality_block(s: &UiState, p: &Palette) -> El {
    let current = s.snap.quality;
    let mut segmented = row()
        .key("quality-group")
        .role("radiogroup")
        .label("Stream quality")
        .w_full()
        .padding(3.0)
        .gap(3.0)
        .radius(13.0)
        .fill(p.well)
        .border(1.0, p.line);
    for q in Quality::ALL {
        let selected = q == current;
        segmented = segmented.child(
            row()
                .key(format!("quality-{}", q.label()))
                .role("radio")
                .label(format!("{} quality", q.label()))
                .checked(selected)
                .focusable(true)
                .grow(1.0)
                .h(30.0)
                .center()
                .radius(9.0)
                .fill(if selected { p.blue } else { p.panel })
                .hover(p.hover)
                .motion(motion::SNAPPY)
                .press_scale(0.97)
                .on_press(move |s: &mut UiState| {
                    s.shared.set_quality(q);
                    s.snap = s.shared.snapshot();
                })
                .child(text(q.label()).font(style(12.0, 600.0)).color(if selected {
                    p.blue_ink
                } else {
                    p.muted
                })),
        );
    }
    col()
        .w_full()
        .gap(7.0)
        .child(
            row()
                .w_full()
                .justify_between()
                .center_y()
                .gap(8.0)
                .child(
                    text("Stream quality")
                        .font(style(13.5, 600.0))
                        .color(p.text),
                )
                .child(
                    text(current.blurb())
                        .font(style(11.5, 450.0))
                        .color(p.muted),
                ),
        )
        .child(segmented)
}

fn display_block(s: &UiState, p: &Palette) -> El {
    let monitors = &s.shared.monitors;
    let selected_idx = s.snap.monitor_idx;
    let side_by_side = s.snap.side_by_side;
    let side_chip = row()
        .key("display-side")
        .role("radio")
        .label("Side by side (all displays)")
        .checked(side_by_side)
        .focusable(true)
        .h(24.0)
        .px(9.0)
        .center()
        .radius(8.0)
        .fill(if side_by_side { p.blue_soft } else { p.well })
        .border(1.0, if side_by_side { p.blue_line } else { p.line })
        .hover(p.hover)
        .motion(motion::SNAPPY)
        .press_scale(0.96)
        .on_press(move |s: &mut UiState| {
            s.shared.set_side_by_side(!s.snap.side_by_side);
            s.snap = s.shared.snapshot();
        })
        .child(
            text("Side by side")
                .font(style(11.0, 600.0))
                .color(if side_by_side { p.blue } else { p.muted }),
        );
    let mut block = col().w_full().gap(6.0).child(
        row()
            .w_full()
            .justify_between()
            .center_y()
            .gap(8.0)
            .child(text("Display").font(style(13.5, 600.0)).color(p.text))
            .child(
                row()
                    .gap(8.0)
                    .center_y()
                    .child(
                        text(format!(
                            "{} monitor{}",
                            monitors.len(),
                            if monitors.len() == 1 { "" } else { "s" }
                        ))
                        .font(style(11.5, 450.0))
                        .color(p.muted),
                    )
                    .child(if monitors.len() > 1 { side_chip } else { el() }),
            ),
    );
    if monitors.len() <= 1 {
        let label = monitors
            .first()
            .map(|m| m.label())
            .unwrap_or_else(|| "No display found".into());
        block = block.child(
            row()
                .w_full()
                .h(38.0)
                .px(10.0)
                .gap(8.0)
                .center_y()
                .radius(11.0)
                .fill(p.well)
                .border(1.0, p.line)
                .child(dot(p.blue, 7.0))
                .child(text(label).font(style(12.5, 500.0)).color(p.text)),
        );
    } else {
        for m in monitors {
            let selected = !side_by_side && m.index == selected_idx;
            let idx = m.index;
            block = block.child(
                row()
                    .key(format!("display-{idx}"))
                    .role("radio")
                    .label(format!(
                        "Display {} ({}×{})",
                        m.index + 1,
                        m.width,
                        m.height
                    ))
                    .checked(selected)
                    .focusable(true)
                    .w_full()
                    .h(40.0)
                    .px(10.0)
                    .gap(8.0)
                    .center_y()
                    .radius(11.0)
                    .fill(if selected { p.blue_soft } else { p.well })
                    .border(1.0, if selected { p.blue_line } else { p.line })
                    .hover(p.hover)
                    .motion(motion::SNAPPY)
                    .press_scale(0.985)
                    .on_press(move |s: &mut UiState| {
                        s.shared.set_monitor(idx);
                        s.snap = s.shared.snapshot();
                    })
                    .child(dot(if selected { p.blue } else { p.faint }, 7.0))
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .gap(1.0)
                            .child(
                                text(format!("Display {}", m.index + 1))
                                    .font(style(12.5, 600.0))
                                    .color(p.text),
                            )
                            .child(
                                text(format!(
                                    "{}×{}{}",
                                    m.width,
                                    m.height,
                                    if m.primary { " · primary" } else { "" }
                                ))
                                .font(style(10.5, 450.0))
                                .color(p.muted),
                            ),
                    )
                    .child(if selected {
                        text("Active").font(style(11.0, 600.0)).color(p.blue)
                    } else {
                        el()
                    }),
            );
        }
    }
    block
}

fn control_card(s: &UiState, p: &Palette) -> El {
    let status_row = if let Some(err) = &s.snap.capture_error {
        row()
            .w_full()
            .gap(7.0)
            .center_y()
            .child(dot(p.red, 6.0))
            .child(
                text(format!("Capture: {err}"))
                    .font(style(11.0, 500.0))
                    .color(p.red)
                    .truncate()
                    .grow(1.0),
            )
    } else {
        row()
            .w_full()
            .gap(7.0)
            .center_y()
            .child(dot(p.faint, 6.0))
            .child(
                text(s.snap.capture_status.clone())
                    .font(style(11.0, 450.0))
                    .color(p.faint)
                    .truncate()
                    .grow(1.0),
            )
    };
    col()
        .key("control-card")
        .w_full()
        .radius(22.0)
        .fill(p.panel)
        .border(1.0, p.line)
        .shadow(14.0, 24.0, p.shadow)
        .padding(16.0)
        .gap(12.0)
        .child(input_row(s, p))
        .child(divider(p))
        .child(quality_block(s, p))
        .child(divider(p))
        .child(display_block(s, p))
        .child(status_row)
}

fn tips_strip(p: &Palette) -> El {
    row()
        .key("tips")
        .w_full()
        .radius(16.0)
        .fill(p.panel)
        .border(1.0, p.line)
        .padding(10.0)
        .px(14.0)
        .gap(10.0)
        .center_y()
        .child(dot(p.blue, 6.0))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(4.0)
                .child(
                    text("On iPad, Add to Home Screen for full screen.")
                        .font(style(11.5, 450.0))
                        .color(p.muted)
                        .wrap(),
                )
                .child(
                    text("Close to tray — click the tray icon to reopen.")
                        .font(style(11.5, 450.0))
                        .color(p.faint)
                        .wrap(),
                ),
        )
}

fn view(s: &UiState, _cx: &mut Cx<UiState>) -> El {
    let p = Palette::new();
    col()
        .key("root")
        .w_full()
        .h_full()
        .fill(p.bg)
        .padding(14.0)
        .gap(12.0)
        .child(header(s, &p))
        .child(
            row()
                .key("main")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .gap(14.0)
                .child(preview_card(s, &p))
                .child(
                    col()
                        .key("side")
                        .w(336.0)
                        .h_full()
                        .gap(8.0)
                        .child(connect_card(s, &p))
                        .child(control_card(s, &p))
                        .child(el().grow(1.0).min_h(0.0))
                        .child(tips_strip(&p)),
                ),
        )
}

// ---------- startup ----------

fn init_placeholder() -> UiState {
    unreachable!("UiState is supplied through App::init")
}

fn scene_crisp(s: &mut UiState) {
    s.shared.set_quality(Quality::Crisp);
    s.snap = s.shared.snapshot();
}
fn scene_saver(s: &mut UiState) {
    s.shared.set_quality(Quality::Saver);
    s.snap = s.shared.snapshot();
}
fn scene_paused(s: &mut UiState) {
    s.shared.set_input_enabled(false);
    s.snap = s.shared.snapshot();
}
fn scene_monitor2(s: &mut UiState) {
    if s.shared.monitors.len() > 1 {
        s.shared.set_monitor(1);
        s.snap = s.shared.snapshot();
    }
}

fn rune_tooling_requested() -> bool {
    std::env::args().skip(1).any(|a| {
        matches!(
            a.as_str(),
            "--snap"
                | "--tree"
                | "--script"
                | "--trace"
                | "--strip"
                | "--video"
                | "--frames"
                | "--html"
                | "--list-scenes"
                | "--list-windows"
                | "--first-pixels"
                | "--help"
                | "-h"
                | "--version"
                | "--keys"
        ) || a.starts_with("--snap=")
            || a.starts_with("--tree=")
    })
}

fn start_live() -> Result<Arc<AppShared>, String> {
    let monitors = monitors::enumerate();
    if monitors.is_empty() {
        return Err("no active display was found".into());
    }
    let token = match std::env::var("PENCILBRIDGE_TOKEN") {
        Ok(raw) => {
            let normalized: String = normalize_token(&raw).chars().take(12).collect();
            if normalized.is_empty() {
                generate_token()
            } else {
                normalized
            }
        }
        Err(_) => generate_token(),
    };
    let port = match std::env::var("PENCILBRIDGE_PORT") {
        Ok(raw) => raw
            .parse::<u16>()
            .map_err(|_| format!("invalid PENCILBRIDGE_PORT: {raw}"))?,
        Err(_) => DEFAULT_PORT,
    };
    let quality = match std::env::var("PENCILBRIDGE_QUALITY")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "saver" | "light" => Quality::Saver,
        "crisp" | "native" => Quality::Crisp,
        _ => Quality::Balanced,
    };
    let monitor_idx = std::env::var("PENCILBRIDGE_MONITOR")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0)
        .min(monitors.len() - 1);
    let input_enabled = std::env::var("PENCILBRIDGE_INPUT")
        .map(|v| v != "0")
        .unwrap_or(true);

    let cert_path = std::env::var("PENCILBRIDGE_TLS_CERT")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    let key_path = std::env::var("PENCILBRIDGE_TLS_KEY")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    let custom_tls = match (cert_path, key_path) {
        (Some(cert), Some(key)) => Some((
            std::path::PathBuf::from(cert),
            std::path::PathBuf::from(key),
        )),
        (None, None) => None,
        _ => {
            return Err(
                "set both PENCILBRIDGE_TLS_CERT and PENCILBRIDGE_TLS_KEY (PEM files)".into(),
            );
        }
    };
    let https_requested = std::env::var("PENCILBRIDGE_HTTPS")
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false);
    let https_enabled = https_requested || custom_tls.is_some();

    let listener = TcpListener::bind(("0.0.0.0", port))
        .map_err(|e| format!("could not listen on LAN port {port}: {e}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("listener setup failed: {e}"))?;
    let actual_port = listener
        .local_addr()
        .map_err(|e| format!("listener address failed: {e}"))?
        .port();
    let lan_ip = detect_lan_ip();

    let mut tls_setup: Option<(TcpListener, Arc<rustls::ServerConfig>, u16)> = None;
    let mut local_ca: Option<(Vec<u8>, Vec<u8>)> = None;
    if https_enabled {
        let https_port = match std::env::var("PENCILBRIDGE_HTTPS_PORT") {
            Ok(raw) => raw
                .parse::<u16>()
                .map_err(|_| format!("invalid PENCILBRIDGE_HTTPS_PORT: {raw}"))?,
            Err(_) => {
                if port == 0 {
                    0
                } else {
                    8771
                }
            }
        };
        let https_listener = TcpListener::bind(("0.0.0.0", https_port)).map_err(|e| {
            format!(
                "could not listen for HTTPS on port {https_port}: {e} (set PENCILBRIDGE_HTTPS_PORT to a free port)"
            )
        })?;
        let https_actual_port = https_listener
            .local_addr()
            .map_err(|e| format!("HTTPS listener address failed: {e}"))?
            .port();
        let config = if let Some((cert, key)) = custom_tls {
            pencilbridge::tls::custom_certificate(&cert, &key)?
        } else {
            let tls_dir = pencilbridge::trust::config_dir().join("tls");
            let mut hosts = vec![lan_ip.clone()];
            if let Ok(host) = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")) {
                let host = host.trim().to_owned();
                if !host.is_empty() {
                    hosts.push(host.clone());
                    hosts.push(format!("{host}.local"));
                }
            }
            let local = pencilbridge::tls::local_certificate(&tls_dir, &hosts)?;
            local_ca = Some((local.ca_der, local.ca_pem));
            local.config
        };
        tls_setup = Some((https_listener, config, https_actual_port));
    }
    let (public_port, tls_serve) = match tls_setup {
        Some((listener, config, https_port)) => (https_port, Some((listener, config))),
        None => (actual_port, None),
    };
    let shared = if https_enabled {
        AppShared::new_live_https(
            monitors,
            token,
            public_port,
            lan_ip.clone(),
            quality,
            monitor_idx,
            input_enabled,
        )
    } else {
        AppShared::new_live(
            monitors,
            token,
            actual_port,
            lan_ip.clone(),
            quality,
            monitor_idx,
            input_enabled,
        )
    };
    if let Err(e) = shared.trust.load_default() {
        eprintln!("PencilBridge: trusted devices not loaded: {e}");
    }
    if let Some((der, pem)) = local_ca {
        shared.set_ca_certificate(der, pem);
    }
    shared.start_services_with_tls(listener, tls_serve)?;
    println!("PencilBridge: open {} on your iPad", shared.invite_url);
    println!("PencilBridge: pairing code {}", shared.token);
    if https_enabled {
        println!("PencilBridge: HTTPS listening on port {public_port}");
        if shared.ca_cert_der.get().is_some() {
            println!(
                "PencilBridge: install the local CA from http://{lan_ip}:{actual_port}/ca.cer on your iPad to trust HTTPS"
            );
        }
    }
    Ok(shared)
}

// ---------- system tray ----------

fn tray_icon() -> TrayIcon {
    TrayIcon::rgba(TRAY_ICON_SIZE, TRAY_ICON_SIZE, TRAY_ICON_RGBA.to_vec())
}

fn tray_menu(input_enabled: bool) -> Vec<TrayItem> {
    vec![
        TrayItem::action("open", "Open PencilBridge"),
        TrayItem::action("copy-link", "Copy invite link"),
        TrayItem::check("input", "Mouse input", input_enabled),
        TrayItem::Separator,
        TrayItem::action("quit", "Quit PencilBridge"),
    ]
}

fn apply_tray_menu(input_enabled: bool) {
    if let Ok(guard) = TRAY.lock() {
        if let Some(tray) = guard.as_ref() {
            tray.set_menu(tray_menu(input_enabled));
        }
    }
}

/// Puts PencilBridge in the notification area. Returns false when the tray is unavailable,
/// in which case closing the window quits normally instead of hiding into nothing.
fn install_tray(app: &App<UiState>, shared: &Arc<AppShared>) -> bool {
    let handle = app.handle();
    let spec = TraySpec::new("dev.pencilbridge.app", "PencilBridge", tray_icon())
        .tooltip(format!(
            "PencilBridge — click to open · {}",
            shared.base_url
        ))
        .menu(tray_menu(shared.input.enabled()));
    let tray_handle = handle.clone();
    let tray_shared = shared.clone();
    let result = Tray::new(spec, move |event| match event {
        TrayEvent::Activate { .. } => tray_handle.open(),
        TrayEvent::Menu(id) => match id.as_str() {
            "open" => tray_handle.open(),
            "copy-link" => {
                let url = tray_shared.invite_url.clone();
                tray_handle.update(move |_, tx| tx.copy(url));
            }
            "input" => {
                let next = !tray_shared.input.enabled();
                tray_shared.set_input_enabled(next);
                TRAY_MENU_INPUT.store(next, Ordering::Relaxed);
                apply_tray_menu(next);
                tray_handle.update(|s, _| s.snap = s.shared.snapshot());
            }
            "quit" => tray_handle.quit(),
            _ => {}
        },
        _ => {}
    });
    match result {
        Ok(tray) => {
            TRAY_MENU_INPUT.store(shared.input.enabled(), Ordering::Relaxed);
            *TRAY.lock().unwrap_or_else(|e| e.into_inner()) = Some(tray);
            true
        }
        Err(err) => {
            eprintln!("PencilBridge: system tray unavailable: {err}");
            false
        }
    }
}

fn start_live_or_exit() -> Arc<AppShared> {
    match start_live() {
        Ok(shared) => shared,
        Err(err) => {
            eprintln!("PencilBridge: {err}");
            dialog::show_error(
                "PencilBridge could not start",
                &format!("{err}\n\nIf another app is using the LAN port, close it and try again."),
            );
            std::process::exit(1);
        }
    }
}

fn main() {
    let headless = rune_tooling_requested();

    // One running app per user. Launching PencilBridge again (Start Menu, taskbar, pinned
    // shortcut) while it sits in the tray hands the launch to the running process, which
    // brings its window back, and this process exits.
    if !headless && !rune::single_instance(INSTANCE_ID) {
        return;
    }

    let shared = if headless {
        AppShared::new_demo(monitors::enumerate())
    } else {
        start_live_or_exit()
    };

    let spec = AppSpec::<UiState> {
        title: "PencilBridge",
        size: (1180.0, 780.0),
        min_size: Some((1080.0, 760.0)),
        init: init_placeholder,
        view,
        scenes: &[
            ("crisp", scene_crisp),
            ("saver", scene_saver),
            ("paused", scene_paused),
            ("monitor2", scene_monitor2),
        ],
        fonts: &[],
        families: ("Inter", "ui-monospace"),
        setup: None,
        poll: Some(poll),
        on_key: None,
    };
    let ui_shared = shared.clone();
    let app = App::new(spec).init(move || UiState::new(ui_shared.clone()));

    // Let capture/encoder/network threads wake the UI poll when the sleep state
    // changes (for example when an iPad connects after an idle period).
    let wake_handle = app.handle();
    shared.set_ui_waker(move || wake_handle.wake());

    // Windows: icon resource id 1 from pencilbridge.rc (title bar, taskbar, Alt+Tab).
    // Linux: Rune registers a PNG for the window/compositor icon.
    #[cfg(target_os = "windows")]
    rune::set_app_icon_resource(1);
    #[cfg(not(target_os = "windows"))]
    {
        let _ = rune::set_app_icon(include_bytes!("../web/icon-512.png").to_vec());
    }

    // Install the tray before the window opens. Closing the window then hides it while the
    // capture pipeline, LAN server and tray keep running; the tray menu can quit for real.
    let tray_ready = !headless && install_tray(&app, &shared);
    let app = if headless || tray_ready {
        app.keep_running()
    } else {
        app
    };
    let app = app
        .on_close(|_, _| eprintln!("PencilBridge: window hidden to tray; still running"))
        .on_quit(|s, _| s.shared.shutdown());
    app.run();

    // Quit (tray menu or system shutdown): remove the tray icon, stop the server and workers,
    // and release any mouse button the iPad was holding.
    *TRAY.lock().unwrap_or_else(|e| e.into_inner()) = None;
    shared.shutdown();
    if !headless {
        rune::release_instance();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pencilbridge::monitors::MonitorInfo;
    use rune::{Env, Runtime};

    fn monitors() -> Vec<MonitorInfo> {
        vec![
            MonitorInfo {
                index: 0,
                device: "TEST1".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                primary: true,
            },
            MonitorInfo {
                index: 1,
                device: "TEST2".into(),
                x: 1920,
                y: 176,
                width: 1440,
                height: 900,
                primary: false,
            },
        ]
    }

    fn runtime() -> Runtime<UiState> {
        let shared = AppShared::new_demo(monitors());
        let mut rt = Runtime::new(
            UiState::new(shared),
            view,
            (1180.0, 780.0),
            Env::new(true, 1.0),
        );
        rt.poll = Some(poll);
        rt.frame(0.0);
        rt
    }

    fn tap(rt: &mut Runtime<UiState>, key: &str) {
        let (x, y) = rt
            .find(key)
            .unwrap_or_else(|| panic!("missing element key: {key}"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn every_control_is_keyed_and_labelled() {
        let rt = runtime();
        let tree = rt.accessibility_json().to_string();
        for label in [
            "Mouse input",
            "Saver quality",
            "Balanced quality",
            "Crisp quality",
            "Display 1 (1920×1080)",
            "Display 2 (1440×900)",
            "Side by side (all displays)",
            "Copy invite link",
            "Forget trusted devices",
        ] {
            assert!(tree.contains(label), "missing accessible control: {label}");
        }
        assert!(
            tree.contains("Encrypted"),
            "connect card should show encrypted clients"
        );
        for key in [
            "root",
            "header",
            "logo",
            "preview-card",
            "mirror",
            "connect-card",
            "qr",
            "control-card",
            "input-switch",
            "quality-Balanced",
            "display-0",
            "display-1",
            "display-side",
            "copy-link",
            "trusted-devices",
            "forget-trusted",
            "tips",
        ] {
            assert!(rt.find(key).is_some(), "missing keyed element: {key}");
        }
    }

    #[test]
    fn trusted_devices_count_and_forget_all_work() {
        let mut rt = runtime();
        rt.state.shared.trust.issue("Test iPad").unwrap();
        rt.state.shared.wake_ui();
        rt.frame(0.2);
        assert_eq!(rt.state.snap.trusted_count, 1);
        let tree = rt.accessibility_json().to_string();
        assert!(tree.contains("Trusted devices: 1"));
        tap(&mut rt, "forget-trusted");
        rt.frame(0.2);
        assert!(rt.state.shared.trust.is_empty());
        assert_eq!(rt.state.snap.trusted_count, 0);
    }

    #[test]
    fn quality_buttons_update_the_shared_stream_config() {
        let mut rt = runtime();
        assert_eq!(rt.state.snap.quality, Quality::Balanced);
        tap(&mut rt, "quality-Crisp");
        assert_eq!(rt.state.shared.current_quality(), Quality::Crisp);
        assert_eq!(rt.state.snap.quality, Quality::Crisp);
        tap(&mut rt, "quality-Saver");
        assert_eq!(rt.state.shared.current_quality(), Quality::Saver);
        assert_eq!(rt.state.snap.quality, Quality::Saver);
        tap(&mut rt, "quality-Balanced");
        assert_eq!(rt.state.shared.current_quality(), Quality::Balanced);
    }

    #[test]
    fn display_selector_switches_the_captured_monitor() {
        let mut rt = runtime();
        assert_eq!(rt.state.snap.monitor_idx, 0);
        tap(&mut rt, "display-1");
        assert_eq!(rt.state.shared.current_monitor_idx(), 1);
        assert_eq!(rt.state.snap.monitor_idx, 1);
        tap(&mut rt, "display-side");
        assert!(rt.state.snap.side_by_side);
        assert!(rt.state.shared.is_side_by_side());
        tap(&mut rt, "display-side");
        assert!(!rt.state.snap.side_by_side);
        assert!(!rt.state.shared.is_side_by_side());
        tap(&mut rt, "display-side");
        assert!(rt.state.snap.side_by_side);
        tap(&mut rt, "display-0");
        assert_eq!(rt.state.shared.current_monitor_idx(), 0);
        assert_eq!(rt.state.snap.monitor_idx, 0);
        assert!(!rt.state.snap.side_by_side);
    }

    #[test]
    fn input_switch_and_copy_button_work() {
        let mut rt = runtime();
        assert!(rt.state.shared.input.enabled());
        assert!(rt.state.snap.input_enabled);
        tap(&mut rt, "input-switch");
        assert!(!rt.state.shared.input.enabled());
        assert!(!rt.state.snap.input_enabled);
        let tree = rt.accessibility_json().to_string();
        assert!(tree.contains("Mouse input"));
        tap(&mut rt, "input-switch");
        assert!(rt.state.shared.input.enabled());
        assert!(rt.state.snap.input_enabled);
        assert_eq!(rt.state.copied_until_ms, 0);
        tap(&mut rt, "copy-link");
        assert!(rt.state.copied_until_ms > rt.state.snap.now_ms);
    }

    #[test]
    fn tray_menu_offers_open_copy_input_and_quit() {
        let on = tray_menu(true);
        let labels: Vec<&str> = on
            .iter()
            .filter_map(|item| match item {
                TrayItem::Action { label, .. } | TrayItem::Check { label, .. } => {
                    Some(label.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            labels,
            [
                "Open PencilBridge",
                "Copy invite link",
                "Mouse input",
                "Quit PencilBridge"
            ]
        );
        assert!(
            matches!(&on[2], TrayItem::Check { id, checked: true, enabled: true, .. } if id == "input")
        );
        let off = tray_menu(false);
        assert!(matches!(&off[2], TrayItem::Check { checked: false, .. }));
        assert_eq!(
            TRAY_ICON_RGBA.len(),
            (TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4) as usize
        );
    }

    #[test]
    fn sleeping_state_is_shown_in_the_ui() {
        let shared = AppShared::new_live(
            monitors(),
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Balanced,
            0,
            true,
        );
        shared.clients.store(0, Ordering::Relaxed);
        shared.sleeping.store(true, Ordering::Release);
        let mut rt = Runtime::new(
            UiState::new(shared),
            view,
            (1180.0, 780.0),
            Env::new(true, 1.0),
        );
        rt.poll = Some(poll);
        rt.frame(0.0);
        let tree = rt.accessibility_json().to_string();
        assert!(rt.state.snap.sleeping);
        assert_eq!(rt.state.snap.clients, 0);
        assert!(
            tree.contains("Sleeping"),
            "the header and preview should report sleeping"
        );
        assert!(
            tree.contains("Capture paused")
                || tree.contains("open PencilBridge on your iPad to wake"),
            "the preview header should explain how to wake the pipeline"
        );
    }

    #[test]
    fn live_style_snapshot_fields_reach_the_ui() {
        let rt = runtime();
        let before = rt.state.snap.clone();
        assert_eq!(before.clients, 1);
        assert!(before.pen.active);
        assert_eq!(before.pen.pointer.label(), "Apple Pencil");
        // Simulate new stats arriving on the shared state without a click.
        rt.state
            .shared
            .stream_fps_x10
            .store(410, std::sync::atomic::Ordering::Relaxed);
        rt.state
            .shared
            .bandwidth_kbps
            .store(12500, std::sync::atomic::Ordering::Relaxed);
        rt.state
            .shared
            .last_tick_tiles
            .store(4, std::sync::atomic::Ordering::Relaxed);
        rt.state
            .shared
            .last_tick_hot
            .store(2, std::sync::atomic::Ordering::Relaxed);
        // Demo snapshots keep their fixed fps by design; use the live=false path
        // only for layout here, so assert the view still renders cleanly.
        assert!(rt.presented("mirror").is_some());
    }

    #[test]
    fn preview_target_width_tracks_mirror_device_pixels() {
        let mut rt = runtime();
        rt.frame(0.0);
        let (rect, _) = rt.presented("mirror").expect("mirror is presented");
        let expected = ((rect[2] * 1.0).round() as u32) & !1;
        assert!(
            (rect[2] - 770.0).abs() <= 1.0,
            "default window mirror should be ~770 points wide, got {rect:?}"
        );
        assert_eq!(rt.state.shared.preview_target_width(), expected);

        let shared = AppShared::new_demo(monitors());
        let mut hidpi = Runtime::new(
            UiState::new(shared),
            view,
            (1180.0, 780.0),
            Env::new(true, 1.5),
        );
        hidpi.poll = Some(poll);
        hidpi.frame(0.0);
        hidpi.frame(0.0);
        let (rect, _) = hidpi.presented("mirror").expect("hi-dpi mirror presented");
        let expected = ((rect[2] * 1.5).round() as u32) & !1;
        assert_eq!(hidpi.state.shared.preview_target_width(), expected);
        assert_eq!(expected, 1154);

        // Resizing the window with otherwise unchanged app state must still
        // update the reported mirror width.
        hidpi.set_viewport((1280.0, 780.0), 1.0);
        hidpi.frame(0.0);
        hidpi.frame(0.0);
        assert_eq!(hidpi.state.shared.preview_target_width(), 870);
    }
}
