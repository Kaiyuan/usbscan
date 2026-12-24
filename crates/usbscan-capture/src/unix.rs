// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 usbscan contributors

//! Unix 摄像头采集后端（Linux V4L2 / macOS AVFoundation）。
//!
//! 通过 `nokhwa` crate 统一包装，向上层提供与 Windows 后端相同的接口：
//! - `list_cameras()` → `Vec<CameraInfo>`
//! - `UnixCamera::open()` → 阻塞读帧 `read_frame() → Frame`
//!
//! 输出格式统一为 top-down BGRA8。

use std::sync::{Arc, Mutex};

use nokhwa::pixel_format::RgbAFormat;
use nokhwa::utils::{
    ApiBackend, CameraIndex, CameraInfo as NokhwaCameraInfo, RequestedFormat, RequestedFormatType,
};
use nokhwa::Camera as NokhwaCamera;

use crate::error::CaptureError;
use crate::frame::{Frame, PixelFormat};
use crate::CameraInfo;

// ---------------------------------------------------------------------------
// 枚举设备
// ---------------------------------------------------------------------------

/// 枚举系统中所有视频采集设备。
pub fn list_cameras() -> Result<Vec<CameraInfo>, CaptureError> {
    let backend = preferred_backend();
    let devices = nokhwa::query(backend).map_err(|err| CaptureError::Backend(err.to_string()))?;
    Ok(devices.iter().map(nokhwa_info_to_camera_info).collect())
}

fn nokhwa_info_to_camera_info(info: &NokhwaCameraInfo) -> CameraInfo {
    let id = format!("unix:{}", info.index());
    let name = info.human_name().clone();
    CameraInfo { id, name }
}

/// 把 `CameraInfo.id`（如 `"unix:0"` 或 `"unix:/dev/video0"`）还原为 nokhwa `CameraIndex`。
fn parse_index(id: &str) -> Option<CameraIndex> {
    let idx_str = id.strip_prefix("unix:")?;
    if let Ok(idx) = idx_str.parse::<u32>() {
        Some(CameraIndex::Index(idx))
    } else {
        Some(CameraIndex::String(idx_str.to_string()))
    }
}

// ---------------------------------------------------------------------------
// 摄像头句柄
// ---------------------------------------------------------------------------

/// Unix 摄像头：持有 nokhwa 相机实例，并缓存当前分辨率。
pub struct UnixCamera {
    inner: Arc<Mutex<NokhwaCamera>>,
    info: CameraInfo,
    width: u32,
    height: u32,
    fps_rates: Vec<u32>,
}

impl UnixCamera {
    /// 打开摄像头，始终请求设备的原生最高分辨率。
    pub fn open(info: &CameraInfo) -> Result<Self, CaptureError> {
        let index = parse_index(&info.id).ok_or_else(|| {
            CaptureError::DeviceNotFound(format!("无法解析摄像头 ID：{}", info.id))
        })?;

        let requested =
            RequestedFormat::new::<RgbAFormat>(RequestedFormatType::AbsoluteHighestResolution);

        let mut camera = NokhwaCamera::new(index, requested)
            .map_err(|err| CaptureError::Backend(err.to_string()))?;

        camera
            .open_stream()
            .map_err(|err| CaptureError::Backend(err.to_string()))?;

        let res = camera.resolution();
        let width = res.width_x;
        let height = res.height_y;
        let fps_rates = supported_fps_rates(&mut camera);

        Ok(Self {
            inner: Arc::new(Mutex::new(camera)),
            info: info.clone(),
            width,
            height,
            fps_rates,
        })
    }

    /// 当前设备支持的分辨率列表（去重，按面积降序）。
    pub fn formats(&self) -> Vec<(u32, u32)> {
        let mut camera = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Ok(formats) = camera.compatible_camera_formats() else {
            return vec![(self.width, self.height)];
        };
        let mut seen = Vec::new();
        let mut res_list: Vec<(u32, u32)> = formats
            .into_iter()
            .map(|f| (f.resolution().width_x, f.resolution().height_y))
            .filter(|r| {
                if seen.contains(r) {
                    false
                } else {
                    seen.push(*r);
                    true
                }
            })
            .collect();
        if res_list.is_empty() {
            // 部分后端在设备已打开但格式查询返回空时，至少保留当前分辨率，
            // 避免界面只剩“自动”而没有可选项。
            res_list.push((self.width, self.height));
        }
        res_list.sort_by_key(|&(w, h)| std::cmp::Reverse(w * h));
        res_list
    }

    /// 原生最高分辨率下支持的帧率。
    #[must_use]
    pub fn fps_rates(&self) -> Vec<u32> {
        self.fps_rates.clone()
    }

    pub fn info(&self) -> &CameraInfo {
        &self.info
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// 阻塞读取下一帧（BGRA8，top-down）。
    pub fn read_frame(&mut self) -> Result<Frame, CaptureError> {
        let frame = {
            let mut camera = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            camera
                .frame()
                .map_err(|err| CaptureError::Backend(err.to_string()))?
        };

        let resolution = frame.resolution();
        let (width, height) = (resolution.width_x, resolution.height_y);
        // nokhwa 解码为 RGBA；我们需要 BGRA（蓝/红通道互换）。
        let rgba_buf: Vec<u8> = frame
            .decode_image::<RgbAFormat>()
            .map_err(|err| CaptureError::Backend(err.to_string()))?
            .into_raw();

        let mut bgra = rgba_buf;
        // RGBA → BGRA：交换 R(0) 与 B(2)
        for chunk in bgra.as_chunks_mut::<4>().0 {
            chunk.swap(0, 2);
        }

        Ok(Frame {
            width,
            height,
            format: PixelFormat::Bgra8,
            data: bgra,
            timestamp: 0,
        })
    }
}

// ---------------------------------------------------------------------------
// 辅助
// ---------------------------------------------------------------------------

/// 摄像头在原生最高分辨率下支持的帧率（取所有像素格式的并集）。
fn supported_fps_rates(camera: &mut NokhwaCamera) -> Vec<u32> {
    let Ok(formats) = camera.compatible_camera_formats() else {
        return vec![30];
    };
    let max_area = formats
        .iter()
        .map(|format| {
            u64::from(format.resolution().width_x) * u64::from(format.resolution().height_y)
        })
        .max()
        .unwrap_or(0);
    let mut rates: Vec<u32> = formats
        .iter()
        .filter(|format| {
            u64::from(format.resolution().width_x) * u64::from(format.resolution().height_y)
                == max_area
        })
        .map(nokhwa::utils::CameraFormat::frame_rate)
        .filter(|rate| (1..=240).contains(rate))
        .collect();
    rates.sort_unstable();
    rates.dedup();
    if rates.is_empty() {
        rates.push(30);
    }
    rates
}

/// 选择当前平台最合适的 nokhwa 后端。
fn preferred_backend() -> ApiBackend {
    #[cfg(target_os = "linux")]
    {
        ApiBackend::Video4Linux
    }
    #[cfg(target_os = "macos")]
    {
        ApiBackend::AVFoundation
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        ApiBackend::Auto
    }
}

// ---------------------------------------------------------------------------
// COM / 平台初始化占位（非 Windows 时为空操作）
// ---------------------------------------------------------------------------

/// Unix 下不需要 COM 初始化，返回一个空守卫。
pub struct ComGuard;

pub fn init_thread() -> ComGuard {
    ComGuard
}

pub fn ensure_platform() -> Result<(), CaptureError> {
    Ok(())
}
