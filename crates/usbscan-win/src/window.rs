// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 usbscan contributors

//! 调整当前进程主窗口的几何（Windows 原生实现与跨平台存根）。
//!
//! **Windows**：直接调用 `SetWindowPos` / `EnumWindows`。
//!
//! **非 Windows**：Slint 自行管理窗口几何，提供空操作实现。

#[cfg(windows)]
pub use windows_impl::*;

#[cfg(not(windows))]
pub use unix_impl::*;

#[cfg(windows)]
mod windows_impl {
    use windows_sys::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONULL,
        MONITOR_DEFAULTTOPRIMARY,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClientRect, GetSystemMetrics, GetWindowRect, GetWindowTextW,
        GetWindowThreadProcessId, IsIconic, IsWindowVisible, LoadIconW, MessageBoxW, SendMessageW,
        SetWindowPos, ICON_BIG, ICON_SMALL, MB_ICONERROR, MB_OK, SM_CXVIRTUALSCREEN,
        SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_NOSIZE,
        SWP_NOZORDER, WM_SETICON,
    };

    struct Search {
        pid: u32,
        found: HWND,
        best_area: i64,
    }

    unsafe extern "system" fn find_main_window(hwnd: HWND, lparam: LPARAM) -> i32 {
        let search = unsafe { &mut *(lparam as *mut Search) };
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        if pid != search.pid || unsafe { IsWindowVisible(hwnd) } == 0 {
            return 1;
        }
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        unsafe { GetWindowRect(hwnd, &mut rect) };
        let area = i64::from(rect.right - rect.left) * i64::from(rect.bottom - rect.top);
        let mut title = [0u16; 160];
        let length = unsafe { GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32) };
        let text = String::from_utf16_lossy(&title[..length.max(0) as usize]);
        if !text.starts_with("UsbScan") {
            return 1;
        }
        if area > search.best_area {
            search.best_area = area;
            search.found = hwnd;
        }
        1
    }

    /// 返回当前进程的主窗口句柄。
    pub fn main_window() -> HWND {
        let mut search = Search {
            pid: std::process::id(),
            found: std::ptr::null_mut(),
            best_area: 0,
        };
        unsafe {
            EnumWindows(
                Some(find_main_window),
                std::ptr::from_mut(&mut search) as LPARAM,
            );
        }
        search.found
    }

    /// 把 exe 内嵌的图标设置为窗口图标。
    pub fn set_window_icon() {
        let hwnd = main_window();
        if hwnd.is_null() {
            return;
        }
        unsafe {
            let module = GetModuleHandleW(std::ptr::null());
            if module.is_null() {
                eprintln!("failed to get current module handle");
                return;
            }
            let icon = LoadIconW(module, std::ptr::without_provenance(1));
            if icon.is_null() {
                eprintln!("failed to load embedded window icon");
            } else {
                SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, icon as isize);
                SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, icon as isize);
            }
        }
    }

    /// 弹出系统原生错误对话框。
    ///
    /// GUI 子系统没有控制台，启动失败时必须让用户看到原因，
    /// 而不是双击后毫无反应。
    pub fn show_error_dialog(title: &str, text: &str) {
        let title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        let text: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: 传入的都是 NUL 结尾的 UTF-16 字符串。
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }

    /// 指定窗口是否处于最小化状态。
    pub fn is_minimized(hwnd: HWND) -> bool {
        if hwnd.is_null() {
            return false;
        }
        unsafe { IsIconic(hwnd) != 0 }
    }

    /// 指定窗口是否可见。
    pub fn is_visible(hwnd: HWND) -> bool {
        if hwnd.is_null() {
            return false;
        }
        unsafe { IsWindowVisible(hwnd) != 0 }
    }

    /// 判断给定的窗口位置是否落在某台显示器上。
    ///
    /// 用标题栏中部取点，避免窗口刚好压在屏幕边缘或显示器之间的空隙。
    /// 最小化窗口的 `GetWindowRect` 会返回 `-32000,-32000`，用这个函数
    /// 可以在恢复配置时把这类无效位置过滤掉。
    pub fn position_is_on_screen(x: i32, y: i32) -> bool {
        let point = POINT {
            x: x.saturating_add(40),
            y: y.saturating_add(16),
        };
        // SAFETY: MonitorFromPoint 只读取传入的点，返回 HMONITOR 或 NULL。
        unsafe { !MonitorFromPoint(point, MONITOR_DEFAULTTONULL).is_null() }
    }

    /// 主窗口是否至少有一块可见区域落在屏幕上。
    pub fn window_is_on_screen() -> bool {
        let hwnd = main_window();
        if hwnd.is_null() {
            return false;
        }
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: hwnd 来自当前进程，RECT 已初始化。
        if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
            return false;
        }
        let (width, height) = visible_area(&rect);
        width >= MIN_VISIBLE_WIDTH && height >= MIN_VISIBLE_HEIGHT
    }

    /// 主窗口几乎完全在屏幕外时，把它移回主显示器中央。
    ///
    /// 返回是否真的移动过。最小化状态不做处理，以免破坏窗口的还原位置。
    pub fn ensure_on_screen() -> bool {
        let hwnd = main_window();
        if hwnd.is_null() || is_minimized(hwnd) {
            return false;
        }
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: hwnd 有效，RECT 已初始化。
        if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
            return false;
        }
        let (visible_width, visible_height) = visible_area(&rect);
        if visible_width >= MIN_VISIBLE_WIDTH && visible_height >= MIN_VISIBLE_HEIGHT {
            return false;
        }
        let (x, y) = centered_position(&rect);
        // SAFETY: 只移动窗口，不改变大小和 Z 序。
        unsafe {
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            ) != 0
        }
    }

    /// 至少需要露出的可见像素；低于这个值就认为窗口“看不见”。
    const MIN_VISIBLE_WIDTH: i32 = 160;
    const MIN_VISIBLE_HEIGHT: i32 = 80;

    /// 窗口矩形与虚拟屏幕的交集尺寸。
    fn visible_area(rect: &RECT) -> (i32, i32) {
        let (x, y, width, height) = virtual_screen();
        let left = rect.left.max(x);
        let top = rect.top.max(y);
        let right = rect.right.min(x.saturating_add(width));
        let bottom = rect.bottom.min(y.saturating_add(height));
        ((right - left).max(0), (bottom - top).max(0))
    }

    /// 所有显示器合起来的虚拟屏幕 `(x, y, width, height)`。
    fn virtual_screen() -> (i32, i32, i32, i32) {
        // SAFETY: GetSystemMetrics 只返回只读的屏幕度量。
        unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        }
    }

    /// 窗口位于主显示器工作区中央时的左上角坐标。
    fn centered_position(rect: &RECT) -> (i32, i32) {
        let (work_x, work_y, work_width, work_height) = primary_work_area();
        let width = (rect.right - rect.left).max(1);
        let height = (rect.bottom - rect.top).max(1);
        (
            work_x + ((work_width - width) / 2).max(0),
            work_y + ((work_height - height) / 2).max(0),
        )
    }

    /// 主显示器的可用工作区 `(x, y, width, height)`；取不到时退回虚拟屏幕。
    fn primary_work_area() -> (i32, i32, i32, i32) {
        // SAFETY: 只查询主显示器信息。
        let monitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
        let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
        info.cbSize = u32::try_from(std::mem::size_of::<MONITORINFO>()).unwrap_or(0);
        // SAFETY: monitor 可能为 NULL；GetMonitorInfoW 会返回 0，此时走回退分支。
        if !monitor.is_null() && unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
            let work = info.rcWork;
            return (
                work.left,
                work.top,
                work.right - work.left,
                work.bottom - work.top,
            );
        }
        virtual_screen()
    }

    /// 返回主窗口当前外框左上角坐标（物理像素）。
    pub fn outer_position() -> Option<(i32, i32)> {
        let hwnd = main_window();
        if hwnd.is_null() {
            return None;
        }
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: hwnd 来自当前进程，RECT 已初始化。
        if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
            return None;
        }
        Some((rect.left, rect.top))
    }

    /// 返回主窗口当前客户端尺寸（物理像素）。
    pub fn client_size() -> Option<(u32, u32)> {
        let hwnd = main_window();
        if hwnd.is_null() {
            return None;
        }
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        unsafe {
            if GetClientRect(hwnd, &mut rect) == 0 {
                return None;
            }
        }
        Some((
            u32::try_from(rect.right - rect.left).ok()?,
            u32::try_from(rect.bottom - rect.top).ok()?,
        ))
    }

    /// 按客户端尺寸设置当前进程主窗口的位置与大小。
    #[must_use]
    pub fn set_client_geometry(x: i32, y: i32, client_width: u32, client_height: u32) -> bool {
        let hwnd = main_window();
        if hwnd.is_null() {
            return false;
        }
        let mut window_rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let mut client_rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        unsafe {
            GetWindowRect(hwnd, &mut window_rect);
            GetClientRect(hwnd, &mut client_rect);
            let frame_width =
                (window_rect.right - window_rect.left) - (client_rect.right - client_rect.left);
            let frame_height =
                (window_rect.bottom - window_rect.top) - (client_rect.bottom - client_rect.top);
            let target_width = client_width as i32 + frame_width;
            let target_height = client_height as i32 + frame_height;
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                x,
                y,
                target_width,
                target_height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            ) != 0
        }
    }
}

#[cfg(not(windows))]
mod unix_impl {
    pub type HWND = *mut ();

    pub fn main_window() -> HWND {
        std::ptr::null_mut()
    }

    pub fn set_window_icon() {}

    pub fn show_error_dialog(title: &str, text: &str) {
        use std::process::Command;

        // UOS/DDE 一般带 zenity；KDE 用 kdialog；最后退回 xmessage。
        // 这些命令不存在时 spawn 会直接失败，不会阻塞启动流程。
        if Command::new("zenity")
            .args(["--error", "--no-wrap", "--title", title, "--text", text])
            .status()
            .is_ok()
        {
            return;
        }
        if Command::new("kdialog")
            .args(["--title", title, "--error", text])
            .status()
            .is_ok()
        {
            return;
        }
        let message = format!("{title}\n\n{text}");
        if Command::new("xmessage")
            .args(["-center", &message])
            .status()
            .is_ok()
        {
            return;
        }
        eprintln!("{title}: {text}");
    }

    pub fn is_minimized(_hwnd: HWND) -> bool {
        false
    }

    pub fn is_visible(_hwnd: HWND) -> bool {
        true
    }

    /// 非 Windows 平台由 Slint 自行管理窗口位置，这里不做屏幕外判断。
    pub fn position_is_on_screen(_x: i32, _y: i32) -> bool {
        true
    }

    pub fn window_is_on_screen() -> bool {
        true
    }

    pub fn outer_position() -> Option<(i32, i32)> {
        None
    }

    pub fn ensure_on_screen() -> bool {
        false
    }

    pub fn client_size() -> Option<(u32, u32)> {
        None
    }

    pub fn set_client_geometry(_x: i32, _y: i32, _client_width: u32, _client_height: u32) -> bool {
        false
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn minimized_window_sentinel_is_off_screen() {
        // 最小化窗口的 GetWindowRect 返回 (-32000,-32000)，必须判为屏幕外。
        assert!(!position_is_on_screen(-32000, -32000));
    }
}
