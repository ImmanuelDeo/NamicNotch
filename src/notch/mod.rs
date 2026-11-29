// src/notch/mod.rs
//! Notch window and rendering for Nusa Notch Clone (v7.2 - D:\NusaNotch-RE)

pub mod renderer;
pub mod states;

use anyhow::Result;
use std::sync::{Arc, RwLock};
use std::time::Instant;
use tokio::sync::mpsc;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Dwm::DwmExtendFrameIntoClientArea;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, GetMonitorInfoW, InvalidateRect, MonitorFromWindow, UpdateWindow, HBRUSH,
    MONITORINFO, MONITOR_DEFAULTTOPRIMARY, PAINTSTRUCT,
};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::settings::Settings;
use crate::tray::{
    create_tray_icon, handle_tray_command, remove_tray_icon, show_tray_menu, WM_TRAYICON,
};

pub use renderer::NotchRenderer;
pub use states::{NotchController, NotchState, OverlayKind};

pub const NOTCH_WINDOW_WIDTH: i32 = 540;
pub const NOTCH_WINDOW_HEIGHT: i32 = 220;
const TIMER_ID_ANIMATION: usize = 1;
/// Repaint cadence while something genuinely moves.
const TICK_ACTIVE_MS: u32 = 15;
/// Cadence once the notch has settled (clock only).
const TICK_IDLE_MS: u32 = 200;
/// Re-asserting topmost per frame cost more CPU than the drawing itself.
const TOPMOST_REFRESH_MS: u64 = 2000;

#[derive(Debug, Clone)]
pub enum NotchEvent {
    SetState(NotchState),
    Show,
    Hide,
    Toggle,
    UpdateMedia(crate::media::MediaInfo),
    UpdateLyrics(Vec<String>),
    UpdateTimer(crate::timers::TimerInfo),
    UpdateShelf(Vec<crate::shelf::ShelfItem>),
    HotkeyVolume(u8),
    HotkeyBrightness(u8),
    HotkeyCapsLock(bool),
    /// Media transport key pressed (play/pause/next/prev/stop).
    HotkeyMedia,
    /// Clipboard contents changed (WM_CLIPBOARDUPDATE).
    ClipboardChanged,
    /// Ctrl+Alt+S: capture screen + OCR.
    OcrRequested,
    /// OCR worker finished.
    OcrDone(std::result::Result<String, String>),
    /// Ctrl+Alt+V: open the clipboard history tab.
    ShowClips,
    /// Character typed into the quick-note input.
    NoteChar(char),
    NoteBackspace,
    NoteCommit,
    NoteCancel,
}

pub struct NotchApp {
    pub hwnd: HWND,
    pub renderer: NotchRenderer,
    pub controller: NotchController,
    pub settings: Arc<RwLock<Settings>>,
    pub event_rx: mpsc::Receiver<NotchEvent>,
    pub dpi_scale: f32,
    pub win_x: i32,
    pub win_y: i32,
    pub win_w: i32,
    pub win_h: i32,
    pub last_tick: Instant,
    pub cursor_in_pill: bool,
    pub last_cursor_logical_x: f32,
    pub last_cursor_logical_y: f32,
    /// True while the notch is hidden because a fullscreen app owns the screen.
    pub fs_hidden: bool,
    /// Self-post channel: lets the wndproc queue events processed on tick.
    pub self_tx: mpsc::Sender<NotchEvent>,
    pub self_rx: mpsc::Receiver<NotchEvent>,
    /// Repaint interval currently armed on the animation timer.
    pub tick_ms: u32,
    /// Last time the topmost z-order was re-asserted.
    pub last_topmost: Instant,
    /// Temporary frame profiler (NAMIC_PROFILE=1).
    pub prof_enabled: bool,
    pub prof_frames: u32,
    pub prof_ms: f64,
    pub prof_window_start: Instant,
}

impl NotchApp {
    pub fn new(
        hwnd: HWND,
        settings: Arc<RwLock<Settings>>,
        event_rx: mpsc::Receiver<NotchEvent>,
        self_tx: mpsc::Sender<NotchEvent>,
        self_rx: mpsc::Receiver<NotchEvent>,
    ) -> Result<Self> {
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        let dpi_scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };

        let monitor_rect = unsafe {
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY);
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let _ = GetMonitorInfoW(monitor, &mut info);
            info.rcMonitor
        };

        let win_w = (NOTCH_WINDOW_WIDTH as f32 * dpi_scale).round() as i32;
        let win_h = (NOTCH_WINDOW_HEIGHT as f32 * dpi_scale).round() as i32;
        let screen_w = monitor_rect.right - monitor_rect.left;
        let win_x = monitor_rect.left + (screen_w - win_w) / 2;
        let win_y = monitor_rect.top;

        unsafe {
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                win_x,
                win_y,
                win_w,
                win_h,
                SWP_NOACTIVATE,
            );

            // WAJIB: SetLayeredWindowAttributes dengan LWA_ALPHA (255) + DwmExtendFrameIntoClientArea
            // agar window 100% terlihat dan mendukung klik tembus (WS_EX_TRANSPARENT) di luar pill!
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);

            let margins = MARGINS {
                cxLeftWidth: -1,
                cxRightWidth: -1,
                cyTopHeight: -1,
                cyBottomHeight: -1,
            };
            let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
        }

        let renderer = NotchRenderer::new(hwnd, win_w as u32, win_h as u32, dpi_scale)?;
        let mut controller = NotchController::new();
        controller.mascot_enabled = true;
        controller.minimal_mode = false;

        Ok(Self {
            hwnd,
            renderer,
            controller,
            settings,
            event_rx,
            dpi_scale,
            win_x,
            win_y,
            win_w,
            win_h,
            last_tick: Instant::now(),
            cursor_in_pill: false,
            last_cursor_logical_x: 0.0,
            last_cursor_logical_y: 0.0,
            fs_hidden: false,
            self_tx,
            self_rx,
            tick_ms: TICK_ACTIVE_MS,
            last_topmost: Instant::now(),
            prof_enabled: std::env::var_os("NAMIC_PROFILE").is_some(),
            prof_frames: 0,
            prof_ms: 0.0,
            prof_window_start: Instant::now(),
        })
    }

    pub fn current_pill_rect(&self) -> D2D_RECT_F {
        let logical_win_w = self.win_w as f32 / self.dpi_scale;
        let pw = self.controller.width.value;
        let ph = self.controller.height.value;
        let left = ((logical_win_w - pw) * 0.5).max(0.0);
        let top = 0.0;
        let right = left + pw;
        let bottom = top + ph;

        D2D_RECT_F {
            left,
            top,
            right,
            bottom,
        }
    }

    pub fn on_tick(&mut self) -> Result<()> {
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick).as_secs_f32();
        self.last_tick = now;

        let mut pending: Vec<NotchEvent> = Vec::new();
        while let Ok(ev) = self.event_rx.try_recv() {
            pending.push(ev);
        }
        while let Ok(ev) = self.self_rx.try_recv() {
            pending.push(ev);
        }
        for ev in pending {
            match ev {
                NotchEvent::SetState(s) => self.controller.transition_to(s),
                NotchEvent::Show => {
                    if !self.fs_hidden {
                        unsafe {
                            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                        }
                    }
                }
                NotchEvent::Hide => unsafe {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                },
                NotchEvent::Toggle => {
                    if self.controller.is_hovered || self.controller.state != NotchState::Pet {
                        self.controller.is_hovered = false;
                        self.controller.transition_to(NotchState::Pet);
                    } else {
                        self.controller.is_hovered = true;
                        let target = self.controller.last_expanded_tab;
                        self.controller.transition_to(target);
                    }
                }
                NotchEvent::UpdateMedia(info) => {
                    if !info.title.is_empty() {
                        let title_changed = self.controller.media_title != info.title;
                        self.controller.media_title = info.title;
                        if title_changed {
                            self.controller.media_elapsed_exact = 0.0;
                            self.controller.media_progress = 0.0;
                        }
                    }
                    if !info.artist.is_empty() {
                        self.controller.media_artist = info.artist;
                    }
                    self.controller.media_playing = info.playing;
                }
                NotchEvent::UpdateLyrics(lines) => {
                    if !lines.is_empty() && self.controller.timed_lyrics.len() <= 4 {
                        let step = (self.controller.media_total_secs.max(60.0))
                            / (lines.len().max(1) as f32);
                        self.controller.timed_lyrics = lines
                            .into_iter()
                            .enumerate()
                            .map(|(i, l)| (i as f32 * step, l))
                            .collect();
                    }
                }
                NotchEvent::UpdateTimer(info) => {
                    self.controller.pomo_remaining_secs = info.remaining_seconds;
                    self.controller.pomo_total_secs = info.total_seconds;
                    self.controller.pomo_running = info.running;
                    self.controller.pomo_is_break = matches!(
                        info.mode,
                        crate::timers::PomodoroMode::ShortBreak
                            | crate::timers::PomodoroMode::LongBreak
                    );
                }
                NotchEvent::UpdateShelf(items) => {
                    self.controller.shelf_files = items
                        .into_iter()
                        .map(|item| {
                            (
                                item.name.clone(),
                                format!("{} · {:?}", item.size, item.item_type),
                                item.path.to_string_lossy().to_string(),
                            )
                        })
                        .collect();
                }
                NotchEvent::HotkeyVolume(vol) => {
                    self.controller
                        .trigger_overlay(crate::notch::states::OverlayKind::Volume(vol));
                }
                NotchEvent::HotkeyBrightness(bri) => {
                    self.controller
                        .trigger_overlay(crate::notch::states::OverlayKind::Brightness(bri));
                }
                NotchEvent::HotkeyCapsLock(on) => {
                    self.controller
                        .trigger_overlay(crate::notch::states::OverlayKind::CapsLock(on));
                }
                NotchEvent::HotkeyMedia => {
                    // No dedicated media overlay: nudge the transport so the music
                    // panel reflects the change on the next poll.
                    NotchController::poke_system_media();
                }
                NotchEvent::ClipboardChanged => {
                    if self.settings.read().map(|s| s.enable_clipboard_history).unwrap_or(true) {
                        if let Some(text) = crate::clipboard::win::read_clipboard_text() {
                            let seq = crate::clipboard::win::clipboard_seq();
                            if seq != self.controller.clip_store.last_own_seq
                                && self.controller.clip_store.push_clip(&text, chrono::Local::now().timestamp())
                            {
                                let _ = self.controller.clip_store.save();
                            }
                        }
                    }
                }
                NotchEvent::OcrRequested => {
                    if !self.controller.ocr_busy {
                        self.controller.ocr_busy = true;
                        self.controller.flash_message("Capturing screen…");
                        let tx = self.self_tx.clone();
                        let save_png = self.settings.read().map(|s| s.ocr_save_png).unwrap_or(true);
                        std::thread::spawn(move || {
                            let outcome = crate::capture::capture_and_ocr(save_png)
                                .map(|o| o.text)
                                .map_err(|e| e.to_string());
                            let _ = tx.blocking_send(NotchEvent::OcrDone(outcome));
                        });
                    }
                }
                NotchEvent::OcrDone(result) => {
                    self.controller.ocr_busy = false;
                    match result {
                        Ok(text) if !text.trim().is_empty() => {
                            self.controller.ocr_text = text.clone();
                            self.controller.ocr_scroll = 0;
                            if let Ok(seq) = crate::clipboard::win::write_clipboard_text(&text) {
                                self.controller.clip_store.last_own_seq = seq;
                                self.controller.clip_store.push_clip(&text, chrono::Local::now().timestamp());
                                let _ = self.controller.clip_store.save();
                            }
                            self.controller.flash_message("OCR text copied ✓");
                            self.controller.is_hovered = true;
                            self.controller.transition_to(NotchState::Clips);
                        }
                        Ok(_) => self.controller.flash_message("No text found on screen"),
                        Err(e) => self.controller.flash_message(&format!("OCR failed: {}", e)),
                    }
                }
                NotchEvent::ShowClips => {
                    self.controller.is_hovered = true;
                    self.controller.transition_to(NotchState::Clips);
                }
                NotchEvent::NoteChar(c) => {
                    if self.controller.note_input_active && self.controller.note_input.chars().count() < 200 {
                        self.controller.note_input.push(c);
                    }
                }
                NotchEvent::NoteBackspace => {
                    self.controller.note_input.pop();
                }
                NotchEvent::NoteCommit => {
                    self.controller.commit_note();
                }
                NotchEvent::NoteCancel => {
                    self.controller.note_input.clear();
                    self.controller.note_input_active = false;
                }
            }
        }

        crate::hooks::NOTE_INPUT_ACTIVE.store(
            self.controller.note_input_active,
            std::sync::atomic::Ordering::Relaxed,
        );

        // Fullscreen auto-hide: a game/presentation owns the screen -> get out
        // of the way entirely (no mini capsule: even a 6px pill steals focus
        // hints and pixels from exclusive-fullscreen rendering). Reappear the
        // moment the desktop is back.
        if self.controller.fullscreen_active && !self.fs_hidden {
            crate::utils::boot_log("fullscreen detected -> hide notch");
            self.fs_hidden = true;
            self.controller.is_hovered = false;
            self.controller.note_input_active = false;
            self.controller.active_overlay = None;
            self.controller.transition_to(NotchState::Pet);
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        } else if !self.controller.fullscreen_active && self.fs_hidden {
            crate::utils::boot_log("fullscreen cleared -> show notch");
            self.fs_hidden = false;
            self.controller.is_hovered = false;
            self.controller.transition_to(NotchState::Pet);
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                );
                let _ = InvalidateRect(self.hwnd, None, false);
            }
        }
        if self.fs_hidden {
            // Skip cursor math, click-through toggling and rendering while hidden;
            // controller.update still runs so the 2 Hz fullscreen poll keeps ticking.
            self.controller.update(dt, false, None);
            self.set_timer_cadence(TICK_IDLE_MS);
            return Ok(());
        }

        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }

        let local_logical_x = (pt.x - self.win_x) as f32 / self.dpi_scale;
        let local_logical_y = (pt.y - self.win_y) as f32 / self.dpi_scale;
        self.last_cursor_logical_x = local_logical_x;
        self.last_cursor_logical_y = local_logical_y;

        let pill_rect = self.current_pill_rect();
        let pad = if self.controller.is_hovered { 10.0 } else { 6.0 };
        let cursor_in_pill = local_logical_x >= pill_rect.left - pad
            && local_logical_x <= pill_rect.right + pad
            && local_logical_y >= pill_rect.top
            && local_logical_y <= pill_rect.bottom + pad;
        self.cursor_in_pill = cursor_in_pill;

        // Dynamic click-through: bekerja mulus karena window memiliki WS_EX_LAYERED!
        unsafe {
            let style = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
            if cursor_in_pill {
                if (style & (WS_EX_TRANSPARENT.0 as isize)) != 0 {
                    let _ = SetWindowLongPtrW(
                        self.hwnd,
                        GWL_EXSTYLE,
                        style & !(WS_EX_TRANSPARENT.0 as isize),
                    );
                }
            } else if (style & (WS_EX_TRANSPARENT.0 as isize)) == 0 {
                let _ = SetWindowLongPtrW(
                    self.hwnd,
                    GWL_EXSTYLE,
                    style | (WS_EX_TRANSPARENT.0 as isize),
                );
            }
        }

        let pill_cx = (pill_rect.left + pill_rect.right) * 0.5;
        let pill_cy = (pill_rect.top + pill_rect.bottom) * 0.5;
        let cursor_offset = Some((local_logical_x - pill_cx, local_logical_y - pill_cy));

        // Dragging track bar secara real-time
        if self.controller.is_dragging_track_bar {
            unsafe {
                if (windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(0x01) as u16 & 0x8000) != 0 {
                    let pill_w = pill_rect.right - pill_rect.left;
                    let lx = local_logical_x - pill_rect.left;
                    let content_l = 26.0;
                    let content_w = pill_w - 52.0;
                    let cx = lx - content_l;
                    let right_limit = if self.controller.show_side_lyrics {
                        content_w * 0.57
                    } else {
                        content_w - 4.0
                    };
                    // Selaras draw_music_panel: track full-width player column.
                    let bar_l = 10.0;
                    let bar_r = (right_limit - 10.0).max(bar_l + 30.0);
                    let ratio = ((cx - bar_l) / (bar_r - bar_l)).clamp(0.0, 1.0);
                    self.controller.media_progress = ratio;
                    self.controller.media_elapsed_exact = ratio * self.controller.media_total_secs;
                } else {
                    self.controller.is_dragging_track_bar = false;
                    states::NotchController::seek_system_media(self.controller.media_elapsed_exact);
                }
            }
        }

        self.controller.update(dt, cursor_in_pill, cursor_offset);

        let animating = self.controller.needs_frames();
        let cadence = self.controller.frame_ms();

        // Re-assert topmost only when interaction just started or every 2 s;
        // per-frame SetWindowPos was pure overhead.
        let now = Instant::now();
        if animating
            || now.duration_since(self.last_topmost).as_millis() >= TOPMOST_REFRESH_MS as u128
        {
            self.last_topmost = now;
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                );
            }
        }

        if self.prof_enabled
            && self.prof_window_start.elapsed().as_millis() >= 2000
        {
            let secs = self.prof_window_start.elapsed().as_secs_f64();
            let fps = self.prof_frames as f64 / secs;
            let avg = if self.prof_frames > 0 {
                self.prof_ms / self.prof_frames as f64
            } else {
                0.0
            };
            let (dms, ems) = crate::notch::renderer::PROF_DRAW_MS.with(|c| {
                let mut b = c.borrow_mut();
                let v = (b.0, b.1);
                *b = (0.0, 0.0);
                v
            });
            let line = format!(
                "[prof] state={:?} hover={} visible_h={:.0} fps={:.1} avg_frame_ms={:.2}\n",
                self.controller.state,
                self.controller.is_hovered,
                self.controller.height.value,
                fps,
                avg
            );
            let line = format!(
                "[prof] draw_ms_per_frame={:.2} enddraw_ms_per_frame={:.2}\n",
                if self.prof_frames > 0 { dms / self.prof_frames as f64 } else { 0.0 },
                if self.prof_frames > 0 { ems / self.prof_frames as f64 } else { 0.0 }
            );
            if let Some(dir) = dirs::data_local_dir() {
                let dir = dir.join("NamicNotch");
                let _ = std::fs::create_dir_all(&dir);
                use std::io::Write as _;
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dir.join("prof.log"))
                {
                    let _ = f.write_all(line.as_bytes());
                }
            }
            self.prof_frames = 0;
            self.prof_ms = 0.0;
            self.prof_window_start = Instant::now();
        }

        self.set_timer_cadence(cadence);
        if animating {
            unsafe {
                let _ = InvalidateRect(self.hwnd, None, false);
            }
        }

        Ok(())
    }

    /// Arm the repaint timer for the requested cadence; the Win32 handle is
    /// touched only when the interval actually changes.
    fn set_timer_cadence(&mut self, ms: u32) {
        let ms = ms.clamp(TICK_ACTIVE_MS, TICK_IDLE_MS);
        if ms == self.tick_ms {
            return;
        }
        self.tick_ms = ms;
        unsafe {
            let _ = SetTimer(self.hwnd, TIMER_ID_ANIMATION, ms, None);
            let _ = InvalidateRect(self.hwnd, None, false);
        }
    }

    pub fn on_lbutton_down(&mut self, phys_x: f32, phys_y: f32) {
        // Clicks only reach us when we are the topmost window under the cursor;
        // re-assert immediately so the next click is never eaten by a rival bar.
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
        let x = phys_x / self.dpi_scale;
        let y = phys_y / self.dpi_scale;

        let pill_rect = self.current_pill_rect();
        let pill_w = pill_rect.right - pill_rect.left;
        let pill_h = pill_rect.bottom - pill_rect.top;
        let lx = x - pill_rect.left;
        let ly = y - pill_rect.top;

        if !self.controller.is_hovered
            && self.controller.active_overlay.is_some()
            && self.controller.handle_overlay_click(lx, pill_w)
        {
            unsafe {
                let _ = InvalidateRect(self.hwnd, None, false);
            }
            return;
        }

        if self.controller.chibi_liebe.handle_click(x, y) {
            unsafe {
                let _ = InvalidateRect(self.hwnd, None, false);
            }
            return;
        }

        if self.controller.height.value > 65.0 {
            // 1. Klik Tombol Bulat `<` (kiri) atau `>` (kanan) di tepi notch
            if (0.0..=pill_h).contains(&ly) {
                if (4.0..=28.0).contains(&lx) {
                    self.controller.prev_tab();
                    unsafe {
                        let _ = InvalidateRect(self.hwnd, None, false);
                    }
                    return;
                } else if lx >= pill_w - 28.0 && lx <= pill_w - 4.0 {
                    self.controller.next_tab();
                    unsafe {
                        let _ = InvalidateRect(self.hwnd, None, false);
                    }
                    return;
                }
            }

            // 2. Klik pager dots 6 section di bawah tengah.
            if ly >= pill_h - 18.0 && ly <= pill_h && lx >= pill_w * 0.5 - 34.0 && lx <= pill_w * 0.5 + 34.0 {
                let start_x = pill_w * 0.5 - 27.5;
                let slot = (((lx - start_x) / 11.0).round() as i32).clamp(0, 5) as usize;
                let tabs = NotchController::ordered_tabs();
                self.controller.transition_to(tabs[slot]);
                unsafe {
                    let _ = InvalidateRect(self.hwnd, None, false);
                }
                return;
            }

            // 3. Klik Konten di Dalam Section Aktif
            if self.controller.handle_panel_click(lx, ly, pill_w) {
                unsafe {
                    let _ = InvalidateRect(self.hwnd, None, false);
                }
                return;
            }
        }

        if matches!(self.controller.state, NotchState::Pet | NotchState::Idle) {
            self.controller.devil_eyes.trigger_wake_surge();
            let target = self.controller.last_expanded_tab;
            self.controller.transition_to(target);
            unsafe {
                let _ = InvalidateRect(self.hwnd, None, false);
            }
        }
    }
}

pub const HOTKEY_ID_OCR: i32 = 0xB001;
pub const HOTKEY_ID_CLIPS: i32 = 0xB002;

pub fn run_ui(
    hinstance: HINSTANCE,
    event_rx: mpsc::Receiver<NotchEvent>,
    settings: Arc<RwLock<Settings>>,
) -> Result<()> {
    // Self-post channel so the wndproc / OCR worker can queue UI events.
    let (self_tx, self_rx) = mpsc::channel::<NotchEvent>(64);
    let class_name = to_wide_string("NamicNotchWindow\0");
    let app_icon = crate::icon::get_app_icon(false);
    let app_icon_sm = crate::icon::get_app_icon(true);

    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(notch_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: app_icon,
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
        hbrBackground: HBRUSH::default(),
        lpszMenuName: PCWSTR::null(),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        hIconSm: app_icon_sm,
    };

    unsafe {
        RegisterClassExW(&wc);

        // WAJIB menyertakan WS_EX_LAYERED bersama WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_ACCEPTFILES | WS_EX_NOACTIVATE
        let ex_style = WS_EX_LAYERED
            | WS_EX_TOPMOST
            | WS_EX_TOOLWINDOW
            | WS_EX_ACCEPTFILES
            | WS_EX_NOACTIVATE;

        let hwnd = CreateWindowExW(
            ex_style,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(to_wide_string("Namic Notch\0").as_ptr()),
            WS_POPUP | WS_VISIBLE,
            0,
            0,
            NOTCH_WINDOW_WIDTH,
            NOTCH_WINDOW_HEIGHT,
            HWND::default(),
            HMENU::default(),
            hinstance,
            None,
        )?;

        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        DragAcceptFiles(hwnd, true);

        // Clipboard change notifications + global hotkeys (Ctrl+Alt+S / Ctrl+Alt+V).
        let _ = windows::Win32::System::DataExchange::AddClipboardFormatListener(hwnd);
        let mods = windows::Win32::UI::Input::KeyboardAndMouse::MOD_CONTROL
            | windows::Win32::UI::Input::KeyboardAndMouse::MOD_ALT
            | windows::Win32::UI::Input::KeyboardAndMouse::MOD_NOREPEAT;
        let _ = windows::Win32::UI::Input::KeyboardAndMouse::RegisterHotKey(
            hwnd, HOTKEY_ID_OCR, mods, 0x53, // S
        );
        let _ = windows::Win32::UI::Input::KeyboardAndMouse::RegisterHotKey(
            hwnd, HOTKEY_ID_CLIPS, mods, 0x56, // V
        );

        let app = Box::new(NotchApp::new(hwnd, settings.clone(), event_rx, self_tx.clone(), self_rx)?);
        let win_x = app.win_x;
        let win_y = app.win_y;
        let win_w = app.win_w;
        let win_h = app.win_h;

        let raw_ptr = Box::into_raw(app);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw_ptr as isize);

        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            win_x,
            win_y,
            win_w,
            win_h,
            SWP_SHOWWINDOW | SWP_NOACTIVATE,
        );

        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = UpdateWindow(hwnd);
        let nid = create_tray_icon(hwnd)?;
        // Without 1 ms timer resolution SetTimer(15) is coalesced to the
        // 15.6 ms system tick and frames stutter. Released on exit.
        let _ = windows::Win32::Media::timeBeginPeriod(1);
        let _ = SetTimer(hwnd, TIMER_ID_ANIMATION, TICK_ACTIVE_MS, None);
        let _ = InvalidateRect(hwnd, None, false);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = remove_tray_icon(&nid);
        let _ = Box::from_raw(raw_ptr);
    }

    Ok(())
}

extern "system" fn notch_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut NotchApp;
    if !ptr.is_null() {
        let app = unsafe { &mut *ptr };
        match msg {
            WM_ERASEBKGND => return LRESULT(1),
            WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
            WM_CLIPBOARDUPDATE => {
                let _ = app.self_tx.try_send(NotchEvent::ClipboardChanged);
                return LRESULT(0);
            }
            WM_HOTKEY => {
                let id = wparam.0 as i32;
                if id == HOTKEY_ID_OCR {
                    let _ = app.self_tx.try_send(NotchEvent::OcrRequested);
                } else if id == HOTKEY_ID_CLIPS {
                    let _ = app.self_tx.try_send(NotchEvent::ShowClips);
                }
                return LRESULT(0);
            }

            WM_TIMER => {
                if wparam.0 == TIMER_ID_ANIMATION {
                    let _ = app.on_tick();
                }
                return LRESULT(0);
            }
            WM_PAINT => {
                let pill_rect = app.current_pill_rect();
                unsafe {
                    let mut ps = PAINTSTRUCT::default();
                    let _ = BeginPaint(hwnd, &mut ps);
                    let t0 = Instant::now();
                    app.renderer.render_frame(&mut app.controller, pill_rect);
                    if app.prof_enabled {
                        app.prof_ms += t0.elapsed().as_secs_f64() * 1000.0;
                        app.prof_frames += 1;
                    }
                    let _ = EndPaint(hwnd, &ps);
                }
                return LRESULT(0);
            }
            WM_LBUTTONDOWN => {
                let x = (lparam.0 & 0xFFFF) as i16 as f32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                app.on_lbutton_down(x, y);
                return LRESULT(0);
            }
            WM_MOUSEMOVE => {
                let x = (lparam.0 & 0xFFFF) as i16 as f32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                let lx = x / app.dpi_scale;
                let ly = y / app.dpi_scale;
                let pill_w = app.controller.width.value;
                // Drag slider volume/brightness atau seek bar selama tombol kiri tertahan.
                let lbutton_down = unsafe {
                    (windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(0x01) as u16 & 0x8000) != 0
                };
                if lbutton_down && app.controller.drag_panel(lx, ly, pill_w) {
                    unsafe {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
                return LRESULT(0);
            }
            WM_LBUTTONUP => {
                if app.controller.is_dragging_track_bar {
                    app.controller.is_dragging_track_bar = false;
                    states::NotchController::seek_system_media(app.controller.media_elapsed_exact);
                    unsafe {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
                return LRESULT(0);
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) & 0xFFFF) as i16;
                let pill_rect = app.current_pill_rect();
                let pill_w = pill_rect.right - pill_rect.left;
                let lx = (((lparam.0 & 0xFFFF) as i16 - app.win_x as i16) as f32 / app.dpi_scale)
                    - pill_rect.left;
                let ly = ((((lparam.0 >> 16) & 0xFFFF) as i16 - app.win_y as i16) as f32
                    / app.dpi_scale)
                    - pill_rect.top;
                app.controller.on_mouse_wheel(delta, lx, ly, pill_w);
                unsafe {
                    let _ = InvalidateRect(hwnd, None, false);
                }
                return LRESULT(0);
            }
            WM_DROPFILES => {
                let hdrop = HDROP(wparam.0 as *mut core::ffi::c_void);
                unsafe {
                    let count = DragQueryFileW(hdrop, 0xFFFFFFFF, None);
                    for i in 0..count {
                        let len = DragQueryFileW(hdrop, i, None);
                        if len > 0 {
                            let mut buf = vec![0u16; (len + 1) as usize];
                            DragQueryFileW(hdrop, i, Some(&mut buf));
                            if let Some(pos) = buf.iter().position(|&c| c == 0) {
                                buf.truncate(pos);
                            }
                            let full_path = String::from_utf16_lossy(&buf);
                            app.controller.add_dropped_file(full_path);
                        }
                    }
                    DragFinish(hdrop);
                    let _ = InvalidateRect(hwnd, None, false);
                }
                return LRESULT(0);
            }
            WM_TRAYICON => {
                let event = lparam.0 as u32;
                if event == WM_RBUTTONUP {
                    if let Ok(cmd) = show_tray_menu(hwnd, &app.settings) {
                        if handle_tray_command(cmd, hwnd, &app.settings).unwrap_or(false) {
                            unsafe {
                                let _ = DestroyWindow(hwnd);
                            }
                        }
                    }
                } else if event == WM_LBUTTONUP {
                    if app.controller.is_hovered || app.controller.state != NotchState::Pet {
                        app.controller.is_hovered = false;
                        app.controller.transition_to(NotchState::Pet);
                    } else {
                        app.controller.is_hovered = true;
                        let target = app.controller.last_expanded_tab;
                        app.controller.transition_to(target);
                    }
                    unsafe {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
                return LRESULT(0);
            }
            WM_DESTROY => {
                unsafe {
                    let _ = windows::Win32::Media::timeEndPeriod(1);
                    let _ = windows::Win32::System::DataExchange::RemoveClipboardFormatListener(hwnd);
                    let _ = windows::Win32::UI::Input::KeyboardAndMouse::UnregisterHotKey(hwnd, HOTKEY_ID_OCR);
                    let _ = windows::Win32::UI::Input::KeyboardAndMouse::UnregisterHotKey(hwnd, HOTKEY_ID_CLIPS);
                    PostQuitMessage(0);
                }
                return LRESULT(0);
            }
            _ => {}
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn to_wide_string(s: &str) -> Vec<u16> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    OsStr::new(s).encode_wide().collect()
}