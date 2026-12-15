//! CoreDevice UniversalHID transport supporting both `mainTouchscreen(0x101)`
//! and a custom virtual USB HID mouse service created via `createService`.
//!
//! `dtuhidd` decodes reports sent to virtual HID services using Apple's
//! `UniversalHID` report protocol keyed by `report[0]` (the report type ID):
//! - `0x13` (`AbsolutePointerReport`, 19 bytes): Q16.16 normalized `(x, y)`,
//!   `buttonMask`, `modifierMask`, and 8-byte `remoteTimestamp`.
//! - `0x07` (`ScrollReport`, 13 bytes): `flags`, `momentum`, `x`/`y` ticks,
//!   and Q16.16 `accelX`/`accelY` scroll deltas.
//! - `0x01` (`KeyboardReport`, 39 bytes): 29-byte HID Keyboard/Keypad usage
//!   bitmap (`0x01..=0xE7`), 1 padding byte, and 8-byte `remoteTimestamp`.

use std::borrow::Cow;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use idevice::core_device::hid::{
    build_touchscreen_report, ButtonState, DIGITIZER_SURFACE_MAIN_TOUCHSCREEN,
    TOUCHSCREEN_STATE_CONTACT, TOUCHSCREEN_STATE_RELEASE,
};
use idevice::rsd::RsdHandshake;
use idevice::tcp::handle::AdapterHandle;
use idevice::xpc::XPCObject;
use idevice::{xpc, IdeviceError, ReadWrite, RemoteXpcClient, RsdService};

const UNIVERSAL_HID_SERVICE_NAME: &str = "com.apple.coredevice.hid.universalhidservice";
const UNIVERSAL_HID_FEATURE: &str = "com.apple.coredevice.feature.remote.universalhidservice";

pub(crate) const ABSOLUTE_POINTER_REPORT_ID: u8 = 0x13;
const ABSOLUTE_POINTER_REPORT_SIZE: usize = 19;
pub(crate) const SCROLL_REPORT_ID: u8 = 0x07;
const SCROLL_REPORT_SIZE: usize = 13;
pub(crate) const KEYBOARD_REPORT_ID: u8 = 0x01;
const KEYBOARD_USAGE_BITMAP_BYTES: usize = 29;
const KEYBOARD_REPORT_SIZE: usize = 39;
const KEYBOARD_MIN_USAGE: u64 = 0x01;
const KEYBOARD_MAX_USAGE: u64 = 0xE7;

const VIRTUAL_MOUSE_PRIMARY_USAGE_PAGE: u64 = 0x01; // Generic Desktop
const VIRTUAL_MOUSE_PRIMARY_USAGE: u64 = 0x02; // Mouse
const VIRTUAL_MOUSE_VENDOR_ID: i64 = 0x05AC;
const VIRTUAL_MOUSE_PRODUCT_ID: i64 = 0x030D;
const VIRTUAL_MOUSE_REQUESTED_SERVICE_ID: u64 = 0x1_0000_2002;
const VIRTUAL_MOUSE_PRODUCT: &str = "DeskFleet Virtual Mouse";
const VIRTUAL_MOUSE_MANUFACTURER: &str = "DeskFleet";

const VIRTUAL_KEYBOARD_PRIMARY_USAGE_PAGE: u64 = 0x01; // Generic Desktop
const VIRTUAL_KEYBOARD_PRIMARY_USAGE: u64 = 0x06; // Keyboard
const VIRTUAL_KEYBOARD_VENDOR_ID: i64 = 0x05AC;
const VIRTUAL_KEYBOARD_PRODUCT_ID: i64 = 0x0250;
const VIRTUAL_KEYBOARD_REQUESTED_SERVICE_ID: u64 = 0x1_0000_2001;
const VIRTUAL_KEYBOARD_PRODUCT: &str = "DeskFleet Virtual Keyboard";
const VIRTUAL_KEYBOARD_MANUFACTURER: &str = "DeskFleet";
const Q16_16_SCALE: f64 = 65536.0;

/// UniversalHID `KeyboardReport` descriptor: Report ID `0x01`, 232 usage bits
/// (`0x01..=0xE7`), 1 constant byte, and 8 bytes of remote timestamp/vendor data.
const VIRTUAL_KEYBOARD_REPORT_DESCRIPTOR: [u8; 56] = [
    0x85, 0x01, 0x05, 0x07, 0x19, 0x01, 0x29, 0xE7, 0x96, 0xE8, 0x00, 0x75, 0x01, 0x15, 0x01, 0x26,
    0xE7, 0x00, 0x81, 0x02, 0xA1, 0x02, 0x06, 0x1A, 0xFF, 0x0A, 0xF1, 0xE0, 0x19, 0x00, 0x29, 0x00,
    0x75, 0x08, 0x95, 0x01, 0x81, 0x01, 0xC0, 0x06, 0x00, 0xFF, 0x0A, 0x02, 0x01, 0x15, 0x00, 0x26,
    0xFF, 0x00, 0x75, 0x08, 0x95, 0x08, 0x81, 0x02,
];

/// Minimal valid USB HID mouse descriptor passed during `createService` so
/// `backboardd` matches the service as a physical `eventSource: mouse` pointer
/// with `suppressPointer: false`.
const VIRTUAL_MOUSE_DESCRIPTOR: [u8; 52] = [
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x02, // Usage (Mouse)
    0xA1, 0x01, // Collection (Application)
    0x09, 0x01, //   Usage (Pointer)
    0xA1, 0x00, //   Collection (Physical)
    0x05, 0x09, //     Usage Page (Button)
    0x19, 0x01, //     Usage Minimum (Button 1)
    0x29, 0x05, //     Usage Maximum (Button 5)
    0x15, 0x00, //     Logical Minimum (0)
    0x25, 0x01, //     Logical Maximum (1)
    0x95, 0x05, //     Report Count (5)
    0x75, 0x01, //     Report Size (1)
    0x81, 0x02, //     Input (Data, Var, Abs)
    0x95, 0x01, //     Report Count (1)
    0x75, 0x03, //     Report Size (3)
    0x81, 0x01, //     Input (Const, Arr, Abs)
    0x05, 0x01, //     Usage Page (Generic Desktop)
    0x09, 0x30, //     Usage (X)
    0x09, 0x31, //     Usage (Y)
    0x09, 0x38, //     Usage (Wheel)
    0x15, 0x81, //     Logical Minimum (-127)
    0x25, 0x7F, //     Logical Maximum (127)
    0x75, 0x08, //     Report Size (8)
    0x95, 0x03, //     Report Count (3)
    0x81, 0x06, //     Input (Data, Var, Rel)
    0xC0, //   End Collection
    0xC0, // End Collection
];

/// Maps DeskFleet mouse button index (`0=Left, 1=Middle, 2=Right, 3=Back, 4=Forward`)
/// to USB HID Mouse button bitmask (`bit0=Left, bit1=Right, bit2=Middle, bit3=Back, bit4=Forward`).
pub(crate) const fn mouse_button_mask(button: u8) -> Option<u8> {
    match button {
        0 => Some(1 << 0),
        1 => Some(1 << 2),
        2 => Some(1 << 1),
        3 => Some(1 << 3),
        4 => Some(1 << 4),
        _ => None,
    }
}

/// Converts a normalized `[0.0, 1.0]` coordinate into signed Q16.16 fixed-point
/// (`0.0 -> 0`, `0.5 -> 32768`, `1.0 -> 65536`) as decoded by `UniversalHID.AbsolutePointerReport`.
pub(crate) fn normalized_to_q16_16(v: f64) -> i32 {
    if !v.is_finite() {
        return 0;
    }
    (v.clamp(0.0, 1.0) * Q16_16_SCALE).round() as i32
}

/// Converts a signed floating-point delta into Q16.16 fixed-point for `UniversalHID.ScrollReport`.
pub(crate) fn delta_to_q16_16(v: f64) -> i32 {
    if !v.is_finite() {
        return 0;
    }
    (v.clamp(-32767.0, 32767.0) * Q16_16_SCALE).round() as i32
}

/// Converts a viewer pixel scroll delta into a signed 8-bit HID wheel step.
pub(crate) fn wheel_delta_to_hid_step(delta: f64, invert: bool) -> i8 {
    if !delta.is_finite() || delta.abs() < 1.0 {
        return 0;
    }
    let signed = if invert { -delta } else { delta };
    let scaled = (signed / 40.0).round();
    let step = if scaled == 0.0 {
        signed.signum()
    } else {
        scaled
    };
    step.clamp(-127.0, 127.0) as i8
}

fn default_remote_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
        & ((1u64 << 48) - 1)
}

/// Builds a 19-byte `UniversalHID.AbsolutePointerReport` (Report ID `0x13`).
///
/// Layout:
/// `[0x13][x:i32 LE Q16.16][y:i32 LE Q16.16][buttonMask:u8][modifierMask:u8][remoteTimestamp:u64 LE]`
pub(crate) fn build_absolute_pointer_report(
    x: f64,
    y: f64,
    buttons: u8,
    modifiers: u8,
    timestamp: Option<u64>,
) -> Vec<u8> {
    let ts = timestamp.unwrap_or_else(default_remote_timestamp);
    let mut report = Vec::with_capacity(ABSOLUTE_POINTER_REPORT_SIZE);
    report.push(ABSOLUTE_POINTER_REPORT_ID);
    report.extend_from_slice(&normalized_to_q16_16(x).to_le_bytes());
    report.extend_from_slice(&normalized_to_q16_16(y).to_le_bytes());
    report.push(buttons & 0x1F);
    report.push(modifiers);
    report.extend_from_slice(&ts.to_le_bytes());
    debug_assert_eq!(report.len(), ABSOLUTE_POINTER_REPORT_SIZE);
    report
}

/// Builds a 13-byte `UniversalHID.ScrollReport` (Report ID `0x07`).
///
/// Layout:
/// `[0x07][flags:u8][momentum:u8][x:i8][y:i8][accelX:i32 LE Q16.16][accelY:i32 LE Q16.16]`
pub(crate) fn build_scroll_report(dx: f64, dy: f64) -> Vec<u8> {
    let step_x = wheel_delta_to_hid_step(dx, false);
    let step_y = wheel_delta_to_hid_step(dy, true);
    let accel_x = delta_to_q16_16(f64::from(step_x));
    let accel_y = delta_to_q16_16(f64::from(step_y));
    let mut report = Vec::with_capacity(SCROLL_REPORT_SIZE);
    report.push(SCROLL_REPORT_ID);
    report.push(0); // flags/phase: discrete scroll
    report.push(0); // momentum: none
    report.push(step_x as u8);
    report.push(step_y as u8);
    report.extend_from_slice(&accel_x.to_le_bytes());
    report.extend_from_slice(&accel_y.to_le_bytes());
    debug_assert_eq!(report.len(), SCROLL_REPORT_SIZE);
    report
}

/// Computes the `(byte_index, bit_mask)` inside the 29-byte `KeyboardReport`
/// usage bitmap for a USB HID Keyboard/Keypad usage in `0x01..=0xE7`.
pub(crate) const fn keyboard_usage_bit(usage: u64) -> Option<(usize, u8)> {
    if usage < KEYBOARD_MIN_USAGE || usage > KEYBOARD_MAX_USAGE {
        return None;
    }
    let idx = (usage as usize) / 8;
    let mask = 1u8 << ((usage as u8) % 8);
    Some((idx, mask))
}

/// Builds a 39-byte `UniversalHID.KeyboardReport` (Report ID `0x01`).
///
/// Layout:
/// `[0x01][usage_bitmap:29 bytes][0x00][remoteTimestamp:u64 LE]`
pub(crate) fn build_keyboard_report(
    bitmap: &[u8; KEYBOARD_USAGE_BITMAP_BYTES],
    timestamp: Option<u64>,
) -> Vec<u8> {
    let ts = timestamp.unwrap_or_else(default_remote_timestamp);
    let mut report = Vec::with_capacity(KEYBOARD_REPORT_SIZE);
    report.push(KEYBOARD_REPORT_ID);
    report.extend_from_slice(bitmap);
    report.push(0);
    report.extend_from_slice(&ts.to_le_bytes());
    debug_assert_eq!(report.len(), KEYBOARD_REPORT_SIZE);
    report
}

fn universal_hid_request(payload: XPCObject) -> XPCObject {
    xpc!({
        "featureIdentifier": UNIVERSAL_HID_FEATURE.to_string(),
        "messageType": "Request",
        "payload": payload,
    })
}

struct VirtualServiceSpec<'a> {
    service_id: u64,
    usage_page: u64,
    usage: u64,
    vendor_id: i64,
    product_id: i64,
    manufacturer: &'a str,
    product: &'a str,
    descriptor: &'a [u8],
}

fn build_create_service_request(spec: &VirtualServiceSpec<'_>) -> XPCObject {
    let payload = xpc!({
        "createService": {
            "_0": {
                "DeviceUsagePairs": [{
                    "DeviceUsage": spec.usage as i64,
                    "DeviceUsagePage": spec.usage_page as i64,
                }],
                "PrimaryUsage": spec.usage,
                "PrimaryUsagePage": spec.usage_page,
                "Product": spec.product.to_string(),
                "ProductID": spec.product_id,
                "VendorID": spec.vendor_id,
                "_CoreDevice_codablePropertyStorage": {
                    "Manufacturer": { "string": spec.manufacturer.to_string() },
                    "Product": { "string": spec.product.to_string() },
                    "ProductID": { "int": spec.product_id },
                    "VendorID": { "int": spec.vendor_id },
                    "PrimaryUsage": { "int": spec.usage as i64 },
                    "PrimaryUsagePage": { "int": spec.usage_page as i64 },
                    "DeviceUsagePairs": {
                        "array": [{
                            "dictionary": {
                                "DeviceUsage": { "int": spec.usage as i64 },
                                "DeviceUsagePage": { "int": spec.usage_page as i64 },
                            },
                        }],
                    },
                    "Transport": { "string": "USB" },
                    "ReportDescriptor": {
                        "data": spec.descriptor.to_vec(),
                    },
                    "UniversalControlVirtualService": { "bool": true },
                    "_ServiceID": { "uint": spec.service_id },
                },
                "_ServiceID": spec.service_id,
            },
        },
    });
    universal_hid_request(payload)
}

fn build_virtual_mouse_create_request() -> XPCObject {
    build_create_service_request(&VirtualServiceSpec {
        service_id: VIRTUAL_MOUSE_REQUESTED_SERVICE_ID,
        usage_page: VIRTUAL_MOUSE_PRIMARY_USAGE_PAGE,
        usage: VIRTUAL_MOUSE_PRIMARY_USAGE,
        vendor_id: VIRTUAL_MOUSE_VENDOR_ID,
        product_id: VIRTUAL_MOUSE_PRODUCT_ID,
        manufacturer: VIRTUAL_MOUSE_MANUFACTURER,
        product: VIRTUAL_MOUSE_PRODUCT,
        descriptor: &VIRTUAL_MOUSE_DESCRIPTOR,
    })
}

fn build_virtual_keyboard_create_request() -> XPCObject {
    build_create_service_request(&VirtualServiceSpec {
        service_id: VIRTUAL_KEYBOARD_REQUESTED_SERVICE_ID,
        usage_page: VIRTUAL_KEYBOARD_PRIMARY_USAGE_PAGE,
        usage: VIRTUAL_KEYBOARD_PRIMARY_USAGE,
        vendor_id: VIRTUAL_KEYBOARD_VENDOR_ID,
        product_id: VIRTUAL_KEYBOARD_PRODUCT_ID,
        manufacturer: VIRTUAL_KEYBOARD_MANUFACTURER,
        product: VIRTUAL_KEYBOARD_PRODUCT,
        descriptor: &VIRTUAL_KEYBOARD_REPORT_DESCRIPTOR,
    })
}

fn build_send_report_request(service_id: u64, report: Vec<u8>) -> XPCObject {
    let payload = xpc!({
        "send": {
            "_0": report,
            "_1": service_id,
        }
    });
    universal_hid_request(payload)
}

fn build_service_control_request(operation: &'static str, service_id: u64) -> XPCObject {
    let payload = xpc!({
        operation: {
            "_0": service_id,
        }
    });
    universal_hid_request(payload)
}

/// Shared `com.apple.coredevice.hid.universalhidservice` connection supporting
/// `mainTouchscreen(0x101)` plus dynamically registered virtual USB mouse and
/// virtual USB keyboard services.
pub(crate) struct UniversalHidTransport {
    inner: RemoteXpcClient<Box<dyn ReadWrite + 'static>>,
    virtual_mouse_id: Option<u64>,
    virtual_keyboard_id: Option<u64>,
    keyboard_bitmap: [u8; KEYBOARD_USAGE_BITMAP_BYTES],
}

impl RsdService for UniversalHidTransport {
    fn rsd_service_name() -> Cow<'static, str> {
        Cow::Borrowed(UNIVERSAL_HID_SERVICE_NAME)
    }

    async fn from_stream(stream: Box<dyn ReadWrite + 'static>) -> Result<Self, IdeviceError> {
        let mut inner = RemoteXpcClient::new(stream).await?;
        inner.do_handshake().await?;
        Ok(Self {
            inner,
            virtual_mouse_id: None,
            virtual_keyboard_id: None,
            keyboard_bitmap: [0; KEYBOARD_USAGE_BITMAP_BYTES],
        })
    }
}

impl UniversalHidTransport {
    pub(crate) async fn connect_and_init(
        adapter: &mut AdapterHandle,
        handshake: &mut RsdHandshake,
    ) -> Result<Self, IdeviceError> {
        let mut transport = Self::connect_rsd(adapter, handshake).await?;
        match tokio::time::timeout(
            Duration::from_secs(3),
            transport.create_service(build_virtual_mouse_create_request()),
        )
        .await
        {
            Ok(Ok(service_id)) => {
                eprintln!("[CoreDevice] virtual mouse service created: id={service_id:#x}");
                transport.virtual_mouse_id = Some(service_id);
            }
            Ok(Err(err)) => {
                eprintln!(
                    "[CoreDevice] virtual mouse createService failed (falling back to touch): {err}"
                );
            }
            Err(_) => {
                eprintln!(
                    "[CoreDevice] virtual mouse createService timed out (falling back to touch)"
                );
            }
        }
        match tokio::time::timeout(
            Duration::from_secs(3),
            transport.create_service(build_virtual_keyboard_create_request()),
        )
        .await
        {
            Ok(Ok(service_id)) => {
                eprintln!("[CoreDevice] virtual keyboard service created: id={service_id:#x}");
                transport.virtual_keyboard_id = Some(service_id);
            }
            Ok(Err(err)) => {
                eprintln!(
                    "[CoreDevice] virtual keyboard createService failed (falling back to indigo): {err}"
                );
            }
            Err(_) => {
                eprintln!(
                    "[CoreDevice] virtual keyboard createService timed out (falling back to indigo)"
                );
            }
        }
        Ok(transport)
    }

    pub(crate) fn has_virtual_mouse(&self) -> bool {
        self.virtual_mouse_id.is_some()
    }

    pub(crate) fn has_virtual_keyboard(&self) -> bool {
        self.virtual_keyboard_id.is_some()
    }

    async fn create_service(&mut self, request: XPCObject) -> Result<u64, String> {
        self.inner
            .send_object(request, true)
            .await
            .map_err(|e| format!("send createService failed: {e}"))?;
        let response = self
            .inner
            .recv()
            .await
            .map_err(|e| format!("recv createService reply failed: {e}"))?;
        let service_id = response
            .as_dictionary()
            .and_then(|dict| dict.get("serviceID"))
            .and_then(|val| val.as_unsigned_integer())
            .filter(|id| *id != 0)
            .ok_or_else(|| format!("unexpected createService reply: {response:?}"))?;
        Ok(service_id)
    }

    pub(crate) async fn send_virtual_keyboard(
        &mut self,
        usage: u64,
        state: ButtonState,
    ) -> Result<(), String> {
        let Some(service_id) = self.virtual_keyboard_id else {
            return Err("virtual keyboard service not registered".to_string());
        };
        let Some((byte_idx, mask)) = keyboard_usage_bit(usage) else {
            return Ok(());
        };
        let mut next_bitmap = self.keyboard_bitmap;
        match state {
            ButtonState::Down => next_bitmap[byte_idx] |= mask,
            ButtonState::Up => next_bitmap[byte_idx] &= !mask,
        }
        let report = build_keyboard_report(&next_bitmap, None);
        self.send_report(service_id, report)
            .await
            .map_err(|e| e.to_string())?;
        self.keyboard_bitmap = next_bitmap;
        Ok(())
    }

    pub(crate) async fn send_report(
        &mut self,
        service_id: u64,
        report: Vec<u8>,
    ) -> Result<(), IdeviceError> {
        let msg = build_send_report_request(service_id, report);
        self.inner.send_object(msg, false).await
    }

    pub(crate) async fn send_mouse_pointer(
        &mut self,
        buttons: u8,
        x: f64,
        y: f64,
    ) -> Result<(), String> {
        let Some(service_id) = self.virtual_mouse_id else {
            return Err("virtual mouse service not registered".to_string());
        };
        let report = build_absolute_pointer_report(x, y, buttons, 0, None);
        self.send_report(service_id, report)
            .await
            .map_err(|e| e.to_string())
    }

    pub(crate) async fn send_mouse_scroll(&mut self, dx: f64, dy: f64) -> Result<(), String> {
        let Some(service_id) = self.virtual_mouse_id else {
            return Err("virtual mouse service not registered".to_string());
        };
        let report = build_scroll_report(dx, dy);
        self.send_report(service_id, report)
            .await
            .map_err(|e| e.to_string())
    }

    pub(crate) async fn send_touchscreen(
        &mut self,
        state: u8,
        x: u16,
        y: u16,
    ) -> Result<(), IdeviceError> {
        self.send_report(
            DIGITIZER_SURFACE_MAIN_TOUCHSCREEN,
            build_touchscreen_report(state, x, y, None),
        )
        .await
    }

    pub(crate) async fn drag(
        &mut self,
        x1: u16,
        y1: u16,
        x2: u16,
        y2: u16,
        steps: u32,
        delay_ms: u64,
    ) -> Result<(), IdeviceError> {
        let steps = steps.max(1);
        for i in 0..steps {
            let t = f64::from(i) / f64::from(steps);
            let x = (f64::from(x1) + (f64::from(x2) - f64::from(x1)) * t).round() as u16;
            let y = (f64::from(y1) + (f64::from(y2) - f64::from(y1)) * t).round() as u16;
            self.send_touchscreen(TOUCHSCREEN_STATE_CONTACT, x, y)
                .await?;
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
        }
        self.send_touchscreen(TOUCHSCREEN_STATE_CONTACT, x2, y2)
            .await?;
        self.send_touchscreen(TOUCHSCREEN_STATE_RELEASE, x2, y2)
            .await
    }

    async fn remove_service(&mut self, label: &str, service_id: u64) {
        let _ = self
            .inner
            .send_object(
                build_service_control_request("resetGestureState", service_id),
                false,
            )
            .await;
        if let Err(err) = self
            .inner
            .send_object(
                build_service_control_request("removeService", service_id),
                false,
            )
            .await
        {
            eprintln!("[CoreDevice] {label} removeService failed: {err}");
        }
    }

    pub(crate) async fn remove_virtual_devices(&mut self) {
        if let Some(service_id) = self.virtual_keyboard_id.take() {
            self.keyboard_bitmap.fill(0);
            self.remove_service("virtual keyboard", service_id).await;
        }
        if let Some(service_id) = self.virtual_mouse_id.take() {
            self.remove_service("virtual mouse", service_id).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_keyboard_report_matching_universal_hid_layout() {
        let mut bitmap = [0u8; KEYBOARD_USAGE_BITMAP_BYTES];
        let (a_idx, a_mask) = keyboard_usage_bit(0x04).unwrap();
        let (meta_idx, meta_mask) = keyboard_usage_bit(0xE7).unwrap();
        bitmap[a_idx] |= a_mask;
        bitmap[meta_idx] |= meta_mask;
        assert_eq!(keyboard_usage_bit(0x00), None);
        assert_eq!(keyboard_usage_bit(0xE8), None);

        let report = build_keyboard_report(&bitmap, Some(0x010203040506));
        assert_eq!(report.len(), KEYBOARD_REPORT_SIZE);
        assert_eq!(report[0], KEYBOARD_REPORT_ID);
        assert_eq!(report[1], 0x10); // bit 4 = KeyA (0x04)
        assert_eq!(report[29], 0x80); // byte 28 bit 7 = MetaRight (0xE7)
        assert_eq!(report[30], 0x00);
        assert_eq!(&report[31..39], &0x010203040506u64.to_le_bytes());
    }

    #[test]
    fn maps_deskfleet_buttons_to_usb_hid_mask() {
        assert_eq!(mouse_button_mask(0), Some(0x01)); // Left -> Button 1
        assert_eq!(mouse_button_mask(1), Some(0x04)); // Middle -> Button 3
        assert_eq!(mouse_button_mask(2), Some(0x02)); // Right -> Button 2
        assert_eq!(mouse_button_mask(3), Some(0x08)); // Back -> Button 4
        assert_eq!(mouse_button_mask(4), Some(0x10)); // Forward -> Button 5
        assert_eq!(mouse_button_mask(5), None);
    }

    #[test]
    fn builds_absolute_pointer_report_matching_universal_hid_layout() {
        let report = build_absolute_pointer_report(0.5, 1.0, 0xFF, 0x02, Some(0x0102030405060708));
        assert_eq!(report.len(), ABSOLUTE_POINTER_REPORT_SIZE);
        assert_eq!(report[0], ABSOLUTE_POINTER_REPORT_ID);
        assert_eq!(&report[1..5], &32768i32.to_le_bytes());
        assert_eq!(&report[5..9], &65536i32.to_le_bytes());
        assert_eq!(report[9], 0x1F);
        assert_eq!(report[10], 0x02);
        assert_eq!(&report[11..19], &0x0102030405060708u64.to_le_bytes());
    }

    #[test]
    fn builds_scroll_report_matching_universal_hid_layout() {
        let report = build_scroll_report(40.0, 120.0);
        assert_eq!(report.len(), SCROLL_REPORT_SIZE);
        assert_eq!(report[0], SCROLL_REPORT_ID);
        assert_eq!(report[1], 0);
        assert_eq!(report[2], 0);
        assert_eq!(report[3] as i8, 1);
        assert_eq!(report[4] as i8, -3);
        assert_eq!(&report[5..9], &65536i32.to_le_bytes());
        assert_eq!(&report[9..13], &(-3 * 65536i32).to_le_bytes());
    }

    #[test]
    fn converts_coords_and_wheel_deltas_safely() {
        assert_eq!(normalized_to_q16_16(0.0), 0);
        assert_eq!(normalized_to_q16_16(0.5), 32768);
        assert_eq!(normalized_to_q16_16(1.0), 65536);
        assert_eq!(normalized_to_q16_16(f64::NAN), 0);

        assert_eq!(wheel_delta_to_hid_step(0.0, true), 0);
        assert_eq!(wheel_delta_to_hid_step(f64::NAN, true), 0);
        assert_eq!(wheel_delta_to_hid_step(120.0, true), -3);
        assert_eq!(wheel_delta_to_hid_step(-120.0, true), 3);
        assert_eq!(wheel_delta_to_hid_step(5.0, true), -1);
        assert_eq!(wheel_delta_to_hid_step(120.0, false), 3);
    }
}
