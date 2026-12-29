#![allow(non_snake_case, non_camel_case_types, dead_code)]

use std::ffi::c_void;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use async_trait::async_trait;
use image::{imageops::FilterType, DynamicImage, RgbaImage};
use tokio::sync::broadcast;
use tokiyofall_core::{AxElement, CursorSpeed, DisplayInfo, MouseButton, Point, WindowInfo};

use crate::windows_support::{normalize_windows_app_target, parse_uia_elements_json, win32_vk_for_key};
use crate::{InputGuardHandle, PermissionStatus, PlatformBackend, ScreenFrame, TakeoverEvent};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const SM_CXSCREEN: i32 = 0;
const SM_CYSCREEN: i32 = 1;
const SRCCOPY: u32 = 0x00CC_0020;
const BI_RGB: u32 = 0;
const DIB_RGB_COLORS: u32 = 0;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const LOGPIXELSX: i32 = 88;

const INPUT_MOUSE: u32 = 0;
const INPUT_KEYBOARD: u32 = 1;
const MOUSEEVENTF_MOVE: u32 = 0x0001;
const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
const MOUSEEVENTF_RIGHTDOWN: u32 = 0x0008;
const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
const MOUSEEVENTF_MIDDLEDOWN: u32 = 0x0020;
const MOUSEEVENTF_MIDDLEUP: u32 = 0x0040;
const MOUSEEVENTF_WHEEL: u32 = 0x0800;
const MOUSEEVENTF_HWHEEL: u32 = 0x1000;
const MOUSEEVENTF_ABSOLUTE: u32 = 0x8000;
const KEYEVENTF_KEYUP: u32 = 0x0002;
const KEYEVENTF_UNICODE: u32 = 0x0004;
const VK_ESCAPE: i32 = 0x1B;

#[repr(C)]
#[derive(Clone, Copy)]
struct POINT {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BITMAPINFOHEADER {
    biSize: u32,
    biWidth: i32,
    biHeight: i32,
    biPlanes: u16,
    biBitCount: u16,
    biCompression: u32,
    biSizeImage: u32,
    biXPelsPerMeter: i32,
    biYPelsPerMeter: i32,
    biClrUsed: u32,
    biClrImportant: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BITMAPINFO {
    bmiHeader: BITMAPINFOHEADER,
    bmiColors: [u32; 1],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MOUSEINPUT {
    dx: i32,
    dy: i32,
    mouseData: u32,
    dwFlags: u32,
    time: u32,
    dwExtraInfo: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KEYBDINPUT {
    wVk: u16,
    wScan: u16,
    dwFlags: u32,
    time: u32,
    dwExtraInfo: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct HARDWAREINPUT {
    uMsg: u32,
    wParamL: u16,
    wParamH: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
union INPUT_U {
    mi: MOUSEINPUT,
    ki: KEYBDINPUT,
    hi: HARDWAREINPUT,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct INPUT {
    type_: u32,
    u: INPUT_U,
}

const _: () = assert!(size_of::<BITMAPINFOHEADER>() == 40);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<INPUT>() == 40);

#[link(name = "user32")]
extern "system" {
    fn SetProcessDPIAware() -> i32;
    fn GetSystemMetrics(nIndex: i32) -> i32;
    fn GetDC(hWnd: isize) -> isize;
    fn ReleaseDC(hWnd: isize, hDC: isize) -> i32;
    fn GetForegroundWindow() -> isize;
    fn GetWindowTextW(hWnd: isize, lpString: *mut u16, nMaxCount: i32) -> i32;
    fn GetWindowThreadProcessId(hWnd: isize, lpdwProcessId: *mut u32) -> u32;
    fn GetCursorPos(lpPoint: *mut POINT) -> i32;
    fn SendInput(cInputs: u32, pInputs: *const INPUT, cbSize: i32) -> u32;
    fn GetAsyncKeyState(vKey: i32) -> i16;
}

#[link(name = "gdi32")]
extern "system" {
    fn CreateCompatibleDC(hdc: isize) -> isize;
    fn DeleteDC(hdc: isize) -> i32;
    fn CreateDIBSection(
        hdc: isize,
        pbmi: *const BITMAPINFO,
        usage: u32,
        ppvBits: *mut *mut c_void,
        hSection: isize,
        offset: u32,
    ) -> isize;
    fn SelectObject(hdc: isize, h: isize) -> isize;
    fn DeleteObject(ho: isize) -> i32;
    fn BitBlt(
        hdc: isize,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        hdcSrc: isize,
        x1: i32,
        y1: i32,
        rop: u32,
    ) -> i32;
    fn GetDeviceCaps(hdc: isize, index: i32) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(dwDesiredAccess: u32, bInheritHandle: i32, dwProcessId: u32) -> isize;
    fn CloseHandle(hObject: isize) -> i32;
    fn QueryFullProcessImageNameW(
        hProcess: isize,
        dwFlags: u32,
        lpExeName: *mut u16,
        lpdwSize: *mut u32,
    ) -> i32;
}

pub struct WindowsPlatform;

impl WindowsPlatform {
    pub fn new() -> Self {
        unsafe {
            let _ = SetProcessDPIAware();
        }
        Self
    }
}

impl Default for WindowsPlatform {
    fn default() -> Self {
        Self::new()
    }
}

pub struct WindowsInputGuard {
    tx: broadcast::Sender<TakeoverEvent>,
    active: Arc<AtomicBool>,
    armed: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl Drop for WindowsInputGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.active.store(false, Ordering::Relaxed);
    }
}

impl InputGuardHandle for WindowsInputGuard {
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

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn current_display_metrics() -> Result<(DisplayInfo, i32, i32)> {
    unsafe {
        let _ = SetProcessDPIAware();
        let px_w = GetSystemMetrics(SM_CXSCREEN).max(640);
        let px_h = GetSystemMetrics(SM_CYSCREEN).max(480);
        let dc = GetDC(0);
        let dpi = if dc != 0 {
            let d = GetDeviceCaps(dc, LOGPIXELSX);
            ReleaseDC(0, dc);
            d.max(96) as f32
        } else {
            96.0
        };
        let scale = (dpi / 96.0).max(1.0);
        let disp = DisplayInfo {
            logical_width: ((px_w as f32) / scale).round() as u32,
            logical_height: ((px_h as f32) / scale).round() as u32,
            backing_scale: scale,
        };
        Ok((disp, px_w, px_h))
    }
}

fn current_display_info() -> Result<DisplayInfo> {
    Ok(current_display_metrics()?.0)
}

fn capture_desktop_rgba() -> Result<(RgbaImage, DisplayInfo)> {
    let (disp, w, h) = current_display_metrics()?;

    unsafe {
        let screen_dc = GetDC(0);
        if screen_dc == 0 {
            bail!("GetDC(0) returned null");
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc == 0 {
            ReleaseDC(0, screen_dc);
            bail!("CreateCompatibleDC failed");
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [0],
        };

        let mut bits: *mut c_void = std::ptr::null_mut();
        let hbmp = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, 0, 0);
        if hbmp == 0 || bits.is_null() {
            DeleteDC(mem_dc);
            ReleaseDC(0, screen_dc);
            bail!("CreateDIBSection failed");
        }

        let old = SelectObject(mem_dc, hbmp);
        let blt_ok = BitBlt(mem_dc, 0, 0, w, h, screen_dc, 0, 0, SRCCOPY);
        let total_bytes = (w as usize) * (h as usize) * 4;
        let mut rgba = vec![0u8; total_bytes];
        if blt_ok != 0 {
            let src = std::slice::from_raw_parts(bits as *const u8, total_bytes);
            for (dst_px, src_px) in rgba.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                dst_px[0] = src_px[2]; // R
                dst_px[1] = src_px[1]; // G
                dst_px[2] = src_px[0]; // B
                dst_px[3] = 255;       // A
            }
        }

        SelectObject(mem_dc, old);
        DeleteObject(hbmp);
        DeleteDC(mem_dc);
        ReleaseDC(0, screen_dc);

        if blt_ok == 0 {
            bail!("BitBlt screen capture failed");
        }

        let img = RgbaImage::from_raw(w as u32, h as u32, rgba)
            .ok_or_else(|| anyhow::anyhow!("Invalid RGBA buffer dimensions"))?;
        Ok((img, disp))
    }
}

fn send_mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: u32) {
    let input = INPUT {
        type_: INPUT_MOUSE,
        u: INPUT_U {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        SendInput(1, &input, size_of::<INPUT>() as i32);
    }
}

fn to_abs_coords(pt: Point, disp: &DisplayInfo) -> (i32, i32) {
    let norm_x = ((pt.x / (disp.logical_width.saturating_sub(1).max(1) as f32)) * 65535.0)
        .clamp(0.0, 65535.0) as i32;
    let norm_y = ((pt.y / (disp.logical_height.saturating_sub(1).max(1) as f32)) * 65535.0)
        .clamp(0.0, 65535.0) as i32;
    (norm_x, norm_y)
}

fn query_foreground_window() -> WindowInfo {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd == 0 {
            return WindowInfo::default();
        }
        let mut title_buf = [0u16; 512];
        let tlen = GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32);
        let title = if tlen > 0 {
            String::from_utf16_lossy(&title_buf[..tlen as usize])
        } else {
            String::new()
        };

        let mut pid: u32 = 0;
        let _ = GetWindowThreadProcessId(hwnd, &mut pid);
        let mut app_name = String::new();
        let mut bundle_id = String::new();
        if pid != 0 {
            let hproc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if hproc != 0 {
                let mut exe_buf = [0u16; 520];
                let mut len = exe_buf.len() as u32;
                if QueryFullProcessImageNameW(hproc, 0, exe_buf.as_mut_ptr(), &mut len) != 0
                    && len > 0
                {
                    let full = String::from_utf16_lossy(&exe_buf[..len as usize]);
                    let p = std::path::Path::new(&full);
                    app_name = p
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string();
                    bundle_id = p
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                }
                CloseHandle(hproc);
            }
        }

        WindowInfo {
            app_name,
            bundle_id,
            title,
            pid: pid as i32,
        }
    }
}

#[async_trait]
impl PlatformBackend for WindowsPlatform {
    fn check_permissions(&self) -> PermissionStatus {
        PermissionStatus {
            screen_recording: true,
            accessibility: true,
            notes: vec![],
        }
    }

    fn display_info(&self) -> Result<DisplayInfo> {
        current_display_info()
    }

    fn capture_screen(&self) -> Result<ScreenFrame> {
        let (img, disp) = capture_desktop_rgba()?;
        let final_img = if disp.backing_scale > 1.01 {
            DynamicImage::ImageRgba8(img)
                .resize_exact(disp.logical_width, disp.logical_height, FilterType::Triangle)
                .to_rgba8()
        } else {
            img
        };
        Ok(ScreenFrame {
            image: final_img,
            display: disp,
            window: query_foreground_window(),
            captured_at_ms: epoch_ms(),
        })
    }

    fn capture_settle_frame(&self) -> Result<ScreenFrame> {
        let (img, disp) = capture_desktop_rgba()?;
        let small = DynamicImage::ImageRgba8(img)
            .resize_exact(64, 40, FilterType::Nearest)
            .to_rgba8();
        Ok(ScreenFrame {
            image: small,
            display: disp,
            window: WindowInfo::default(),
            captured_at_ms: epoch_ms(),
        })
    }

    fn active_window(&self) -> Result<WindowInfo> {
        Ok(query_foreground_window())
    }

    fn extract_ax_tree(&self, max_elements: usize) -> Result<Vec<AxElement>> {
        let disp = current_display_info()?;
        let script = format!(
            "Add-Type -AssemblyName UIAutomationClient,UIAutomationTypes; \
             Add-Type 'using System; using System.Runtime.InteropServices; public class W {{ [DllImport(\"user32.dll\")] public static extern IntPtr GetForegroundWindow(); }}'; \
             $h=[W]::GetForegroundWindow(); \
             if ($h -eq [IntPtr]::Zero) {{ '[]'; exit }}; \
             $root=[System.Windows.Automation.AutomationElement]::FromHandle($h); \
             $cond=[System.Windows.Automation.Condition]::TrueCondition; \
             $all=$root.FindAll([System.Windows.Automation.TreeScope]::Descendants, $cond); \
             $res=@(); \
             for($i=0; $i -lt $all.Count -and $res.Count -lt {max_elements}; $i++){{ \
               try {{ \
                 $el=$all.Item($i); $c=$el.Current; \
                 if($c.IsOffscreen){{continue}}; \
                 $r=$c.BoundingRectangle; \
                 if($r.IsEmpty -or $r.Width -lt 4 -or $r.Height -lt 4){{continue}}; \
                 $ctrl=$c.ControlType.ProgrammaticName -replace 'ControlType\\.',''; \
                 if(@('Button','Edit','ComboBox','MenuItem','TabItem','CheckBox','RadioButton','Hyperlink','ListItem') -notcontains $ctrl){{continue}}; \
                 $res += [PSCustomObject]@{{role=$ctrl;title=$c.Name;value=$null;x=$r.X;y=$r.Y;w=$r.Width;h=$r.Height;enabled=$c.IsEnabled;focused=$c.HasKeyboardFocus;secure=$c.IsPassword}}; \
               }} catch {{}} \
             }}; \
             ConvertTo-Json -Compress -InputObject $res"
        );
        let out = Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                &script,
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        match out {
            Ok(res) if res.status.success() => {
                let raw = String::from_utf8_lossy(&res.stdout);
                Ok(parse_uia_elements_json(&raw, disp.backing_scale, max_elements))
            }
            _ => Ok(Vec::new()),
        }
    }

    async fn move_cursor(&self, to: Point, speed: CursorSpeed) -> Result<()> {
        let disp = current_display_info()?;
        let steps = match speed {
            CursorSpeed::Instant => 1,
            CursorSpeed::Fast => 8,
            CursorSpeed::Smooth => 16,
        };
        let mut cur = POINT { x: 0, y: 0 };
        unsafe {
            let _ = GetCursorPos(&mut cur);
        }
        let start_x = (cur.x as f32) / disp.backing_scale;
        let start_y = (cur.y as f32) / disp.backing_scale;
        for step in 1..=steps {
            let t = (step as f32) / (steps as f32);
            let p = Point::new(start_x + (to.x - start_x) * t, start_y + (to.y - start_y) * t);
            let (ax, ay) = to_abs_coords(p, &disp);
            send_mouse_input(ax, ay, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE);
            if steps > 1 {
                tokio::time::sleep(Duration::from_millis(6)).await;
            }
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
        let disp = current_display_info()?;
        let (ax, ay) = to_abs_coords(at, &disp);
        let (down_f, up_f) = match button {
            MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
            MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
            MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        };
        for _ in 0..count.max(1) {
            send_mouse_input(ax, ay, 0, MOUSEEVENTF_ABSOLUTE | down_f);
            send_mouse_input(ax, ay, 0, MOUSEEVENTF_ABSOLUTE | up_f);
            if count > 1 {
                tokio::time::sleep(Duration::from_millis(28)).await;
            }
        }
        Ok(())
    }

    async fn type_text(&self, text: &str) -> Result<()> {
        let mut inputs = Vec::new();
        for unit in std::ffi::OsStr::new(text).encode_wide() {
            inputs.push(INPUT {
                type_: INPUT_KEYBOARD,
                u: INPUT_U {
                    ki: KEYBDINPUT {
                        wVk: 0,
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
            inputs.push(INPUT {
                type_: INPUT_KEYBOARD,
                u: INPUT_U {
                    ki: KEYBDINPUT {
                        wVk: 0,
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        if !inputs.is_empty() {
            unsafe {
                SendInput(inputs.len() as u32, inputs.as_ptr(), size_of::<INPUT>() as i32);
            }
        }
        Ok(())
    }

    async fn press_hotkey(&self, keys: &[String]) -> Result<()> {
        let mut vks = Vec::new();
        for k in keys {
            if let Some(vk) = win32_vk_for_key(k) {
                vks.push(vk);
            }
        }
        if vks.is_empty() {
            return Ok(());
        }
        let mut inputs = Vec::with_capacity(vks.len() * 2);
        for &vk in &vks {
            inputs.push(INPUT {
                type_: INPUT_KEYBOARD,
                u: INPUT_U {
                    ki: KEYBDINPUT {
                        wVk: vk,
                        wScan: 0,
                        dwFlags: 0,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        for &vk in vks.iter().rev() {
            inputs.push(INPUT {
                type_: INPUT_KEYBOARD,
                u: INPUT_U {
                    ki: KEYBDINPUT {
                        wVk: vk,
                        wScan: 0,
                        dwFlags: KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        unsafe {
            SendInput(inputs.len() as u32, inputs.as_ptr(), size_of::<INPUT>() as i32);
        }
        Ok(())
    }

    async fn scroll(&self, at: Point, dx: f32, dy: f32) -> Result<()> {
        self.move_cursor(at, CursorSpeed::Instant).await?;
        let disp = current_display_info()?;
        let (ax, ay) = to_abs_coords(at, &disp);
        if dy.abs() > 0.1 {
            let delta = (dy * 24.0).round() as i32 as u32;
            send_mouse_input(ax, ay, delta, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_WHEEL);
        }
        if dx.abs() > 0.1 {
            let delta = (dx * 24.0).round() as i32 as u32;
            send_mouse_input(ax, ay, delta, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_HWHEEL);
        }
        Ok(())
    }

    fn open_app(&self, app_name: &str) -> Result<()> {
        let target = normalize_windows_app_target(app_name);
        let status = Command::new("cmd")
            .args(["/C", "start", "", &target])
            .creation_flags(CREATE_NO_WINDOW)
            .status()?;
        if !status.success() {
            bail!("Failed to launch Windows app '{}'", target);
        }
        Ok(())
    }

    fn start_input_guard(
        &self,
        takeover_px: f32,
        double_esc_ms: u64,
    ) -> Result<Arc<dyn InputGuardHandle>> {
        let (tx, _) = broadcast::channel(32);
        let active = Arc::new(AtomicBool::new(true));
        let armed = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));

        let tx_c = tx.clone();
        let active_c = active.clone();
        let armed_c = armed.clone();
        let stop_c = stop.clone();

        thread::spawn(move || {
            let mut last_pt = POINT { x: 0, y: 0 };
            unsafe {
                let _ = GetCursorPos(&mut last_pt);
            }
            let mut esc_down_prev = false;
            let mut last_esc_at: Option<Instant> = None;

            while !stop_c.load(Ordering::Relaxed) {
                let esc_down = unsafe { (GetAsyncKeyState(VK_ESCAPE) as u16 & 0x8000) != 0 };
                if esc_down && !esc_down_prev {
                    let now = Instant::now();
                    if let Some(prev) = last_esc_at {
                        if now.duration_since(prev).as_millis() as u64 <= double_esc_ms {
                            let _ = tx_c.send(TakeoverEvent::EmergencyStop);
                            last_esc_at = None;
                        } else {
                            last_esc_at = Some(now);
                        }
                    } else {
                        last_esc_at = Some(now);
                    }
                }
                esc_down_prev = esc_down;

                let mut cur = POINT { x: 0, y: 0 };
                unsafe {
                    let _ = GetCursorPos(&mut cur);
                }
                let dx = (cur.x - last_pt.x) as f32;
                let dy = (cur.y - last_pt.y) as f32;
                last_pt = cur;
                if armed_c.load(Ordering::Relaxed) && (dx * dx + dy * dy).sqrt() > takeover_px {
                    let _ = tx_c.send(TakeoverEvent::PhysicalMouse);
                }

                thread::sleep(Duration::from_millis(25));
            }
            active_c.store(false, Ordering::Relaxed);
        });

        Ok(Arc::new(WindowsInputGuard {
            tx,
            active,
            armed,
            stop,
        }))
    }
}
