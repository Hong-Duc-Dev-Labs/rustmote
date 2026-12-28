//! Mouse, wheel, relative movement and touch/pen injection helpers.
//!
//! Absolute pointer movement targets Win32 virtual-desktop normalized space
//! (`MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`);
//! scroll deltas are accumulated in wheel notches (`120` units per detent) so
//! fractional trackpad scroll does not lose precision. Touch and pen builders
//! are pure and ready for Phase 7 Extended Display input routing.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use rustmote_proto::{PointerButton, TouchPhase};
use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::UI::Controls::{
    CreateSyntheticPointerDevice, DestroySyntheticPointerDevice, HSYNTHETICPOINTERDEVICE,
    POINTER_FEEDBACK_NONE, POINTER_TYPE_INFO, POINTER_TYPE_INFO_0,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_MOUSE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
};
use windows::Win32::UI::Input::Pointer::{
    InitializeTouchInjection, InjectSyntheticPointerInput, InjectTouchInput, POINTER_FLAG_CANCELED,
    POINTER_FLAG_DOWN, POINTER_FLAG_INCONTACT, POINTER_FLAG_INRANGE, POINTER_FLAG_PRIMARY,
    POINTER_FLAG_UP, POINTER_FLAG_UPDATE, POINTER_FLAGS, POINTER_INFO, POINTER_PEN_INFO,
    POINTER_TOUCH_INFO, TOUCH_FEEDBACK_NONE,
};
use windows::Win32::UI::WindowsAndMessaging::{PT_PEN, PT_TOUCH, WHEEL_DELTA};

use crate::error::HostError;
use crate::input::RUSTMOTE_INJECT_TAG;

const XBUTTON1: u32 = 1;
const XBUTTON2: u32 = 2;
const MAX_SCROLL_NOTCHES_PER_EVENT: f32 = 100.0;
const MAX_WHEEL_ACCUMULATOR: f32 = 12_000.0;
const TOUCH_MASK_CONTACTAREA: u32 = 0x1;
const TOUCH_MASK_PRESSURE: u32 = 0x4;
const PEN_MASK_PRESSURE: u32 = 0x1;
const TOUCH_PRESSURE_DEFAULT: u32 = 512;
const TOUCH_CONTACT_RADIUS: i32 = 2;
/// Maximum simultaneous synthetic touch contacts initialized per process.
pub const MAX_TOUCH_CONTACTS: u32 = 10;

fn mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: RUSTMOTE_INJECT_TAG,
            },
        },
    }
}

/// Absolute virtual-desktop movement record.
#[must_use]
pub fn move_absolute_input(abs_x: i32, abs_y: i32) -> INPUT {
    mouse_input(
        abs_x.clamp(0, 65_535),
        abs_y.clamp(0, 65_535),
        0,
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    )
}

/// Relative movement record (`dx`/`dy` in mouse counts) for trackpad/FPS drag.
#[must_use]
pub fn relative_move_input(dx: i32, dy: i32) -> INPUT {
    mouse_input(dx, dy, 0, MOUSEEVENTF_MOVE)
}

/// Mouse button down/up record including X1/X2 (`Back`/`Forward`).
#[must_use]
pub fn button_input(button: PointerButton, pressed: bool) -> INPUT {
    let (down, up, data) = match button {
        PointerButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
        PointerButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
        PointerButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
        PointerButton::Back => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON1),
        PointerButton::Forward => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON2),
    };
    mouse_input(0, 0, data, if pressed { down } else { up })
}

fn wheel_input(delta: i32, horizontal: bool) -> INPUT {
    mouse_input(
        0,
        0,
        delta as u32,
        if horizontal {
            MOUSEEVENTF_HWHEEL
        } else {
            MOUSEEVENTF_WHEEL
        },
    )
}

/// Accumulates smooth `(dx, dy)` scroll notches into discrete Win32 wheel events.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct WheelAccumulator {
    horizontal: f32,
    vertical: f32,
}

impl WheelAccumulator {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn accumulate(accumulator: f32, notches: f32, valid: bool) -> f32 {
        if !valid {
            return accumulator;
        }
        let delta = notches.clamp(-MAX_SCROLL_NOTCHES_PER_EVENT, MAX_SCROLL_NOTCHES_PER_EVENT)
            * WHEEL_DELTA as f32;
        (accumulator + delta).clamp(-MAX_WHEEL_ACCUMULATOR, MAX_WHEEL_ACCUMULATOR)
    }

    /// Push one smooth scroll sample and return any complete wheel records.
    pub fn push(&mut self, dx: f32, dy: f32) -> Vec<INPUT> {
        self.horizontal = Self::accumulate(self.horizontal, dx, dx.is_finite());
        self.vertical = Self::accumulate(self.vertical, dy, dy.is_finite());
        let mut inputs = Vec::with_capacity(2);
        let vertical_steps = (self.vertical / WHEEL_DELTA as f32).trunc();
        if vertical_steps != 0.0 {
            let delta = vertical_steps as i32 * WHEEL_DELTA as i32;
            self.vertical -= delta as f32;
            inputs.push(wheel_input(delta, false));
        }
        let horizontal_steps = (self.horizontal / WHEEL_DELTA as f32).trunc();
        if horizontal_steps != 0.0 {
            let delta = horizontal_steps as i32 * WHEEL_DELTA as i32;
            self.horizontal -= delta as f32;
            inputs.push(wheel_input(delta, true));
        }
        inputs
    }

    pub fn reset(&mut self) {
        self.horizontal = 0.0;
        self.vertical = 0.0;
    }
}

fn touch_flags(phase: TouchPhase, primary: bool) -> POINTER_FLAGS {
    // `DOWN` and `UPDATE` are mutually exclusive; a lifted contact (`UP`) must
    // not carry `UPDATE`/`INRANGE`/`INCONTACT`. `InjectTouchInput` rejects
    // invalid flag combinations with ERROR_INVALID_PARAMETER.
    let mut flags = match phase {
        TouchPhase::Down => POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
        TouchPhase::Move => POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
        TouchPhase::Up => POINTER_FLAG_UP,
        TouchPhase::Cancel => POINTER_FLAG_UP | POINTER_FLAG_CANCELED,
    };
    if primary {
        flags |= POINTER_FLAG_PRIMARY;
    }
    flags
}

fn base_pointer_info(
    pointer_type: windows::Win32::UI::WindowsAndMessaging::POINTER_INPUT_TYPE,
    contact_id: u32,
    phase: TouchPhase,
    pixel_x: i32,
    pixel_y: i32,
) -> POINTER_INFO {
    POINTER_INFO {
        pointerType: pointer_type,
        pointerId: contact_id,
        pointerFlags: touch_flags(phase, contact_id == 0),
        ptPixelLocation: POINT {
            x: pixel_x,
            y: pixel_y,
        },
        ptPixelLocationRaw: POINT {
            x: pixel_x,
            y: pixel_y,
        },
        ..Default::default()
    }
}

/// Build a `POINTER_TOUCH_INFO` record for `InjectTouchInput`.
#[must_use]
pub fn build_touch_contact(
    contact_id: u32,
    phase: TouchPhase,
    pixel_x: i32,
    pixel_y: i32,
    pressure: u32,
) -> POINTER_TOUCH_INFO {
    let contact = RECT {
        left: pixel_x - TOUCH_CONTACT_RADIUS,
        top: pixel_y - TOUCH_CONTACT_RADIUS,
        right: pixel_x + TOUCH_CONTACT_RADIUS,
        bottom: pixel_y + TOUCH_CONTACT_RADIUS,
    };
    POINTER_TOUCH_INFO {
        pointerInfo: base_pointer_info(PT_TOUCH, contact_id, phase, pixel_x, pixel_y),
        touchFlags: 0,
        touchMask: TOUCH_MASK_CONTACTAREA | TOUCH_MASK_PRESSURE,
        rcContact: contact,
        rcContactRaw: contact,
        orientation: 0,
        pressure: pressure.min(1024),
    }
}

fn ensure_touch_injection() -> Result<(), HostError> {
    static TOUCH_INIT: LazyLock<Result<(), String>> = LazyLock::new(|| unsafe {
        InitializeTouchInjection(MAX_TOUCH_CONTACTS, TOUCH_FEEDBACK_NONE)
            .map_err(|err| err.to_string())
    });
    TOUCH_INIT
        .as_ref()
        .map(|_| ())
        .map_err(|err| HostError::Input(format!("Windows touch injection unavailable: {err}")))
}

/// Submit a complete synthetic touch frame. Every currently active contact
/// must be present in `contacts`; Win32 rejects partial or single-contact
/// updates while other contacts are down.
pub fn inject_touch_frame(contacts: &[POINTER_TOUCH_INFO]) -> Result<(), HostError> {
    if contacts.is_empty() {
        return Ok(());
    }
    ensure_touch_injection()?;
    unsafe { InjectTouchInput(contacts)? };
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveTouch {
    pixel_x: i32,
    pixel_y: i32,
}

/// Tracks active synthetic touch contacts so every injected frame contains all
/// active contacts, `Up`/`Cancel` reuse the last contact coordinates, and
/// `release_all` can cancel any contacts left down.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TouchState {
    active: BTreeMap<u32, ActiveTouch>,
}

impl TouchState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    #[must_use]
    pub fn is_active(&self, contact_id: u32) -> bool {
        self.active.contains_key(&contact_id)
    }

    /// Apply one contact event and return the complete frame to inject.
    /// Returns an empty frame for idempotent/duplicate events.
    pub fn frame_for(
        &mut self,
        contact_id: u32,
        phase: TouchPhase,
        pixel_x: i32,
        pixel_y: i32,
    ) -> Result<Vec<POINTER_TOUCH_INFO>, HostError> {
        if contact_id >= MAX_TOUCH_CONTACTS {
            return Err(HostError::Input(format!(
                "touch contact id {contact_id} exceeds {}",
                MAX_TOUCH_CONTACTS - 1
            )));
        }
        match phase {
            TouchPhase::Down => {
                if self.active.contains_key(&contact_id) {
                    return Ok(Vec::new());
                }
                if self.active.len() >= MAX_TOUCH_CONTACTS as usize {
                    return Err(HostError::Input(format!(
                        "touch contact count exceeds {MAX_TOUCH_CONTACTS}"
                    )));
                }
                self.active
                    .insert(contact_id, ActiveTouch { pixel_x, pixel_y });
                Ok(self.frame(Some((contact_id, phase, pixel_x, pixel_y))))
            }
            TouchPhase::Move => {
                let Some(contact) = self.active.get_mut(&contact_id) else {
                    return Ok(Vec::new());
                };
                contact.pixel_x = pixel_x;
                contact.pixel_y = pixel_y;
                Ok(self.frame(Some((contact_id, phase, pixel_x, pixel_y))))
            }
            TouchPhase::Up | TouchPhase::Cancel => {
                let Some(contact) = self.active.get(&contact_id).copied() else {
                    return Ok(Vec::new());
                };
                // Up/Cancel must repeat the contact's last pixel coordinates.
                let frame = self.frame(Some((contact_id, phase, contact.pixel_x, contact.pixel_y)));
                self.active.remove(&contact_id);
                Ok(frame)
            }
        }
    }

    /// Build a `Cancel` frame for every active contact and clear the state.
    /// Returns an empty frame when no contacts are active.
    pub fn cancel_all_frame(&mut self) -> Vec<POINTER_TOUCH_INFO> {
        if self.active.is_empty() {
            return Vec::new();
        }
        let frame = self
            .active
            .iter()
            .map(|(&contact_id, contact)| {
                build_touch_contact(
                    contact_id,
                    TouchPhase::Cancel,
                    contact.pixel_x,
                    contact.pixel_y,
                    0,
                )
            })
            .collect();
        self.active.clear();
        frame
    }

    fn frame(&self, special: Option<(u32, TouchPhase, i32, i32)>) -> Vec<POINTER_TOUCH_INFO> {
        self.active
            .iter()
            .map(|(&contact_id, contact)| {
                if let Some((special_id, phase, pixel_x, pixel_y)) = special
                    && contact_id == special_id
                {
                    let pressure = match phase {
                        TouchPhase::Up | TouchPhase::Cancel => 0,
                        TouchPhase::Down | TouchPhase::Move => TOUCH_PRESSURE_DEFAULT,
                    };
                    build_touch_contact(contact_id, phase, pixel_x, pixel_y, pressure)
                } else {
                    build_touch_contact(
                        contact_id,
                        TouchPhase::Move,
                        contact.pixel_x,
                        contact.pixel_y,
                        TOUCH_PRESSURE_DEFAULT,
                    )
                }
            })
            .collect()
    }
}

/// Build a `POINTER_PEN_INFO` wrapped in `POINTER_TYPE_INFO` for
/// `InjectSyntheticPointerInput`.
#[must_use]
pub fn build_pen_pointer(
    phase: TouchPhase,
    pixel_x: i32,
    pixel_y: i32,
    pressure: u32,
) -> POINTER_TYPE_INFO {
    POINTER_TYPE_INFO {
        r#type: PT_PEN,
        Anonymous: POINTER_TYPE_INFO_0 {
            penInfo: POINTER_PEN_INFO {
                pointerInfo: base_pointer_info(PT_PEN, 0, phase, pixel_x, pixel_y),
                penFlags: 0,
                penMask: PEN_MASK_PRESSURE,
                pressure: pressure.min(1024),
                rotation: 0,
                tiltX: 0,
                tiltY: 0,
            },
        },
    }
}

/// Windows synthetic pen device wrapper (`CreateSyntheticPointerDevice`).
pub struct SyntheticPenInjector {
    device: HSYNTHETICPOINTERDEVICE,
}

impl SyntheticPenInjector {
    pub fn new() -> Result<Self, HostError> {
        let device = unsafe { CreateSyntheticPointerDevice(PT_PEN, 1, POINTER_FEEDBACK_NONE)? };
        Ok(Self { device })
    }

    pub fn inject(
        &self,
        phase: TouchPhase,
        pixel_x: i32,
        pixel_y: i32,
        pressure: u32,
    ) -> Result<(), HostError> {
        let info = build_pen_pointer(phase, pixel_x, pixel_y, pressure);
        unsafe { InjectSyntheticPointerInput(self.device, &[info])? };
        Ok(())
    }
}

impl Drop for SyntheticPenInjector {
    fn drop(&mut self) {
        unsafe { DestroySyntheticPointerDevice(self.device) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mouse(input: &INPUT) -> MOUSEINPUT {
        assert_eq!(
            input.r#type,
            windows::Win32::UI::Input::KeyboardAndMouse::INPUT_MOUSE
        );
        // SAFETY: mouse records are constructed as INPUT_0 { mi }.
        unsafe { input.Anonymous.mi }
    }

    #[test]
    fn absolute_move_targets_virtual_desktop_with_tag() {
        let input = move_absolute_input(65_535, 12_345);
        let mi = mouse(&input);
        assert_eq!(mi.dx, 65_535);
        assert_eq!(mi.dy, 12_345);
        assert_eq!(mi.mouseData, 0);
        assert_eq!(
            mi.dwFlags,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK
        );
        assert_eq!(mi.dwExtraInfo, RUSTMOTE_INJECT_TAG);

        let clamped = mouse(&move_absolute_input(-10, 70_000));
        assert_eq!((clamped.dx, clamped.dy), (0, 65_535));
    }

    #[test]
    fn relative_move_does_not_set_absolute_or_virtual_desktop_flags() {
        let mi = mouse(&relative_move_input(-12, 34));
        assert_eq!((mi.dx, mi.dy), (-12, 34));
        assert_eq!(mi.dwFlags, MOUSEEVENTF_MOVE);
        assert_eq!(mi.dwExtraInfo, RUSTMOTE_INJECT_TAG);
    }

    #[test]
    fn button_mapping_covers_left_right_middle_and_x1_x2() {
        let left = mouse(&button_input(PointerButton::Left, true));
        assert_eq!(left.dwFlags, MOUSEEVENTF_LEFTDOWN);
        assert_eq!(left.mouseData, 0);
        assert_eq!(
            mouse(&button_input(PointerButton::Left, false)).dwFlags,
            MOUSEEVENTF_LEFTUP
        );

        let right = mouse(&button_input(PointerButton::Right, true));
        assert_eq!(right.dwFlags, MOUSEEVENTF_RIGHTDOWN);
        assert_eq!(
            mouse(&button_input(PointerButton::Right, false)).dwFlags,
            MOUSEEVENTF_RIGHTUP
        );

        let middle = mouse(&button_input(PointerButton::Middle, true));
        assert_eq!(middle.dwFlags, MOUSEEVENTF_MIDDLEDOWN);
        assert_eq!(
            mouse(&button_input(PointerButton::Middle, false)).dwFlags,
            MOUSEEVENTF_MIDDLEUP
        );

        let back = mouse(&button_input(PointerButton::Back, true));
        assert_eq!(back.dwFlags, MOUSEEVENTF_XDOWN);
        assert_eq!(back.mouseData, XBUTTON1);
        let forward_up = mouse(&button_input(PointerButton::Forward, false));
        assert_eq!(forward_up.dwFlags, MOUSEEVENTF_XUP);
        assert_eq!(forward_up.mouseData, XBUTTON2);
        assert_eq!(back.dwExtraInfo, RUSTMOTE_INJECT_TAG);
    }

    #[test]
    fn wheel_accumulates_fractional_notches_and_supports_horizontal() {
        let mut wheel = WheelAccumulator::new();
        assert!(wheel.push(0.0, 0.5).is_empty());
        let inputs = wheel.push(0.0, 0.5);
        assert_eq!(inputs.len(), 1);
        let mi = mouse(&inputs[0]);
        assert_eq!(mi.dwFlags, MOUSEEVENTF_WHEEL);
        assert_eq!(mi.mouseData as i32, 120);
        assert_eq!(mi.dwExtraInfo, RUSTMOTE_INJECT_TAG);

        let up = wheel.push(0.0, -1.0);
        assert_eq!(mouse(&up[0]).mouseData as i32, -120);
        assert_eq!(mouse(&up[0]).dwFlags, MOUSEEVENTF_WHEEL);

        let horizontal = wheel.push(1.0, 0.0);
        assert_eq!(mouse(&horizontal[0]).dwFlags, MOUSEEVENTF_HWHEEL);
        assert_eq!(mouse(&horizontal[0]).mouseData as i32, 120);

        // Both axes in one sample emit vertical then horizontal wheel records.
        let both = wheel.push(1.0, 1.0);
        assert_eq!(both.len(), 2);
        assert_eq!(mouse(&both[0]).dwFlags, MOUSEEVENTF_WHEEL);
        assert_eq!(mouse(&both[1]).dwFlags, MOUSEEVENTF_HWHEEL);

        // Non-finite input is ignored and reset clears fractional residue.
        assert!(wheel.push(f32::NAN, f32::INFINITY).is_empty());
        assert!(wheel.push(0.0, 0.5).is_empty());
        wheel.reset();
        assert!(wheel.push(0.0, 0.5).is_empty());
        assert_eq!(wheel.push(0.0, 0.5).len(), 1);
    }

    #[test]
    fn touch_contact_builder_maps_phases_pressure_and_primary_flag() {
        let down = build_touch_contact(0, TouchPhase::Down, 100, 200, 300);
        assert_eq!(down.pointerInfo.pointerType, PT_TOUCH);
        assert_eq!(down.pointerInfo.pointerId, 0);
        assert_eq!(
            (
                down.pointerInfo.ptPixelLocation.x,
                down.pointerInfo.ptPixelLocation.y
            ),
            (100, 200)
        );
        assert_eq!(
            down.pointerInfo.pointerFlags,
            POINTER_FLAG_DOWN
                | POINTER_FLAG_INRANGE
                | POINTER_FLAG_INCONTACT
                | POINTER_FLAG_PRIMARY
        );
        assert!(!down.pointerInfo.pointerFlags.contains(POINTER_FLAG_UPDATE));
        assert_eq!(down.touchMask, TOUCH_MASK_CONTACTAREA | TOUCH_MASK_PRESSURE);
        assert_eq!(down.pressure, 300);
        assert_eq!(down.rcContact.left, 98);
        assert_eq!(down.rcContact.right, 102);

        let secondary = build_touch_contact(1, TouchPhase::Move, 150, 250, 2000);
        assert!(
            !secondary
                .pointerInfo
                .pointerFlags
                .contains(POINTER_FLAG_PRIMARY)
        );
        assert_eq!(
            secondary.pointerInfo.pointerFlags,
            POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
        );
        assert!(
            !secondary
                .pointerInfo
                .pointerFlags
                .contains(POINTER_FLAG_DOWN)
        );
        assert_eq!(secondary.pressure, 1024);

        let up = build_touch_contact(0, TouchPhase::Up, 100, 200, 0);
        assert_eq!(
            up.pointerInfo.pointerFlags,
            POINTER_FLAG_UP | POINTER_FLAG_PRIMARY
        );
        assert!(!up.pointerInfo.pointerFlags.contains(POINTER_FLAG_UPDATE));
        assert!(!up.pointerInfo.pointerFlags.contains(POINTER_FLAG_INCONTACT));
        assert_eq!(up.pressure, 0);

        let cancel = build_touch_contact(0, TouchPhase::Cancel, 100, 200, 0);
        assert_eq!(
            cancel.pointerInfo.pointerFlags,
            POINTER_FLAG_UP | POINTER_FLAG_CANCELED | POINTER_FLAG_PRIMARY
        );
        assert!(
            !cancel
                .pointerInfo
                .pointerFlags
                .contains(POINTER_FLAG_UPDATE)
        );
        assert!(
            !cancel
                .pointerInfo
                .pointerFlags
                .contains(POINTER_FLAG_INCONTACT)
        );
    }

    #[test]
    fn touch_state_submits_all_contacts_and_up_reuses_last_coordinates() {
        let mut touch = TouchState::new();
        let first = touch.frame_for(0, TouchPhase::Down, 100, 200).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].pointerInfo.pointerId, 0);
        assert!(
            first[0]
                .pointerInfo
                .pointerFlags
                .contains(POINTER_FLAG_DOWN)
        );

        // Second finger down: frame must include contact 0 as an UPDATE and
        // contact 1 as DOWN together.
        let both = touch.frame_for(1, TouchPhase::Down, 300, 400).unwrap();
        assert_eq!(both.len(), 2);
        assert_eq!(touch.active_count(), 2);
        let c0 = both.iter().find(|c| c.pointerInfo.pointerId == 0).unwrap();
        let c1 = both.iter().find(|c| c.pointerInfo.pointerId == 1).unwrap();
        assert!(!c0.pointerInfo.pointerFlags.contains(POINTER_FLAG_DOWN));
        assert!(c0.pointerInfo.pointerFlags.contains(POINTER_FLAG_UPDATE));
        assert_eq!(
            (
                c0.pointerInfo.ptPixelLocation.x,
                c0.pointerInfo.ptPixelLocation.y
            ),
            (100, 200)
        );
        assert!(c1.pointerInfo.pointerFlags.contains(POINTER_FLAG_DOWN));
        assert_eq!(
            (
                c1.pointerInfo.ptPixelLocation.x,
                c1.pointerInfo.ptPixelLocation.y
            ),
            (300, 400)
        );

        // Move contact 1; contact 0 remains included as UPDATE.
        let moved = touch.frame_for(1, TouchPhase::Move, 320, 430).unwrap();
        assert_eq!(moved.len(), 2);
        let c1 = moved.iter().find(|c| c.pointerInfo.pointerId == 1).unwrap();
        assert!(c1.pointerInfo.pointerFlags.contains(POINTER_FLAG_UPDATE));
        assert_eq!(
            (
                c1.pointerInfo.ptPixelLocation.x,
                c1.pointerInfo.ptPixelLocation.y
            ),
            (320, 430)
        );

        // Up carries stale wire coordinates; frame must reuse the last (320,430)
        // and still include contact 0.
        let up = touch.frame_for(1, TouchPhase::Up, 999, 999).unwrap();
        assert_eq!(up.len(), 2);
        let c1 = up.iter().find(|c| c.pointerInfo.pointerId == 1).unwrap();
        assert_eq!(c1.pointerInfo.pointerFlags, POINTER_FLAG_UP);
        assert_eq!(
            (
                c1.pointerInfo.ptPixelLocation.x,
                c1.pointerInfo.ptPixelLocation.y
            ),
            (320, 430)
        );
        assert_eq!(touch.active_count(), 1);
        assert!(!touch.is_active(1));

        // Duplicate Down/Move/Up are idempotent while only contact 0 is active.
        assert!(
            touch
                .frame_for(0, TouchPhase::Down, 0, 0)
                .unwrap()
                .is_empty()
        );
        assert!(
            touch
                .frame_for(1, TouchPhase::Move, 0, 0)
                .unwrap()
                .is_empty()
        );
        assert!(touch.frame_for(1, TouchPhase::Up, 0, 0).unwrap().is_empty());

        // Cancel all lifts contact 0 at its last coordinates.
        let cancel = touch.cancel_all_frame();
        assert_eq!(cancel.len(), 1);
        assert_eq!(cancel[0].pointerInfo.pointerId, 0);
        assert_eq!(
            cancel[0].pointerInfo.pointerFlags,
            POINTER_FLAG_UP | POINTER_FLAG_CANCELED | POINTER_FLAG_PRIMARY
        );
        assert_eq!(
            (
                cancel[0].pointerInfo.ptPixelLocation.x,
                cancel[0].pointerInfo.ptPixelLocation.y
            ),
            (100, 200)
        );
        assert_eq!(touch.active_count(), 0);
        assert!(touch.cancel_all_frame().is_empty());

        assert!(matches!(
            touch.frame_for(MAX_TOUCH_CONTACTS, TouchPhase::Down, 0, 0),
            Err(HostError::Input(_))
        ));
    }

    #[test]
    fn pen_pointer_builder_uses_pen_type_and_pressure_mask() {
        let info = build_pen_pointer(TouchPhase::Move, 640, 480, 700);
        assert_eq!(info.r#type, PT_PEN);
        // SAFETY: pen records are constructed as POINTER_TYPE_INFO_0 { penInfo }.
        let pen = unsafe { info.Anonymous.penInfo };
        assert_eq!(pen.pointerInfo.pointerType, PT_PEN);
        assert!(pen.pointerInfo.pointerFlags.contains(POINTER_FLAG_UPDATE));
        assert!(
            pen.pointerInfo
                .pointerFlags
                .contains(POINTER_FLAG_INCONTACT)
        );
        assert_eq!(pen.penMask, PEN_MASK_PRESSURE);
        assert_eq!(pen.pressure, 700);
        assert_eq!(
            (
                pen.pointerInfo.ptPixelLocation.x,
                pen.pointerInfo.ptPixelLocation.y
            ),
            (640, 480)
        );
    }
}
