use std::collections::VecDeque;
use std::ffi::c_void;
use std::process::Command;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use async_trait::async_trait;
use core_foundation::array::{CFArrayGetCount, CFArrayGetValueAtIndex, CFArrayRef};
use core_foundation::base::{CFRelease, CFTypeRef, TCFType};
use core_foundation::boolean::CFBooleanRef;
use core_foundation::string::{CFString, CFStringRef};
use core_graphics::geometry::{CGPoint, CGRect, CGSize};
use image::RgbaImage;
use objc2::msg_send;
use objc2::runtime::AnyObject;
use parking_lot::Mutex;
use tokio::sync::broadcast;
use tokiyofall_core::{AxElement, CursorSpeed, DisplayInfo, MouseButton, Point, Rect, WindowInfo};

use crate::{InputGuardHandle, PermissionStatus, PlatformBackend, ScreenFrame, TakeoverEvent};

/// Magic tag written to CGEvent kCGEventSourceUserData (field 42) so our listen-only
/// CGEventTap can distinguish TokiyoFall's synthetic input from physical human input.
const TOKIYOFALL_EVENT_TAG: i64 = 0x544F_4B49_594F;
const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;
const K_CG_HID_EVENT_TAP: u32 = 0;

// CGEventTypes
const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
const K_CG_EVENT_KEY_DOWN: u32 = 10;
const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;

// CGEventFlags
const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

// AXValueType constants
const K_AX_VALUE_CGPOINT_TYPE: i32 = 1;
const K_AX_VALUE_CGSIZE_TYPE: i32 = 2;

type CGDirectDisplayID = u32;
type CGImageRef = *const c_void;
type CGContextRef = *mut c_void;
type CGColorSpaceRef = *const c_void;
type CGEventRef = *mut c_void;
type CGEventSourceRef = *const c_void;
type CFMachPortRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CFRunLoopRef = *mut c_void;
type AXUIElementRef = *const c_void;
type AXValueRef = *const c_void;

// kCGImageAlphaPremultipliedLast (1) | kCGBitmapByteOrder32Big (4 << 12) => RGBA8 byte order
const K_CG_BITMAP_RGBA8: u32 = 1 | (4 << 12);
const K_CG_INTERPOLATION_LOW: i32 = 2;

type CGEventTapCallBack = extern "C" fn(
    proxy: *mut c_void,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef;

#[link(name = "AppKit", kind = "framework")]
extern "C" {}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGMainDisplayID() -> CGDirectDisplayID;
    fn CGDisplayBounds(display: CGDirectDisplayID) -> CGRect;
    fn CGDisplayCreateImage(display: CGDirectDisplayID) -> CGImageRef;
    fn CGPreflightScreenCaptureAccess() -> bool;

    fn CGImageGetWidth(image: CGImageRef) -> usize;
    fn CGImageRelease(image: CGImageRef);

    fn CGColorSpaceCreateDeviceRGB() -> CGColorSpaceRef;
    fn CGColorSpaceRelease(space: CGColorSpaceRef);
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: CGColorSpaceRef,
        bitmap_info: u32,
    ) -> CGContextRef;
    fn CGContextSetInterpolationQuality(c: CGContextRef, quality: i32);
    fn CGContextDrawImage(c: CGContextRef, rect: CGRect, image: CGImageRef);
    fn CGContextRelease(c: CGContextRef);

    fn CGEventSourceCreate(state_id: i32) -> CGEventSourceRef;
    fn CGEventCreate(source: CGEventSourceRef) -> CGEventRef;
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CGEventCreateMouseEvent(
        source: CGEventSourceRef,
        mouse_type: u32,
        mouse_cursor_position: CGPoint,
        mouse_button: u32,
    ) -> CGEventRef;
    fn CGEventCreateKeyboardEvent(
        source: CGEventSourceRef,
        virtual_key: u16,
        key_down: bool,
    ) -> CGEventRef;
    fn CGEventCreateScrollWheelEvent(
        source: CGEventSourceRef,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        ...
    ) -> CGEventRef;
    fn CGEventKeyboardSetUnicodeString(
        event: CGEventRef,
        string_length: usize,
        unicode_string: *const u16,
    );
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    fn CGEventPost(tap: u32, event: CGEventRef);

    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: CGEventTapCallBack,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXUIElementCreateSystemWide() -> AXUIElementRef;
    fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
    fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: *mut CFTypeRef,
    ) -> i32;
    fn AXValueGetValue(value: AXValueRef, the_type: i32, value_ptr: *mut c_void) -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFRunLoopCommonModes: CFStringRef;
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: CFMachPortRef,
        order: isize,
    ) -> CFRunLoopSourceRef;
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopRun();
    fn CFRunLoopStop(rl: CFRunLoopRef);
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFBooleanGetValue(boolean: CFBooleanRef) -> bool;
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFArrayGetTypeID() -> usize;
}

pub struct MacInputGuard {
    tx: broadcast::Sender<TakeoverEvent>,
    active: Arc<AtomicBool>,
    armed: Arc<AtomicBool>,
    run_loop: Arc<Mutex<Option<usize>>>,
    tap: Arc<Mutex<Option<usize>>>,
}

impl InputGuardHandle for MacInputGuard {
    fn subscribe(&self) -> broadcast::Receiver<TakeoverEvent> {
        self.tx.subscribe()
    }

    fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    fn set_armed(&self, armed: bool) {
        self.armed.store(armed, Ordering::Relaxed);
    }
}

impl Drop for MacInputGuard {
    fn drop(&mut self) {
        self.armed.store(false, Ordering::Relaxed);
        self.active.store(false, Ordering::Relaxed);
        if let Some(tap_ptr) = self.tap.lock().take() {
            unsafe {
                CGEventTapEnable(tap_ptr as CFMachPortRef, false);
            }
        }
        if let Some(rl_ptr) = self.run_loop.lock().take() {
            unsafe {
                CFRunLoopStop(rl_ptr as CFRunLoopRef);
                CFRelease(rl_ptr as CFTypeRef);
            }
        }
    }
}

struct TapContext {
    tx: broadcast::Sender<TakeoverEvent>,
    armed: Arc<AtomicBool>,
    takeover_px: f32,
    double_esc_ms: u64,
    last_mouse: Mutex<Option<Point>>,
    last_esc: Mutex<Option<Instant>>,
}

extern "C" fn event_tap_cb(
    _proxy: *mut c_void,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef {
    if event.is_null() || user_info.is_null() {
        return event;
    }
    unsafe {
        let tag = CGEventGetIntegerValueField(event, K_CG_EVENT_SOURCE_USER_DATA);
        if tag == TOKIYOFALL_EVENT_TAG {
            return event;
        }
        let ctx = &*(user_info as *const TapContext);

        // Emergency Double-Esc ALWAYS works even while LLM is thinking (unarmed).
        if event_type == K_CG_EVENT_KEY_DOWN {
            let keycode = CGEventGetIntegerValueField(event, 9);
            if keycode == 53 {
                let now = Instant::now();
                let mut last = ctx.last_esc.lock();
                if let Some(prev_esc) = *last {
                    if now.duration_since(prev_esc).as_millis() as u64 <= ctx.double_esc_ms {
                        *last = None;
                        let _ = ctx.tx.send(TakeoverEvent::EmergencyStop);
                        return event;
                    }
                }
                *last = Some(now);
            }
        }

        if !ctx.armed.load(Ordering::Relaxed) {
            // Track latest cursor position silently while unarmed so arming never sees a stale jump.
            if event_type == K_CG_EVENT_MOUSE_MOVED {
                let loc = CGEventGetLocation(event);
                *ctx.last_mouse.lock() = Some(Point::new(loc.x as f32, loc.y as f32));
            }
            return event;
        }

        match event_type {
            K_CG_EVENT_MOUSE_MOVED => {
                let loc = CGEventGetLocation(event);
                let cur = Point::new(loc.x as f32, loc.y as f32);
                let mut prev = ctx.last_mouse.lock();
                if let Some(p) = *prev {
                    if p.distance_to(cur) >= ctx.takeover_px {
                        let _ = ctx.tx.send(TakeoverEvent::PhysicalMouse);
                    }
                }
                *prev = Some(cur);
            }
            K_CG_EVENT_LEFT_MOUSE_DOWN | K_CG_EVENT_RIGHT_MOUSE_DOWN => {
                let _ = ctx.tx.send(TakeoverEvent::PhysicalMouse);
            }
            K_CG_EVENT_KEY_DOWN => {
                let _ = ctx.tx.send(TakeoverEvent::PhysicalKeyboard);
            }
            _ => {}
        }
    }
    event
}

#[derive(Default)]
pub struct MacPlatform;

impl MacPlatform {
    pub fn new() -> Self {
        Self
    }

    fn current_cursor() -> Point {
        unsafe {
            let ev = CGEventCreate(ptr::null());
            if ev.is_null() {
                return Point::new(0.0, 0.0);
            }
            let p = CGEventGetLocation(ev);
            CFRelease(ev as CFTypeRef);
            Point::new(p.x as f32, p.y as f32)
        }
    }

    fn post_tagged_event(ev: CGEventRef) {
        if ev.is_null() {
            return;
        }
        unsafe {
            CGEventSetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA, TOKIYOFALL_EVENT_TAG);
            CGEventPost(K_CG_HID_EVENT_TAP, ev);
            CFRelease(ev as CFTypeRef);
        }
    }

    fn frontmost_app_info() -> WindowInfo {
        unsafe {
            let Some(ws_cls) = objc2::runtime::AnyClass::get(c"NSWorkspace") else {
                return WindowInfo::default();
            };
            let ws: *mut AnyObject = msg_send![ws_cls, sharedWorkspace];
            if ws.is_null() {
                return WindowInfo::default();
            }
            let app: *mut AnyObject = msg_send![ws, frontmostApplication];
            if app.is_null() {
                return WindowInfo::default();
            }
            let pid: i32 = msg_send![app, processIdentifier];
            let name_ns: *mut AnyObject = msg_send![app, localizedName];
            let bundle_ns: *mut AnyObject = msg_send![app, bundleIdentifier];

            let app_name = nsstring_to_rust(name_ns).unwrap_or_else(|| "Unknown".into());
            let bundle_id = nsstring_to_rust(bundle_ns).unwrap_or_default();
            let title = focused_window_title(pid).unwrap_or_default();

            WindowInfo {
                app_name,
                bundle_id,
                title,
                pid,
            }
        }
    }
}

unsafe fn nsstring_to_rust(ns_str: *mut AnyObject) -> Option<String> {
    if ns_str.is_null() {
        return None;
    }
    let utf8: *const std::ffi::c_char = msg_send![ns_str, UTF8String];
    if utf8.is_null() {
        return None;
    }
    Some(
        std::ffi::CStr::from_ptr(utf8)
            .to_string_lossy()
            .into_owned(),
    )
}

unsafe fn ax_attr(el: AXUIElementRef, attr: &str) -> Option<CFTypeRef> {
    let key = CFString::new(attr);
    let mut out: CFTypeRef = ptr::null();
    let err = AXUIElementCopyAttributeValue(el, key.as_concrete_TypeRef(), &mut out);
    if err == 0 && !out.is_null() {
        Some(out)
    } else {
        None
    }
}

unsafe fn ax_string(el: AXUIElementRef, attr: &str) -> Option<String> {
    let val = ax_attr(el, attr)?;
    let res = if CFGetTypeID(val) == CFStringGetTypeID() {
        let cf_str = CFString::wrap_under_get_rule(val as CFStringRef);
        Some(cf_str.to_string())
    } else {
        None
    };
    CFRelease(val);
    res
}

unsafe fn ax_bool(el: AXUIElementRef, attr: &str) -> bool {
    let Some(val) = ax_attr(el, attr) else {
        return false;
    };
    let res = if CFGetTypeID(val) == CFBooleanGetTypeID() {
        CFBooleanGetValue(val as CFBooleanRef)
    } else {
        false
    };
    CFRelease(val);
    res
}

unsafe fn ax_rect(el: AXUIElementRef) -> Option<Rect> {
    let pos_ref = ax_attr(el, "AXPosition")?;
    let mut pt = CGPoint::new(0.0, 0.0);
    let ok_pos = AXValueGetValue(
        pos_ref as AXValueRef,
        K_AX_VALUE_CGPOINT_TYPE,
        &mut pt as *mut CGPoint as *mut c_void,
    );
    CFRelease(pos_ref);
    if !ok_pos {
        return None;
    }

    let size_ref = ax_attr(el, "AXSize")?;
    let mut sz = CGSize::new(0.0, 0.0);
    let ok_size = AXValueGetValue(
        size_ref as AXValueRef,
        K_AX_VALUE_CGSIZE_TYPE,
        &mut sz as *mut CGSize as *mut c_void,
    );
    CFRelease(size_ref);
    if !ok_size {
        return None;
    }

    let rect = Rect::new(pt.x as f32, pt.y as f32, sz.width as f32, sz.height as f32);
    if rect.is_valid() {
        Some(rect)
    } else {
        None
    }
}

unsafe fn focused_window_title(pid: i32) -> Option<String> {
    if pid <= 0 || !AXIsProcessTrusted() {
        return None;
    }
    let app_el = AXUIElementCreateApplication(pid);
    if app_el.is_null() {
        return None;
    }
    let win = ax_attr(app_el, "AXFocusedWindow");
    CFRelease(app_el as CFTypeRef);
    let win = win?;
    let title = ax_string(win as AXUIElementRef, "AXTitle");
    CFRelease(win);
    title
}

fn is_interactive_role(role: &str) -> bool {
    matches!(
        role,
        "AXButton"
            | "AXTextField"
            | "AXTextArea"
            | "AXSecureTextField"
            | "AXLink"
            | "AXCheckBox"
            | "AXRadioButton"
            | "AXPopUpButton"
            | "AXComboBox"
            | "AXMenuItem"
            | "AXMenuButton"
            | "AXTab"
            | "AXSlider"
            | "AXSearchField"
    )
}

#[async_trait]
impl PlatformBackend for MacPlatform {
    fn check_permissions(&self) -> PermissionStatus {
        let screen = unsafe { CGPreflightScreenCaptureAccess() };
        let ax = unsafe { AXIsProcessTrusted() };
        let mut notes = Vec::new();
        if !screen {
            notes.push("Grant Screen Recording to your terminal app in System Preferences -> Security & Privacy -> Privacy (or System Settings -> Privacy & Security)".into());
        }
        if !ax {
            notes.push("Grant Accessibility to your terminal app in System Preferences -> Security & Privacy -> Privacy (or System Settings -> Privacy & Security)".into());
        }
        PermissionStatus {
            screen_recording: screen,
            accessibility: ax,
            notes,
        }
    }

    fn display_info(&self) -> Result<DisplayInfo> {
        unsafe {
            let main = CGMainDisplayID();
            let bounds = CGDisplayBounds(main);
            let logical_width = bounds.size.width.max(1.0) as u32;
            let logical_height = bounds.size.height.max(1.0) as u32;
            // Measure pixel backing ratio cheaply
            let img = CGDisplayCreateImage(main);
            let backing_scale = if !img.is_null() {
                let px_w = CGImageGetWidth(img) as f32;
                CGImageRelease(img);
                (px_w / logical_width as f32).max(1.0)
            } else {
                2.0
            };
            Ok(DisplayInfo {
                logical_width,
                logical_height,
                backing_scale,
            })
        }
    }

    fn capture_screen(&self) -> Result<ScreenFrame> {
        // Hardware-accelerated CoreGraphics downscale directly to logical resolution
        // (<= 1600px wide), ~15-25ms instead of a 5M-pixel Retina BGRA loop.
        capture_display_scaled(None)
    }

    fn capture_settle_frame(&self) -> Result<ScreenFrame> {
        // Ultra-fast 64x40 settle-diff frame (< 5ms, zero 20MB allocation).
        capture_display_scaled(Some((64, 40)))
    }

    fn active_window(&self) -> Result<WindowInfo> {
        Ok(Self::frontmost_app_info())
    }

    fn extract_ax_tree(&self, max_elements: usize) -> Result<Vec<AxElement>> {
        unsafe {
            if !AXIsProcessTrusted() {
                return Ok(Vec::new());
            }
            let sys = AXUIElementCreateSystemWide();
            if sys.is_null() {
                return Ok(Vec::new());
            }
            let app = ax_attr(sys, "AXFocusedApplication");
            CFRelease(sys as CFTypeRef);
            let Some(app) = app else {
                return Ok(Vec::new());
            };

            let root = ax_attr(app as AXUIElementRef, "AXFocusedWindow").unwrap_or(app);
            if root != app {
                CFRelease(app);
            }

            let mut results = Vec::new();
            let mut queue: VecDeque<(AXUIElementRef, usize)> = VecDeque::new();
            queue.push_back((root as AXUIElementRef, 0));

            let mut owned_refs: Vec<CFTypeRef> = vec![root];

            while let Some((el, depth)) = queue.pop_front() {
                if results.len() >= max_elements {
                    break;
                }
                let role = ax_string(el, "AXRole").unwrap_or_default();
                if is_interactive_role(&role) {
                    if let Some(bounds) = ax_rect(el) {
                        let is_secure = role == "AXSecureTextField";
                        let label = ax_string(el, "AXTitle")
                            .or_else(|| ax_string(el, "AXDescription"))
                            .or_else(|| ax_string(el, "AXPlaceholderValue"))
                            .or_else(|| ax_string(el, "AXHelp"))
                            .unwrap_or_default();
                        let value = if is_secure {
                            None
                        } else {
                            ax_string(el, "AXValue")
                        };
                        let is_focused = ax_bool(el, "AXFocused");
                        let id = (results.len() + 1) as u32;
                        results.push(AxElement {
                            id,
                            role,
                            label,
                            value,
                            bounds,
                            is_secure,
                            is_focused,
                        });
                    }
                }

                if depth < 7 {
                    if let Some(children_ref) = ax_attr(el, "AXChildren") {
                        if CFGetTypeID(children_ref) == CFArrayGetTypeID() {
                            let arr = children_ref as CFArrayRef;
                            let count = CFArrayGetCount(arr);
                            for i in 0..count.min(48) {
                                let child = CFArrayGetValueAtIndex(arr, i);
                                if !child.is_null() {
                                    queue.push_back((child as AXUIElementRef, depth + 1));
                                }
                            }
                        }
                        owned_refs.push(children_ref);
                    }
                }
            }

            for r in owned_refs {
                CFRelease(r);
            }
            Ok(results)
        }
    }

    async fn move_cursor(&self, to: Point, speed: CursorSpeed) -> Result<()> {
        let duration_ms = speed.move_duration_ms();
        if duration_ms == 0 {
            unsafe {
                let src = CGEventSourceCreate(1);
                let ev = CGEventCreateMouseEvent(
                    src,
                    K_CG_EVENT_MOUSE_MOVED,
                    CGPoint::new(to.x as f64, to.y as f64),
                    0,
                );
                Self::post_tagged_event(ev);
                if !src.is_null() {
                    CFRelease(src);
                }
            }
            return Ok(());
        }

        let start = Self::current_cursor();
        let steps = (duration_ms / 16).max(4);
        for i in 1..=steps {
            let t = i as f32 / steps as f32;
            // Smoothstep easing
            let ease = t * t * (3.0 - 2.0 * t);
            let cur = Point::new(
                start.x + (to.x - start.x) * ease,
                start.y + (to.y - start.y) * ease,
            );
            unsafe {
                let src = CGEventSourceCreate(1);
                let ev = CGEventCreateMouseEvent(
                    src,
                    K_CG_EVENT_MOUSE_MOVED,
                    CGPoint::new(cur.x as f64, cur.y as f64),
                    0,
                );
                Self::post_tagged_event(ev);
                if !src.is_null() {
                    CFRelease(src);
                }
            }
            tokio::time::sleep(Duration::from_millis(duration_ms / steps)).await;
        }
        Ok(())
    }

    async fn click(
        &self,
        at: Point,
        button: MouseButton,
        count: u8,
        speed: CursorSpeed,
    ) -> Result<()> {
        self.move_cursor(at, speed).await?;
        let (down_ty, up_ty, btn_code) = match button {
            MouseButton::Left => (K_CG_EVENT_LEFT_MOUSE_DOWN, K_CG_EVENT_LEFT_MOUSE_UP, 0),
            MouseButton::Right => (K_CG_EVENT_RIGHT_MOUSE_DOWN, K_CG_EVENT_RIGHT_MOUSE_UP, 1),
            MouseButton::Middle => (K_CG_EVENT_OTHER_MOUSE_DOWN, K_CG_EVENT_OTHER_MOUSE_UP, 2),
        };
        for c in 1..=count.max(1) {
            unsafe {
                let src = CGEventSourceCreate(1);
                let pt = CGPoint::new(at.x as f64, at.y as f64);
                let down = CGEventCreateMouseEvent(src, down_ty, pt, btn_code);
                let up = CGEventCreateMouseEvent(src, up_ty, pt, btn_code);
                if !down.is_null() {
                    CGEventSetIntegerValueField(down, 1 /* kCGMouseEventClickState */, c as i64);
                    Self::post_tagged_event(down);
                }
                if !up.is_null() {
                    CGEventSetIntegerValueField(up, 1, c as i64);
                    Self::post_tagged_event(up);
                }
                if !src.is_null() {
                    CFRelease(src);
                }
            }
            if c < count {
                tokio::time::sleep(Duration::from_millis(45)).await;
            }
        }
        Ok(())
    }

    async fn type_text(&self, text: &str) -> Result<()> {
        let utf16: Vec<u16> = text.encode_utf16().collect();
        // Chunk Unicode payloads into <= 16 UTF-16 code units for macOS reliability
        for chunk in utf16.chunks(16) {
            unsafe {
                let src = CGEventSourceCreate(1);
                let down = CGEventCreateKeyboardEvent(src, 0, true);
                let up = CGEventCreateKeyboardEvent(src, 0, false);
                if !down.is_null() {
                    CGEventKeyboardSetUnicodeString(down, chunk.len(), chunk.as_ptr());
                    Self::post_tagged_event(down);
                }
                if !up.is_null() {
                    CGEventKeyboardSetUnicodeString(up, chunk.len(), chunk.as_ptr());
                    Self::post_tagged_event(up);
                }
                if !src.is_null() {
                    CFRelease(src);
                }
            }
            tokio::time::sleep(Duration::from_millis(8)).await;
        }
        Ok(())
    }

    async fn press_hotkey(&self, keys: &[String]) -> Result<()> {
        let mut flags: u64 = 0;
        let mut primary_key: Option<u16> = None;

        for k in keys {
            match k.to_ascii_lowercase().as_str() {
                "cmd" | "command" | "super" | "meta" => flags |= K_CG_EVENT_FLAG_MASK_COMMAND,
                "shift" => flags |= K_CG_EVENT_FLAG_MASK_SHIFT,
                "ctrl" | "control" => flags |= K_CG_EVENT_FLAG_MASK_CONTROL,
                "alt" | "opt" | "option" => flags |= K_CG_EVENT_FLAG_MASK_ALTERNATE,
                other => {
                    primary_key = key_name_to_macos_keycode(other);
                }
            }
        }

        let Some(vk) = primary_key else {
            bail!("No primary key recognized in hotkey: {:?}", keys);
        };

        unsafe {
            let src = CGEventSourceCreate(1);
            let down = CGEventCreateKeyboardEvent(src, vk, true);
            let up = CGEventCreateKeyboardEvent(src, vk, false);
            if !down.is_null() {
                CGEventSetFlags(down, flags);
                Self::post_tagged_event(down);
            }
            if !up.is_null() {
                CGEventSetFlags(up, flags);
                Self::post_tagged_event(up);
            }
            if !src.is_null() {
                CFRelease(src);
            }
        }
        Ok(())
    }

    async fn scroll(&self, at: Point, dx: f32, dy: f32) -> Result<()> {
        self.move_cursor(at, CursorSpeed::Instant).await?;
        unsafe {
            let src = CGEventSourceCreate(1);
            let ev = CGEventCreateScrollWheelEvent(src, 0 /* pixel */, 2, dy as i32, dx as i32);
            Self::post_tagged_event(ev);
            if !src.is_null() {
                CFRelease(src);
            }
        }
        Ok(())
    }

    fn open_app(&self, app_name: &str) -> Result<()> {
        let status = Command::new("open").arg("-a").arg(app_name).status()?;
        if !status.success() {
            bail!("`open -a {}` exited with {}", app_name, status);
        }
        Ok(())
    }

    fn start_input_guard(
        &self,
        takeover_px: f32,
        double_esc_ms: u64,
    ) -> Result<Arc<dyn InputGuardHandle>> {
        let (tx, _) = broadcast::channel(32);
        let active = Arc::new(AtomicBool::new(false));
        let armed = Arc::new(AtomicBool::new(false));
        let run_loop_slot: Arc<Mutex<Option<usize>>> = Arc::new(Mutex::new(None));
        let tap_slot: Arc<Mutex<Option<usize>>> = Arc::new(Mutex::new(None));

        let active_thread = active.clone();
        let armed_thread = armed.clone();
        let run_loop_thread = run_loop_slot.clone();
        let tap_thread = tap_slot.clone();
        let tx_thread = tx.clone();

        std::thread::spawn(move || unsafe {
            let ctx = Box::new(TapContext {
                tx: tx_thread,
                armed: armed_thread,
                takeover_px,
                double_esc_ms,
                last_mouse: Mutex::new(None),
                last_esc: Mutex::new(None),
            });
            let ctx_ptr = Box::into_raw(ctx);
            let mask: u64 = (1 << K_CG_EVENT_MOUSE_MOVED)
                | (1 << K_CG_EVENT_LEFT_MOUSE_DOWN)
                | (1 << K_CG_EVENT_RIGHT_MOUSE_DOWN)
                | (1 << K_CG_EVENT_KEY_DOWN);

            // Listen-only tap (options = 1) never stalls system input
            let tap = CGEventTapCreate(1, 0, 1, mask, event_tap_cb, ctx_ptr as *mut c_void);
            if tap.is_null() {
                drop(Box::from_raw(ctx_ptr));
                return;
            }
            let source = CFMachPortCreateRunLoopSource(ptr::null(), tap, 0);
            if source.is_null() {
                CFRelease(tap as CFTypeRef);
                drop(Box::from_raw(ctx_ptr));
                return;
            }
            let rl = CFRunLoopGetCurrent();
            CFRetain(rl as CFTypeRef);
            CFRunLoopAddSource(rl, source, kCFRunLoopCommonModes);
            CGEventTapEnable(tap, true);

            *run_loop_thread.lock() = Some(rl as usize);
            *tap_thread.lock() = Some(tap as usize);
            active_thread.store(true, Ordering::Relaxed);

            CFRunLoopRun();

            // Guard dropped: cleanly release CoreFoundation objects and TapContext!
            CGEventTapEnable(tap, false);
            CFRelease(source as CFTypeRef);
            CFRelease(tap as CFTypeRef);
            drop(Box::from_raw(ctx_ptr));
        });

        Ok(Arc::new(MacInputGuard {
            tx,
            active,
            armed,
            run_loop: run_loop_slot,
            tap: tap_slot,
        }))
    }
}

fn capture_display_scaled(forced_size: Option<(usize, usize)>) -> Result<ScreenFrame> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let window = MacPlatform::frontmost_app_info();

    unsafe {
        let main = CGMainDisplayID();
        let bounds = CGDisplayBounds(main);
        let logical_w = bounds.size.width.max(1.0) as u32;
        let logical_h = bounds.size.height.max(1.0) as u32;

        let cg_img = CGDisplayCreateImage(main);
        if cg_img.is_null() {
            bail!("CGDisplayCreateImage returned null (check Screen Recording permission)");
        }

        let px_w = CGImageGetWidth(cg_img).max(1);
        let (dst_w, dst_h) = match forced_size {
            Some((fw, fh)) => (fw.max(1), fh.max(1)),
            None => {
                let target_w = (logical_w as usize).min(1440).max(1);
                let target_h = ((logical_h as usize * target_w) / logical_w as usize).max(1);
                (target_w, target_h)
            }
        };

        let cs = CGColorSpaceCreateDeviceRGB();
        let mut rgba = vec![0u8; dst_w * dst_h * 4];
        let ctx = if !cs.is_null() {
            CGBitmapContextCreate(
                rgba.as_mut_ptr() as *mut c_void,
                dst_w,
                dst_h,
                8,
                dst_w * 4,
                cs,
                K_CG_BITMAP_RGBA8,
            )
        } else {
            ptr::null_mut()
        };

        if ctx.is_null() {
            if !cs.is_null() {
                CGColorSpaceRelease(cs);
            }
            CGImageRelease(cg_img);
            bail!("CGBitmapContextCreate returned null");
        }

        CGContextSetInterpolationQuality(ctx, K_CG_INTERPOLATION_LOW);
        CGContextDrawImage(
            ctx,
            CGRect::new(&CGPoint::new(0.0, 0.0), &core_graphics::geometry::CGSize::new(dst_w as f64, dst_h as f64)),
            cg_img,
        );
        CGContextRelease(ctx);
        CGColorSpaceRelease(cs);
        CGImageRelease(cg_img);

        let image = RgbaImage::from_raw(dst_w as u32, dst_h as u32, rgba)
            .ok_or_else(|| anyhow::anyhow!("failed to construct RgbaImage"))?;
        let backing_scale = (px_w as f32 / logical_w as f32).max(1.0);

        Ok(ScreenFrame {
            image,
            display: DisplayInfo {
                logical_width: logical_w,
                logical_height: logical_h,
                backing_scale,
            },
            window,
            captured_at_ms: now,
        })
    }
}

fn key_name_to_macos_keycode(name: &str) -> Option<u16> {
    Some(match name {
        "a" => 0x00,
        "s" => 0x01,
        "d" => 0x02,
        "f" => 0x03,
        "h" => 0x04,
        "g" => 0x05,
        "z" => 0x06,
        "x" => 0x07,
        "c" => 0x08,
        "v" => 0x09,
        "b" => 0x0B,
        "q" => 0x0C,
        "w" => 0x0D,
        "e" => 0x0E,
        "r" => 0x0F,
        "y" => 0x10,
        "t" => 0x11,
        "1" => 0x12,
        "2" => 0x13,
        "3" => 0x14,
        "4" => 0x15,
        "6" => 0x16,
        "5" => 0x17,
        "=" => 0x18,
        "9" => 0x19,
        "7" => 0x1A,
        "-" => 0x1B,
        "8" => 0x1C,
        "0" => 0x1D,
        "]" => 0x1E,
        "o" => 0x1F,
        "u" => 0x20,
        "[" => 0x21,
        "i" => 0x22,
        "p" => 0x23,
        "return" | "enter" => 0x24,
        "l" => 0x25,
        "j" => 0x26,
        "k" => 0x28,
        "n" => 0x2D,
        "m" => 0x2E,
        "tab" => 0x30,
        "space" => 0x31,
        "backspace" | "delete" => 0x33,
        "esc" | "escape" => 0x35,
        "left" => 0x7B,
        "right" => 0x7C,
        "down" => 0x7D,
        "up" => 0x7E,
        _ => return None,
    })
}
