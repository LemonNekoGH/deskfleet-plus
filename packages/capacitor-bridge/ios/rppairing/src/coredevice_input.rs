//! CoreDevice HID touch, keyboard, hardware button, and pasteboard command translation.

use std::ffi::{c_char, c_void, CString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use idevice::core_device::hid::{
    ButtonState, IndigoHidClient, TOUCHSCREEN_STATE_CONTACT, TOUCHSCREEN_STATE_RELEASE,
};
use idevice::core_device::{PasteboardServiceClient, GENERAL_PASTEBOARD};
use idevice::rsd::RsdHandshake;
use idevice::tcp::handle::AdapterHandle;
use idevice::{ReadWrite, RsdService};
use serde::Deserialize;
use tokio::sync::mpsc;

use crate::coredevice_mouse::{mouse_button_mask, wheel_delta_to_hid_step, UniversalHidTransport};

pub(crate) const MAX_CLIPBOARD_BYTES: usize = 32 * 1024;
const HID_AUTH_SETTLE_DELAY: Duration = Duration::from_millis(300);
const HID_CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const HID_RECONNECT_COOLDOWN: Duration = Duration::from_secs(2);
const HID_ERROR_LOG_INTERVAL: Duration = Duration::from_secs(2);
const MIN_TOUCH_HOLD: Duration = Duration::from_millis(20);
const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(750);

pub type ClipboardCallback = extern "C" fn(ctx: *mut c_void, utf8_text: *const c_char);

#[derive(Clone, Copy)]
pub(crate) struct SendCtx(pub(crate) *mut c_void);
unsafe impl Send for SendCtx {}
unsafe impl Sync for SendCtx {}

// Named Apple hardware buttons (HID Consumer page 0x0C).
const HID_PAGE_CONSUMER: u64 = 0x0C;
const HID_USAGE_HOME: u64 = 0x40;
const HID_USAGE_POWER: u64 = 0x30;

#[derive(Debug, Deserialize)]
#[serde(tag = "t", rename_all = "camelCase")]
pub(crate) enum InputCommand {
    Move {
        x: f64,
        y: f64,
    },
    Btn {
        b: u8,
        p: bool,
    },
    Wheel {
        dx: f64,
        dy: f64,
    },
    Key {
        c: String,
        p: bool,
        #[serde(default)]
        r: bool,
    },
    Clip {
        s: String,
    },
    Release,
}

/// Maps normalized [0.0, 1.0] coordinates to UniversalHID touchscreen [0, 65535].
pub(crate) fn normalized_to_hid_coord(v: f64) -> u16 {
    if !v.is_finite() {
        return 0;
    }
    (v.clamp(0.0, 1.0) * 65535.0).round() as u16
}

/// Maps physical DOM `KeyboardEvent.code` names to USB HID Keyboard/Keypad (page 0x07) usage IDs.
pub(crate) fn dom_code_to_hid_usage(code: &str) -> Option<u64> {
    if let [b @ b'A'..=b'Z'] = code.strip_prefix("Key").map_or(&[][..], str::as_bytes) {
        return Some(0x04 + u64::from(b - b'A'));
    }
    if let [b @ b'1'..=b'9'] = code.strip_prefix("Digit").map_or(&[][..], str::as_bytes) {
        return Some(0x1E + u64::from(b - b'1'));
    }
    if code == "Digit0" {
        return Some(0x27);
    }
    if let Some(n) = code
        .strip_prefix('F')
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| (1..=12).contains(n))
    {
        return Some(0x3A + (n - 1));
    }
    Some(match code {
        "Enter" => 0x28,
        "NumpadEnter" => 0x58,
        "Escape" => 0x29,
        "Backspace" => 0x2A,
        "Tab" => 0x2B,
        "Space" => 0x2C,
        "Minus" => 0x2D,
        "Equal" => 0x2E,
        "BracketLeft" => 0x2F,
        "BracketRight" => 0x30,
        "Backslash" => 0x31,
        "Semicolon" => 0x33,
        "Quote" => 0x34,
        "Backquote" => 0x35,
        "Comma" => 0x36,
        "Period" => 0x37,
        "Slash" => 0x38,
        "CapsLock" => 0x39,
        "Insert" => 0x49,
        "Home" => 0x4A,
        "PageUp" => 0x4B,
        "Delete" => 0x4C,
        "End" => 0x4D,
        "PageDown" => 0x4E,
        "ArrowRight" => 0x4F,
        "ArrowLeft" => 0x50,
        "ArrowDown" => 0x51,
        "ArrowUp" => 0x52,
        "NumpadDivide" => 0x54,
        "NumpadMultiply" => 0x55,
        "NumpadSubtract" => 0x56,
        "NumpadAdd" => 0x57,
        "Numpad1" => 0x59,
        "Numpad2" => 0x5A,
        "Numpad3" => 0x5B,
        "Numpad4" => 0x5C,
        "Numpad5" => 0x5D,
        "Numpad6" => 0x5E,
        "Numpad7" => 0x5F,
        "Numpad8" => 0x60,
        "Numpad9" => 0x61,
        "Numpad0" => 0x62,
        "NumpadDecimal" => 0x63,
        "IntlBackslash" => 0x64,
        "ControlLeft" => 0xE0,
        "ShiftLeft" => 0xE1,
        "AltLeft" => 0xE2,
        "MetaLeft" => 0xE3,
        "ControlRight" => 0xE4,
        "ShiftRight" => 0xE5,
        "AltRight" => 0xE6,
        "MetaRight" => 0xE7,
        _ => return None,
    })
}

pub(crate) trait HidSink {
    fn has_virtual_mouse(&self) -> bool;
    async fn send_mouse_pointer(&mut self, buttons: u8, x: f64, y: f64) -> Result<(), String>;
    async fn send_mouse_scroll(&mut self, dx: f64, dy: f64) -> Result<(), String>;
    async fn send_touchscreen(&mut self, state: u8, x: u16, y: u16) -> Result<(), String>;
    async fn drag(
        &mut self,
        x1: u16,
        y1: u16,
        x2: u16,
        y2: u16,
        steps: u32,
        delay_ms: u64,
    ) -> Result<(), String>;
    async fn send_button(
        &mut self,
        usage_page: u64,
        usage_code: u64,
        state: ButtonState,
    ) -> Result<(), String>;
    async fn send_keyboard(&mut self, usage: u64, state: ButtonState) -> Result<(), String>;
    async fn set_clipboard(&mut self, text: &str) -> Result<(), String>;
}

struct CoreDeviceHidClients {
    adapter: AdapterHandle,
    handshake: RsdHandshake,
    touch: Option<UniversalHidTransport>,
    indigo: Option<IndigoHidClient<Box<dyn ReadWrite + 'static>>>,
    pasteboard: Option<PasteboardServiceClient<Box<dyn ReadWrite + 'static>>>,
    touch_retry_after: Option<Instant>,
    indigo_retry_after: Option<Instant>,
    pasteboard_retry_after: Option<Instant>,
    last_error_log_at: Option<Instant>,
}

impl CoreDeviceHidClients {
    async fn connect_initial(mut adapter: AdapterHandle, mut handshake: RsdHandshake) -> Self {
        let touch = match tokio::time::timeout(
            HID_CONNECT_TIMEOUT,
            UniversalHidTransport::connect_and_init(&mut adapter, &mut handshake),
        )
        .await
        {
            Ok(Ok(client)) => Some(client),
            Ok(Err(err)) => {
                eprintln!("[CoreDevice] universalhidservice connect failed: {err}");
                None
            }
            Err(_) => {
                eprintln!("[CoreDevice] universalhidservice connect timed out");
                None
            }
        };

        // Keep IndigoHidClient lazy so dtuhidd does not spin up a duplicate pool of
        // virtual touchscreen/gesture/keyboard services until keyboard or hardware
        // buttons are actually used.
        let pasteboard = match tokio::time::timeout(
            HID_CONNECT_TIMEOUT,
            PasteboardServiceClient::<Box<dyn ReadWrite + 'static>>::connect_rsd(
                &mut adapter,
                &mut handshake,
            ),
        )
        .await
        {
            Ok(Ok(client)) => Some(client),
            Ok(Err(err)) => {
                eprintln!("[CoreDevice] pasteboardservice connect failed: {err}");
                None
            }
            Err(_) => {
                eprintln!("[CoreDevice] pasteboardservice connect timed out");
                None
            }
        };

        eprintln!(
            "[CoreDevice] input services ready: touch={} virtual_mouse={} virtual_keyboard={} indigo=lazy pasteboard={}",
            touch.is_some(),
            touch.as_ref().is_some_and(UniversalHidTransport::has_virtual_mouse),
            touch.as_ref().is_some_and(UniversalHidTransport::has_virtual_keyboard),
            pasteboard.is_some()
        );

        let now = Instant::now();
        Self {
            adapter,
            handshake,
            touch_retry_after: touch.is_none().then_some(now + HID_RECONNECT_COOLDOWN),
            indigo_retry_after: None,
            pasteboard_retry_after: pasteboard.is_none().then_some(now + HID_RECONNECT_COOLDOWN),
            touch,
            indigo: None,
            pasteboard,
            last_error_log_at: None,
        }
    }

    fn log_error_rate_limited(&mut self, op: &str, err: &str) {
        let now = Instant::now();
        let should_log = self
            .last_error_log_at
            .is_none_or(|prev| now.duration_since(prev) >= HID_ERROR_LOG_INTERVAL);
        if should_log {
            self.last_error_log_at = Some(now);
            eprintln!("[CoreDevice] {op} failed: {err}");
        }
    }

    async fn ensure_touch(&mut self) -> Result<&mut UniversalHidTransport, String> {
        if self.touch.is_none() {
            let now = Instant::now();
            if self.touch_retry_after.is_some_and(|until| now < until) {
                return Err("universalhidservice unavailable (reconnect backoff)".to_string());
            }
            match tokio::time::timeout(
                HID_CONNECT_TIMEOUT,
                UniversalHidTransport::connect_and_init(&mut self.adapter, &mut self.handshake),
            )
            .await
            {
                Ok(Ok(client)) => {
                    eprintln!("[CoreDevice] universalhidservice reconnected");
                    self.touch = Some(client);
                    self.touch_retry_after = None;
                }
                Ok(Err(err)) => {
                    let msg = format!("universalhidservice reconnect failed: {err}");
                    self.touch_retry_after = Some(Instant::now() + HID_RECONNECT_COOLDOWN);
                    self.log_error_rate_limited("universalhidservice reconnect", &msg);
                    return Err(msg);
                }
                Err(_) => {
                    let msg = "universalhidservice reconnect timed out".to_string();
                    self.touch_retry_after = Some(Instant::now() + HID_RECONNECT_COOLDOWN);
                    self.log_error_rate_limited("universalhidservice reconnect", &msg);
                    return Err(msg);
                }
            }
        }
        self.touch
            .as_mut()
            .ok_or_else(|| "universalhidservice unavailable".to_string())
    }

    async fn ensure_indigo(
        &mut self,
    ) -> Result<&mut IndigoHidClient<Box<dyn ReadWrite + 'static>>, String> {
        if self.indigo.is_none() {
            let now = Instant::now();
            if self.indigo_retry_after.is_some_and(|until| now < until) {
                return Err("indigo HID unavailable (reconnect backoff)".to_string());
            }
            match tokio::time::timeout(
                HID_CONNECT_TIMEOUT,
                IndigoHidClient::<Box<dyn ReadWrite + 'static>>::connect_rsd(
                    &mut self.adapter,
                    &mut self.handshake,
                ),
            )
            .await
            {
                Ok(Ok(client)) => {
                    eprintln!("[CoreDevice] indigo HID service connected on demand");
                    self.indigo = Some(client);
                    self.indigo_retry_after = None;
                }
                Ok(Err(err)) => {
                    let msg = format!("indigo HID connect failed: {err}");
                    self.indigo_retry_after = Some(Instant::now() + HID_RECONNECT_COOLDOWN);
                    self.log_error_rate_limited("indigo HID connect", &msg);
                    return Err(msg);
                }
                Err(_) => {
                    let msg = "indigo HID connect timed out".to_string();
                    self.indigo_retry_after = Some(Instant::now() + HID_RECONNECT_COOLDOWN);
                    self.log_error_rate_limited("indigo HID connect", &msg);
                    return Err(msg);
                }
            }
        }
        self.indigo
            .as_mut()
            .ok_or_else(|| "indigo HID unavailable".to_string())
    }

    async fn ensure_pasteboard(
        &mut self,
    ) -> Result<&mut PasteboardServiceClient<Box<dyn ReadWrite + 'static>>, String> {
        if self.pasteboard.is_none() {
            let now = Instant::now();
            if self.pasteboard_retry_after.is_some_and(|until| now < until) {
                return Err("pasteboardservice unavailable (reconnect backoff)".to_string());
            }
            match tokio::time::timeout(
                HID_CONNECT_TIMEOUT,
                PasteboardServiceClient::<Box<dyn ReadWrite + 'static>>::connect_rsd(
                    &mut self.adapter,
                    &mut self.handshake,
                ),
            )
            .await
            {
                Ok(Ok(client)) => {
                    self.pasteboard = Some(client);
                    self.pasteboard_retry_after = None;
                }
                Ok(Err(err)) => {
                    let msg = format!("pasteboardservice reconnect failed: {err}");
                    self.pasteboard_retry_after = Some(Instant::now() + HID_RECONNECT_COOLDOWN);
                    self.log_error_rate_limited("pasteboardservice reconnect", &msg);
                    return Err(msg);
                }
                Err(_) => {
                    let msg = "pasteboardservice reconnect timed out".to_string();
                    self.pasteboard_retry_after = Some(Instant::now() + HID_RECONNECT_COOLDOWN);
                    self.log_error_rate_limited("pasteboardservice reconnect", &msg);
                    return Err(msg);
                }
            }
        }
        self.pasteboard
            .as_mut()
            .ok_or_else(|| "pasteboardservice unavailable".to_string())
    }

    fn has_pasteboard(&self) -> bool {
        self.pasteboard.is_some()
    }

    async fn cleanup(&mut self) {
        if let Some(hid) = self.touch.as_mut() {
            hid.remove_virtual_devices().await;
        }
    }
}

impl HidSink for CoreDeviceHidClients {
    fn has_virtual_mouse(&self) -> bool {
        self.touch
            .as_ref()
            .is_some_and(UniversalHidTransport::has_virtual_mouse)
    }

    async fn send_mouse_pointer(&mut self, buttons: u8, x: f64, y: f64) -> Result<(), String> {
        let hid = self.ensure_touch().await?;
        if let Err(err) = hid.send_mouse_pointer(buttons, x, y).await {
            self.touch = None;
            self.touch_retry_after = Some(Instant::now() + HID_RECONNECT_COOLDOWN);
            self.log_error_rate_limited("send_mouse_pointer", &err);
            return Err(err);
        }
        Ok(())
    }

    async fn send_mouse_scroll(&mut self, dx: f64, dy: f64) -> Result<(), String> {
        let hid = self.ensure_touch().await?;
        if let Err(err) = hid.send_mouse_scroll(dx, dy).await {
            self.touch = None;
            self.touch_retry_after = Some(Instant::now() + HID_RECONNECT_COOLDOWN);
            self.log_error_rate_limited("send_mouse_scroll", &err);
            return Err(err);
        }
        Ok(())
    }

    async fn send_touchscreen(&mut self, state: u8, x: u16, y: u16) -> Result<(), String> {
        let hid = self.ensure_touch().await?;
        if let Err(err) = hid.send_touchscreen(state, x, y).await {
            let msg = err.to_string();
            self.touch = None;
            self.touch_retry_after = Some(Instant::now() + HID_RECONNECT_COOLDOWN);
            self.log_error_rate_limited("send_touchscreen", &msg);
            return Err(msg);
        }
        Ok(())
    }

    async fn drag(
        &mut self,
        x1: u16,
        y1: u16,
        x2: u16,
        y2: u16,
        steps: u32,
        delay_ms: u64,
    ) -> Result<(), String> {
        let hid = self.ensure_touch().await?;
        if let Err(err) = hid.drag(x1, y1, x2, y2, steps, delay_ms).await {
            let msg = err.to_string();
            self.touch = None;
            self.touch_retry_after = Some(Instant::now() + HID_RECONNECT_COOLDOWN);
            self.log_error_rate_limited("drag", &msg);
            return Err(msg);
        }
        Ok(())
    }

    async fn send_button(
        &mut self,
        usage_page: u64,
        usage_code: u64,
        state: ButtonState,
    ) -> Result<(), String> {
        let ind = self.ensure_indigo().await?;
        if let Err(err) = ind.send_button(usage_page, usage_code, state).await {
            let msg = err.to_string();
            self.indigo = None;
            self.indigo_retry_after = Some(Instant::now() + HID_RECONNECT_COOLDOWN);
            self.log_error_rate_limited("send_button", &msg);
            return Err(msg);
        }
        Ok(())
    }

    async fn send_keyboard(&mut self, usage: u64, state: ButtonState) -> Result<(), String> {
        if self
            .touch
            .as_ref()
            .is_some_and(UniversalHidTransport::has_virtual_keyboard)
        {
            let hid = self.ensure_touch().await?;
            if let Err(err) = hid.send_virtual_keyboard(usage, state).await {
                self.touch = None;
                self.touch_retry_after = Some(Instant::now() + HID_RECONNECT_COOLDOWN);
                self.log_error_rate_limited("send_virtual_keyboard", &err);
                return Err(err);
            }
            return Ok(());
        }
        let ind = self.ensure_indigo().await?;
        if let Err(err) = ind.send_keyboard(usage, state).await {
            let msg = err.to_string();
            self.indigo = None;
            self.indigo_retry_after = Some(Instant::now() + HID_RECONNECT_COOLDOWN);
            self.log_error_rate_limited("send_keyboard", &msg);
            return Err(msg);
        }
        Ok(())
    }

    async fn set_clipboard(&mut self, text: &str) -> Result<(), String> {
        let pb = self.ensure_pasteboard().await?;
        if let Err(err) = pb.set_text(text, GENERAL_PASTEBOARD).await {
            let msg = err.to_string();
            self.pasteboard = None;
            self.pasteboard_retry_after = Some(Instant::now() + HID_RECONNECT_COOLDOWN);
            self.log_error_rate_limited("set_clipboard", &msg);
            return Err(msg);
        }
        Ok(())
    }
}

pub(crate) struct InputState {
    x: f64,
    y: f64,
    mouse_buttons: u8,
    touch_down: bool,
    touch_down_at: Option<Instant>,
    min_touch_hold: Duration,
    held_keys: Vec<u64>,
    pub(crate) last_clipboard: Option<String>,
    pub(crate) last_change_count: Option<i64>,
}

impl InputState {
    pub(crate) fn new() -> Self {
        Self::with_min_touch_hold(MIN_TOUCH_HOLD)
    }

    pub(crate) fn with_min_touch_hold(min_touch_hold: Duration) -> Self {
        Self {
            x: 0.5,
            y: 0.5,
            mouse_buttons: 0,
            touch_down: false,
            touch_down_at: None,
            min_touch_hold,
            held_keys: Vec::new(),
            last_clipboard: None,
            last_change_count: None,
        }
    }

    pub(crate) async fn handle(&mut self, cmd: InputCommand, sink: &mut impl HidSink) {
        match cmd {
            InputCommand::Move { x, y } => {
                if x.is_finite() {
                    self.x = x.clamp(0.0, 1.0);
                }
                if y.is_finite() {
                    self.y = y.clamp(0.0, 1.0);
                }
                if sink.has_virtual_mouse() {
                    if sink
                        .send_mouse_pointer(self.mouse_buttons, self.x, self.y)
                        .await
                        .is_err()
                    {
                        self.mouse_buttons = 0;
                    }
                    return;
                }
                if self.touch_down {
                    let ux = normalized_to_hid_coord(self.x);
                    let uy = normalized_to_hid_coord(self.y);
                    if sink
                        .send_touchscreen(TOUCHSCREEN_STATE_CONTACT, ux, uy)
                        .await
                        .is_err()
                    {
                        self.touch_down = false;
                        self.touch_down_at = None;
                    }
                }
            }
            InputCommand::Btn { b, p } => {
                if sink.has_virtual_mouse() {
                    let Some(mask) = mouse_button_mask(b) else {
                        return;
                    };
                    let next_buttons = if p {
                        self.mouse_buttons | mask
                    } else {
                        self.mouse_buttons & !mask
                    };
                    if next_buttons == self.mouse_buttons {
                        return;
                    }
                    if sink
                        .send_mouse_pointer(next_buttons, self.x, self.y)
                        .await
                        .is_ok()
                    {
                        self.mouse_buttons = next_buttons;
                    } else {
                        self.mouse_buttons = 0;
                    }
                    return;
                }
                match b {
                    0 => {
                        if p == self.touch_down {
                            return;
                        }
                        let ux = normalized_to_hid_coord(self.x);
                        let uy = normalized_to_hid_coord(self.y);
                        if p {
                            if sink
                                .send_touchscreen(TOUCHSCREEN_STATE_CONTACT, ux, uy)
                                .await
                                .is_ok()
                            {
                                self.touch_down = true;
                                self.touch_down_at = Some(Instant::now());
                            }
                        } else {
                            if let Some(down_at) = self.touch_down_at.take() {
                                if let Some(remaining) =
                                    self.min_touch_hold.checked_sub(down_at.elapsed())
                                {
                                    if !remaining.is_zero() {
                                        tokio::time::sleep(remaining).await;
                                    }
                                }
                            }
                            self.touch_down = false;
                            let _ = sink
                                .send_touchscreen(TOUCHSCREEN_STATE_RELEASE, ux, uy)
                                .await;
                        }
                    }
                    1 => {
                        // Middle click -> Hardware Home button
                        let state = if p {
                            ButtonState::Down
                        } else {
                            ButtonState::Up
                        };
                        let _ = sink
                            .send_button(HID_PAGE_CONSUMER, HID_USAGE_HOME, state)
                            .await;
                    }
                    2 | 3 => {
                        // Right click / Back button -> iOS left-edge swipe back gesture
                        if p && !self.touch_down {
                            let y = normalized_to_hid_coord(self.y.clamp(0.15, 0.85));
                            let _ = sink
                                .drag(
                                    normalized_to_hid_coord(0.02),
                                    y,
                                    normalized_to_hid_coord(0.45),
                                    y,
                                    8,
                                    12,
                                )
                                .await;
                        }
                    }
                    4 => {
                        // Forward button -> Power / Lock button
                        let state = if p {
                            ButtonState::Down
                        } else {
                            ButtonState::Up
                        };
                        let _ = sink
                            .send_button(HID_PAGE_CONSUMER, HID_USAGE_POWER, state)
                            .await;
                    }
                    _ => {}
                }
            }
            InputCommand::Wheel { dx, dy } => {
                if sink.has_virtual_mouse() {
                    if wheel_delta_to_hid_step(dy, true) == 0
                        && wheel_delta_to_hid_step(dx, false) == 0
                    {
                        return;
                    }
                    let _ = sink.send_mouse_scroll(dx, dy).await;
                    return;
                }
                if self.touch_down {
                    return;
                }
                let dx = if dx.is_finite() { dx } else { 0.0 };
                let dy = if dy.is_finite() { dy } else { 0.0 };
                let delta_x = (-dx / 1200.0).clamp(-0.35, 0.35);
                let delta_y = (-dy / 1200.0).clamp(-0.35, 0.35);
                if delta_x.abs() < 0.005 && delta_y.abs() < 0.005 {
                    return;
                }
                let start_x = self.x.clamp(0.1, 0.9);
                let start_y = self.y.clamp(0.1, 0.9);
                let end_x = (start_x + delta_x).clamp(0.02, 0.98);
                let end_y = (start_y + delta_y).clamp(0.02, 0.98);
                let _ = sink
                    .drag(
                        normalized_to_hid_coord(start_x),
                        normalized_to_hid_coord(start_y),
                        normalized_to_hid_coord(end_x),
                        normalized_to_hid_coord(end_y),
                        6,
                        10,
                    )
                    .await;
            }
            InputCommand::Key { c, p, r } => {
                let Some(usage) = dom_code_to_hid_usage(&c) else {
                    return;
                };
                if p {
                    if r && self.held_keys.contains(&usage) {
                        return;
                    }
                    if sink.send_keyboard(usage, ButtonState::Down).await.is_ok()
                        && !self.held_keys.contains(&usage)
                    {
                        self.held_keys.push(usage);
                    }
                } else {
                    self.held_keys.retain(|k| *k != usage);
                    let _ = sink.send_keyboard(usage, ButtonState::Up).await;
                }
            }
            InputCommand::Clip { s } => {
                if !s.is_empty() && s.len() <= MAX_CLIPBOARD_BYTES {
                    self.last_clipboard = Some(s.clone());
                    let _ = sink.set_clipboard(&s).await;
                }
            }
            InputCommand::Release => {
                self.release_all(sink).await;
            }
        }
    }

    pub(crate) async fn release_all(&mut self, sink: &mut impl HidSink) {
        if self.mouse_buttons != 0 {
            self.mouse_buttons = 0;
            if sink.has_virtual_mouse() {
                let _ = sink.send_mouse_pointer(0, self.x, self.y).await;
            }
        }
        if self.touch_down {
            self.touch_down = false;
            self.touch_down_at = None;
            let ux = normalized_to_hid_coord(self.x);
            let uy = normalized_to_hid_coord(self.y);
            let _ = sink
                .send_touchscreen(TOUCHSCREEN_STATE_RELEASE, ux, uy)
                .await;
        }
        for usage in std::mem::take(&mut self.held_keys) {
            let _ = sink.send_keyboard(usage, ButtonState::Up).await;
        }
    }
}

/// Coalesces consecutive queued `Move` or `Wheel` commands without reordering any
/// other input event, keeping fast drags responsive and preventing wheel bursts
/// from blocking subsequent clicks.
fn coalesce_queued_command(
    first: InputCommand,
    input_rx: &mut mpsc::UnboundedReceiver<InputCommand>,
    pending: &mut Option<InputCommand>,
) -> InputCommand {
    match first {
        InputCommand::Move { mut x, mut y } => {
            while let Ok(next) = input_rx.try_recv() {
                match next {
                    InputCommand::Move { x: nx, y: ny } => {
                        if nx.is_finite() {
                            x = nx;
                        }
                        if ny.is_finite() {
                            y = ny;
                        }
                    }
                    other => {
                        *pending = Some(other);
                        break;
                    }
                }
            }
            InputCommand::Move { x, y }
        }
        InputCommand::Wheel { dx, dy } => {
            let mut total_dx = if dx.is_finite() { dx } else { 0.0 };
            let mut total_dy = if dy.is_finite() { dy } else { 0.0 };
            while let Ok(next) = input_rx.try_recv() {
                match next {
                    InputCommand::Wheel { dx: ndx, dy: ndy } => {
                        if ndx.is_finite() {
                            total_dx += ndx;
                        }
                        if ndy.is_finite() {
                            total_dy += ndy;
                        }
                    }
                    other => {
                        *pending = Some(other);
                        break;
                    }
                }
            }
            InputCommand::Wheel {
                dx: total_dx,
                dy: total_dy,
            }
        }
        other => other,
    }
}

pub(crate) async fn run_input_and_clipboard_task(
    adapter: AdapterHandle,
    handshake: RsdHandshake,
    mut input_rx: mpsc::UnboundedReceiver<InputCommand>,
    stopped: Arc<AtomicBool>,
    on_clipboard: Option<ClipboardCallback>,
    ctx: SendCtx,
) {
    tokio::time::sleep(HID_AUTH_SETTLE_DELAY).await;
    if stopped.load(Ordering::Acquire) {
        return;
    }

    let mut clients = CoreDeviceHidClients::connect_initial(adapter, handshake).await;
    let mut input_state = InputState::new();
    if let Some(pb) = clients.pasteboard.as_mut() {
        if let Ok(Ok(snap)) =
            tokio::time::timeout(Duration::from_millis(500), pb.get(GENERAL_PASTEBOARD)).await
        {
            input_state.last_change_count = snap.change_count;
            input_state.last_clipboard = snap.text();
        }
    }

    let mut clipboard_interval = tokio::time::interval(CLIPBOARD_POLL_INTERVAL);
    clipboard_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut pending_cmd: Option<InputCommand> = None;

    loop {
        if stopped.load(Ordering::Acquire) {
            break;
        }
        if let Some(cmd) = pending_cmd.take() {
            let coalesced = coalesce_queued_command(cmd, &mut input_rx, &mut pending_cmd);
            input_state.handle(coalesced, &mut clients).await;
            continue;
        }
        tokio::select! {
            biased;
            cmd = input_rx.recv() => {
                match cmd {
                    Some(cmd) => {
                        let coalesced = coalesce_queued_command(cmd, &mut input_rx, &mut pending_cmd);
                        input_state.handle(coalesced, &mut clients).await;
                    }
                    None => break,
                }
            }
            _ = clipboard_interval.tick(), if on_clipboard.is_some() && clients.has_pasteboard() => {
                if let Some(pb) = clients.pasteboard.as_mut() {
                    if let Ok(Ok(snap)) = tokio::time::timeout(
                        Duration::from_millis(500),
                        pb.get(GENERAL_PASTEBOARD),
                    ).await {
                        let changed = match (input_state.last_change_count, snap.change_count) {
                            (Some(prev), Some(curr)) => curr != prev,
                            (None, Some(_)) => true,
                            _ => false,
                        };
                        if changed {
                            input_state.last_change_count = snap.change_count;
                            if let Some(text) = snap.text() {
                                if !text.is_empty()
                                    && text.len() <= MAX_CLIPBOARD_BYTES
                                    && input_state.last_clipboard.as_deref() != Some(text.as_str())
                                {
                                    input_state.last_clipboard = Some(text.clone());
                                    if let (Some(cb), Ok(cs)) =
                                        (on_clipboard, CString::new(text.replace('\0', "")))
                                    {
                                        cb(ctx.0, cs.as_ptr());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let _ = tokio::time::timeout(Duration::from_millis(750), async {
        input_state.release_all(&mut clients).await;
        clients.cleanup().await;
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    enum RecordedEvent {
        MousePointer(u8, i32, i32),
        MouseScroll(i8, i8),
        Touch(u8, u16, u16),
        Drag(u16, u16, u16, u16, u32, u64),
        Button(u64, u64, ButtonState),
        Key(u64, ButtonState),
        Clip(String),
    }

    #[derive(Default)]
    struct MockHidSink {
        events: Vec<RecordedEvent>,
        virtual_mouse: bool,
        fail_next_touch: bool,
    }

    impl HidSink for MockHidSink {
        fn has_virtual_mouse(&self) -> bool {
            self.virtual_mouse
        }

        async fn send_mouse_pointer(&mut self, buttons: u8, x: f64, y: f64) -> Result<(), String> {
            self.events.push(RecordedEvent::MousePointer(
                buttons,
                crate::coredevice_mouse::normalized_to_q16_16(x),
                crate::coredevice_mouse::normalized_to_q16_16(y),
            ));
            Ok(())
        }

        async fn send_mouse_scroll(&mut self, dx: f64, dy: f64) -> Result<(), String> {
            self.events.push(RecordedEvent::MouseScroll(
                wheel_delta_to_hid_step(dx, false),
                wheel_delta_to_hid_step(dy, true),
            ));
            Ok(())
        }
        async fn send_touchscreen(&mut self, state: u8, x: u16, y: u16) -> Result<(), String> {
            if self.fail_next_touch {
                self.fail_next_touch = false;
                return Err("transport closed".to_string());
            }
            self.events.push(RecordedEvent::Touch(state, x, y));
            Ok(())
        }

        async fn drag(
            &mut self,
            x1: u16,
            y1: u16,
            x2: u16,
            y2: u16,
            steps: u32,
            delay_ms: u64,
        ) -> Result<(), String> {
            self.events
                .push(RecordedEvent::Drag(x1, y1, x2, y2, steps, delay_ms));
            Ok(())
        }

        async fn send_button(
            &mut self,
            usage_page: u64,
            usage_code: u64,
            state: ButtonState,
        ) -> Result<(), String> {
            self.events
                .push(RecordedEvent::Button(usage_page, usage_code, state));
            Ok(())
        }

        async fn send_keyboard(&mut self, usage: u64, state: ButtonState) -> Result<(), String> {
            self.events.push(RecordedEvent::Key(usage, state));
            Ok(())
        }

        async fn set_clipboard(&mut self, text: &str) -> Result<(), String> {
            self.events.push(RecordedEvent::Clip(text.to_string()));
            Ok(())
        }
    }

    #[test]
    fn maps_dom_codes_to_usb_hid_usages() {
        assert_eq!(dom_code_to_hid_usage("KeyA"), Some(0x04));
        assert_eq!(dom_code_to_hid_usage("KeyZ"), Some(0x1D));
        assert_eq!(dom_code_to_hid_usage("Digit1"), Some(0x1E));
        assert_eq!(dom_code_to_hid_usage("Digit0"), Some(0x27));
        assert_eq!(dom_code_to_hid_usage("Enter"), Some(0x28));
        assert_eq!(dom_code_to_hid_usage("Backspace"), Some(0x2A));
        assert_eq!(dom_code_to_hid_usage("ShiftLeft"), Some(0xE1));
        assert_eq!(dom_code_to_hid_usage("MetaRight"), Some(0xE7));
        assert_eq!(dom_code_to_hid_usage("F12"), Some(0x45));
        assert_eq!(dom_code_to_hid_usage("UnknownKey"), None);
    }

    #[test]
    fn converts_normalized_coordinates_safely() {
        assert_eq!(normalized_to_hid_coord(0.0), 0);
        assert_eq!(normalized_to_hid_coord(0.5), 32768);
        assert_eq!(normalized_to_hid_coord(1.0), 65535);
        assert_eq!(normalized_to_hid_coord(-1.0), 0);
        assert_eq!(normalized_to_hid_coord(2.0), 65535);
        assert_eq!(normalized_to_hid_coord(f64::NAN), 0);
    }

    #[test]
    fn parses_wire_input_commands() {
        let mv: InputCommand = serde_json::from_str(r#"{"t":"move","x":0.25,"y":0.75}"#).unwrap();
        assert!(
            matches!(mv, InputCommand::Move { x, y } if (x - 0.25).abs() < 1e-6 && (y - 0.75).abs() < 1e-6)
        );
        let key: InputCommand = serde_json::from_str(r#"{"t":"key","c":"KeyA","p":true}"#).unwrap();
        assert!(matches!(key, InputCommand::Key { c, p: true, r: false } if c == "KeyA"));
        let clip: InputCommand = serde_json::from_str(r#"{"t":"clip","s":"hello"}"#).unwrap();
        assert!(matches!(clip, InputCommand::Clip { s } if s == "hello"));
    }

    #[tokio::test]
    async fn deduplicates_touch_transitions_and_resets_state_on_send_error() {
        let mut state = InputState::with_min_touch_hold(Duration::ZERO);
        let mut sink = MockHidSink::default();

        // Spurious release before press is ignored.
        state
            .handle(InputCommand::Btn { b: 0, p: false }, &mut sink)
            .await;
        assert!(sink.events.is_empty());

        // Non-finite Move preserves previous coordinates.
        state
            .handle(InputCommand::Move { x: 0.25, y: 0.75 }, &mut sink)
            .await;
        state
            .handle(
                InputCommand::Move {
                    x: f64::NAN,
                    y: f64::INFINITY,
                },
                &mut sink,
            )
            .await;
        state
            .handle(InputCommand::Btn { b: 0, p: true }, &mut sink)
            .await;
        // Duplicate press is ignored.
        state
            .handle(InputCommand::Btn { b: 0, p: true }, &mut sink)
            .await;

        let expected_x = normalized_to_hid_coord(0.25);
        let expected_y = normalized_to_hid_coord(0.75);
        assert_eq!(
            sink.events,
            vec![RecordedEvent::Touch(
                TOUCHSCREEN_STATE_CONTACT,
                expected_x,
                expected_y
            )]
        );

        // Synthetic drags (wheel / right-click back) are skipped while finger is down.
        state
            .handle(InputCommand::Wheel { dx: 0.0, dy: 240.0 }, &mut sink)
            .await;
        state
            .handle(InputCommand::Btn { b: 2, p: true }, &mut sink)
            .await;
        assert_eq!(sink.events.len(), 1);

        // Transport failure during drag resets touch_down so next click recovers cleanly.
        sink.fail_next_touch = true;
        state
            .handle(InputCommand::Move { x: 0.5, y: 0.5 }, &mut sink)
            .await;
        assert!(!state.touch_down);

        state
            .handle(InputCommand::Btn { b: 0, p: true }, &mut sink)
            .await;
        assert!(state.touch_down);
        state.handle(InputCommand::Release, &mut sink).await;
        assert!(!state.touch_down);
        assert_eq!(
            sink.events.last(),
            Some(&RecordedEvent::Touch(
                TOUCHSCREEN_STATE_RELEASE,
                normalized_to_hid_coord(0.5),
                normalized_to_hid_coord(0.5),
            ))
        );
    }

    #[tokio::test]
    async fn enforces_minimum_touch_hold_for_rapid_clicks() {
        let hold = Duration::from_millis(20);
        let mut state = InputState::with_min_touch_hold(hold);
        let mut sink = MockHidSink::default();

        let started = Instant::now();
        state
            .handle(InputCommand::Btn { b: 0, p: true }, &mut sink)
            .await;
        state
            .handle(InputCommand::Btn { b: 0, p: false }, &mut sink)
            .await;

        assert!(started.elapsed() >= Duration::from_millis(15));
        assert_eq!(sink.events.len(), 2);
        assert!(matches!(
            sink.events[0],
            RecordedEvent::Touch(TOUCHSCREEN_STATE_CONTACT, _, _)
        ));
        assert!(matches!(
            sink.events[1],
            RecordedEvent::Touch(TOUCHSCREEN_STATE_RELEASE, _, _)
        ));
    }

    #[tokio::test]
    async fn skips_redundant_key_repeats_and_releases_held_keys() {
        let mut state = InputState::with_min_touch_hold(Duration::ZERO);
        let mut sink = MockHidSink::default();

        state
            .handle(
                InputCommand::Key {
                    c: "KeyA".into(),
                    p: true,
                    r: false,
                },
                &mut sink,
            )
            .await;
        state
            .handle(
                InputCommand::Key {
                    c: "KeyA".into(),
                    p: true,
                    r: true,
                },
                &mut sink,
            )
            .await;
        state.handle(InputCommand::Release, &mut sink).await;
        // Second release does not touch Indigo when no keys are held.
        state.handle(InputCommand::Release, &mut sink).await;

        assert_eq!(
            sink.events,
            vec![
                RecordedEvent::Key(0x04, ButtonState::Down),
                RecordedEvent::Key(0x04, ButtonState::Up),
            ]
        );
    }

    #[test]
    fn coalesces_queued_moves_and_wheels_without_reordering() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(InputCommand::Move { x: 0.1, y: 0.2 }).unwrap();
        tx.send(InputCommand::Move { x: 0.3, y: 0.4 }).unwrap();
        tx.send(InputCommand::Btn { b: 0, p: true }).unwrap();
        tx.send(InputCommand::Wheel {
            dx: 10.0,
            dy: 120.0,
        })
        .unwrap();
        tx.send(InputCommand::Wheel { dx: -5.0, dy: 60.0 }).unwrap();
        tx.send(InputCommand::Release).unwrap();

        let mut pending = None;
        let first = rx.try_recv().unwrap();
        let mv = coalesce_queued_command(first, &mut rx, &mut pending);
        assert!(
            matches!(mv, InputCommand::Move { x, y } if (x - 0.3).abs() < 1e-6 && (y - 0.4).abs() < 1e-6)
        );
        assert!(matches!(pending, Some(InputCommand::Btn { b: 0, p: true })));

        let btn = coalesce_queued_command(pending.take().unwrap(), &mut rx, &mut pending);
        assert!(matches!(btn, InputCommand::Btn { b: 0, p: true }));
        assert!(pending.is_none());

        let first_wheel = rx.try_recv().unwrap();
        let wheel = coalesce_queued_command(first_wheel, &mut rx, &mut pending);
        assert!(
            matches!(wheel, InputCommand::Wheel { dx, dy } if (dx - 5.0).abs() < 1e-6 && (dy - 180.0).abs() < 1e-6)
        );
        assert!(matches!(pending, Some(InputCommand::Release)));
    }

    #[tokio::test]
    async fn routes_hover_buttons_and_wheel_to_virtual_mouse_when_available() {
        let mut state = InputState::with_min_touch_hold(Duration::ZERO);
        let mut sink = MockHidSink {
            virtual_mouse: true,
            ..Default::default()
        };

        state
            .handle(InputCommand::Move { x: 0.5, y: 0.25 }, &mut sink)
            .await;
        state
            .handle(InputCommand::Btn { b: 2, p: true }, &mut sink)
            .await; // Right click
        state
            .handle(
                InputCommand::Wheel {
                    dx: 40.0,
                    dy: 120.0,
                },
                &mut sink,
            )
            .await;
        state.handle(InputCommand::Release, &mut sink).await;

        let mx = crate::coredevice_mouse::normalized_to_q16_16(0.5);
        let my = crate::coredevice_mouse::normalized_to_q16_16(0.25);
        assert_eq!(
            sink.events,
            vec![
                RecordedEvent::MousePointer(0x00, mx, my),
                RecordedEvent::MousePointer(0x02, mx, my),
                RecordedEvent::MouseScroll(1, -3),
                RecordedEvent::MousePointer(0x00, mx, my),
            ]
        );
    }
}
