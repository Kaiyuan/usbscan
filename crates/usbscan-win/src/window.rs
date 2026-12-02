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
    use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClientRect, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId,
        IsIconic, IsWindowVisible, LoadIconW, MessageBoxW, SendMessageW, SetWindowPos, ICON_BIG,
        ICON_SMALL, MB_ICONERROR, MB_OK, SWP_NOACTIVATE, SWP_NOZORDER, WM_SETICON,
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

    pub fn client_size() -> Option<(u32, u32)> {
        None
    }

    pub fn set_client_geometry(_x: i32, _y: i32, _client_width: u32, _client_height: u32) -> bool {
        false
    }
}
