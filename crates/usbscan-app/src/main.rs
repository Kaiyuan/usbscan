// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 usbscan contributors

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]

use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rodio::{Decoder, OutputStream, OutputStreamHandle, Sink};
use slint::{Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use usbscan_capture as capture;
use usbscan_doc as doc;
use usbscan_export as export;
use usbscan_imaging as imaging;
use usbscan_naming as naming;
use usbscan_ocr as ocr;
use usbscan_win::config::Config;
use usbscan_win::paths;
use usbscan_win::recorder::Recorder;
use usbscan_win::theme;

slint::include_modules!();

mod http;
mod i18n;
mod tesseract_install;
mod update;

const CAMERA_SOUND: &[u8] = include_bytes!("../../../assets/camera.mp3");
const RECORD_SOUND: &[u8] = include_bytes!("../../../assets/record.mp3");

struct Audio {
    _stream: OutputStream,
    handle: OutputStreamHandle,
}

impl Audio {
    fn new() -> Option<Self> {
        match OutputStream::try_default() {
            Ok((stream, handle)) => Some(Self {
                _stream: stream,
                handle,
            }),
            Err(err) => {
                eprintln!("audio output unavailable: {err}");
                None
            }
        }
    }

    fn play(&self, bytes: &'static [u8]) {
        let Ok(source) = Decoder::new(std::io::Cursor::new(bytes)) else {
            return;
        };
        let Ok(sink) = Sink::try_new(&self.handle) else {
            return;
        };
        sink.append(source);
        sink.detach();
    }
}

const DETECT_INTERVAL: Duration = Duration::from_millis(300);
/// 采集过程中重新枚举设备的间隔：双摄高拍仪的两个镜头可能先后枚举完成，
/// 或在使用中才被系统识别；定期刷新才能让第二个镜头出现在下拉列表里。
const DEVICE_SCAN_INTERVAL: Duration = Duration::from_secs(5);
const PREVIEW_MAX_SIDE: u32 = 1024;
const DETECT_MAX_SIDE: u32 = 480;

// ---------------------------------------------------------------------------
// 采集线程
// ---------------------------------------------------------------------------

struct WorkerShared {
    frame: Option<Arc<capture::Frame>>,
    sequence: u64,
    devices: Vec<capture::CameraInfo>,
    devices_version: u64,
    formats: Vec<(u32, u32)>,
    formats_version: u64,
    fps_rates: Vec<u32>,
    fps_rates_version: u64,
    status: String,
    connected: bool,
    corners: Option<[(f64, f64); 4]>,
    corners_frame: Option<(u32, u32)>,
    frame_size: Option<(u32, u32)>,
    selected: Option<String>,
    selected_name: Option<String>,
    auto_crop: bool,
    rotation: u32,
    restart: bool,
    last_detect: Option<Instant>,
    record_sink: Option<SyncSender<Arc<capture::Frame>>>,
}

impl Default for WorkerShared {
    fn default() -> Self {
        Self {
            frame: None,
            sequence: 0,
            devices: Vec::new(),
            devices_version: 0,
            formats: Vec::new(),
            formats_version: 0,
            fps_rates: Vec::new(),
            fps_rates_version: 0,
            status: i18n::t("status.detecting").to_string(),
            connected: false,
            corners: None,
            corners_frame: None,
            frame_size: None,
            selected: None,
            selected_name: None,
            auto_crop: true,
            rotation: 0,
            restart: false,
            last_detect: None,
            record_sink: None,
        }
    }
}

struct Worker {
    shared: Arc<Mutex<WorkerShared>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn start() -> Self {
        let shared = Arc::new(Mutex::new(WorkerShared::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_shared = Arc::clone(&shared);
        let thread_stop = Arc::clone(&stop);
        let thread = thread::spawn(move || worker_loop(&thread_shared, &thread_stop));
        Self {
            shared,
            stop,
            thread: Some(thread),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, WorkerShared> {
        self.shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn select_device(&self, id: String, name: String) {
        let mut shared = self.lock();
        shared.selected = Some(id);
        shared.selected_name = Some(name);
        shared.restart = true;
    }

    fn refresh(&self) {
        self.lock().restart = true;
    }

    fn set_auto_crop(&self, enabled: bool) {
        self.lock().auto_crop = enabled;
    }

    fn set_rotation(&self, degrees: u32) {
        let mut shared = self.lock();
        shared.rotation = degrees % 360;
        // 旧坐标系下的裁边结果已失效，等待下一帧重新检测。
        shared.corners = None;
    }

    fn set_record_sink(&self, sink: Option<SyncSender<Arc<capture::Frame>>>) {
        self.lock().record_sink = sink;
    }

    /// 停止并回收采集线程；可重复调用。
    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // 不在这里 join：AppState 可能直到进程退出阶段的 TLS 析构才被释放，
        // 那时等待其他线程会让 std 直接 abort。正常退出路径由 shutdown() 回收。
        let _ = self.thread.take();
    }
}

#[allow(clippy::too_many_lines)]
fn worker_loop(shared: &Arc<Mutex<WorkerShared>>, stop: &AtomicBool) {
    let _com = capture::init_thread();
    if let Err(err) = capture::ensure_platform() {
        set_status(
            shared,
            false,
            i18n::t_args("status.mfInitFailed", &[&err.to_string()]),
        );
        return;
    }

    while !stop.load(Ordering::SeqCst) {
        {
            let mut guard = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.frame = None;
            guard.corners = None;
            guard.restart = false;
        }
        let cameras = match capture::list_cameras() {
            Ok(cameras) => cameras,
            Err(err) => {
                set_status(
                    shared,
                    false,
                    i18n::t_args("status.enumerateFailed", &[&err.to_string()]),
                );
                sleep_interruptible(stop, Duration::from_millis(1000));
                continue;
            }
        };
        publish_devices(shared, &cameras);

        let (selected, selected_name) = {
            let guard = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (guard.selected.clone(), guard.selected_name.clone())
        };
        if selected.is_some()
            && cameras
                .iter()
                .all(|camera| Some(&camera.id) != selected.as_ref())
        {
            let saved_name =
                selected_name.unwrap_or_else(|| i18n::t("status.savedDevice").to_string());
            set_status(
                shared,
                false,
                i18n::t_args("status.waitingCamera", &[&saved_name]),
            );
            sleep_interruptible(stop, Duration::from_millis(1000));
            continue;
        }
        let Some(info) = select_camera(&cameras, selected.as_deref(), selected_name.as_deref())
        else {
            set_status(shared, false, i18n::t("status.noCamera").to_string());
            sleep_interruptible(stop, Duration::from_millis(1000));
            continue;
        };

        let mut camera = match capture::Camera::open(info, None) {
            Ok(camera) => camera,
            Err(err) => {
                set_status(
                    shared,
                    false,
                    i18n::t_args("status.openCameraFailed", &[&err.to_string()]),
                );
                sleep_interruptible(stop, Duration::from_millis(1000));
                continue;
            }
        };
        let formats = camera.formats();
        let fps_rates = camera.fps_rates();
        let (width, height) = camera.size();
        publish_formats(shared, &formats);
        publish_fps_rates(shared, &fps_rates);
        {
            let mut guard = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.selected = Some(info.id.clone());
            guard.selected_name = Some(info.name.clone());
            guard.connected = true;
            guard.status = i18n::t_args(
                "status.connected",
                &[&info.name, &width.to_string(), &height.to_string()],
            );
            guard.corners_frame = Some((width, height));
        }

        let mut last_device_scan = Instant::now();
        while !stop.load(Ordering::SeqCst) {
            // 定期重新枚举：双摄设备常有两个先后就绪的 UVC 接口，插拔后
            // 也无需用户手动点“刷新”才能看到第二个摄像头。
            if last_device_scan.elapsed() >= DEVICE_SCAN_INTERVAL {
                last_device_scan = Instant::now();
                if let Ok(cameras) = capture::list_cameras() {
                    // 枚举偶尔会在 USB 重新枚举的瞬间返回空列表；此时保留
                    // 已有设备，避免下拉框短暂变空。
                    if !cameras.is_empty() {
                        publish_devices(shared, &cameras);
                    }
                }
            }
            let restart = {
                let mut guard = shared
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                std::mem::take(&mut guard.restart)
            };
            if restart {
                break;
            }
            match camera.read_frame() {
                Ok(frame) => {
                    let rotation = shared
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .rotation;
                    let mut frame = trim_frame(frame);
                    if rotation != 0 {
                        if let Ok((width, height, data)) =
                            imaging::rotate_bgra(frame.width, frame.height, &frame.data, rotation)
                        {
                            frame = capture::Frame {
                                width,
                                height,
                                format: frame.format,
                                data,
                                timestamp: frame.timestamp,
                            };
                        }
                    }
                    let frame = Arc::new(frame);
                    let (record_sink, auto_crop) = {
                        let mut guard = shared
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if guard.frame_size != Some((frame.width, frame.height)) {
                            guard.frame_size = Some((frame.width, frame.height));
                            if guard.connected {
                                if let Some(name) = &guard.selected_name {
                                    guard.status = i18n::t_args(
                                        "status.connected",
                                        &[
                                            name,
                                            &frame.width.to_string(),
                                            &frame.height.to_string(),
                                        ],
                                    );
                                }
                            }
                        }
                        guard.frame = Some(Arc::clone(&frame));
                        guard.sequence = guard.sequence.wrapping_add(1);
                        (guard.record_sink.clone(), guard.auto_crop)
                    };
                    if let Some(sink) = record_sink {
                        let _ = sink.try_send(Arc::clone(&frame));
                    }
                    if auto_crop {
                        maybe_detect(shared, &frame);
                    }
                }
                Err(capture::CaptureError::NoFrame) => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(err) => {
                    {
                        let mut guard = shared
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        guard.frame = None;
                        guard.corners = None;
                        guard.connected = false;
                        guard.status = i18n::t_args("status.cameraError", &[&err.to_string()]);
                    }
                    sleep_interruptible(stop, Duration::from_millis(600));
                    break;
                }
            }
        }
    }
}

fn trim_frame(frame: capture::Frame) -> capture::Frame {
    let Some((_x, _y, width, height, data)) =
        imaging::trim_letterbox(frame.width, frame.height, &frame.data)
    else {
        return frame;
    };
    capture::Frame {
        width,
        height,
        format: frame.format,
        data,
        timestamp: frame.timestamp,
    }
}

fn maybe_detect(shared: &Arc<Mutex<WorkerShared>>, frame: &capture::Frame) {
    let now = Instant::now();
    {
        let mut guard = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard
            .last_detect
            .is_some_and(|last| now.duration_since(last) < DETECT_INTERVAL)
        {
            return;
        }
        guard.last_detect = Some(now);
    }
    let scale = (f64::from(DETECT_MAX_SIDE) / f64::from(frame.width.max(1)))
        .min(f64::from(DETECT_MAX_SIDE) / f64::from(frame.height.max(1)))
        .min(1.0);
    let (small_width, small_height, small_data) = if scale < 1.0 {
        match imaging::thumbnail_bgra(
            frame.width,
            frame.height,
            &frame.data,
            DETECT_MAX_SIDE,
            DETECT_MAX_SIDE,
        ) {
            Ok(result) => result,
            Err(_) => return,
        }
    } else {
        (frame.width, frame.height, frame.data.clone())
    };
    let corners = imaging::detect_document_corners(small_width, small_height, &small_data);
    let mut guard = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.corners_frame = Some((frame.width, frame.height));
    guard.corners = corners.map(|corners| {
        corners.map(|(x, y)| {
            (
                x * f64::from(frame.width) / f64::from(small_width.max(1)),
                y * f64::from(frame.height) / f64::from(small_height.max(1)),
            )
        })
    });
}

fn publish_devices(shared: &Arc<Mutex<WorkerShared>>, cameras: &[capture::CameraInfo]) {
    let changed = {
        let mut guard = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.devices == cameras {
            false
        } else {
            guard.devices = cameras.to_vec();
            guard.devices_version = guard.devices_version.wrapping_add(1);
            true
        }
    };
    if changed {
        // 记下系统实际枚举到的设备，排查“双摄只看到一个”时可以直接对比。
        let list = cameras
            .iter()
            .map(|camera| format!("{} [{}]", camera.name, camera.id))
            .collect::<Vec<_>>()
            .join(" | ");
        startup_log(&format!("摄像头列表：{list}"));
    }
}

fn publish_formats(shared: &Arc<Mutex<WorkerShared>>, formats: &[(u32, u32)]) {
    let mut guard = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.formats != formats {
        guard.formats = formats.to_vec();
        guard.formats_version = guard.formats_version.wrapping_add(1);
    }
}

fn publish_fps_rates(shared: &Arc<Mutex<WorkerShared>>, rates: &[u32]) {
    let mut guard = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.fps_rates != rates {
        guard.fps_rates = rates.to_vec();
        guard.fps_rates_version = guard.fps_rates_version.wrapping_add(1);
    }
}

fn set_status(shared: &Arc<Mutex<WorkerShared>>, connected: bool, status: String) {
    let mut guard = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.connected = connected;
    guard.status = status;
}

/// 生成摄像头下拉列表的显示名。
///
/// 双摄高拍仪的两个镜头通常使用同一个友好名（例如两台都叫
/// “USB2.0 Camera”）。这里给同名项追加序号，用户才能分辨并选中第二个。
fn device_labels(devices: &[capture::CameraInfo]) -> Vec<String> {
    let mut totals: HashMap<&str, usize> = HashMap::new();
    for device in devices {
        *totals.entry(device.name.as_str()).or_insert(0) += 1;
    }
    let mut seen: HashMap<&str, usize> = HashMap::new();
    devices
        .iter()
        .map(|device| {
            if totals.get(device.name.as_str()).copied().unwrap_or(0) > 1 {
                let count = seen.entry(device.name.as_str()).or_insert(0);
                *count += 1;
                format!("{} ({count})", device.name)
            } else {
                device.name.clone()
            }
        })
        .collect()
}

fn select_camera<'a>(
    cameras: &'a [capture::CameraInfo],
    id: Option<&str>,
    name: Option<&str>,
) -> Option<&'a capture::CameraInfo> {
    id.and_then(|id| cameras.iter().find(|camera| camera.id == id))
        .or_else(|| name.and_then(|name| cameras.iter().find(|camera| camera.name == name)))
        .or_else(|| cameras.first())
}

fn sleep_interruptible(stop: &AtomicBool, duration: Duration) {
    let sleep_step = Duration::from_millis(50);
    let mut elapsed = Duration::ZERO;
    while elapsed < duration && !stop.load(Ordering::SeqCst) {
        thread::sleep(sleep_step);
        elapsed += sleep_step;
    }
}

// ---------------------------------------------------------------------------
// 应用状态
// ---------------------------------------------------------------------------

type UpdateCheckSlot = Arc<Mutex<Option<Result<Option<update::UpdateInfo>, String>>>>;
type UpdateDownloadSlot = Arc<Mutex<Option<Result<PathBuf, String>>>>;

/// 界面主题模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ThemeMode {
    /// 跟随系统亮色/深色设置。
    Auto,
    Light,
    Dark,
}

impl ThemeMode {
    fn from_config(value: Option<&str>) -> Self {
        match value {
            Some("light") => Self::Light,
            Some("dark") => Self::Dark,
            _ => Self::Auto,
        }
    }

    fn from_index(index: usize) -> Self {
        match index {
            1 => Self::Light,
            2 => Self::Dark,
            _ => Self::Auto,
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Auto => 0,
            Self::Light => 1,
            Self::Dark => 2,
        }
    }

    const fn code(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    fn resolve(self) -> bool {
        match self {
            Self::Auto => theme::system_uses_dark_mode(),
            Self::Light => false,
            Self::Dark => true,
        }
    }
}

/// 手动裁剪框：中心点与宽高均相对画面归一化（0–1），角度为顺时针度数。
#[derive(Clone, Copy, Debug, PartialEq)]
struct CropRect {
    cx: f32,
    cy: f32,
    w: f32,
    h: f32,
    angle: f32,
}

impl Default for CropRect {
    fn default() -> Self {
        Self {
            cx: 0.5,
            cy: 0.5,
            w: 0.85,
            h: 0.85,
            angle: 0.0,
        }
    }
}

impl CropRect {
    fn from_config(config: &Config) -> Self {
        let normalized = |value: Option<u16>, fallback: f32| {
            value.map_or(fallback, |value| f32::from(value) / 1000.0)
        };
        Self {
            cx: normalized(config.crop_cx, 0.5),
            cy: normalized(config.crop_cy, 0.5),
            w: normalized(config.crop_w, 0.85),
            h: normalized(config.crop_h, 0.85),
            angle: config.crop_angle.map_or(0.0, f32::from),
        }
        .normalized()
    }

    /// 限制最小尺寸与角度；不考虑画面宽高比。
    fn normalized(mut self) -> Self {
        self.w = self.w.clamp(0.05, 1.0);
        self.h = self.h.clamp(0.05, 1.0);
        self.angle = self.angle.clamp(-45.0, 45.0);
        self.cx = self.cx.clamp(0.0, 1.0);
        self.cy = self.cy.clamp(0.0, 1.0);
        self
    }

    /// 按画面像素尺寸限制旋转后的裁剪框，保证四角不越界。
    fn clamped(mut self, width: f32, height: f32) -> Self {
        self = self.normalized();
        if width <= 0.0 || height <= 0.0 {
            return self;
        }
        let (sin, cos) = self.angle.to_radians().sin_cos();
        let mut pixel_w = self.w * width;
        let mut pixel_h = self.h * height;
        let mut extent_x = f32::midpoint(pixel_w * cos.abs(), pixel_h * sin.abs());
        let mut extent_y = f32::midpoint(pixel_w * sin.abs(), pixel_h * cos.abs());
        let scale = (0.49 * width / extent_x.max(f32::EPSILON))
            .min(0.49 * height / extent_y.max(f32::EPSILON))
            .min(1.0);
        if scale < 1.0 {
            pixel_w *= scale;
            pixel_h *= scale;
            extent_x *= scale;
            extent_y *= scale;
        }
        self.cx = (self.cx * width).clamp(extent_x, width - extent_x) / width;
        self.cy = (self.cy * height).clamp(extent_y, height - extent_y) / height;
        self.w = pixel_w / width;
        self.h = pixel_h / height;
        self
    }

    /// 返回左上、右上、右下、左下四个角（像素坐标）。
    fn corners(self, width: u32, height: u32) -> [(f64, f64); 4] {
        let width = f64::from(width);
        let height = f64::from(height);
        let center_x = f64::from(self.cx) * width;
        let center_y = f64::from(self.cy) * height;
        let half_w = f64::from(self.w) * width / 2.0;
        let half_h = f64::from(self.h) * height / 2.0;
        let (sin, cos) = f64::from(self.angle).to_radians().sin_cos();
        let point = |dx: f64, dy: f64| {
            (
                center_x + dx * cos - dy * sin,
                center_y + dx * sin + dy * cos,
            )
        };
        [
            point(-half_w, -half_h),
            point(half_w, -half_h),
            point(half_w, half_h),
            point(-half_w, half_h),
        ]
    }
}

/// 自由裁剪：四个角点均相对画面归一化（0–1），顺序为左上、右上、右下、左下。
#[derive(Clone, Copy, Debug, PartialEq)]
struct CropQuad {
    points: [(f32, f32); 4],
}

impl Default for CropQuad {
    fn default() -> Self {
        Self {
            points: [(0.04, 0.04), (0.96, 0.04), (0.96, 0.96), (0.04, 0.96)],
        }
    }
}

impl CropQuad {
    fn from_config(config: &Config) -> Self {
        config
            .crop_quad
            .as_deref()
            .and_then(Self::parse)
            .unwrap_or_default()
            .normalized()
    }

    /// 解析 `x0,y0;x1,y1;x2,y2;x3,y3`（0–1000 归一化整数）。
    fn parse(text: &str) -> Option<Self> {
        let mut points = [(0.0f32, 0.0f32); 4];
        let mut count = 0usize;
        for part in text.split(';') {
            if count == 4 {
                return None;
            }
            let (x, y) = part.split_once(',')?;
            let x: f32 = x.trim().parse().ok()?;
            let y: f32 = y.trim().parse().ok()?;
            if !x.is_finite() || !y.is_finite() {
                return None;
            }
            points[count] = (x / 1000.0, y / 1000.0);
            count += 1;
        }
        (count == 4).then_some(Self { points })
    }

    fn to_config(self) -> String {
        let value = |v: f32| (v * 1000.0).round().clamp(0.0, 1000.0) as u16;
        self.points
            .iter()
            .map(|(x, y)| format!("{},{}", value(*x), value(*y)))
            .collect::<Vec<_>>()
            .join(";")
    }

    fn normalized(mut self) -> Self {
        for point in &mut self.points {
            point.0 = point.0.clamp(0.0, 1.0);
            point.1 = point.1.clamp(0.0, 1.0);
        }
        self
    }

    /// 由当前（可旋转的）矩形裁剪框推导四个角点。
    fn from_rect(crop: CropRect, width: u32, height: u32) -> Self {
        let width = width.max(1);
        let height = height.max(1);
        let corners = crop.corners(width, height);
        Self {
            points: corners.map(|(x, y)| {
                (
                    (x / f64::from(width)) as f32,
                    (y / f64::from(height)) as f32,
                )
            }),
        }
        .normalized()
    }

    fn corners(self, width: u32, height: u32) -> [(f64, f64); 4] {
        self.points.map(|(x, y)| {
            (
                f64::from(x) * f64::from(width),
                f64::from(y) * f64::from(height),
            )
        })
    }

    /// 四个点是否构成凸的、面积足够的四边形。
    ///
    /// 拖动时允许暂时越界；这里用于实时提示（边框变红）和拍摄前的校验。
    fn is_valid(self) -> bool {
        let points = self.points;
        let mut sign: Option<bool> = None;
        for index in 0..4 {
            let a = points[index];
            let b = points[(index + 1) % 4];
            let c = points[(index + 2) % 4];
            let cross = (b.0 - a.0) * (c.1 - b.1) - (b.1 - a.1) * (c.0 - b.0);
            if cross.abs() < 1e-4 {
                return false;
            }
            let positive = cross > 0.0;
            if sign.is_some_and(|sign| sign != positive) {
                return false;
            }
            sign = Some(positive);
        }
        let mut area = 0.0f32;
        for index in 0..4 {
            let (x1, y1) = points[index];
            let (x2, y2) = points[(index + 1) % 4];
            area += x1 * y2 - x2 * y1;
        }
        area.abs() / 2.0 >= 0.01
    }

    /// 生成 Slint `Path` 命令（100×100 坐标系）：轮廓 + 三分参考线。
    fn path_commands(self) -> String {
        use std::fmt::Write as _;

        let scale = |point: (f32, f32)| (point.0 * 100.0, point.1 * 100.0);
        let [p0, p1, p2, p3] = self.points.map(scale);
        let mut commands = format!(
            "M{:.2} {:.2} L{:.2} {:.2} L{:.2} {:.2} L{:.2} {:.2} Z",
            p0.0, p0.1, p1.0, p1.1, p2.0, p2.1, p3.0, p3.1
        );
        let lerp =
            |a: (f32, f32), b: (f32, f32), t: f32| (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t);
        for t in [1.0 / 3.0, 2.0 / 3.0] {
            // 按四边形做双线性插值，帮助用户判断透视是否贴合纸张。
            let top = lerp(p0, p1, t);
            let bottom = lerp(p3, p2, t);
            let left = lerp(p0, p3, t);
            let right = lerp(p1, p2, t);
            let _ = write!(
                commands,
                " M{:.2} {:.2} L{:.2} {:.2} M{:.2} {:.2} L{:.2} {:.2}",
                top.0, top.1, bottom.0, bottom.1, left.0, left.1, right.0, right.1
            );
        }
        commands
    }

    /// 生成“外框减四边形”的遮罩路径（even-odd），用于压暗选区之外的画面。
    fn mask_commands(self) -> String {
        let scale = |point: (f32, f32)| (point.0 * 100.0, point.1 * 100.0);
        let [p0, p1, p2, p3] = self.points.map(scale);
        format!(
            "M0 0 L100 0 L100 100 L0 100 Z M{:.2} {:.2} L{:.2} {:.2} L{:.2} {:.2} L{:.2} {:.2} Z",
            p0.0, p0.1, p1.0, p1.1, p2.0, p2.1, p3.0, p3.1
        )
    }
}

/// 预览画面在交互区域中的实际显示矩形。
#[derive(Clone, Copy, Debug)]
struct CropView {
    width: f32,
    height: f32,
    left: f32,
    top: f32,
}

/// 手动裁剪拖拽模式。
#[derive(Clone, Copy, Debug)]
enum CropDragMode {
    Move,
    Resize { corner: (f32, f32) },
    Rotate { start_angle: f32 },
    NewRect,
    FreeCorner { index: usize },
    FreeMove,
}

#[derive(Clone, Copy, Debug)]
struct CropDrag {
    mode: CropDragMode,
    view: CropView,
    start: (f32, f32),
    origin: CropRect,
    origin_quad: CropQuad,
}

/// 判断指针落在移动区域、四角缩放手柄、旋转手柄还是空白处。
fn crop_hit_test(view: &CropView, crop: &CropRect, x: f32, y: f32) -> CropDragMode {
    let center_x = view.left + crop.cx * view.width;
    let center_y = view.top + crop.cy * view.height;
    let (sin, cos) = crop.angle.to_radians().sin_cos();
    let dx = x - center_x;
    let dy = y - center_y;
    let local_x = dx * cos + dy * sin;
    let local_y = -dx * sin + dy * cos;
    let half_w = crop.w * view.width / 2.0;
    let half_h = crop.h * view.height / 2.0;
    let radius2 = 14.0_f32.powi(2);

    if local_x.powi(2) + (local_y + half_h + 22.0).powi(2) <= radius2 {
        return CropDragMode::Rotate {
            start_angle: dy.atan2(dx).to_degrees(),
        };
    }
    for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
        if (local_x - sx * half_w).powi(2) + (local_y - sy * half_h).powi(2) <= radius2 {
            return CropDragMode::Resize { corner: (sx, sy) };
        }
    }
    if local_x.abs() <= half_w && local_y.abs() <= half_h {
        CropDragMode::Move
    } else {
        CropDragMode::NewRect
    }
}

/// 自由裁剪命中测试：四角手柄优先，其次是四边形内部；空白处不响应，
/// 避免误触把已经贴合好的四点重置。
fn quad_hit_test(view: &CropView, quad: &CropQuad, x: f32, y: f32) -> Option<CropDragMode> {
    let points = quad
        .points
        .map(|(px, py)| (view.left + px * view.width, view.top + py * view.height));
    let radius2 = 16.0_f32.powi(2);
    for (index, (px, py)) in points.iter().enumerate() {
        if (x - px).powi(2) + (y - py).powi(2) <= radius2 {
            return Some(CropDragMode::FreeCorner { index });
        }
    }
    point_in_polygon(&points, x, y).then_some(CropDragMode::FreeMove)
}

fn point_in_polygon(points: &[(f32, f32); 4], x: f32, y: f32) -> bool {
    let mut inside = false;
    let mut j = 3;
    for index in 0..4 {
        let (xi, yi) = points[index];
        let (xj, yj) = points[j];
        if ((yi > y) != (yj > y)) && (x < (xj - xi) * (y - yi) / (yj - yi) + xi) {
            inside = !inside;
        }
        j = index;
    }
    inside
}

/// 后台拍照任务：只包含 `Send` 数据，处理过程不访问 UI 或会话状态。
struct CaptureJob {
    frame: Arc<capture::Frame>,
    manual_crop: bool,
    crop_free: bool,
    crop: CropRect,
    quad: CropQuad,
    options: imaging::EnhanceOptions,
    rotation: u32,
    output_format: Option<(u32, u32)>,
    jpeg_quality: u8,
    seq: u64,
    captured_at: u64,
    device: Option<String>,
    output_root: PathBuf,
    rule: naming::NamingRule,
}

/// 后台拍照任务的结果；由 UI 线程在 `poll` 中取回并写入会话。
struct CaptureResult {
    seq: u64,
    captured_at: u64,
    device: Option<String>,
    path: Option<PathBuf>,
    relative: Option<PathBuf>,
    width: u32,
    height: u32,
    /// 预先缩小的缩略图，避免 UI 线程再解码整张 JPEG。
    thumbnail: Option<(u32, u32, Vec<u8>)>,
    error: Option<String>,
}

/// 在后台线程执行拍照：裁剪、增强、缩放、编码和落盘。
fn run_capture_job(job: &CaptureJob) -> CaptureResult {
    let mut result = CaptureResult {
        seq: job.seq,
        captured_at: job.captured_at,
        device: job.device.clone(),
        path: None,
        relative: None,
        width: 0,
        height: 0,
        thumbnail: None,
        error: None,
    };

    let cropped = if job.manual_crop {
        if job.crop_free {
            Some(crop_frame_quad(&job.frame, job.quad))
        } else {
            Some(crop_frame(&job.frame, job.crop))
        }
    } else {
        None
    };
    let source: &capture::Frame = cropped.as_ref().map_or(job.frame.as_ref(), |frame| frame);
    let enhanced = scale_to_output(
        enhance_frame(source, job.options),
        job.output_format,
        job.rotation,
    );
    let path = capture_image_path(
        &job.output_root,
        &job.rule,
        job.seq,
        job.device.as_deref(),
        enhanced.width,
        enhanced.height,
    );
    if let Some(parent) = path.parent() {
        if let Err(err) = fs::create_dir_all(parent) {
            result.error = Some(format!("{}：{err}", parent.display()));
            return result;
        }
    }
    if let Err(err) = write_jpeg_atomic(
        &path,
        enhanced.width,
        enhanced.height,
        &enhanced.bgra,
        job.jpeg_quality,
    ) {
        let _ = fs::remove_file(&path);
        result.error = Some(format!("{}：{err}", path.display()));
        return result;
    }
    result.relative = Some(
        path.strip_prefix(&job.output_root)
            .unwrap_or(&path)
            .to_path_buf(),
    );
    result.path = Some(path);
    result.width = enhanced.width;
    result.height = enhanced.height;
    result.thumbnail =
        imaging::thumbnail_bgra(enhanced.width, enhanced.height, &enhanced.bgra, 144, 108).ok();
    result
}

fn enhance_frame(
    frame: &capture::Frame,
    options: imaging::EnhanceOptions,
) -> imaging::EnhancedImage {
    if options.is_active() {
        // 直接在真正要保存的帧上检测，精度高于预览用的缩略图角点。
        // 只有增强失败时才复制原图，避免每次拍照都多拷一份整帧。
        if let Ok(image) = imaging::enhance(frame.width, frame.height, &frame.data, options) {
            return image;
        }
    }
    imaging::EnhancedImage {
        width: frame.width,
        height: frame.height,
        bgra: frame.data.clone(),
    }
}

/// 把处理后的图像缩放到界面选择的分辨率（自动模式下保持原生尺寸）。
///
/// 旋转 90°/270° 时输出尺寸也随之交换，避免把竖拍页面压回横向。
fn scale_to_output(
    image: imaging::EnhancedImage,
    output_format: Option<(u32, u32)>,
    rotation: u32,
) -> imaging::EnhancedImage {
    let Some((target_width, target_height)) = output_format else {
        return image;
    };
    let (target_width, target_height) = if rotation % 180 == 90 {
        (target_height, target_width)
    } else {
        (target_width, target_height)
    };
    if image.width == 0 || image.height == 0 {
        return image;
    }
    let scale = (f64::from(target_width) / f64::from(image.width))
        .min(f64::from(target_height) / f64::from(image.height));
    if (scale - 1.0).abs() < f64::EPSILON {
        return image;
    }
    let width = (f64::from(image.width) * scale).round().max(1.0) as u32;
    let height = (f64::from(image.height) * scale).round().max(1.0) as u32;
    imaging::resize_bgra(image.width, image.height, &image.bgra, width, height).map_or(
        image,
        |(width, height, bgra)| imaging::EnhancedImage {
            width,
            height,
            bgra,
        },
    )
}

fn capture_image_path(
    output_root: &Path,
    rule: &naming::NamingRule,
    seq: u64,
    device: Option<&str>,
    width: u32,
    height: u32,
) -> PathBuf {
    let context = naming::NamingContext {
        now: naming::TimeStamp::now(),
        device,
        width: Some(width),
        height: Some(height),
        seq,
        ..naming::NamingContext::default()
    };
    let engine = naming::NamingEngine::default();
    let rendered = engine.render(rule, &context).map_or_else(
        |_| {
            output_root.join(format!(
                "{}_{}.jpg",
                i18n::t("file.scan"),
                naming::TimeStamp::now().format("yyyyMMdd_HHmmss")
            ))
        },
        |rendered| rendered.path(output_root, "jpg"),
    );
    unique_path(&rendered)
}

#[allow(clippy::struct_excessive_bools)]
struct AppState {
    ui: slint::Weak<MainWindow>,
    worker: Worker,
    config: Config,
    dark: bool,
    theme_mode: ThemeMode,
    session: doc::Session,
    store: doc::SessionStore,
    output_root: PathBuf,
    rule: naming::NamingRule,
    devices: Vec<capture::CameraInfo>,
    formats: Vec<(u32, u32)>,
    fps_rates: Vec<u32>,
    /// 照片与录像的目标输出尺寸；`None` 表示使用摄像头原生尺寸。
    output_format: Option<(u32, u32)>,
    rows: Vec<usize>,
    selected_row: Option<usize>,
    thumb_cache: HashMap<u64, Image>,
    last_sequence: u64,
    last_devices_version: u64,
    last_formats_version: u64,
    last_fps_rates_version: u64,
    last_status: String,
    last_auto_crop: bool,
    manual_crop: bool,
    crop_free: bool,
    crop: CropRect,
    quad: CropQuad,
    crop_drag: Option<CropDrag>,
    last_connected: bool,
    last_recording: bool,
    last_output_dir: String,
    settings_dirty: bool,
    last_settings_save: Instant,
    recording: Option<Recorder>,
    record_started: Option<Instant>,
    rotation: u32,
    rename_row: Option<usize>,
    audio: Option<Audio>,
    update_check: UpdateCheckSlot,
    update_download: UpdateDownloadSlot,
    update_progress: Arc<Mutex<update::DownloadProgress>>,
    update_info: Option<update::UpdateInfo>,
    update_checking: bool,
    update_check_manual: bool,
    update_downloading: bool,
    tessdata_dir: Option<PathBuf>,
    tesseract_install: Arc<Mutex<Option<Result<tesseract_install::Installed, String>>>>,
    tesseract_progress: Arc<Mutex<tesseract_install::Progress>>,
    tesseract_cancel: Arc<AtomicBool>,
    tesseract_installing: bool,
    timer: Option<slint::Timer>,
    /// 后台拍照任务完成后写入的结果队列。
    capture_results: Arc<Mutex<Vec<CaptureResult>>>,
    /// 是否已有拍照任务在后台处理。
    capture_busy: bool,
}

impl AppState {
    fn ui(&self) -> Option<MainWindow> {
        self.ui.upgrade()
    }

    fn frame(&self) -> Option<Arc<capture::Frame>> {
        self.worker.lock().frame.clone()
    }

    /// 计算预览画面的显示矩形（与 Slint 侧 `image-fit: contain` 一致）。
    fn crop_view(&self) -> Option<CropView> {
        let ui = self.ui()?;
        let frame = self.frame()?;
        let area_width = ui.get_preview_w();
        let area_height = ui.get_preview_h();
        if area_width <= 0.0 || area_height <= 0.0 || frame.width == 0 || frame.height == 0 {
            return None;
        }
        let aspect = frame.width as f32 / frame.height as f32;
        let (width, height) = if area_width / area_height > aspect {
            (area_height * aspect, area_height)
        } else {
            (area_width, area_width / aspect)
        };
        Some(CropView {
            width,
            height,
            left: (area_width - width) / 2.0,
            top: (area_height - height) / 2.0,
        })
    }

    fn push_crop(&self) {
        if let Some(ui) = self.ui() {
            ui.set_crop_cx(self.crop.cx);
            ui.set_crop_cy(self.crop.cy);
            ui.set_crop_w(self.crop.w);
            ui.set_crop_h(self.crop.h);
            ui.set_crop_angle(self.crop.angle);
            ui.set_crop_free(self.crop_free);
            ui.set_crop_p0x(self.quad.points[0].0);
            ui.set_crop_p0y(self.quad.points[0].1);
            ui.set_crop_p1x(self.quad.points[1].0);
            ui.set_crop_p1y(self.quad.points[1].1);
            ui.set_crop_p2x(self.quad.points[2].0);
            ui.set_crop_p2y(self.quad.points[2].1);
            ui.set_crop_p3x(self.quad.points[3].0);
            ui.set_crop_p3y(self.quad.points[3].1);
            ui.set_crop_free_path(self.quad.path_commands().into());
            ui.set_crop_free_mask(self.quad.mask_commands().into());
            ui.set_crop_free_valid(self.quad.is_valid());
        }
    }

    fn remember_crop(&mut self) {
        self.config.manual_crop = Some(self.manual_crop);
        self.config.crop_free = Some(self.crop_free);
        self.config.crop_quad = Some(self.quad.to_config());
        self.config.crop_cx = Some((self.crop.cx * 1000.0).round().clamp(0.0, 1000.0) as u16);
        self.config.crop_cy = Some((self.crop.cy * 1000.0).round().clamp(0.0, 1000.0) as u16);
        self.config.crop_w = Some((self.crop.w * 1000.0).round().clamp(1.0, 1000.0) as u16);
        self.config.crop_h = Some((self.crop.h * 1000.0).round().clamp(1.0, 1000.0) as u16);
        self.config.crop_angle = Some(self.crop.angle.round().clamp(-45.0, 45.0) as i16);
        self.settings_dirty = true;
    }

    /// 切换矩形/自由裁剪。第一次进入自由模式时，从当前矩形框生成四点，
    /// 避免用户看到一个与刚才选区无关的默认四边形。
    fn set_crop_free(&mut self, free: bool) {
        if free == self.crop_free {
            return;
        }
        if free && self.quad == CropQuad::default() {
            if let Some(frame) = self.frame() {
                self.quad = CropQuad::from_rect(self.crop, frame.width, frame.height);
            }
        }
        self.crop_free = free;
        self.crop_drag = None;
        self.push_crop();
        self.remember_crop();
    }

    fn crop_pointer_down(&mut self, x: f32, y: f32) {
        if !self.manual_crop {
            return;
        }
        let Some(view) = self.crop_view() else {
            return;
        };
        let mode = if self.crop_free {
            let Some(mode) = quad_hit_test(&view, &self.quad, x, y) else {
                return;
            };
            mode
        } else {
            crop_hit_test(&view, &self.crop, x, y)
        };
        self.crop_drag = Some(CropDrag {
            mode,
            view,
            start: (x, y),
            origin: self.crop,
            origin_quad: self.quad,
        });
    }

    fn crop_pointer_move(&mut self, x: f32, y: f32) {
        let Some(drag) = self.crop_drag else {
            return;
        };
        if self.crop_free {
            self.drag_free(x, y, drag);
            return;
        }
        let view = drag.view;
        let (sin, cos) = drag.origin.angle.to_radians().sin_cos();
        let next = match drag.mode {
            CropDragMode::FreeCorner { .. } | CropDragMode::FreeMove => return,
            CropDragMode::Move => {
                let mut crop = drag.origin;
                crop.cx += (x - drag.start.0) / view.width;
                crop.cy += (y - drag.start.1) / view.height;
                crop
            }
            CropDragMode::Resize { corner: (sx, sy) } => {
                let delta_x = x - drag.start.0;
                let delta_y = y - drag.start.1;
                let local_x = delta_x * cos + delta_y * sin;
                let local_y = -delta_x * sin + delta_y * cos;
                let origin_w = drag.origin.w * view.width;
                let origin_h = drag.origin.h * view.height;
                let new_w = (origin_w + 2.0 * sx * local_x).clamp(32.0, view.width);
                let new_h = (origin_h + 2.0 * sy * local_y).clamp(32.0, view.height);
                // 固定对角，中心随尺寸变化移动一半。
                let shift_x = sx * (new_w - origin_w) / 2.0;
                let shift_y = sy * (new_h - origin_h) / 2.0;
                let mut crop = drag.origin;
                crop.cx += (shift_x * cos - shift_y * sin) / view.width;
                crop.cy += (shift_x * sin + shift_y * cos) / view.height;
                crop.w = new_w / view.width;
                crop.h = new_h / view.height;
                crop
            }
            CropDragMode::Rotate { start_angle } => {
                let center_x = view.left + drag.origin.cx * view.width;
                let center_y = view.top + drag.origin.cy * view.height;
                let angle = (y - center_y).atan2(x - center_x).to_degrees();
                let mut crop = drag.origin;
                crop.angle = (drag.origin.angle + angle - start_angle).clamp(-45.0, 45.0);
                crop
            }
            CropDragMode::NewRect => {
                let left = drag.start.0.min(x).max(view.left);
                let right = drag.start.0.max(x).min(view.left + view.width);
                let top = drag.start.1.min(y).max(view.top);
                let bottom = drag.start.1.max(y).min(view.top + view.height);
                CropRect {
                    cx: (f32::midpoint(left, right) - view.left) / view.width,
                    cy: (f32::midpoint(top, bottom) - view.top) / view.height,
                    w: (right - left) / view.width,
                    h: (bottom - top) / view.height,
                    angle: 0.0,
                }
            }
        }
        .normalized()
        .clamped(view.width, view.height);
        if next != self.crop {
            self.crop = next;
            self.push_crop();
            self.remember_crop();
        }
    }

    fn drag_free(&mut self, x: f32, y: f32, drag: CropDrag) {
        let view = drag.view;
        let mut quad = drag.origin_quad;
        match drag.mode {
            CropDragMode::FreeCorner { index } => {
                if let Some(point) = quad.points.get_mut(index) {
                    point.0 = ((x - view.left) / view.width).clamp(0.0, 1.0);
                    point.1 = ((y - view.top) / view.height).clamp(0.0, 1.0);
                }
            }
            CropDragMode::FreeMove => {
                let dx = (x - drag.start.0) / view.width;
                let dy = (y - drag.start.1) / view.height;
                let min = |values: [f32; 4]| values.iter().copied().fold(f32::INFINITY, f32::min);
                let max =
                    |values: [f32; 4]| values.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                let xs = quad.points.map(|point| point.0);
                let ys = quad.points.map(|point| point.1);
                let dx = dx.clamp(-min(xs), 1.0 - max(xs));
                let dy = dy.clamp(-min(ys), 1.0 - max(ys));
                for point in &mut quad.points {
                    point.0 += dx;
                    point.1 += dy;
                }
            }
            _ => return,
        }
        quad = quad.normalized();
        if quad != self.quad {
            self.quad = quad;
            self.push_crop();
            self.remember_crop();
        }
    }

    fn crop_pointer_up(&mut self) {
        let Some(drag) = self.crop_drag.take() else {
            return;
        };
        // 轻点空白处会生成一个极小的框；恢复原裁剪框。
        if matches!(drag.mode, CropDragMode::NewRect)
            && (self.crop.w * drag.view.width < 24.0 || self.crop.h * drag.view.height < 24.0)
        {
            self.crop = drag.origin;
            self.push_crop();
            self.remember_crop();
        }
    }

    fn crop_reset_rect(&mut self) {
        if self.crop_free {
            self.quad = CropQuad::default();
            self.push_crop();
            self.remember_crop();
            return;
        }
        let (width, height) = self
            .crop_view()
            .map_or((4.0, 3.0), |view| (view.width, view.height));
        self.crop = CropRect::default().clamped(width, height);
        self.push_crop();
        self.remember_crop();
    }

    fn crop_reset_angle(&mut self) {
        let (width, height) = self
            .crop_view()
            .map_or((4.0, 3.0), |view| (view.width, view.height));
        self.crop.angle = 0.0;
        self.crop = self.crop.clamped(width, height);
        self.push_crop();
        self.remember_crop();
    }

    fn capture_feedback(&mut self) -> bool {
        if self.capture_busy {
            self.set_status(i18n::t("status.captureProcessing"));
            return false;
        }
        if self.frame().is_none() {
            self.set_status(i18n::t("status.noFrameCapture"));
            return false;
        }
        self.play_sound(CAMERA_SOUND);
        self.flash();
        self.show_toast(i18n::t("toast.captured"));
        true
    }

    fn rotate_preview(&mut self) {
        self.rotation = (self.rotation + 90) % 360;
        self.worker.set_rotation(self.rotation);
        self.config.rotation = Some(self.rotation as u16);
        self.config.save();
        if let Some(ui) = self.ui() {
            ui.set_rotation_degrees(self.rotation as i32);
        }
        self.show_toast(&i18n::t_args(
            "toast.rotated",
            &[&self.rotation.to_string()],
        ));
    }

    fn capture_now(&mut self) {
        if self.capture_busy {
            self.set_status(i18n::t("status.captureProcessing"));
            return;
        }
        let Some(frame) = self.frame() else {
            self.set_status(i18n::t("status.noFrameCapture"));
            return;
        };
        if self.manual_crop && self.crop_free && !self.quad.is_valid() {
            self.set_status(i18n::t("status.cropQuadInvalid"));
            return;
        }
        let mut options = self.enhance_options();
        if self.manual_crop {
            // 手动裁剪已经确定边界与角度，不再叠加自动检测。
            options.auto_crop = false;
            options.perspective = false;
        }
        let device = self
            .worker
            .lock()
            .selected_name
            .clone()
            .or_else(|| Some("Web Camera".to_string()));
        // 先占用序号：后台处理期间如果用户导入/删除页面，结果回来时不会
        // 与新的 next_seq 冲突。失败时只留下一个空号，不影响后续命名。
        let seq = self.session.next_seq;
        self.session.next_seq = seq.saturating_add(1);
        let job = CaptureJob {
            frame,
            manual_crop: self.manual_crop,
            crop_free: self.crop_free,
            crop: self.crop,
            quad: self.quad,
            options,
            rotation: self.rotation,
            output_format: self.output_format,
            jpeg_quality: self.config.jpeg_quality.unwrap_or(92),
            seq,
            captured_at: doc::now_unix(),
            device,
            output_root: self.output_root.clone(),
            rule: self.rule.clone(),
        };
        let results = Arc::clone(&self.capture_results);
        self.capture_busy = true;
        self.set_status(i18n::t("status.captureProcessing"));
        // 增强、缩放和 JPEG 编码在低配电脑上可能耗时数秒。放到后台线程，
        // 保证预览、按钮和窗口消息始终可响应；完成后由 poll 写回会话。
        thread::spawn(move || {
            let result = run_capture_job(&job);
            results
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(result);
        });
    }

    fn enhance_options(&self) -> imaging::EnhanceOptions {
        let ui = self.ui();
        let (auto_crop, deskew, perspective, remove_shadow, white_background, strength) = ui
            .as_ref()
            .map_or((true, true, true, false, false, 60.0), |ui| {
                (
                    ui.get_auto_crop(),
                    ui.get_auto_deskew(),
                    ui.get_perspective(),
                    ui.get_remove_shadow(),
                    ui.get_white_background(),
                    ui.get_strength(),
                )
            });
        imaging::EnhanceOptions {
            auto_crop,
            perspective,
            deskew,
            remove_shadow,
            white_background,
            strength: strength.round().clamp(0.0, 100.0) as u8,
        }
    }

    fn new_import_path(&self) -> PathBuf {
        let now = naming::TimeStamp::now();
        unique_path(&self.output_root.join(format!(
            "{}_{}.jpg",
            i18n::t("file.import"),
            now.format("yyyyMMdd_HHmmss")
        )))
    }

    fn rebuild_pages(&mut self) {
        let Some(ui) = self.ui() else {
            return;
        };
        let mut items = Vec::with_capacity(self.session.pages.len());
        let mut rows = Vec::with_capacity(self.session.pages.len());
        let pages = self.session.pages.clone();
        for (index, page) in pages.iter().enumerate().rev() {
            rows.push(index);
            let title = page.path.file_name().map_or_else(
                || page.path.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            );
            items.push(PageItem {
                seq: page.seq as i32,
                title: title.into(),
                thumb: self.thumbnail(page),
            });
        }
        self.rows = rows;
        ui.set_pages(ModelRc::from(Rc::new(VecModel::from(items))));
        ui.set_page_count_text(i18n::page_count(self.session.pages.len()).into());
        let selected = self
            .selected_row
            .filter(|row| *row < self.rows.len())
            .map_or(-1, |row| row as i32);
        ui.set_selected_page(selected);
    }

    fn thumbnail(&mut self, page: &doc::Page) -> Image {
        if let Some(image) = self.thumb_cache.get(&page.seq) {
            return image.clone();
        }
        let path = self.output_root.join(&page.path);
        let image = imaging::load_bgra(&path)
            .ok()
            .and_then(|(width, height, data)| {
                imaging::thumbnail_bgra(width, height, &data, 144, 108).ok()
            })
            .map_or_else(Image::default, |(width, height, data)| {
                bgra_to_image(width, height, &data)
            });
        self.thumb_cache.insert(page.seq, image.clone());
        image
    }

    fn apply_formats(&mut self, ui: &MainWindow, formats: Vec<(u32, u32)>) {
        self.formats = formats;
        let mut names = vec![slint::SharedString::from(i18n::t("ui.auto"))];
        names.extend(
            self.formats
                .iter()
                .map(|(width, height)| format!("{width} × {height}").into()),
        );
        ui.set_format_options(ModelRc::from(Rc::new(VecModel::from(names))));
        let index = self
            .output_format
            .and_then(|output| self.formats.iter().position(|format| *format == output))
            .map_or(0, |index| index + 1);
        if index == 0 && self.output_format.is_some() {
            // 摄像头更换后旧分辨率可能不再可用，界面与行为一起退回自动。
            self.output_format = None;
            self.config.capture_width = None;
            self.config.capture_height = None;
            self.settings_dirty = true;
        }
        ui.set_format_index(index as i32);
    }

    fn apply_fps_rates(&mut self, ui: &MainWindow, rates: Vec<u32>) {
        self.fps_rates = rates;
        let names: Vec<slint::SharedString> = self
            .fps_rates
            .iter()
            .map(|rate| format!("{rate} fps").into())
            .collect();
        ui.set_fps_options(ModelRc::from(Rc::new(VecModel::from(names))));
        let desired = u32::from(self.config.record_fps.unwrap_or(0));
        let index = self
            .fps_rates
            .iter()
            .position(|rate| *rate == desired)
            .unwrap_or_else(|| self.fps_rates.len().saturating_sub(1));
        ui.set_fps_index(index as i32);
        if let Some(rate) = self.fps_rates.get(index) {
            if self.config.record_fps != Some(*rate as u8) {
                self.config.record_fps = Some(*rate as u8);
                self.settings_dirty = true;
            }
        }
    }

    /// 把后台拍照任务的结果写回会话；由 40ms 轮询调用。
    fn poll_capture_results(&mut self) {
        let results = {
            let mut queue = self
                .capture_results
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if queue.is_empty() {
                return;
            }
            std::mem::take(&mut *queue)
        };
        for result in results {
            self.capture_busy = false;
            if let Some(error) = result.error {
                self.set_status(&i18n::t_args("status.saveImageFailed", &[&error]));
                continue;
            }
            let Some(path) = result.path else {
                self.set_status(i18n::t("status.captureFailed"));
                continue;
            };
            let name = path.file_name().map_or_else(
                || path.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            );
            let Some(relative) = result.relative else {
                self.set_status(i18n::t("status.captureFailed"));
                continue;
            };
            // 缩略图已在后台生成，UI 线程只做一次小尺寸 BGRA→RGBA 转换。
            if let Some((width, height, data)) = result.thumbnail {
                self.thumb_cache
                    .insert(result.seq, bgra_to_image(width, height, &data));
            }
            self.session.pages.push(doc::Page {
                seq: result.seq,
                path: relative,
                raw: None,
                width: result.width,
                height: result.height,
                captured_at: result.captured_at,
                device: result.device,
            });
            self.session.updated_at = doc::now_unix();
            self.session.closed_cleanly = false;
            let _ = self.store.save(&self.session);
            // 页面列表按最新在前排列：选中第 0 行并滚回顶部，保证新拍的照片可见。
            self.selected_row = Some(0);
            self.rebuild_pages();
            if let Some(ui) = self.ui() {
                ui.set_pages_scroll_y(0.0);
            }
            self.set_status(&i18n::t_args(
                "status.savedPage",
                &[&name, &result.width.to_string(), &result.height.to_string()],
            ));
        }
    }

    fn poll(&mut self) {
        let Some(ui) = self.ui() else {
            return;
        };
        self.poll_capture_results();
        let (
            sequence,
            frame,
            status,
            connected,
            devices,
            devices_version,
            formats,
            formats_version,
            fps_rates,
            fps_rates_version,
            corners,
            corners_frame,
        ) = {
            let guard = self.worker.lock();
            (
                guard.sequence,
                guard.frame.clone(),
                guard.status.clone(),
                guard.connected,
                guard.devices.clone(),
                guard.devices_version,
                guard.formats.clone(),
                guard.formats_version,
                guard.fps_rates.clone(),
                guard.fps_rates_version,
                guard.corners,
                guard.corners_frame,
            )
        };
        if devices_version != self.last_devices_version {
            self.last_devices_version = devices_version;
            self.devices = devices;
            let names = device_labels(&self.devices);
            ui.set_device_options(ModelRc::from(Rc::new(VecModel::from(
                names
                    .into_iter()
                    .map(slint::SharedString::from)
                    .collect::<Vec<_>>(),
            ))));
            // 列表变化（例如双摄的第二个镜头刚刚就绪）时保持当前选择，
            // 不能一律跳回第 0 项，否则用户会觉得“选不了第二个摄像头”。
            let selected = self.worker.lock().selected.clone();
            let index = selected
                .as_deref()
                .and_then(|id| self.devices.iter().position(|camera| camera.id == id))
                .unwrap_or(0);
            ui.set_device_index(index as i32);
        }
        if formats_version != self.last_formats_version {
            self.last_formats_version = formats_version;
            self.apply_formats(&ui, formats);
        }
        if fps_rates_version != self.last_fps_rates_version {
            self.last_fps_rates_version = fps_rates_version;
            self.apply_fps_rates(&ui, fps_rates);
        }
        if status != self.last_status {
            self.last_status.clone_from(&status);
            ui.set_status_text(status.into());
        }
        if connected != self.last_connected {
            self.last_connected = connected;
            ui.set_has_camera(connected);
        }
        let recording = self.recording.is_some();
        if recording != self.last_recording {
            self.last_recording = recording;
            ui.set_recording(recording);
        }
        self.sync_settings_from_ui();
        if sequence != self.last_sequence {
            self.last_sequence = sequence;
            if let Some(frame) = frame {
                let aspect = frame.width as f32 / frame.height.max(1) as f32;
                if (ui.get_preview_aspect() - aspect).abs() > 1e-4 {
                    ui.set_preview_aspect(aspect);
                }
                if self.manual_crop {
                    let clamped = self.crop.clamped(frame.width as f32, frame.height as f32);
                    if clamped != self.crop {
                        self.crop = clamped;
                        self.push_crop();
                    }
                }
                let overlay = if ui.get_auto_crop() { corners } else { None };
                ui.set_preview_source(preview_image(&frame, overlay, corners_frame));
            }
        }
    }

    /// 把扫描设置实时同步到命名规则、配置文件和采集线程。
    ///
    /// 这里的设置没有“应用”按钮；轮询里发现界面值变化就立即生效，并延迟
    /// 落盘，避免用户每敲一个字符都写配置文件。
    fn sync_settings_from_ui(&mut self) {
        let Some(ui) = self.ui() else {
            return;
        };
        let mut changed = false;

        let template = ui.get_file_template().to_string();
        if template != self.rule.template {
            self.rule.template.clone_from(&template);
            self.config.file_template = Some(template);
            changed = true;
        }
        let folder = ui.get_folder_template().to_string();
        if folder != self.rule.folder {
            self.rule.folder.clone_from(&folder);
            self.config.folder_template = Some(folder);
            changed = true;
        }
        let output = ui.get_output_dir().to_string();
        if output != self.last_output_dir {
            let trimmed = output.trim();
            if !trimmed.is_empty() {
                let path = PathBuf::from(trimmed);
                if path != self.output_root {
                    self.set_output_root(path);
                }
                // 以界面里的原始文本为准，避免路径规范化（如末尾斜杠）导致每帧重复同步。
                self.last_output_dir.clone_from(&output);
                changed = true;
            }
        }

        let auto_crop = ui.get_auto_crop();
        if auto_crop != self.last_auto_crop {
            self.last_auto_crop = auto_crop;
            self.config.auto_crop = Some(auto_crop);
            self.worker.set_auto_crop(auto_crop);
            changed = true;
        }
        let manual_crop = ui.get_manual_crop();
        if manual_crop != self.manual_crop {
            self.manual_crop = manual_crop;
            self.config.manual_crop = Some(manual_crop);
            if manual_crop {
                // 手动裁剪优先：打开后立即关闭自动裁边。
                self.last_auto_crop = false;
                self.config.auto_crop = Some(false);
                self.worker.set_auto_crop(false);
                ui.set_auto_crop(false);
            }
            changed = true;
        }
        if self.manual_crop && ui.get_auto_crop() {
            // 用户重新打开自动裁边时退出手动裁剪，两者互斥。
            self.manual_crop = false;
            self.config.manual_crop = Some(false);
            ui.set_manual_crop(false);
            changed = true;
        }
        let deskew = ui.get_auto_deskew();
        if self.config.deskew != Some(deskew) {
            self.config.deskew = Some(deskew);
            changed = true;
        }
        let perspective = ui.get_perspective();
        if self.config.perspective != Some(perspective) {
            self.config.perspective = Some(perspective);
            changed = true;
        }
        let remove_shadow = ui.get_remove_shadow();
        if self.config.remove_shadow != Some(remove_shadow) {
            self.config.remove_shadow = Some(remove_shadow);
            changed = true;
        }
        let white_background = ui.get_white_background();
        if self.config.white_background != Some(white_background) {
            self.config.white_background = Some(white_background);
            changed = true;
        }
        let strength = ui.get_strength().round().clamp(0.0, 100.0) as u8;
        if self.config.enhance_strength != Some(strength) {
            self.config.enhance_strength = Some(strength);
            changed = true;
        }

        if changed {
            self.settings_dirty = true;
        }
        if self.settings_dirty && self.last_settings_save.elapsed() >= Duration::from_millis(600) {
            self.config.save();
            self.settings_dirty = false;
            self.last_settings_save = Instant::now();
        }
    }

    fn set_status(&self, message: &str) {
        if let Some(ui) = self.ui() {
            ui.set_status_text(message.into());
        }
    }

    fn set_language(&mut self, lang: i18n::Lang) {
        i18n::set_language(lang);
        self.config.language = Some(lang.code().to_string());
        self.config.save();
        let Some(ui) = self.ui() else {
            return;
        };
        apply_ui_language(&ui);
        ui.set_page_count_text(i18n::page_count(self.session.pages.len()).into());

        let mut names = vec![slint::SharedString::from(i18n::t("ui.auto"))];
        names.extend(
            self.formats
                .iter()
                .map(|(width, height)| format!("{width} × {height}").into()),
        );
        ui.set_format_options(ModelRc::from(Rc::new(VecModel::from(names))));

        let message = i18n::t("status.languageChanged").to_string();
        {
            let mut guard = self.worker.lock();
            guard.status.clone_from(&message);
        }
        self.last_status.clone_from(&message);
        ui.set_status_text(message.into());

        if let Some(info) = &self.update_info {
            let text = if self.update_downloading {
                i18n::t("status.downloadingUpdate").to_string()
            } else {
                i18n::t_args("dialog.updateBody", &[&info.version])
            };
            ui.set_update_text(text.into());
        }
    }

    fn set_theme_mode(&mut self, mode: ThemeMode) {
        self.theme_mode = mode;
        self.config.theme = Some(mode.code().to_string());
        self.config.save();
        self.apply_theme();
        if let Some(ui) = self.ui() {
            ui.set_theme_index(mode.index() as i32);
        }
    }

    /// 根据当前模式刷新深色状态，并同步 Slint 与原生窗口标题栏。
    fn apply_theme(&mut self) {
        let dark = self.theme_mode.resolve();
        if dark == self.dark {
            return;
        }
        self.dark = dark;
        theme::init_process(dark);
        if let Some(ui) = self.ui() {
            ui.set_dark(dark);
            ui.window().request_redraw();
        }
        let hwnd = usbscan_win::window::main_window();
        if !hwnd.is_null() {
            #[cfg(windows)]
            usbscan_win::theme::apply_window(hwnd, dark);
        }
    }

    /// “跟随系统”模式下定期检查系统主题是否变化。
    fn poll_system_theme(&mut self) {
        if self.theme_mode == ThemeMode::Auto {
            self.apply_theme();
        }
    }

    fn play_sound(&mut self, bytes: &'static [u8]) {
        if self.audio.is_none() {
            self.audio = Audio::new();
        }
        if let Some(audio) = &self.audio {
            audio.play(bytes);
        }
    }

    fn flash(&self) {
        if let Some(ui) = self.ui() {
            ui.set_flash(true);
            let weak = ui.as_weak();
            slint::Timer::single_shot(Duration::from_millis(80), move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_flash(false);
                }
            });
        }
    }

    fn show_toast(&self, message: &str) {
        self.show_toast_for(message, 1600);
    }

    fn show_toast_for(&self, message: &str, millis: u64) {
        if let Some(ui) = self.ui() {
            ui.set_toast_text(message.into());
            ui.set_show_toast(true);
            let weak = ui.as_weak();
            slint::Timer::single_shot(Duration::from_millis(millis), move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_show_toast(false);
                }
            });
        }
    }

    fn start_update_check(&mut self, manual: bool) {
        if self.update_checking {
            if manual {
                self.set_status(i18n::t("ui.checkingUpdates"));
            }
            return;
        }
        self.update_checking = true;
        self.update_check_manual = manual;
        if let Some(ui) = self.ui() {
            ui.set_update_checking(true);
            ui.set_update_up_to_date(false);
            ui.set_update_failed(false);
        }
        if manual {
            self.set_status(i18n::t("ui.checkingUpdates"));
        }
        let slot = Arc::clone(&self.update_check);
        thread::spawn(move || {
            let result = update::check_latest();
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(result);
            }
        });
    }

    fn poll_updates(&mut self) {
        let check = self
            .update_check
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        if let Some(result) = check {
            self.update_checking = false;
            let manual = self.update_check_manual;
            self.update_check_manual = false;
            if let Some(ui) = self.ui() {
                ui.set_update_checking(false);
            }
            match result {
                Ok(Some(info)) => {
                    if let Some(ui) = self.ui() {
                        ui.set_update_up_to_date(false);
                        ui.set_update_failed(false);
                        ui.set_update_version(format!("v{}", info.version).into());
                        ui.set_update_text(
                            i18n::t_args("dialog.updateBody", &[&info.version]).into(),
                        );
                        ui.set_has_update(true);
                    }
                    if manual {
                        self.set_status(&i18n::t_args("status.newVersion", &[&info.version]));
                    }
                    self.update_info = Some(info);
                }
                Ok(None) => {
                    if let Some(ui) = self.ui() {
                        ui.set_update_up_to_date(true);
                        ui.set_update_failed(false);
                    }
                    if manual {
                        self.set_status(i18n::t("status.upToDate"));
                    }
                }
                Err(err) => {
                    if let Some(ui) = self.ui() {
                        ui.set_update_up_to_date(false);
                        ui.set_update_failed(true);
                    }
                    if manual {
                        self.set_status(&i18n::t_args("status.updateCheckFailed", &[&err]));
                    } else {
                        eprintln!("update check failed: {err}");
                    }
                }
            }
        }

        if self.update_downloading {
            let progress = self
                .update_progress
                .lock()
                .map(|progress| *progress)
                .unwrap_or_default();
            if let Some(ui) = self.ui() {
                ui.set_update_progress(progress.fraction().unwrap_or(0.0));
                ui.set_update_progress_visible(true);
            }
            self.set_status(&update_download_text(progress));
        }

        let download = self
            .update_download
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        if let Some(result) = download {
            self.update_downloading = false;
            if let Some(ui) = self.ui() {
                ui.set_update_progress_visible(false);
                ui.set_update_progress(0.0);
            }
            match result {
                Ok(path) => self.finish_update_install(&path),
                Err(err) => {
                    self.set_status(&i18n::t_args("status.updateDownloadFailed", &[&err]));
                    if let Some(ui) = self.ui() {
                        ui.set_update_text(i18n::t("status.updateFailedRetry").into());
                    }
                }
            }
        }
    }

    /// 下载完成后的安装步骤：Windows 直接启动安装器，其它平台按包类型处理。
    fn finish_update_install(&mut self, path: &Path) {
        let kind = self
            .update_info
            .as_ref()
            .and_then(|info| info.kind)
            .unwrap_or(update::PackageKind::WindowsSetup);
        if let Some(ui) = self.ui() {
            ui.set_update_text(i18n::t("status.installingUpdate").into());
        }
        match kind {
            update::PackageKind::WindowsSetup => {
                self.persist_before_update();
                let _ = std::process::Command::new(path).spawn();
                std::process::exit(0);
            }
            update::PackageKind::Deb => self.install_deb_update(path),
            update::PackageKind::Archive => self.install_archive_update(path),
            update::PackageKind::Dmg => self.open_update_dmg(path),
        }
    }

    fn start_update_download(&mut self) {
        if self.update_downloading {
            return;
        }
        let Some(info) = self.update_info.clone() else {
            return;
        };
        if info.installer_url.is_none() {
            let _ = webbrowser::open(&info.release_url);
            self.set_status(i18n::t("status.updateManual"));
            return;
        }
        self.update_downloading = true;
        if let Ok(mut progress) = self.update_progress.lock() {
            *progress = update::DownloadProgress::default();
        }
        if let Some(ui) = self.ui() {
            ui.set_update_text(i18n::t("status.downloadingUpdate").into());
            ui.set_update_progress(0.0);
            ui.set_update_progress_visible(true);
        }
        let slot = Arc::clone(&self.update_download);
        let progress = Arc::clone(&self.update_progress);
        thread::spawn(move || {
            let report = move |value: update::DownloadProgress| {
                if let Ok(mut guard) = progress.lock() {
                    *guard = value;
                }
            };
            let result = update::download_installer(&info, &report);
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(result);
            }
        });
    }

    /// 关闭前持久化会话与配置，供安装/退出前调用。
    fn persist_before_update(&mut self) {
        self.session.closed_cleanly = true;
        let _ = self.store.save(&self.session);
        self.config.save();
    }

    /// 通过 `pkexec dpkg -i` 安装 `.deb` 更新包；失败时定位到安装包并提示手动安装。
    fn install_deb_update(&mut self, path: &Path) {
        self.persist_before_update();
        let path_text = path.to_string_lossy().into_owned();
        match usbscan_win::shell::run_elevated_command(Path::new("dpkg"), &["-i", &path_text]) {
            Ok(0) => std::process::exit(0),
            Ok(code) => {
                self.set_status(&i18n::t_args(
                    "status.updateInstallFailed",
                    &[&format!("dpkg {code}")],
                ));
                usbscan_win::shell::reveal_in_explorer(path);
            }
            Err(
                usbscan_win::shell::ElevatedError::Cancelled
                | usbscan_win::shell::ElevatedError::NotSupported,
            ) => {
                usbscan_win::shell::reveal_in_explorer(path);
                self.set_status(&i18n::t_args(
                    "status.updatePackageReady",
                    &[&path.display().to_string()],
                ));
            }
            Err(err) => {
                self.set_status(&i18n::t_args(
                    "status.updateInstallFailed",
                    &[&err.to_string()],
                ));
                usbscan_win::shell::reveal_in_explorer(path);
            }
        }
    }

    /// 解压便携更新包，并在文件管理器中显示解压结果（macOS 定位到 `.app`）。
    fn install_archive_update(&mut self, path: &Path) {
        let directory = std::env::temp_dir()
            .join("usbscan-update")
            .join("extracted");
        let _ = fs::remove_dir_all(&directory);
        let extracted = fs::create_dir_all(&directory)
            .map_err(|err| err.to_string())
            .and_then(|()| {
                std::process::Command::new("tar")
                    .arg("-xzf")
                    .arg(path)
                    .arg("-C")
                    .arg(&directory)
                    .status()
                    .map_err(|err| err.to_string())
            })
            .and_then(|status| {
                if status.success() {
                    Ok(())
                } else {
                    Err(format!("tar {}", status.code().unwrap_or(-1)))
                }
            });
        match extracted {
            Ok(()) => {
                let app = directory.join("usbscan.app");
                let reveal = if app.exists() { app } else { directory.clone() };
                usbscan_win::shell::reveal_in_explorer(&reveal);
                self.set_status(&i18n::t_args(
                    "status.updatePackageReady",
                    &[&directory.display().to_string()],
                ));
            }
            Err(err) => self.set_status(&i18n::t_args("status.updateExtractFailed", &[&err])),
        }
    }

    /// 打开 macOS `.dmg`，由系统挂载安装映像。
    fn open_update_dmg(&mut self, path: &Path) {
        usbscan_win::shell::open_path(path);
        self.set_status(&i18n::t_args(
            "status.updatePackageReady",
            &[&path.display().to_string()],
        ));
    }

    fn select_device(&mut self, index: usize) {
        let Some(camera) = self.devices.get(index).cloned() else {
            return;
        };
        self.worker
            .select_device(camera.id.clone(), camera.name.clone());
        self.config.last_camera_id = Some(camera.id);
        self.config.last_camera_name = Some(camera.name.clone());
        self.config.save();
        self.set_status(&i18n::t_args("status.switchingCamera", &[&camera.name]));
    }

    fn select_format(&mut self, index: usize) {
        let format = index
            .checked_sub(1)
            .and_then(|index| self.formats.get(index).copied());
        self.output_format = format;
        self.config.capture_width = format.and_then(|(width, _)| u16::try_from(width).ok());
        self.config.capture_height = format.and_then(|(_, height)| u16::try_from(height).ok());
        self.config.save();
        self.set_status(&format.map_or_else(
            || i18n::t("status.resolutionAuto").to_string(),
            |(width, height)| {
                i18n::t_args(
                    "status.resolution",
                    &[&width.to_string(), &height.to_string()],
                )
            },
        ));
    }

    fn select_fps(&mut self, index: usize) {
        let Some(fps) = self
            .fps_rates
            .get(index)
            .copied()
            .or_else(|| self.fps_rates.last().copied())
        else {
            return;
        };
        self.config.record_fps = Some(fps as u8);
        self.config.save();
        self.set_status(&i18n::t_args("status.recordFps", &[&fps.to_string()]));
    }

    /// 当前配置的录像帧率；摄像头不支持时退回其最高帧率。
    fn selected_fps(&self) -> u32 {
        let desired = u32::from(self.config.record_fps.unwrap_or(0));
        if self.fps_rates.is_empty() {
            return if desired > 0 { desired } else { 30 };
        }
        if desired > 0 && self.fps_rates.contains(&desired) {
            return desired;
        }
        self.fps_rates.last().copied().unwrap_or(30)
    }

    fn toggle_record(&mut self) {
        if self.recording.is_none() && !usbscan_win::recorder::recording_supported() {
            self.set_status(i18n::t("status.recordingUnavailable"));
            return;
        }
        self.play_sound(RECORD_SOUND);
        if let Some(recorder) = self.recording.take() {
            self.worker.set_record_sink(None);
            self.record_started = None;
            match recorder.stop() {
                Ok(path) => {
                    self.set_status(&i18n::t_args(
                        "status.recordingSaved",
                        &[&path.display().to_string()],
                    ));
                    self.show_toast(i18n::t("toast.recordingSaved"));
                }
                Err(err) => self.set_status(&i18n::t_args("status.recordingSaveFailed", &[&err])),
            }
            if let Some(ui) = self.ui() {
                ui.set_recording(false);
            }
            return;
        }
        let Some(frame) = self.frame() else {
            self.set_status(i18n::t("status.noFrameRecord"));
            return;
        };
        let directory = self.output_root.join(i18n::t("dir.recordings"));
        if let Err(err) = fs::create_dir_all(&directory) {
            self.set_status(&i18n::t_args(
                "status.createRecordDirFailed",
                &[&err.to_string()],
            ));
            return;
        }
        let name = format!(
            "{}_{}.{}",
            i18n::t("file.recording"),
            naming::TimeStamp::now().format("yyyyMMdd_HHmmss"),
            usbscan_win::recorder::recording_extension()
        );
        let path = unique_path(&directory.join(name));
        let (record_width, record_height) = self.recording_size((frame.width, frame.height));
        let fps = self.selected_fps();
        let (sender, receiver) = sync_channel(4);
        let recorder = Recorder::start(path, record_width, record_height, fps, receiver);
        self.worker.set_record_sink(Some(sender));
        self.recording = Some(recorder);
        self.record_started = Some(Instant::now());
        if let Some(ui) = self.ui() {
            ui.set_recording(true);
            ui.set_recording_elapsed("00:00".into());
        }
        self.set_status(&i18n::t_args(
            "status.recordingNow",
            &[
                &record_width.to_string(),
                &record_height.to_string(),
                &fps.to_string(),
            ],
        ));
        self.show_toast(i18n::t("toast.recordingStarted"));
    }

    /// 录像目标尺寸：界面选定分辨率优先，自动模式使用摄像头原生尺寸。
    fn recording_size(&self, native: (u32, u32)) -> (u32, u32) {
        self.output_format.map_or(native, |(width, height)| {
            if self.rotation % 180 == 90 {
                (height, width)
            } else {
                (width, height)
            }
        })
    }

    /// 刷新预览窗口底部的录像计时。
    fn tick_recording(&mut self) {
        let Some(started) = self.record_started else {
            return;
        };
        let text = format_elapsed(started.elapsed().as_secs());
        if let Some(ui) = self.ui() {
            if ui.get_recording_elapsed().as_str() != text {
                ui.set_recording_elapsed(text.into());
            }
        }
    }

    fn auto_fix_page(&mut self, row: usize, crop: bool) {
        let Some(index) = self.session_index(row) else {
            return;
        };
        let Some(page) = self.session.pages.get(index).cloned() else {
            return;
        };
        let path = self.output_root.join(&page.path);
        let (width, height, data) = match imaging::load_bgra(&path) {
            Ok(image) => image,
            Err(err) => {
                self.set_status(&i18n::t_args("status.loadImageFailed", &[&err.to_string()]));
                return;
            }
        };
        // 纠偏不依赖文档边界：已经裁过边的页面同样需要转正。
        // 裁边不能因为有/没有四边形就提前放弃：检测不到边界时，增强管线会
        // 回退到“背景色包围盒”策略。这里直接把检测与回退都交给模型层。
        let options = imaging::EnhanceOptions {
            auto_crop: crop,
            perspective: crop,
            deskew: !crop,
            strength: 60,
            ..imaging::EnhanceOptions::default()
        };
        let fixed = match imaging::enhance(width, height, &data, options) {
            Ok(image) => image,
            Err(err) => {
                self.set_status(&i18n::t_args(
                    "status.autoProcessFailed",
                    &[&err.to_string()],
                ));
                return;
            }
        };
        if fixed.width == width && fixed.height == height && fixed.bgra == data {
            self.set_status(i18n::t("status.noCorrectionNeeded"));
            if crop {
                // 背景太杂或纸张已铺满画面时无从裁边，提醒用户改善拍摄环境。
                self.show_toast(i18n::t("toast.cropHint"));
            } else {
                self.show_toast(i18n::t("toast.noCorrection"));
            }
            return;
        }
        if let Err(err) = write_jpeg_atomic(
            &path,
            fixed.width,
            fixed.height,
            &fixed.bgra,
            self.config.jpeg_quality.unwrap_or(92),
        ) {
            self.set_status(&i18n::t_args("status.writeBackFailed", &[&err]));
            return;
        }
        if let Some(page) = self.session.pages.get_mut(index) {
            page.width = fixed.width;
            page.height = fixed.height;
        }
        self.thumb_cache.remove(&page.seq);
        self.session.updated_at = doc::now_unix();
        let _ = self.store.save(&self.session);
        self.selected_row = Some(row);
        self.rebuild_pages();
        self.set_status(if crop {
            i18n::t("status.autoCropped")
        } else {
            i18n::t("status.deskewed")
        });
        self.show_toast(if crop {
            i18n::t("toast.autoCropped")
        } else {
            i18n::t("toast.deskewed")
        });
    }

    fn rename_page(&mut self, row: usize) {
        let Some(index) = self.session_index(row) else {
            return;
        };
        let Some(page) = self.session.pages.get(index).cloned() else {
            return;
        };
        let current = page.path.file_name().map_or_else(
            || page.path.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        );
        self.rename_row = Some(row);
        if let Some(ui) = self.ui() {
            ui.set_rename_text(current.into());
            ui.set_show_rename(true);
        }
    }

    fn show_page_menu(&mut self, row: usize) {
        let labels = usbscan_win::page_menu::PageMenuLabels {
            open: i18n::t("menu.open"),
            rename: i18n::t("menu.rename"),
            reveal: i18n::t("menu.reveal"),
            auto_crop: i18n::t("menu.autoCrop"),
            auto_deskew: i18n::t("menu.autoDeskew"),
            ocr: i18n::t("menu.ocr"),
            export_jpg: i18n::t("menu.exportJpg"),
            delete: i18n::t("menu.delete"),
        };
        let command = usbscan_win::page_menu::show_page_menu(&labels);
        self.run_page_menu_command(row, command);
    }

    /// 执行右键菜单命令。Windows 走原生菜单，其它平台走 Slint 内置菜单，
    /// 两边共用这份分发逻辑。
    fn run_page_menu_command(
        &mut self,
        row: usize,
        command: usbscan_win::page_menu::PageMenuCommand,
    ) {
        use usbscan_win::page_menu::PageMenuCommand;
        match command {
            PageMenuCommand::Open => self.open_page(row),
            PageMenuCommand::Rename => self.rename_page(row),
            PageMenuCommand::RevealInExplorer => self.reveal_page(row),
            PageMenuCommand::AutoCrop => self.auto_fix_page(row, true),
            PageMenuCommand::AutoDeskew => self.auto_fix_page(row, false),
            PageMenuCommand::Ocr => {
                self.selected_row = Some(row);
                self.ocr_page();
            }
            PageMenuCommand::ExportJpg => {
                self.selected_row = Some(row);
                self.export_jpg();
            }
            PageMenuCommand::Delete => self.delete_page(row),
            PageMenuCommand::None => {}
        }
    }

    fn page_menu_command(&mut self, row: usize, id: i32) {
        self.run_page_menu_command(row, usbscan_win::page_menu::PageMenuCommand::from_id(id));
    }

    fn open_page(&mut self, row: usize) {
        let Some(path) = self.page_path(row) else {
            return;
        };
        if !path.exists() {
            self.set_status(i18n::t("status.fileMissing"));
            return;
        }
        usbscan_win::shell::open_path(&path);
    }

    fn reveal_page(&mut self, row: usize) {
        let Some(path) = self.page_path(row) else {
            return;
        };
        if !path.exists() {
            self.set_status(i18n::t("status.fileMissing"));
            return;
        }
        usbscan_win::shell::reveal_in_explorer(&path);
    }

    fn page_path(&self, row: usize) -> Option<PathBuf> {
        let index = self.session_index(row)?;
        let page = self.session.pages.get(index)?;
        Some(self.output_root.join(&page.path))
    }

    fn confirm_rename(&mut self, input: &str) {
        let Some(row) = self.rename_row else {
            return;
        };
        let Some(index) = self.session_index(row) else {
            return;
        };
        let Some(page) = self.session.pages.get(index).cloned() else {
            return;
        };
        let old_path = self.output_root.join(&page.path);
        let stem = Path::new(input.trim())
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        if stem.is_empty()
            || stem.chars().any(|ch| {
                ch.is_control()
                    || matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            })
        {
            self.set_status(i18n::t("status.invalidFileName"));
            return;
        }
        let extension = old_path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or("jpg");
        let new_path = old_path.with_file_name(format!("{stem}.{extension}"));
        if new_path.exists() {
            self.set_status(i18n::t("status.fileExists"));
            return;
        }
        if let Err(err) = fs::rename(&old_path, &new_path) {
            self.set_status(&i18n::t_args("status.renameFailed", &[&err.to_string()]));
            return;
        }
        for sidecar in ["txt", "ocr.tsv"] {
            let old = old_path.with_extension(sidecar);
            if old.exists() {
                let _ = fs::rename(old, new_path.with_extension(sidecar));
            }
        }
        if let Ok(relative) = new_path.strip_prefix(&self.output_root) {
            if let Some(page) = self.session.pages.get_mut(index) {
                page.path = relative.to_path_buf();
            }
        }
        self.thumb_cache.remove(&page.seq);
        self.session.updated_at = doc::now_unix();
        let _ = self.store.save(&self.session);
        if let Some(ui) = self.ui() {
            ui.set_show_rename(false);
        }
        self.rename_row = None;
        self.selected_row = Some(row);
        self.rebuild_pages();
        self.set_status(i18n::t("status.renamed"));
    }

    fn delete_page(&mut self, row: usize) {
        let Some(index) = self.session_index(row) else {
            return;
        };
        let Some(page) = self.session.pages.get(index).cloned() else {
            return;
        };
        let path = self.output_root.join(&page.path);
        let trash = paths::app_data_dir().join("trash");
        let _ = fs::create_dir_all(&trash);
        if path.exists() {
            let destination = unique_path(
                &trash.join(
                    page.path
                        .file_name()
                        .unwrap_or_else(|| std::ffi::OsStr::new("page.jpg")),
                ),
            );
            let _ = fs::rename(&path, destination);
        }
        self.session.pages.remove(index);
        self.thumb_cache.remove(&page.seq);
        self.session.updated_at = doc::now_unix();
        let _ = self.store.save(&self.session);
        self.selected_row = None;
        self.rebuild_pages();
        self.set_status(i18n::t("status.movedToTrash"));
    }

    /// 清空左侧页面列表；磁盘上的照片保持不动。
    fn clear_pages(&mut self) {
        if self.session.pages.is_empty() {
            return;
        }
        self.session.pages.clear();
        self.session.updated_at = doc::now_unix();
        self.thumb_cache.clear();
        self.selected_row = None;
        let _ = self.store.save(&self.session);
        self.rebuild_pages();
        if let Some(ui) = self.ui() {
            ui.set_pages_scroll_y(0.0);
        }
        self.set_status(i18n::t("status.pagesCleared"));
    }

    fn import_images(&mut self) {
        let Some(files) = rfd::FileDialog::new()
            .add_filter(i18n::t("dialog.images"), &["jpg", "jpeg", "png", "bmp"])
            .pick_files()
        else {
            return;
        };
        for file in files {
            let Ok((width, height, data)) = imaging::load_bgra(&file) else {
                continue;
            };
            let path = self.new_import_path();
            if write_jpeg_atomic(
                &path,
                width,
                height,
                &data,
                self.config.jpeg_quality.unwrap_or(92),
            )
            .is_err()
            {
                continue;
            }
            let relative = path
                .strip_prefix(&self.output_root)
                .unwrap_or(&path)
                .to_path_buf();
            let seq = self.session.next_seq;
            self.session.pages.push(doc::Page {
                seq,
                path: relative,
                raw: None,
                width,
                height,
                captured_at: doc::now_unix(),
                device: None,
            });
            self.session.next_seq = seq.saturating_add(1);
        }
        self.session.updated_at = doc::now_unix();
        let _ = self.store.save(&self.session);
        // 导入后同样选中列表顶部的最新页面。
        self.selected_row = (!self.session.pages.is_empty()).then_some(0);
        self.rebuild_pages();
        if let Some(ui) = self.ui() {
            ui.set_pages_scroll_y(0.0);
        }
        self.set_status(i18n::t("status.imagesImported"));
    }

    fn export_pdf(&mut self) {
        if self.session.pages.is_empty() {
            self.set_status(i18n::t("status.noPagesToExport"));
            return;
        }
        let Some(path) = rfd::FileDialog::new()
            .set_file_name("usbscan.pdf")
            .add_filter("PDF", &["pdf"])
            .save_file()
        else {
            return;
        };
        let mut jpegs = Vec::new();
        for page in &self.session.pages {
            jpegs.push((
                fs::read(self.output_root.join(&page.path)).unwrap_or_default(),
                page.width,
                page.height,
            ));
        }
        let images: Vec<export::PdfImage<'_>> = jpegs
            .iter()
            .map(|(jpeg, width, height)| export::PdfImage {
                jpeg,
                width: *width,
                height: *height,
                text: &[],
            })
            .collect();
        let result = fs::File::create(&path)
            .and_then(|file| export::write_pdf(std::io::BufWriter::new(file), &images));
        match result {
            Ok(()) => self.set_status(&i18n::t_args(
                "status.pdfExported",
                &[&path.display().to_string()],
            )),
            Err(err) => {
                self.set_status(&i18n::t_args("status.pdfExportFailed", &[&err.to_string()]));
            }
        }
    }

    fn export_jpg(&mut self) {
        let Some(row) = self.selected_row else {
            self.set_status(i18n::t("status.selectPageFirst"));
            return;
        };
        let Some(index) = self.session_index(row) else {
            return;
        };
        let Some(page) = self.session.pages.get(index) else {
            return;
        };
        let source = self.output_root.join(&page.path);
        let Some(path) = rfd::FileDialog::new()
            .set_file_name("page.jpg")
            .add_filter("JPEG", &["jpg"])
            .save_file()
        else {
            return;
        };
        match fs::copy(source, &path) {
            Ok(_) => self.set_status(&i18n::t_args(
                "status.exported",
                &[&path.display().to_string()],
            )),
            Err(err) => {
                self.set_status(&i18n::t_args("status.exportFailed", &[&err.to_string()]));
            }
        }
    }

    fn ocr_page(&mut self) {
        let Some(row) = self.selected_row else {
            self.set_status(i18n::t("status.selectPageFirst"));
            return;
        };
        let Some(index) = self.session_index(row) else {
            return;
        };
        let Some(page) = self.session.pages.get(index) else {
            return;
        };
        let Some(executable) =
            ocr::find_tesseract(self.config.tesseract_path.as_deref().map(Path::new))
        else {
            self.prompt_tesseract_install();
            return;
        };
        let language = self
            .config
            .ocr_language
            .clone()
            .unwrap_or_else(|| ocr::DEFAULT_LANGUAGE.to_string());
        if !ocr::has_language_data(&executable, self.tessdata_dir.as_deref(), &language) {
            self.prompt_tesseract_languages(&language);
            return;
        }
        let path = self.output_root.join(&page.path);
        match ocr::recognize_with_tessdata(
            &executable,
            self.tessdata_dir.as_deref(),
            &path,
            &language,
        ) {
            Ok(text) => {
                let text_path = path.with_extension("txt");
                if let Err(err) = fs::write(&text_path, text.as_bytes()) {
                    self.set_status(&i18n::t_args("status.saveImageFailed", &[&err.to_string()]));
                }
                self.set_status(&i18n::t_args(
                    "status.ocrDone",
                    &[&text.chars().count().to_string()],
                ));
                self.show_toast_for(i18n::t("toast.ocrSaved"), 3000);
                if let Some(ui) = self.ui() {
                    let info = i18n::t_args("dialog.ocrSaved", &[&text_path.display().to_string()]);
                    ui.set_ocr_info(info.into());
                    ui.set_ocr_text(text.into());
                    ui.set_show_ocr_result(true);
                }
            }
            Err(err) => self.set_status(&i18n::t_args("status.ocrFailed", &[&err.to_string()])),
        }
    }

    fn copy_ocr_text(&mut self) {
        // 文本通过 Slint `TextEdit` 的剪贴板接口复制，跨平台一致。
        self.show_toast(i18n::t("ui.copied"));
    }

    fn close_ocr_result(&mut self) {
        if let Some(ui) = self.ui() {
            ui.set_show_ocr_result(false);
        }
    }

    fn prompt_tesseract_install(&mut self) {
        self.set_status(i18n::t("status.tesseractNotFound"));
        if let Some(ui) = self.ui() {
            ui.set_show_about(false);
            ui.set_tesseract_installing(false);
            ui.set_tesseract_title(i18n::t("tesseract.title").into());
            // Linux / macOS 不支持自动安装安装包，直接给出包管理器命令；离线时同样适用。
            #[cfg(target_os = "linux")]
            {
                ui.set_tesseract_status(i18n::t("tesseract.linuxBody").into());
                ui.set_tesseract_install_label(i18n::t("tesseract.known").into());
            }
            #[cfg(target_os = "macos")]
            {
                ui.set_tesseract_status(i18n::t("tesseract.macBody").into());
                ui.set_tesseract_install_label(i18n::t("tesseract.known").into());
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                ui.set_tesseract_status(i18n::t("tesseract.body").into());
                ui.set_tesseract_install_label(i18n::t("tesseract.install").into());
            }
            ui.set_show_tesseract_prompt(true);
        }
    }

    fn prompt_tesseract_languages(&mut self, language: &str) {
        self.set_status(i18n::t("status.tesseractLanguagesMissing"));
        if let Some(ui) = self.ui() {
            ui.set_show_about(false);
            ui.set_tesseract_installing(false);
            ui.set_tesseract_title(i18n::t("tesseract.languageTitle").into());
            let body = i18n::t_args("tesseract.languageBody", &[language]);
            #[cfg(not(windows))]
            let body = format!("{body}\n\n{}", i18n::t("tesseract.offlineHint"));
            ui.set_tesseract_status(body.into());
            ui.set_tesseract_install_label(i18n::t("tesseract.downloadLanguages").into());
            ui.set_show_tesseract_prompt(true);
        }
    }

    fn install_tesseract(&mut self) {
        if self.tesseract_installing {
            return;
        }
        // 非 Windows 不支持静默安装 Tesseract 本体。提示改为说明后，按钮只负责关闭。
        #[cfg(not(windows))]
        {
            let configured = self.config.tesseract_path.as_deref().map(Path::new);
            if ocr::find_tesseract(configured).is_none() {
                if let Some(ui) = self.ui() {
                    ui.set_show_tesseract_prompt(false);
                }
                self.set_status(i18n::t("status.tesseractManual"));
                return;
            }
        }
        self.tesseract_installing = true;
        // 每次安装使用新的取消标记，旧线程持有的标记保持为已取消。
        self.tesseract_cancel = Arc::new(AtomicBool::new(false));
        if let Ok(mut slot) = self.tesseract_install.lock() {
            *slot = None;
        }
        if let Ok(mut progress) = self.tesseract_progress.lock() {
            *progress = tesseract_install::Progress::default();
        }
        if let Some(ui) = self.ui() {
            ui.set_tesseract_installing(true);
            ui.set_tesseract_progress(0.0);
            ui.set_tesseract_status(i18n::t("tesseract.installing").into());
        }
        let slot = Arc::clone(&self.tesseract_install);
        let progress = Arc::clone(&self.tesseract_progress);
        let cancel = Arc::clone(&self.tesseract_cancel);
        let languages = self
            .config
            .ocr_language
            .clone()
            .unwrap_or_else(|| ocr::DEFAULT_LANGUAGE.to_string());
        thread::spawn(move || {
            let report = move |value: tesseract_install::Progress| {
                if let Ok(mut guard) = progress.lock() {
                    *guard = value;
                }
            };
            let result = tesseract_install::install(&languages, &report, &cancel);
            // 用户已关闭提示时丢弃结果，避免弹窗再次出现。
            if !cancel.load(Ordering::SeqCst) {
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some(result);
                }
            }
        });
    }

    fn poll_tesseract(&mut self) {
        if self.tesseract_installing {
            let progress = self
                .tesseract_progress
                .lock()
                .map(|progress| *progress)
                .unwrap_or_default();
            if let Some(ui) = self.ui() {
                let fraction = progress.fraction().unwrap_or_else(|| {
                    if progress.stage == tesseract_install::Stage::Installing {
                        1.0
                    } else {
                        0.0
                    }
                });
                ui.set_tesseract_progress(fraction);
                ui.set_tesseract_status(tesseract_progress_text(progress).into());
            }
        }

        let result = self
            .tesseract_install
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        let Some(result) = result else {
            return;
        };
        // 提示已被用户关闭：丢弃迟到的结果，不再操作界面。
        if !self.tesseract_installing {
            return;
        }
        self.tesseract_installing = false;
        let Some(ui) = self.ui() else {
            return;
        };
        ui.set_tesseract_installing(false);
        match result {
            Ok(installed) => {
                self.config.tesseract_path =
                    Some(installed.executable.to_string_lossy().into_owned());
                self.config.tessdata_dir = installed
                    .tessdata
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned());
                self.config.save();
                self.tessdata_dir = installed.tessdata;
                ui.set_show_tesseract_prompt(false);
                ui.set_tesseract_status(i18n::t("tesseract.installed").into());
                self.set_status(i18n::t("status.tesseractInstalled"));
                self.ocr_page();
            }
            Err(err) => {
                ui.set_tesseract_status(i18n::t_args("tesseract.failed", &[&err]).into());
            }
        }
    }

    fn cancel_tesseract_install(&mut self) {
        // 安装过程中也允许关闭提示：后台线程会尽快停止，结果被丢弃。
        self.tesseract_cancel.store(true, Ordering::SeqCst);
        self.tesseract_installing = false;
        if let Ok(mut progress) = self.tesseract_progress.lock() {
            *progress = tesseract_install::Progress::default();
        }
        if let Some(ui) = self.ui() {
            ui.set_tesseract_installing(false);
            ui.set_tesseract_progress(0.0);
            ui.set_show_tesseract_prompt(false);
        }
    }

    fn set_output_root(&mut self, folder: PathBuf) {
        let empty = self.session.pages.is_empty();
        if empty {
            self.output_root.clone_from(&folder);
        }
        let text = folder.to_string_lossy().into_owned();
        self.last_output_dir.clone_from(&text);
        self.config.output_root = Some(folder);
        if empty {
            if let Some(ui) = self.ui() {
                ui.set_output_dir(text.into());
            }
        }
    }

    fn browse_output(&mut self) {
        let Some(folder) = rfd::FileDialog::new().pick_folder() else {
            return;
        };
        let empty = self.session.pages.is_empty();
        self.set_output_root(folder);
        self.config.save();
        self.set_status(if empty {
            i18n::t("status.outputDirUpdated")
        } else {
            i18n::t("status.outputDirSaved")
        });
    }

    fn session_index(&self, row: usize) -> Option<usize> {
        self.rows.get(row).copied()
    }

    fn shutdown(&mut self) {
        if let Some(recorder) = self.recording.take() {
            self.worker.set_record_sink(None);
            let _ = recorder.stop();
        }
        // 必须在事件循环结束后、进程退出前回收采集线程。若留到进程退出阶段的
        // TLS 析构里再 join，std 会因为线程已被系统终止而 abort。
        self.worker.shutdown();
        self.session.closed_cleanly = true;
        let _ = self.store.save(&self.session);
    }
}

// ---------------------------------------------------------------------------
// 启动与界面绑定
// ---------------------------------------------------------------------------

/// 把下载/安装进度格式化成当前语言的提示。
fn tesseract_progress_text(progress: tesseract_install::Progress) -> String {
    use tesseract_install::Stage;

    if progress.total.is_none() && progress.received == 0 && progress.stage != Stage::Installing {
        return i18n::t("tesseract.installing").to_string();
    }
    let percent = progress
        .fraction()
        .map(|fraction| format!("{}", (fraction * 100.0).round() as u32));
    match progress.stage {
        Stage::Downloading => percent.map_or_else(
            || {
                i18n::t_args(
                    "tesseract.downloadingSize",
                    &[&format!(
                        "{:.1}",
                        progress.received as f64 / (1024.0 * 1024.0)
                    )],
                )
            },
            |percent| i18n::t_args("tesseract.downloading", &[&percent]),
        ),
        Stage::Installing => i18n::t("tesseract.waitingElevation").to_string(),
        Stage::Languages => percent.map_or_else(
            || {
                i18n::t_args(
                    "tesseract.languagesSize",
                    &[&format!("{}", progress.received / 1024)],
                )
            },
            |percent| i18n::t_args("tesseract.languages", &[&percent]),
        ),
    }
}

/// 把更新安装包的下载进度格式化成当前语言的提示。
fn update_download_text(progress: update::DownloadProgress) -> String {
    progress.fraction().map_or_else(
        || {
            if progress.received == 0 {
                i18n::t("status.downloadingUpdate").to_string()
            } else {
                i18n::t_args(
                    "status.downloadingUpdateSize",
                    &[&format!(
                        "{:.1}",
                        progress.received as f64 / (1024.0 * 1024.0)
                    )],
                )
            }
        },
        |fraction| {
            i18n::t_args(
                "status.downloadingUpdatePercent",
                &[&format!("{}", (fraction * 100.0).round() as u32)],
            )
        },
    )
}

/// 进程启动时刻，用于在启动日志里记录相对时间。
static STARTUP_ORIGIN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// 判断配置文件里保存的窗口位置是否还能用。
///
/// Windows 最小化窗口的窗口矩形是 `(-32000, -32000)`；如果关闭时把
/// 它写进配置，下次启动就会把窗口放到屏幕外，用户只会看到“打不开”。
fn window_position_usable(x: i32, y: i32) -> bool {
    // Windows 最小化窗口的矩形是 (-32000,-32000)；其他平台也可能出现
    // 类似的哨兵坐标。这里统一过滤，避免把窗口恢复到看不见的位置。
    if x <= -30_000 && y <= -30_000 {
        return false;
    }
    #[cfg(windows)]
    {
        x.abs() < 100_000 && y.abs() < 100_000 && usbscan_win::window::position_is_on_screen(x, y)
    }
    #[cfg(not(windows))]
    {
        x.abs() < 100_000 && y.abs() < 100_000
    }
}

/// 启动日志路径：`%LOCALAPPDATA%\usbscan\startup.log`（Windows）
/// 或应用数据目录下的 `startup.log`。
///
/// 目标目录不可写时（例如 Windows“受控文件夹访问”拦截了“文档”目录），
/// 退回到临时目录，保证排查“双击没反应”时仍有日志可看。
fn startup_log_path() -> PathBuf {
    STARTUP_LOG_PATH
        .get_or_init(|| {
            let preferred = paths::log_dir().join("startup.log");
            if let Some(parent) = preferred.parent() {
                let _ = fs::create_dir_all(parent);
            }
            for candidate in [
                preferred.clone(),
                std::env::temp_dir().join("usbscan-startup.log"),
            ] {
                let writable = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&candidate)
                    .is_ok();
                if writable {
                    return candidate;
                }
            }
            preferred
        })
        .clone()
}

/// 实际选中的启动日志路径（首次写日志时确定）。
static STARTUP_LOG_PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// 追加一条启动日志。
///
/// Windows 使用 `windows_subsystem = "windows"`，没有控制台；
/// 启动失败时 `eprintln!` 的内容会全部丢失。日志文件是排查
/// “双击没反应”类问题的唯一线索。
fn startup_log(message: &str) {
    use std::io::Write as _;

    let origin = STARTUP_ORIGIN.get_or_init(Instant::now);
    let path = startup_log_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "[{:>6} ms] {message}", origin.elapsed().as_millis());
    }
}

/// 每次启动重写日志，避免历史记录无限增长。
fn reset_startup_log() {
    let path = startup_log_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let renderer = std::env::var("SLINT_BACKEND").unwrap_or_else(|_| "default".into());
    let header = format!(
        "usbscan {} ({}-{}, renderer={renderer})\n",
        update::CURRENT_VERSION,
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let _ = fs::write(&path, header);
    STARTUP_ORIGIN.get_or_init(Instant::now);
}

/// panic 也要写进日志（释放构建使用 `panic = "abort"`，控制台看不到）。
fn install_startup_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        startup_log(&format!("panic: {info}"));
        default_hook(info);
    }));
}

/// 默认渲染器选择。
///
/// **Linux ARM64**：飞腾 D2000 / 鲲鹏等国产 ARM64 桌面常配景嘉微 JM7201 等
/// 显卡，OpenGL 驱动只提供很旧的版本；Slint `FemtoVG` 创建上下文会失败。
///
/// **UOS / Deepin**：部分 x86 显卡驱动在编译 Slint 的 GLSL 时只给出
/// `GLSL:276: warning`，随后在驱动内部段错误（核心已转储）。ARM64 上
/// 软件渲染已经验证可用，因此 UOS/Deepin 无论架构都默认使用软件渲染器。
///
/// 软件渲染器不依赖 GPU，可以稳定启动；需要硬件加速时可显式设置
/// `SLINT_BACKEND=gl`（或 `femtovg`）。
#[cfg(target_os = "linux")]
fn configure_default_renderer() {
    if std::env::var_os("SLINT_BACKEND").is_some() {
        return;
    }
    if cfg!(target_arch = "aarch64") || uos_like_desktop() {
        std::env::set_var("SLINT_BACKEND", "software");
    }
}

#[cfg(not(target_os = "linux"))]
fn configure_default_renderer() {}

/// 是否运行在 UOS / Deepin 桌面。
#[cfg(target_os = "linux")]
fn uos_like_desktop() -> bool {
    // UOS / Deepin 都带有各自的版本文件。
    if [
        "/etc/uos-release",
        "/etc/deepin-version",
        "/etc/uniontech-release",
    ]
    .iter()
    .any(|path| std::path::Path::new(path).exists())
    {
        return true;
    }
    // DDE（深度桌面环境）是 UOS / Deepin 的标志；部分定制系统的
    // os-release 会被改写，用桌面环境名称兜底。
    if std::env::var("XDG_CURRENT_DESKTOP")
        .is_ok_and(|value| value.to_ascii_lowercase().contains("dde"))
    {
        return true;
    }
    // 标准 lsb-release（老版本 UOS）与 os-release。
    ["/etc/os-release", "/etc/lsb-release"]
        .iter()
        .any(|path| std::fs::read_to_string(path).is_ok_and(|text| os_release_is_uos_like(&text)))
}

/// 解析 `/etc/os-release` / `/etc/lsb-release` 内容，判断是否为 UOS / Deepin。
#[cfg(any(test, target_os = "linux"))]
fn os_release_is_uos_like(text: &str) -> bool {
    text.lines().any(|line| {
        let Some((key, value)) = line.split_once('=') else {
            return false;
        };
        let value = value.trim().trim_matches('"');
        match key.trim() {
            "ID" | "ID_LIKE" | "DISTRIB_ID" => value.split_whitespace().any(|id| {
                matches!(
                    id.to_ascii_lowercase().as_str(),
                    "uos" | "deepin" | "uniontech"
                )
            }),
            "NAME" | "PRETTY_NAME" | "DISTRIB_DESCRIPTION" => {
                let lower = value.to_ascii_lowercase();
                lower.contains("uniontech") || lower.contains("deepin") || lower.contains("uos")
            }
            _ => false,
        }
    })
}

/// 当前是否使用 Slint 软件渲染器。
fn using_software_renderer() -> bool {
    std::env::var("SLINT_BACKEND").is_ok_and(|value| {
        value.eq_ignore_ascii_case("software") || value.eq_ignore_ascii_case("sw")
    })
}

/// 渲染器探测标记的路径。
///
/// 使用硬件渲染启动前写入标记，窗口稳定显示后删除。如果上一次启动在创建
/// OpenGL 上下文时崩溃（包括段错误），标记会保留下来，下次启动自动改用
/// 软件渲染器。临时目录不可写时静默放弃这层保护。
fn renderer_probe_path() -> PathBuf {
    std::env::temp_dir().join("usbscan-renderer.probe")
}

/// 在创建 Slint 后端之前决定是否降级到软件渲染器。
///
/// 返回是否因为上次启动崩溃而改用软件渲染器。
fn arm_renderer_probe() -> bool {
    if using_software_renderer() {
        return false;
    }
    // 用户显式指定了别的渲染器（例如 `SLINT_BACKEND=gl`），尊重其选择，
    // 不再因为上次崩溃就覆盖掉。
    if std::env::var_os("SLINT_BACKEND").is_some() {
        return false;
    }
    let path = renderer_probe_path();
    if path.exists() {
        std::env::set_var("SLINT_BACKEND", "software");
        return true;
    }
    let _ = fs::write(&path, b"");
    false
}

/// 窗口已经正常显示，说明硬件渲染没有崩溃，可以删除探测标记。
fn clear_renderer_probe() {
    let _ = fs::remove_file(renderer_probe_path());
}

/// 首次启动失败时，用 Slint 软件渲染器再试一次。
///
/// 部分国产显卡（尤其 ARM64 平台的景嘉微）OpenGL 实现不完整，
/// `FemtoVG` 无法创建上下文；软件渲染器不依赖 GPU，可以正常显示界面。
fn restart_with_software_renderer() -> bool {
    const RETRY_ENV: &str = "USBSCAN_SOFTWARE_RENDERING";
    if std::env::var_os(RETRY_ENV).is_some() {
        return false;
    }
    // 已经在用软件渲染器还失败，说明问题不在渲染器，重试没有意义。
    if std::env::var("SLINT_BACKEND").is_ok_and(|value| value == "software") {
        return false;
    }
    let Ok(executable) = std::env::current_exe() else {
        return false;
    };
    let mut command = std::process::Command::new(executable);
    command.env(RETRY_ENV, "1");
    command.env("SLINT_BACKEND", "software");
    command.args(std::env::args_os().skip(1));
    match command.spawn() {
        Ok(_) => {
            startup_log("已使用软件渲染器重新启动");
            true
        }
        Err(err) => {
            startup_log(&format!("无法以软件渲染器重新启动：{err}"));
            false
        }
    }
}

fn main() {
    configure_default_renderer();
    // 上次硬件渲染在创建 OpenGL 上下文时崩溃过，就改用软件渲染。
    let downgraded = arm_renderer_probe();
    reset_startup_log();
    install_startup_panic_hook();
    startup_log("启动");
    if downgraded {
        startup_log("上次使用硬件渲染启动失败，改用软件渲染器");
    }

    if let Err(err) = run() {
        startup_log(&format!("启动失败：{err}"));

        // OpenGL 初始化失败时换软件渲染器重试一次。
        if restart_with_software_renderer() {
            return;
        }

        let log = startup_log_path();
        startup_log(&format!("日志位置：{}", log.display()));
        eprintln!("usbscan 启动失败：{err}");
        usbscan_win::window::show_error_dialog(
            "UsbScan 启动失败",
            &format!(
                "UsbScan 无法启动：\n{err}\n\n详细信息已写入：\n{}\n\n请将该文件发送给开发者。",
                log.display()
            ),
        );
        std::process::exit(1);
    }
    // 正常退出时清理探测标记，避免下次误判。
    clear_renderer_probe();
    startup_log("正常退出");
}

fn apply_ui_language(ui: &MainWindow) {
    ui.set_t_device(i18n::t("ui.device").into());
    ui.set_t_resolution(i18n::t("ui.resolution").into());
    ui.set_t_fps(i18n::t("ui.fps").into());
    ui.set_t_refresh(i18n::t("ui.refresh").into());
    ui.set_t_record_start(i18n::t("ui.recordStart").into());
    ui.set_t_record_stop(i18n::t("ui.recordStop").into());
    ui.set_t_capture(i18n::t("ui.capture").into());
    ui.set_t_rotate(i18n::t("ui.rotate").into());
    ui.set_t_pages(i18n::t("ui.pages").into());
    ui.set_t_waiting(i18n::t("ui.waiting").into());
    ui.set_t_scan_settings(i18n::t("ui.scanSettings").into());
    ui.set_t_output_dir(i18n::t("ui.outputDir").into());
    ui.set_t_browse(i18n::t("ui.browse").into());
    ui.set_t_file_template(i18n::t("ui.fileTemplate").into());
    ui.set_t_folder_template(i18n::t("ui.folderTemplate").into());
    ui.set_t_import_images(i18n::t("ui.importImages").into());
    ui.set_t_export_pdf(i18n::t("ui.exportPdf").into());
    ui.set_t_enhance(i18n::t("ui.enhance").into());
    ui.set_t_auto_crop(i18n::t("ui.autoCrop").into());
    ui.set_t_auto_deskew(i18n::t("ui.autoDeskew").into());
    ui.set_t_perspective(i18n::t("ui.perspective").into());
    ui.set_t_remove_shadow(i18n::t("ui.removeShadow").into());
    ui.set_t_white_background(i18n::t("ui.whiteBackground").into());
    ui.set_t_strength(i18n::t("ui.strength").into());
    ui.set_t_rename_title(i18n::t("ui.renameTitle").into());
    ui.set_t_cancel(i18n::t("ui.cancel").into());
    ui.set_t_save(i18n::t("ui.save").into());
    ui.set_t_about(i18n::t("ui.about").into());
    ui.set_t_auto_check(i18n::t("ui.autoCheckUpdates").into());
    ui.set_t_update_hint(i18n::t("ui.updateHint").into());
    ui.set_t_check_updates(i18n::t("ui.checkUpdates").into());
    ui.set_t_checking_updates(i18n::t("ui.checkingUpdates").into());
    ui.set_t_up_to_date(i18n::t("status.upToDate").into());
    ui.set_t_retry_check(i18n::t("ui.retryCheck").into());
    ui.set_t_update_title(i18n::t("dialog.updateTitle").into());
    ui.set_t_update_now(i18n::t("dialog.updateNow").into());
    ui.set_t_update_later(i18n::t("dialog.later").into());
    ui.set_t_view_github(i18n::t("ui.viewOnGithub").into());
    ui.set_t_close(i18n::t("ui.close").into());
    ui.set_t_language(i18n::t("ui.language").into());
    ui.set_t_page_prefix(i18n::t("ui.pagePrefix").into());
    ui.set_t_page_suffix(i18n::t("ui.pageSuffix").into());
    ui.set_t_clear_pages(i18n::t("ui.clearPages").into());
    ui.set_t_naming_hint(i18n::t("ui.namingHint").into());
    ui.set_t_clean_hint(i18n::t("ui.cleanBackgroundHint").into());
    ui.set_t_manual_crop(i18n::t("ui.manualCrop").into());
    ui.set_t_manual_crop_hint(i18n::t("ui.manualCropHint").into());
    ui.set_t_crop_reset(i18n::t("ui.cropReset").into());
    ui.set_t_crop_reset_angle(i18n::t("ui.cropResetAngle").into());
    ui.set_t_crop_mode_rect(i18n::t("ui.cropModeRect").into());
    ui.set_t_crop_mode_free(i18n::t("ui.cropModeFree").into());
    ui.set_t_menu_open(i18n::t("menu.open").into());
    ui.set_t_menu_rename(i18n::t("menu.rename").into());
    ui.set_t_menu_reveal(i18n::t("menu.reveal").into());
    ui.set_t_menu_auto_crop(i18n::t("menu.autoCrop").into());
    ui.set_t_menu_auto_deskew(i18n::t("menu.autoDeskew").into());
    ui.set_t_menu_ocr(i18n::t("menu.ocr").into());
    ui.set_t_menu_export_jpg(i18n::t("menu.exportJpg").into());
    ui.set_t_menu_delete(i18n::t("menu.delete").into());
    ui.set_t_ocr_title(i18n::t("dialog.ocrTitle").into());
    ui.set_t_ocr_copy(i18n::t("ui.copy").into());
    ui.set_tesseract_title(i18n::t("tesseract.title").into());
    ui.set_tesseract_install_label(i18n::t("tesseract.install").into());

    let options: Vec<slint::SharedString> = i18n::Lang::ALL
        .iter()
        .map(|lang| lang.native_name().into())
        .collect();
    ui.set_language_options(ModelRc::from(Rc::new(VecModel::from(options))));
    ui.set_language_index(i18n::current().index() as i32);
    ui.set_t_theme(i18n::t("ui.theme").into());
    let themes = vec![
        slint::SharedString::from(i18n::t("theme.auto")),
        slint::SharedString::from(i18n::t("theme.light")),
        slint::SharedString::from(i18n::t("theme.dark")),
    ];
    ui.set_theme_options(ModelRc::from(Rc::new(VecModel::from(themes))));
    apply_naming_variables(ui);
}

/// 命名模板里可一键插入的变量：显示名用当前语言，插入的是模板记号。
fn apply_naming_variables(ui: &MainWindow) {
    let variable = |label: &str, token: &str| NamingVariable {
        label: label.into(),
        token: token.into(),
    };
    let file = vec![
        variable(i18n::t("naming.date"), "{date:yyyyMMdd}"),
        variable(i18n::t("naming.time"), "{time:HHmmss}"),
        variable(i18n::t("naming.seq"), "{seq:3}"),
        variable(i18n::t("naming.user"), "{user}"),
        variable(i18n::t("naming.device"), "{device}"),
    ];
    let folder = vec![
        variable(i18n::t("naming.year"), "{date:yyyy}"),
        variable(i18n::t("naming.month"), "{date:MM}"),
        variable(i18n::t("naming.day"), "{date:dd}"),
        variable(i18n::t("naming.document"), "{doc}"),
    ];
    ui.set_file_variables(ModelRc::from(Rc::new(VecModel::from(file))));
    ui.set_folder_variables(ModelRc::from(Rc::new(VecModel::from(folder))));
}

#[allow(clippy::too_many_lines)]
fn run() -> Result<(), Box<dyn Error>> {
    startup_log("run: 载入配置");
    let mut config = Config::load();
    let language = config
        .language
        .as_deref()
        .and_then(i18n::Lang::from_code)
        .unwrap_or_else(i18n::Lang::from_system);
    i18n::set_language(language);

    startup_log("run: 创建界面");
    let ui = MainWindow::new()?;
    startup_log("run: 界面对象已创建");
    // 界面字体：Windows 保持 Segoe UI；Linux/UOS 与 macOS 交给系统默认字体（含中文回退）。
    ui.set_ui_font_family(
        if cfg!(windows) {
            "Segoe UI Variable Text"
        } else {
            ""
        }
        .into(),
    );
    // Windows 使用系统原生右键菜单；Linux/UOS 与 macOS 使用界面内置菜单。
    ui.set_native_page_menu(cfg!(windows));
    apply_ui_language(&ui);
    ui.set_version_text(format!("v{}", env!("CARGO_PKG_VERSION")).into());
    ui.set_status_text(i18n::t("status.detecting").into());
    ui.set_format_options(ModelRc::from(Rc::new(VecModel::from(vec![
        slint::SharedString::from(i18n::t("ui.auto")),
    ]))));
    let window_width = config.window_width.unwrap_or(1280).clamp(1100, 10000);
    let window_height = config.window_height.unwrap_or(800).clamp(680, 10000);
    // 保存的位置必须落在某台显示器上。旧版本在窗口最小化时关闭会记下
    // (-32000,-32000)，这样的配置会让窗口恢复到屏幕外，看起来就是
    // “双击后没有窗口”。这里直接丢弃无效位置，让 Slint 重新摆放。
    let saved_position = match (config.window_x, config.window_y) {
        (Some(x), Some(y)) if window_position_usable(x, y) => Some((x, y)),
        (Some(x), Some(y)) => {
            startup_log(&format!("run: 忽略屏幕外的窗口位置 ({x}, {y})"));
            None
        }
        _ => None,
    };
    ui.window().set_size(slint::LogicalSize::new(
        window_width as f32,
        window_height as f32,
    ));
    if let Some((x, y)) = saved_position {
        ui.window().set_position(slint::PhysicalPosition::new(x, y));
    }
    let output_root = config
        .output_root
        .clone()
        .filter(|path| path.is_absolute())
        .unwrap_or_else(default_output_root);
    let store = doc::SessionStore::in_dir(paths::app_data_dir());
    // 每次启动都从空白页面列表开始：旧照片仍保留在磁盘上，但不再出现在左侧，
    // 避免把上一次会话的页面误当成新文档的一部分。
    let mut session = doc::Session::new(doc::DEFAULT_DOC_NAME, doc::now_unix());
    session.closed_cleanly = false;
    let mut rule = naming::NamingRule::default();
    if config.file_template.is_none() {
        rule.template = format!(
            "{}_{{date:yyyyMMdd}}_{{time:HHmmss}}_{{seq:3}}",
            i18n::t("file.scan")
        );
    }
    if let Some(template) = &config.file_template {
        rule.template.clone_from(template);
    }
    if let Some(folder) = &config.folder_template {
        rule.folder.clone_from(folder);
    }
    let theme_mode = ThemeMode::from_config(config.theme.as_deref());
    let dark = theme_mode.resolve();
    theme::init_process(dark);
    ui.set_dark(dark);
    ui.set_theme_index(theme_mode.index() as i32);
    ui.set_output_dir(output_root.to_string_lossy().to_string().into());
    ui.set_file_template(rule.template.clone().into());
    ui.set_folder_template(rule.folder.clone().into());
    let manual_crop = config.manual_crop.unwrap_or(false);
    let crop = CropRect::from_config(&config);
    let crop_free = config.crop_free.unwrap_or(false);
    let quad = CropQuad::from_config(&config);
    // 手动裁剪与自动裁边互斥：配置里同时开启时以手动裁剪为准。
    let auto_crop = if manual_crop {
        false
    } else {
        config.auto_crop.unwrap_or(true)
    };
    config.auto_crop = Some(auto_crop);
    ui.set_auto_crop(auto_crop);
    ui.set_manual_crop(manual_crop);
    ui.set_crop_cx(crop.cx);
    ui.set_crop_cy(crop.cy);
    ui.set_crop_w(crop.w);
    ui.set_crop_h(crop.h);
    ui.set_crop_angle(crop.angle);
    ui.set_crop_free(crop_free);
    ui.set_crop_p0x(quad.points[0].0);
    ui.set_crop_p0y(quad.points[0].1);
    ui.set_crop_p1x(quad.points[1].0);
    ui.set_crop_p1y(quad.points[1].1);
    ui.set_crop_p2x(quad.points[2].0);
    ui.set_crop_p2y(quad.points[2].1);
    ui.set_crop_p3x(quad.points[3].0);
    ui.set_crop_p3y(quad.points[3].1);
    ui.set_crop_free_path(quad.path_commands().into());
    ui.set_crop_free_mask(quad.mask_commands().into());
    ui.set_crop_free_valid(quad.is_valid());
    ui.set_preview_aspect(4.0 / 3.0);
    ui.set_auto_deskew(config.deskew.unwrap_or(true));
    ui.set_perspective(config.perspective.unwrap_or(true));
    ui.set_remove_shadow(config.remove_shadow.unwrap_or(false));
    ui.set_white_background(config.white_background.unwrap_or(false));
    ui.set_strength(f32::from(config.enhance_strength.unwrap_or(60)));
    ui.set_version_text(format!("v{}", update::CURRENT_VERSION).into());
    ui.set_auto_check_updates(config.auto_check_updates.unwrap_or(true));
    let rotation = u32::from(config.rotation.unwrap_or(0) % 360);
    ui.set_rotation_degrees(rotation as i32);

    let worker = Worker::start();
    {
        let mut shared = worker.lock();
        shared.selected.clone_from(&config.last_camera_id);
        shared.selected_name.clone_from(&config.last_camera_name);
        shared.rotation = rotation;
        shared.auto_crop = auto_crop;
    }

    let tessdata_dir = config
        .tessdata_dir
        .as_ref()
        .map(PathBuf::from)
        .filter(|path| path.is_dir());
    let output_format = match (config.capture_width, config.capture_height) {
        (Some(width), Some(height)) => Some((u32::from(width), u32::from(height))),
        _ => None,
    };
    let last_auto_crop = auto_crop;
    let last_output_dir = output_root.to_string_lossy().into_owned();
    let state = std::rc::Rc::new(std::cell::RefCell::new(AppState {
        ui: ui.as_weak(),
        worker,
        config,
        dark,
        theme_mode,
        session,
        store,
        output_root,
        rule,
        devices: Vec::new(),
        formats: Vec::new(),
        fps_rates: Vec::new(),
        output_format,
        rows: Vec::new(),
        selected_row: None,
        thumb_cache: HashMap::new(),
        last_sequence: 0,
        last_devices_version: 0,
        last_formats_version: 0,
        last_fps_rates_version: 0,
        last_status: String::new(),
        last_auto_crop,
        manual_crop,
        crop_free,
        crop,
        quad,
        crop_drag: None,
        last_connected: false,
        last_recording: false,
        last_output_dir,
        settings_dirty: false,
        last_settings_save: Instant::now(),
        recording: None,
        record_started: None,
        rotation,
        rename_row: None,
        audio: None,
        update_check: Arc::new(Mutex::new(None)),
        update_download: Arc::new(Mutex::new(None)),
        update_progress: Arc::new(Mutex::new(update::DownloadProgress::default())),
        update_info: None,
        update_checking: false,
        update_check_manual: false,
        update_downloading: false,
        tessdata_dir,
        tesseract_install: Arc::new(Mutex::new(None)),
        tesseract_progress: Arc::new(Mutex::new(tesseract_install::Progress::default())),
        tesseract_cancel: Arc::new(AtomicBool::new(false)),
        tesseract_installing: false,
        timer: None,
        capture_results: Arc::new(Mutex::new(Vec::new())),
        capture_busy: false,
    }));

    wire_callbacks(&ui, &state);
    {
        let mut app = state.borrow_mut();
        // 启动时默认选中最新一页（列表顶部），与拍照后的行为一致。
        app.selected_row = (!app.session.pages.is_empty()).then_some(0);
        app.rebuild_pages();
        if let Some(ui) = app.ui() {
            ui.set_pages_scroll_y(0.0);
        }
    }

    if state.borrow().config.auto_check_updates.unwrap_or(true) {
        state.borrow_mut().start_update_check(false);
    }

    startup_log("run: 显示窗口");
    ui.show()?;
    startup_log("run: 窗口已显示");
    {
        let weak = ui.as_weak();
        let state_close = std::rc::Rc::clone(&state);
        ui.window().on_close_requested(move || {
            if let Some(ui) = weak.upgrade() {
                let mut app = state_close.borrow_mut();
                // 确保关闭前最后 40ms 内的开关/滑块改动也写入配置。
                app.sync_settings_from_ui();
                // 最小化时窗口矩形是 (-32000,-32000)，尺寸也只有标题栏大小。
                // 把它写进配置会让下次启动的窗口落在屏幕外，表现为“双击后
                // 没有窗口”，所以只在正常显示状态下记录窗口几何。
                let hwnd = usbscan_win::window::main_window();
                let minimized = !hwnd.is_null() && usbscan_win::window::is_minimized(hwnd);
                if !minimized {
                    // 直接读 Win32 矩形：最小化或窗口被外部移动时 Slint 缓存的
                    // 几何不可靠；取不到时退回 Slint 的值。
                    let scale = ui.window().scale_factor();
                    let size = ui.window().size();
                    let (width, height) =
                        usbscan_win::window::client_size().unwrap_or((size.width, size.height));
                    let position = usbscan_win::window::outer_position().or_else(|| {
                        let position = ui.window().position();
                        Some((position.x, position.y))
                    });
                    if let Some((x, y)) = position {
                        if width > 0 && height > 0 && window_position_usable(x, y) {
                            app.config.window_width =
                                Some(((width as f32) / scale).round().max(1.0) as u32);
                            app.config.window_height =
                                Some(((height as f32) / scale).round().max(1.0) as u32);
                            app.config.window_x = Some(x);
                            app.config.window_y = Some(y);
                        }
                    }
                }
                app.config.save();
                // 关闭窗口后退出事件循环：本程序没有托盘图标，隐藏窗口会让
                // 进程留在后台，看上去就像“软件还在运行但没有窗口”。
                slint::quit_event_loop().ok();
            }
            slint::CloseRequestResponse::HideWindow
        });
    }
    let apply_geometry = |ui: &MainWindow| {
        let scale = ui.window().scale_factor();
        let width = (window_width as f32 * scale).round().max(1.0) as u32;
        let height = (window_height as f32 * scale).round().max(1.0) as u32;
        let (x, y) = saved_position.unwrap_or_else(|| {
            let current = ui.window().position();
            (current.x, current.y)
        });
        let _ = usbscan_win::window::set_client_geometry(x, y, width, height);
    };
    apply_geometry(&ui);
    if usbscan_win::window::ensure_on_screen() {
        startup_log("run: 窗口原在屏幕外，已移回主显示器中央");
    }
    {
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(200), move || {
            if let Some(ui) = weak.upgrade() {
                let scale = ui.window().scale_factor();
                let width = (window_width as f32 * scale).round().max(1.0) as u32;
                let height = (window_height as f32 * scale).round().max(1.0) as u32;
                let (x, y) = saved_position.unwrap_or_else(|| {
                    let current = ui.window().position();
                    (current.x, current.y)
                });
                let _ = usbscan_win::window::set_client_geometry(x, y, width, height);
                // 显示器分辨率/布局可能在启动过程中才就绪，再校正一次。
                usbscan_win::window::ensure_on_screen();
                usbscan_win::window::set_window_icon();
                // `ui.show()` 返回时原生窗口可能还没创建，主题要等句柄可用再应用。
                #[cfg(windows)]
                {
                    let hwnd = usbscan_win::window::main_window();
                    if !hwnd.is_null() {
                        usbscan_win::theme::apply_window(hwnd, dark);
                    }
                }
            }
        });
    }
    // 窗口稳定显示两秒后删除渲染器探测标记：下次启动即使遇到
    // 进程被强杀，也不会误判为 OpenGL 崩溃。
    slint::Timer::single_shot(Duration::from_secs(2), clear_renderer_probe);
    {
        let weak = ui.as_weak();
        let timer_state = std::rc::Rc::clone(&state);
        // 窗口句柄在 `ui.show()` 之后才由 winit 创建，这里缓存并在拿到后固定。
        let hwnd = std::cell::Cell::new(usbscan_win::window::main_window());
        let was_minimized = std::cell::Cell::new(false);
        let was_visible = std::cell::Cell::new(false);
        let last_tick = std::cell::Cell::new(std::time::Instant::now());
        let last_theme_check = std::cell::Cell::new(std::time::Instant::now());
        let timer = slint::Timer::default();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(40),
            move || {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                let now = std::time::Instant::now();
                let long_gap = now.duration_since(last_tick.replace(now)) > Duration::from_secs(2);
                let mut handle = hwnd.get();
                if handle.is_null() {
                    handle = usbscan_win::window::main_window();
                    hwnd.set(handle);
                    was_minimized
                        .set(!handle.is_null() && usbscan_win::window::is_minimized(handle));
                    was_visible.set(!handle.is_null() && usbscan_win::window::is_visible(handle));
                }
                if !handle.is_null() {
                    let minimized = usbscan_win::window::is_minimized(handle);
                    let visible = usbscan_win::window::is_visible(handle);
                    let restored = (was_minimized.replace(minimized) && !minimized)
                        || (was_visible.replace(visible) && visible)
                        || (long_gap && visible && !minimized);
                    if restored {
                        // Windows 可能在最小化后丢弃窗口表面，而软件渲染器仍按旧画面
                        // 做局部重绘。改变全屏覆盖层的一个透明度色阶可强制整窗重绘。
                        let tick = ui.get_redraw_tick();
                        ui.set_redraw_tick(i32::from(tick == 0));
                        ui.window().request_redraw();
                    }
                }
                let mut app = timer_state.borrow_mut();
                if now.duration_since(last_theme_check.replace(now)) > Duration::from_secs(3) {
                    app.poll_system_theme();
                }
                app.poll();
                app.poll_updates();
                app.poll_tesseract();
                app.tick_recording();
            },
        );
        state.borrow_mut().timer = Some(timer);
    }

    startup_log("run: 进入事件循环");
    slint::run_event_loop()?;
    startup_log("run: 事件循环结束");
    state.borrow_mut().shutdown();
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn wire_callbacks(ui: &MainWindow, state: &std::rc::Rc<std::cell::RefCell<AppState>>) {
    {
        let state = std::rc::Rc::clone(state);
        ui.on_capture(move || {
            let should_capture = state.borrow_mut().capture_feedback();
            if should_capture {
                let state = std::rc::Rc::clone(&state);
                slint::Timer::single_shot(Duration::from_millis(90), move || {
                    state.borrow_mut().capture_now();
                });
            }
        });
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_toggle_record(move || state.borrow_mut().toggle_record());
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_rotate_preview(move || state.borrow_mut().rotate_preview());
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_device_changed(move |index| state.borrow_mut().select_device(index as usize));
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_format_changed(move |index| state.borrow_mut().select_format(index as usize));
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_fps_changed(move |index| state.borrow_mut().select_fps(index as usize));
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_page_selected(move |row| state.borrow_mut().selected_row = Some(row as usize));
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_rename_page(move |row| state.borrow_mut().rename_page(row as usize));
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_open_page(move |row| state.borrow_mut().open_page(row as usize));
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_page_menu(move |row| state.borrow_mut().show_page_menu(row as usize));
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_page_menu_command(move |row, command| {
            state.borrow_mut().page_menu_command(row as usize, command);
        });
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_crop_pointer_down(move |x, y| state.borrow_mut().crop_pointer_down(x, y));
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_crop_pointer_move(move |x, y| state.borrow_mut().crop_pointer_move(x, y));
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_crop_pointer_up(move || state.borrow_mut().crop_pointer_up());
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_crop_reset_rect(move || state.borrow_mut().crop_reset_rect());
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_crop_reset_angle(move || state.borrow_mut().crop_reset_angle());
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_crop_set_free(move |free| state.borrow_mut().set_crop_free(free));
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_delete_page(move |row| state.borrow_mut().delete_page(row as usize));
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_clear_pages(move || state.borrow_mut().clear_pages());
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_auto_crop_page(move |row| state.borrow_mut().auto_fix_page(row as usize, true));
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_auto_deskew_page(move |row| state.borrow_mut().auto_fix_page(row as usize, false));
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_rename_confirm(move |text| state.borrow_mut().confirm_rename(text.as_str()));
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_rename_cancel(move || {
            let mut app = state.borrow_mut();
            app.rename_row = None;
            if let Some(ui) = app.ui() {
                ui.set_show_rename(false);
            }
        });
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_import_images(move || state.borrow_mut().import_images());
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_export_pdf(move || state.borrow_mut().export_pdf());
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_export_jpg(move || state.borrow_mut().export_jpg());
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_ocr_page(move || state.borrow_mut().ocr_page());
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_browse_output(move || state.borrow_mut().browse_output());
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_refresh_devices(move || {
            state.borrow_mut().worker.refresh();
            state.borrow_mut().set_status(i18n::t("status.redetecting"));
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_open_about(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_show_about(true);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_close_about(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_show_about(false);
            }
        });
    }
    ui.on_open_github(update::open_repo);
    {
        let state = std::rc::Rc::clone(state);
        ui.on_auto_check_changed(move |enabled| {
            let mut app = state.borrow_mut();
            app.config.auto_check_updates = Some(enabled);
            app.config.save();
            if enabled {
                app.start_update_check(false);
            }
        });
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_install_update(move || state.borrow_mut().start_update_download());
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_check_updates(move || state.borrow_mut().start_update_check(true));
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_language_changed(move |index| {
            state
                .borrow_mut()
                .set_language(i18n::Lang::from_index(index as usize));
        });
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_theme_changed(move |index| {
            state
                .borrow_mut()
                .set_theme_mode(ThemeMode::from_index(index as usize));
        });
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_install_tesseract(move || state.borrow_mut().install_tesseract());
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_cancel_tesseract(move || state.borrow_mut().cancel_tesseract_install());
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_copy_ocr_text(move || state.borrow_mut().copy_ocr_text());
    }
    {
        let state = std::rc::Rc::clone(state);
        ui.on_close_ocr_result(move || state.borrow_mut().close_ocr_result());
    }
}

// ---------------------------------------------------------------------------
// 图像与文件辅助
// ---------------------------------------------------------------------------

/// 按手动裁剪框（可旋转）提取画面。裁剪框已归一化，输出为直边矩形。
fn crop_frame(frame: &capture::Frame, crop: CropRect) -> capture::Frame {
    let corners = crop
        .clamped(frame.width as f32, frame.height as f32)
        .corners(frame.width, frame.height);
    match imaging::perspective_from_corners(frame.width, frame.height, &frame.data, &corners) {
        Ok((width, height, data)) => capture::Frame {
            width,
            height,
            format: capture::PixelFormat::Bgra8,
            data,
            timestamp: frame.timestamp,
        },
        Err(_) => frame.clone(),
    }
}

/// 按自由四点提取画面并纠正透视形变（输出为拉直后的矩形）。
fn crop_frame_quad(frame: &capture::Frame, quad: CropQuad) -> capture::Frame {
    let corners = quad.normalized().corners(frame.width, frame.height);
    match imaging::perspective_from_corners(frame.width, frame.height, &frame.data, &corners) {
        Ok((width, height, data)) => capture::Frame {
            width,
            height,
            format: capture::PixelFormat::Bgra8,
            data,
            timestamp: frame.timestamp,
        },
        Err(_) => frame.clone(),
    }
}

fn preview_image(
    frame: &capture::Frame,
    corners: Option<[(f64, f64); 4]>,
    corners_frame: Option<(u32, u32)>,
) -> Image {
    let scale = (f64::from(PREVIEW_MAX_SIDE) / f64::from(frame.width.max(1)))
        .min(f64::from(PREVIEW_MAX_SIDE) / f64::from(frame.height.max(1)))
        .min(1.0);
    // 只在需要缩小时分配新缓冲区；否则直接借用采集帧，省掉一次整帧拷贝。
    let scaled = if scale < 1.0 {
        imaging::thumbnail_bgra(
            frame.width,
            frame.height,
            &frame.data,
            PREVIEW_MAX_SIDE,
            PREVIEW_MAX_SIDE,
        )
        .ok()
    } else {
        None
    };
    let (width, height, data) = match &scaled {
        Some((width, height, data)) => (*width, *height, data.as_slice()),
        None => (frame.width, frame.height, frame.data.as_slice()),
    };
    let mut image = bgra_to_buffer(width, height, data);
    if let (Some(corners), Some((frame_width, frame_height))) = (corners, corners_frame) {
        let sx = f64::from(width) / f64::from(frame_width.max(1));
        let sy = f64::from(height) / f64::from(frame_height.max(1));
        let scaled = corners.map(|(x, y)| (x * sx, y * sy));
        draw_overlay(image.make_mut_bytes(), width, height, &scaled);
    }
    Image::from_rgba8(image)
}

fn bgra_to_buffer(width: u32, height: u32, data: &[u8]) -> SharedPixelBuffer<Rgba8Pixel> {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
    let dst = buffer.make_mut_bytes();
    // 逐像素交换 R/B，并强制不透明：部分摄像头驱动把 alpha 写成 0，
    // 直接透传会让预览整块变黑。
    for (src, out) in data
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<4>().0)
    {
        out[0] = src[2];
        out[1] = src[1];
        out[2] = src[0];
        out[3] = 255;
    }
    buffer
}

fn bgra_to_image(width: u32, height: u32, data: &[u8]) -> Image {
    Image::from_rgba8(bgra_to_buffer(width, height, data))
}

fn draw_overlay(data: &mut [u8], width: u32, height: u32, corners: &[(f64, f64); 4]) {
    let accent = [10u8, 132, 255, 255];
    let halo = [255u8, 255, 255, 230];
    for index in 0..4 {
        let start = corners[index];
        let end = corners[(index + 1) % 4];
        draw_line(data, width, height, start, end, halo, 2);
    }
    for index in 0..4 {
        let start = corners[index];
        let end = corners[(index + 1) % 4];
        draw_line(data, width, height, start, end, accent, 1);
    }
    for (x, y) in corners {
        draw_handle(data, width, height, *x, *y, halo, 6);
    }
    for (x, y) in corners {
        draw_handle(data, width, height, *x, *y, accent, 4);
    }
}

fn draw_line(
    data: &mut [u8],
    width: u32,
    height: u32,
    start: (f64, f64),
    end: (f64, f64),
    color: [u8; 4],
    radius: i32,
) {
    let steps = (end.0 - start.0).abs().max((end.1 - start.1).abs()).ceil() as i32;
    for step in 0..=steps.max(1) {
        let t = f64::from(step) / f64::from(steps.max(1));
        let x = (start.0 + (end.0 - start.0) * t).round() as i32;
        let y = (start.1 + (end.1 - start.1) * t).round() as i32;
        for dy in -radius..=radius {
            for dx in -radius..=radius {
                set_pixel(data, width, height, x + dx, y + dy, color);
            }
        }
    }
}

fn draw_handle(
    data: &mut [u8],
    width: u32,
    height: u32,
    x: f64,
    y: f64,
    color: [u8; 4],
    radius: i32,
) {
    let cx = x.round() as i32;
    let cy = y.round() as i32;
    for dy in -radius..=radius {
        for dx in -radius..=radius {
            set_pixel(data, width, height, cx + dx, cy + dy, color);
        }
    }
}

fn set_pixel(data: &mut [u8], width: u32, height: u32, x: i32, y: i32, color: [u8; 4]) {
    if x < 0 || y < 0 || x >= width as i32 || y >= height as i32 {
        return;
    }
    let offset = (y as usize * width as usize + x as usize) * 4;
    if offset + 3 < data.len() {
        data[offset..offset + 4].copy_from_slice(&color);
    }
}

fn write_jpeg_atomic(
    path: &Path,
    width: u32,
    height: u32,
    bgra: &[u8],
    quality: u8,
) -> Result<(), String> {
    let temp = path.with_extension("tmp.jpg");
    let mut jpeg = Vec::new();
    imaging::encode_jpeg_bgra(width, height, bgra, quality, &mut jpeg)
        .map_err(|err| err.to_string())?;
    fs::write(&temp, jpeg).map_err(|err| err.to_string())?;
    fs::rename(&temp, path).map_err(|err| {
        let _ = fs::remove_file(&temp);
        err.to_string()
    })
}

fn unique_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let stem = path
        .file_stem()
        .map_or_else(|| "page".into(), std::ffi::OsStr::to_os_string);
    let extension = path
        .extension()
        .map_or_else(|| "jpg".into(), std::ffi::OsStr::to_os_string);
    for index in 2..1000 {
        let candidate = path.with_file_name(format!(
            "{}_{index}.{}",
            stem.to_string_lossy(),
            extension.to_string_lossy()
        ));
        if !candidate.exists() {
            return candidate;
        }
    }
    path.to_path_buf()
}

/// 把秒数格式化成录像计时：不足一小时为 `mm:ss`，否则为 `h:mm:ss`。
fn format_elapsed(total: u64) -> String {
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

fn default_output_root() -> PathBuf {
    usbscan_win::paths::default_output_root()
}

#[cfg(test)]
mod tests {
    use super::{
        crop_frame, crop_frame_quad, crop_hit_test, device_labels, imaging, naming,
        os_release_is_uos_like, quad_hit_test, run_capture_job, window_position_usable, CaptureJob,
        CropDragMode, CropQuad, CropRect, CropView,
    };
    use std::sync::Arc;
    use usbscan_capture as capture;

    #[test]
    fn detects_uos_like_os_release() {
        assert!(os_release_is_uos_like(
            "NAME=\"UnionTech OS Desktop 20 Pro\"\nID=uos\nVERSION_ID=\"20\"\n"
        ));
        assert!(os_release_is_uos_like("NAME=\"deepin\"\nID=deepin\n"));
        assert!(os_release_is_uos_like("NAME=UnionTech OS\n"));
        assert!(os_release_is_uos_like("ID=uos\n"));
        assert!(os_release_is_uos_like(
            "DISTRIB_ID=uos\nDISTRIB_DESCRIPTION=\"UnionTech OS Desktop 20 Pro\"\n"
        ));
        assert!(!os_release_is_uos_like(
            "NAME=\"Ubuntu\"\nID=ubuntu\nID_LIKE=debian\n"
        ));
        assert!(!os_release_is_uos_like(""));
    }

    #[test]
    fn off_screen_window_positions_are_rejected() {
        // 最小化窗口的 GetWindowRect 会返回 (-32000,-32000)。
        assert!(!window_position_usable(-32000, -32000));
        assert!(!window_position_usable(0, i32::MAX));
    }

    fn solid_frame(width: u32, height: u32) -> capture::Frame {
        capture::Frame {
            width,
            height,
            format: capture::PixelFormat::Bgra8,
            data: vec![255; width as usize * height as usize * 4],
            timestamp: 0,
        }
    }

    #[test]
    fn rotated_crop_stays_inside_the_frame() {
        let crop = CropRect {
            cx: 0.05,
            cy: 0.95,
            w: 0.9,
            h: 0.9,
            angle: 40.0,
        }
        .clamped(1000.0, 800.0);
        let corners = crop.corners(1000, 800);
        for (x, y) in corners {
            assert!((-0.5..=1000.5).contains(&x), "x={x}");
            assert!((-0.5..=800.5).contains(&y), "y={y}");
        }
    }

    #[test]
    fn manual_crop_extracts_the_selected_area() {
        let frame = solid_frame(100, 80);
        let crop = CropRect {
            cx: 0.5,
            cy: 0.5,
            w: 0.5,
            h: 0.5,
            angle: 0.0,
        };
        let output = crop_frame(&frame, crop);
        assert!(output.width.abs_diff(50) <= 1, "width={}", output.width);
        assert!(output.height.abs_diff(40) <= 1, "height={}", output.height);
        assert!(output.data.iter().all(|&value| value == 255));
    }

    #[test]
    fn crop_hit_test_finds_handles_and_body() {
        let view = CropView {
            width: 400.0,
            height: 300.0,
            left: 0.0,
            top: 0.0,
        };
        let crop = CropRect {
            cx: 0.5,
            cy: 0.5,
            w: 0.5,
            h: 0.5,
            angle: 0.0,
        };
        assert!(matches!(
            crop_hit_test(&view, &crop, 200.0, 150.0),
            CropDragMode::Move
        ));
        assert!(matches!(
            crop_hit_test(&view, &crop, 100.0, 75.0),
            CropDragMode::Resize { .. }
        ));
        assert!(matches!(
            crop_hit_test(&view, &crop, 200.0, 55.0),
            CropDragMode::Rotate { .. }
        ));
        assert!(matches!(
            crop_hit_test(&view, &crop, 10.0, 10.0),
            CropDragMode::NewRect
        ));
    }

    #[test]
    fn quad_roundtrips_through_the_config_string() {
        let quad = CropQuad::parse("40,40;960,40;960,960;40,960").expect("parse");
        assert!((quad.points[2].0 - 0.96).abs() < 1e-6);
        assert_eq!(CropQuad::parse(&quad.to_config()), Some(quad));
        assert!(CropQuad::parse("1,2;3,4").is_none());
        assert!(CropQuad::parse("a,b;1,2;3,4;5,6").is_none());
    }

    #[test]
    fn quad_validity_rejects_crossed_corners() {
        let convex = CropQuad {
            points: [(0.1, 0.1), (0.9, 0.1), (0.9, 0.9), (0.1, 0.9)],
        };
        assert!(convex.is_valid());
        // 蝴蝶结：左上→右下→右上→左下，边相交。
        let crossed = CropQuad {
            points: [(0.1, 0.1), (0.9, 0.9), (0.9, 0.1), (0.1, 0.9)],
        };
        assert!(!crossed.is_valid());
        let collapsed = CropQuad {
            points: [(0.5, 0.5), (0.5, 0.5), (0.5, 0.5), (0.5, 0.5)],
        };
        assert!(!collapsed.is_valid());
    }

    #[test]
    fn free_crop_extracts_and_straightens_the_quad() {
        let frame = solid_frame(100, 80);
        let quad = CropQuad {
            points: [(0.25, 0.25), (0.75, 0.25), (0.75, 0.75), (0.25, 0.75)],
        };
        let output = crop_frame_quad(&frame, quad);
        assert!(output.width.abs_diff(50) <= 1, "width={}", output.width);
        assert!(output.height.abs_diff(40) <= 1, "height={}", output.height);
        assert!(output.data.iter().all(|&value| value == 255));
    }

    #[test]
    fn from_rect_keeps_a_rotated_selection_inside_the_frame() {
        let crop = CropRect {
            cx: 0.5,
            cy: 0.5,
            w: 0.8,
            h: 0.8,
            angle: 30.0,
        };
        let quad = CropQuad::from_rect(crop, 1000, 800);
        for (x, y) in quad.points {
            assert!((0.0..=1.0).contains(&x), "x={x}");
            assert!((0.0..=1.0).contains(&y), "y={y}");
        }
        assert!(quad.is_valid());
    }

    #[test]
    fn quad_path_commands_match_the_normalized_points() {
        let quad = CropQuad {
            points: [(0.1, 0.2), (0.8, 0.25), (0.9, 0.75), (0.05, 0.9)],
        };
        assert!(quad
            .path_commands()
            .starts_with("M10.00 20.00 L80.00 25.00 L90.00 75.00 L5.00 90.00 Z"));
        assert!(quad
            .mask_commands()
            .starts_with("M0 0 L100 0 L100 100 L0 100 Z M10.00 20.00"));
    }

    #[test]
    fn quad_hit_test_finds_corners_and_interior() {
        let view = CropView {
            width: 400.0,
            height: 300.0,
            left: 0.0,
            top: 0.0,
        };
        let quad = CropQuad {
            points: [(0.1, 0.1), (0.9, 0.1), (0.9, 0.9), (0.1, 0.9)],
        };
        assert!(matches!(
            quad_hit_test(&view, &quad, 40.0, 30.0),
            Some(CropDragMode::FreeCorner { index: 0 })
        ));
        assert!(matches!(
            quad_hit_test(&view, &quad, 200.0, 150.0),
            Some(CropDragMode::FreeMove)
        ));
        assert!(quad_hit_test(&view, &quad, 5.0, 5.0).is_none());
    }

    #[test]
    fn device_labels_disambiguate_identical_camera_names() {
        let devices = vec![
            capture::CameraInfo {
                id: "a".into(),
                name: "USB2.0 Camera".into(),
            },
            capture::CameraInfo {
                id: "b".into(),
                name: "USB2.0 Camera".into(),
            },
            capture::CameraInfo {
                id: "c".into(),
                name: "HD Camera".into(),
            },
        ];
        assert_eq!(
            device_labels(&devices),
            vec!["USB2.0 Camera (1)", "USB2.0 Camera (2)", "HD Camera"]
        );
    }

    #[test]
    fn background_capture_job_writes_a_jpeg_page() {
        // 单元测试也在受限环境里跑，写到仓库 target 目录而不是系统临时目录。
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp")
            .join(format!(
                "usbscan-capture-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("clock")
                    .as_nanos()
            ));
        let job = CaptureJob {
            frame: Arc::new(solid_frame(200, 120)),
            manual_crop: false,
            crop_free: false,
            crop: CropRect::default(),
            quad: CropQuad::default(),
            options: imaging::EnhanceOptions::default(),
            rotation: 0,
            output_format: None,
            jpeg_quality: 90,
            seq: 3,
            captured_at: 1,
            device: Some("test camera".to_string()),
            output_root: root.clone(),
            rule: naming::NamingRule::default(),
        };

        let result = run_capture_job(&job);
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!((result.width, result.height), (200, 120));
        let path = result.path.expect("saved path");
        assert!(path.exists(), "{}", path.display());
        let bytes = std::fs::read(&path).expect("read jpeg");
        assert!(bytes.starts_with(&[0xFF, 0xD8]), "JPEG SOI");
        assert!(bytes.ends_with(&[0xFF, 0xD9]), "JPEG EOI");
        let _ = std::fs::remove_dir_all(&root);
    }
}
