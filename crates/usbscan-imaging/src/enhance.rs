// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 usbscan contributors

//! 文档图像增强。
//!
//! 这一阶段实现四个基础算子：自动裁边、纠偏、去阴影、白底净化。
//! 所有输入输出均为 top-down BGRA8，处理失败时由调用方决定是否使用原图。

#![allow(
    clippy::cast_precision_loss,
    clippy::similar_names,
    clippy::struct_excessive_bools,
    clippy::needless_range_loop
)]

use crate::ImagingError;

/// 增强选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EnhanceOptions {
    pub auto_crop: bool,
    pub perspective: bool,
    pub deskew: bool,
    pub remove_shadow: bool,
    pub white_background: bool,
    /// 综合强度 0–100。
    pub strength: u8,
}

impl EnhanceOptions {
    /// 是否至少启用了一个算子。
    #[must_use]
    pub const fn is_active(self) -> bool {
        self.auto_crop
            || self.perspective
            || self.deskew
            || self.remove_shadow
            || self.white_background
    }
}

/// 增强后的图像。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnhancedImage {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// 执行增强管线。
pub fn enhance(
    width: u32,
    height: u32,
    bgra: &[u8],
    options: EnhanceOptions,
) -> Result<EnhancedImage, ImagingError> {
    let expected = width as usize * height as usize * 4;
    if width == 0 || height == 0 {
        return Err(ImagingError::InvalidSize {
            width,
            height,
            max_width: 0,
            max_height: 0,
        });
    }
    if bgra.len() < expected {
        return Err(ImagingError::BufferSize {
            width,
            height,
            len: bgra.len(),
        });
    }
    let mut image = EnhancedImage {
        width,
        height,
        bgra: bgra[..expected].to_vec(),
    };
    if !options.is_active() {
        return Ok(image);
    }

    // 只检测一次，供透视、裁边和纠偏共用。
    let corners = if options.perspective || options.auto_crop || options.deskew {
        crate::document::detect_document_corners(image.width, image.height, &image.bgra)
    } else {
        None
    };
    let mut geometry_changed = false;

    if options.perspective {
        if let Some(corners) = corners.as_ref() {
            if let Some(rectified) = rectify_document(&image, corners) {
                image = rectified;
                geometry_changed = true;
            }
        }
    }
    if options.auto_crop && !geometry_changed {
        let cropped = crop_to_content(&image, corners.as_ref());
        geometry_changed = cropped.width != image.width || cropped.height != image.height;
        image = cropped;
    }
    if options.deskew && !geometry_changed {
        // 纠偏的第一原则是把文档还原成轴对齐的矩形，而不是把整幅画面旋转一个
        // 任意角度。任意角度旋转会重新引入白边、把矩形内容转斜，且与“矩形
        // 优先”冲突；所以这里只做透视矩形化，允许的旋转只有 90°/180°/270°。
        //
        // 只对“几乎铺满画面”的页面做矩形化：一张已经裁好边的页面里如果有一块
        // 深色页脚或照片，检测可能只找到剩下的亮纸区域；直接透视会被当成裁边，
        // 把页脚/图片裁掉。贴边检查可以避免这种内容损失。
        if let Some(corners) = corners.as_ref() {
            if quad_fills_frame(corners, image.width, image.height, 0.04) {
                if let Some(rectified) = rectify_document(&image, corners) {
                    image = rectified;
                }
            }
        }
        // 页面方向（90°/180°/270°）仍由界面上的旋转按钮控制。
        // 90° 旋转必须保持矩形完整，不能再用 estimate_deskew 的小角度旋转。
    }
    if options.remove_shadow && options.strength > 0 {
        remove_shadow(&mut image, options.strength);
    }
    if options.white_background && options.strength > 0 {
        whiten_background(&mut image, options.strength);
    }
    Ok(image)
}

/// 把检测到的文档四边形透视拉直成轴对齐矩形。
///
/// 返回 `None` 表示四边形本身就是画面矩形，或单应性求解失败。
fn rectify_document(image: &EnhancedImage, corners: &[(f64, f64); 4]) -> Option<EnhancedImage> {
    if is_frame_rect(corners, image.width, image.height) {
        return None;
    }
    let (width, height, bgra) = crate::perspective::perspective_from_corners(
        image.width,
        image.height,
        &image.bgra,
        corners,
    )
    .ok()?;
    if width < 16 || height < 16 {
        return None;
    }
    Some(EnhancedImage {
        width,
        height,
        bgra,
    })
}

/// 四边形是否已经就是画面四边（此时透视变换是恒等变换）。
fn is_frame_rect(corners: &[(f64, f64); 4], width: u32, height: u32) -> bool {
    let right = f64::from(width) - 1.0;
    let bottom = f64::from(height) - 1.0;
    let mut hits = [false; 4];
    for &(x, y) in corners {
        let left = x <= 2.0;
        let is_right = x >= right - 2.0;
        let top = y <= 2.0;
        let is_bottom = y >= bottom - 2.0;
        if left && top {
            hits[0] = true;
        } else if is_right && top {
            hits[1] = true;
        } else if is_right && is_bottom {
            hits[2] = true;
        } else if left && is_bottom {
            hits[3] = true;
        }
    }
    hits.iter().all(|&hit| hit)
}

/// 四边形的包围盒是否贴近画面四边（`ratio` 为允许的边距比例）。
fn quad_fills_frame(corners: &[(f64, f64); 4], width: u32, height: u32, ratio: f64) -> bool {
    let min_x = corners.iter().map(|point| point.0).fold(f64::MAX, f64::min);
    let max_x = corners.iter().map(|point| point.0).fold(f64::MIN, f64::max);
    let min_y = corners.iter().map(|point| point.1).fold(f64::MAX, f64::min);
    let max_y = corners.iter().map(|point| point.1).fold(f64::MIN, f64::max);
    let right = f64::from(width) - 1.0;
    let bottom = f64::from(height) - 1.0;
    let margin_x = (f64::from(width) * ratio).max(2.0);
    let margin_y = (f64::from(height) * ratio).max(2.0);
    min_x <= margin_x
        && max_x >= right - margin_x
        && min_y <= margin_y
        && max_y >= bottom - margin_y
}

fn pixel(image: &EnhancedImage, x: usize, y: usize) -> &[u8] {
    let offset = (y * image.width as usize + x) * 4;
    &image.bgra[offset..offset + 4]
}

fn luminance(pixel: &[u8]) -> u32 {
    (u32::from(pixel[2]) * 299 + u32::from(pixel[1]) * 587 + u32::from(pixel[0]) * 114) / 1000
}

#[allow(clippy::too_many_lines)]
fn crop_to_content(image: &EnhancedImage, corners: Option<&[(f64, f64); 4]>) -> EnhancedImage {
    let width = image.width as usize;
    let height = image.height as usize;
    if width < 8 || height < 8 {
        return image.clone();
    }

    // 优先使用检测到的文档边界；检测失败时才谨慎回退到背景色裁剪。
    if let Some(corners) = corners {
        // 文档边界优先还原成轴对齐矩形：透视拉直后输出天然是矩形，
        // 后续不需要再对内容做任意角度旋转。
        if let Some(rectified) = rectify_document(image, corners) {
            return rectified;
        }
        let min_x = corners
            .iter()
            .map(|point| point.0)
            .fold(f64::MAX, f64::min)
            .floor()
            .clamp(0.0, width as f64 - 1.0) as usize;
        let min_y = corners
            .iter()
            .map(|point| point.1)
            .fold(f64::MAX, f64::min)
            .floor()
            .clamp(0.0, height as f64 - 1.0) as usize;
        let max_x = corners
            .iter()
            .map(|point| point.0)
            .fold(f64::MIN, f64::max)
            .ceil()
            .clamp(0.0, width as f64 - 1.0) as usize;
        let max_y = corners
            .iter()
            .map(|point| point.1)
            .fold(f64::MIN, f64::max)
            .ceil()
            .clamp(0.0, height as f64 - 1.0) as usize;
        let margin = 2;
        let left = min_x.saturating_sub(margin);
        let top = min_y.saturating_sub(margin);
        let right = (max_x + margin).min(width - 1);
        let bottom = (max_y + margin).min(height - 1);
        let crop_width = right - left + 1;
        let crop_height = bottom - top + 1;
        if crop_width >= 16
            && crop_height >= 16
            && (crop_width + 2 < width || crop_height + 2 < height)
        {
            return crop_rect(image, left, top, right, bottom);
        }
    }

    // 用四条边的平均颜色作为背景估计。
    let mut background = [0u32; 3];
    let mut samples = 0u32;
    let step = (width / 128).max(1);
    for x in (0..width).step_by(step) {
        for y in [0, height - 1] {
            let p = pixel(image, x, y);
            background[0] += u32::from(p[0]);
            background[1] += u32::from(p[1]);
            background[2] += u32::from(p[2]);
            samples += 1;
        }
    }
    let step = (height / 128).max(1);
    for y in (0..height).step_by(step) {
        for x in [0, width - 1] {
            let p = pixel(image, x, y);
            background[0] += u32::from(p[0]);
            background[1] += u32::from(p[1]);
            background[2] += u32::from(p[2]);
            samples += 1;
        }
    }
    if samples == 0 {
        return image.clone();
    }
    let background = [
        (background[0] / samples) as i32,
        (background[1] / samples) as i32,
        (background[2] / samples) as i32,
    ];
    let background_luminance =
        (background[0] * 299 + background[1] * 587 + background[2] * 114) / 1000;
    // 边框本身就是亮纸色时，画面很可能已经铺满整张纸；此时“内容包围盒”其实
    // 只是文字区域，按它裁剪会把页面裁成一条。纹理复杂的桌面同样不可信。
    if background_luminance >= 200 {
        return image.clone();
    }
    let mut deviation = 0u32;
    let mut border_samples = 0u32;
    let step = (width / 128).max(1);
    for x in (0..width).step_by(step) {
        for y in [0, height - 1] {
            let p = pixel(image, x, y);
            deviation += (i32::from(p[2]) - background[0])
                .abs()
                .max((i32::from(p[1]) - background[1]).abs())
                .max((i32::from(p[0]) - background[2]).abs()) as u32;
            border_samples += 1;
        }
    }
    let step = (height / 128).max(1);
    for y in (0..height).step_by(step) {
        for x in [0, width - 1] {
            let p = pixel(image, x, y);
            deviation += (i32::from(p[2]) - background[0])
                .abs()
                .max((i32::from(p[1]) - background[1]).abs())
                .max((i32::from(p[0]) - background[2]).abs()) as u32;
            border_samples += 1;
        }
    }
    if border_samples > 0 && deviation / border_samples > 26 {
        return image.clone();
    }

    let mut row_counts = vec![0u32; height];
    let mut column_counts = vec![0u32; width];
    let mut content = 0usize;
    for y in 0..height {
        for x in 0..width {
            let p = pixel(image, x, y);
            let distance = (i32::from(p[2]) - background[0])
                .abs()
                .max((i32::from(p[1]) - background[1]).abs())
                .max((i32::from(p[0]) - background[2]).abs());
            if distance > 32 {
                content += 1;
                row_counts[y] += 1;
                column_counts[x] += 1;
            }
        }
    }
    let total = width * height;
    if content < total / 50 || content > total * 95 / 100 {
        return image.clone();
    }
    // 用分位数而不是绝对极值，避免一个亮斑/线缆把裁剪框拉到画面边缘。
    let Some((min_y, max_y)) = dense_bounds(&row_counts) else {
        return image.clone();
    };
    let Some((min_x, max_x)) = dense_bounds(&column_counts) else {
        return image.clone();
    };

    let margin = (width.min(height) / 40).max(4);
    let left = min_x.saturating_sub(margin);
    let top = min_y.saturating_sub(margin);
    let right = (max_x + margin).min(width - 1);
    let bottom = (max_y + margin).min(height - 1);
    let crop_width = right - left + 1;
    let crop_height = bottom - top + 1;
    if crop_width < 16 || crop_height < 16 {
        return image.clone();
    }
    crop_rect(image, left, top, right, bottom)
}

fn crop_rect(
    image: &EnhancedImage,
    left: usize,
    top: usize,
    right: usize,
    bottom: usize,
) -> EnhancedImage {
    let width = image.width as usize;
    let crop_width = right - left + 1;
    let crop_height = bottom - top + 1;
    let mut out = vec![0u8; crop_width * crop_height * 4];
    for y in 0..crop_height {
        let src = ((top + y) * width + left) * 4;
        let dst = y * crop_width * 4;
        out[dst..dst + crop_width * 4].copy_from_slice(&image.bgra[src..src + crop_width * 4]);
    }
    EnhancedImage {
        width: crop_width as u32,
        height: crop_height as u32,
        bgra: out,
    }
}

/// 用 0.2% / 99.8% 分位数求主要内容的连续范围。
///
/// 单个亮斑、线缆或桌面反光只贡献极少量像素，分位数会把它们裁掉，
/// 不会像 min/max 那样把裁剪框拉到画面边缘。
fn dense_bounds(counts: &[u32]) -> Option<(usize, usize)> {
    let total: u64 = counts.iter().map(|&count| u64::from(count)).sum();
    if total == 0 {
        return None;
    }
    let low = (total / 500).max(1);
    let high = total.saturating_sub(low).max(low);
    let mut cumulative = 0u64;
    let mut first = 0usize;
    let mut last = counts.len().saturating_sub(1);
    for (index, &count) in counts.iter().enumerate() {
        let next = cumulative + u64::from(count);
        if cumulative < low && next >= low {
            first = index;
        }
        if next >= high {
            last = index;
            break;
        }
        cumulative = next;
    }
    Some((first, last))
}

fn remove_shadow(image: &mut EnhancedImage, strength: u8) {
    let width = image.width as usize;
    let height = image.height as usize;
    let mut integral = vec![0u64; (width + 1) * (height + 1)];
    for y in 0..height {
        let mut row_sum = 0u64;
        for x in 0..width {
            row_sum += u64::from(luminance(pixel(image, x, y)));
            integral[(y + 1) * (width + 1) + x + 1] = integral[y * (width + 1) + x + 1] + row_sum;
        }
    }

    let radius = (width.min(height) / 20).max(8);
    let strength = u32::from(strength.min(100));
    let pixels = image.bgra.as_mut_slice();
    for y in 0..height {
        let top = y.saturating_sub(radius);
        let bottom = (y + radius + 1).min(height);
        for x in 0..width {
            let left = x.saturating_sub(radius);
            let right = (x + radius + 1).min(width);
            let area = (right - left) * (bottom - top);
            if area == 0 {
                continue;
            }
            let sum = integral[bottom * (width + 1) + right] + integral[top * (width + 1) + left]
                - integral[top * (width + 1) + right]
                - integral[bottom * (width + 1) + left];
            let mean = (sum / area as u64).max(1) as u32;
            let factor = (245_u32 * 100 / mean).clamp(100, 320);
            let offset = (y * width + x) * 4;
            for channel in 0..3 {
                let original = u32::from(pixels[offset + channel]);
                let corrected = (original * factor / 100).min(255);
                let blended = original + (corrected - original) * strength / 100;
                pixels[offset + channel] = u8::try_from(blended.min(255)).unwrap_or(255);
            }
        }
    }
}

/// 白底净化：只把“接近纸色、低饱和度”的背景拉白。
///
/// 旧实现是对整幅画面做直方图拉伸，浅灰内容会被一起推到 255，看起来像
/// “内容也被加白”。这里改为：
/// 1. 用 Otsu 阈值把画面分成内容区和背景区；
/// 2. 只在亮度接近纸色、饱和度低的像素上做拉伸；
/// 3. 文字、印章、彩色图片和明显低于局部纸色的内容保持原样。
fn whiten_background(image: &mut EnhancedImage, strength: u8) {
    let mut histogram = [0u32; 256];
    for pixel in image.bgra.as_chunks::<4>().0 {
        histogram[luminance(pixel) as usize] += 1;
    }
    let total: u32 = histogram.iter().sum();
    if total == 0 {
        return;
    }
    let Some(knee) = otsu_luminance(&histogram, total) else {
        return;
    };
    // 只对“背景占主体”的画面做白底净化。整页照片或深色设计稿的亮部
    // 只是内容的一部分，不能当成纸张拉白。
    let bright_total: u32 = histogram[usize::from(knee) + 1..].iter().sum();
    if u64::from(bright_total) * 100 < u64::from(total) * 35 {
        return;
    }
    let paper_low = luminance_percentile(&histogram, total, 90);
    if paper_low < 150 || u32::from(paper_low) <= u32::from(knee) + 16 {
        return;
    }

    // 纸色取最亮 10% 像素的平均颜色，用它把偏灰/偏黄的纸拉回白色。
    let mut sums = [0u64; 3];
    let mut count = 0u64;
    for pixel in image.bgra.as_chunks::<4>().0 {
        if luminance(pixel) >= u32::from(paper_low) {
            sums[0] += u64::from(pixel[0]);
            sums[1] += u64::from(pixel[1]);
            sums[2] += u64::from(pixel[2]);
            count += 1;
        }
    }
    if count == 0 {
        return;
    }
    let mut white = [0u32; 3];
    for (channel, sum) in sums.iter().enumerate() {
        let value = u32::try_from(sum / count).unwrap_or(255);
        if value <= u32::from(knee) + 16 {
            return;
        }
        white[channel] = value;
    }
    if paper_low >= 250 && white.iter().all(|&value| value >= 250) {
        return;
    }

    let knee = u32::from(knee);
    let paper_low = u32::from(paper_low);
    let strength = u32::from(strength.min(100));
    let min_gain = knee;
    for pixel in image.bgra.as_chunks_mut::<4>().0 {
        let luma = luminance(pixel);
        let max = u32::from(pixel[0].max(pixel[1]).max(pixel[2]));
        let min = u32::from(pixel[0].min(pixel[1]).min(pixel[2]));
        let saturation = max - min;
        // 只处理接近纸色的背景；文字、印章和彩色内容不动。
        if luma <= knee || saturation > 40 || luma + 42 < paper_low {
            continue;
        }
        for (channel, &white_point) in white.iter().enumerate() {
            let original = u32::from(pixel[channel]);
            if original <= min_gain {
                continue;
            }
            let span = white_point.saturating_sub(knee).max(16);
            let stretched = knee + ((original - knee) * (255 - knee) / span).min(255 - knee);
            let stretched = stretched.max(original);
            let blended = original + (stretched - original) * strength / 100;
            pixel[channel] = u8::try_from(blended.min(255)).unwrap_or(255);
        }
    }
}

/// 灰度直方图的 Otsu 阈值；画面没有明显的两类时返回 `None`。
fn otsu_luminance(histogram: &[u32; 256], total: u32) -> Option<u8> {
    if total == 0 {
        return None;
    }
    let total = f64::from(total);
    let sum_all: f64 = histogram
        .iter()
        .enumerate()
        .map(|(value, &count)| value as f64 * f64::from(count))
        .sum();
    let mut weight_dark = 0.0f64;
    let mut sum_dark = 0.0f64;
    let mut best_variance = -1.0f64;
    let mut best_threshold = 0usize;
    for (value, &count) in histogram.iter().enumerate() {
        weight_dark += f64::from(count);
        if weight_dark == 0.0 {
            continue;
        }
        let weight_bright = total - weight_dark;
        if weight_bright <= 0.0 {
            break;
        }
        sum_dark += value as f64 * f64::from(count);
        let mean_dark = sum_dark / weight_dark;
        let mean_bright = (sum_all - sum_dark) / weight_bright;
        let variance = weight_dark * weight_bright * (mean_dark - mean_bright).powi(2);
        if variance > best_variance {
            best_variance = variance;
            best_threshold = value;
        }
    }
    if best_variance <= 0.0 {
        None
    } else {
        u8::try_from(best_threshold).ok()
    }
}

/// 灰度直方图的分位数。
fn luminance_percentile(histogram: &[u32; 256], total: u32, percent: u32) -> u8 {
    let target = (u64::from(total) * u64::from(percent) / 100).max(1);
    let mut cumulative = 0u64;
    for (value, &count) in histogram.iter().enumerate() {
        cumulative += u64::from(count);
        if cumulative >= target {
            return u8::try_from(value).unwrap_or(255);
        }
    }
    255
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: u32, height: u32, bgra: [u8; 4]) -> Vec<u8> {
        let mut data = Vec::with_capacity(width as usize * height as usize * 4);
        for _ in 0..width * height {
            data.extend_from_slice(&bgra);
        }
        data
    }

    fn point_in_polygon(x: f64, y: f64, points: &[(f64, f64); 4]) -> bool {
        let mut inside = false;
        let mut previous = 3;
        for current in 0..4 {
            let (xi, yi) = points[current];
            let (xj, yj) = points[previous];
            if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
                inside = !inside;
            }
            previous = current;
        }
        inside
    }

    #[test]
    fn inactive_options_returns_copy() {
        let data = solid(4, 4, [10, 20, 30, 255]);
        let out = enhance(4, 4, &data, EnhanceOptions::default()).expect("enhance");
        assert_eq!(out.width, 4);
        assert_eq!(out.height, 4);
        assert_eq!(out.bgra, data);
    }

    #[test]
    fn shadow_removal_evens_gradient() {
        let width = 64u32;
        let height = 64u32;
        let mut data = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..height {
            for x in 0..width {
                let value = (80 + x * 140 / (width - 1)) as u8;
                data.extend_from_slice(&[value, value, value, 255]);
            }
        }
        let out = enhance(
            width,
            height,
            &data,
            EnhanceOptions {
                remove_shadow: true,
                strength: 100,
                ..EnhanceOptions::default()
            },
        )
        .expect("enhance");
        let left = luminance(&out.bgra[((height / 2) * width) as usize * 4..][..4]);
        let right = luminance(&out.bgra[(((height / 2) * width + width - 1) as usize * 4)..][..4]);
        assert!(left > 180, "left background should be brightened: {left}");
        assert!(
            (left as i32 - right as i32).abs() < 40,
            "gradient should be reduced: {left} vs {right}"
        );
    }

    #[test]
    fn crop_detects_content() {
        let width = 120u32;
        let height = 100u32;
        let mut data = solid(width, height, [20, 20, 20, 255]);
        for y in 30..70 {
            for x in 20..90 {
                let offset = (y * width + x) as usize * 4;
                data[offset..offset + 4].copy_from_slice(&[240, 240, 240, 255]);
            }
        }
        let out = enhance(
            width,
            height,
            &data,
            EnhanceOptions {
                auto_crop: true,
                ..EnhanceOptions::default()
            },
        )
        .expect("enhance");
        assert!(out.width < width);
        assert!(out.height < height);
        assert!(out.width >= 60);
        assert!(out.height >= 35);
    }

    #[test]
    fn crop_finds_bright_paper_on_wood() {
        let width = 300u32;
        let height = 220u32;
        let mut data = solid(width, height, [120, 95, 60, 255]);
        for y in 40..180 {
            for x in 70..240 {
                let offset = (y * width + x) as usize * 4;
                data[offset..offset + 4].copy_from_slice(&[245, 245, 240, 255]);
            }
        }
        for y in 0..40 {
            for x in 0..60 {
                let offset = (y * width + x) as usize * 4;
                data[offset..offset + 4].copy_from_slice(&[30, 30, 30, 255]);
            }
        }
        let out = enhance(
            width,
            height,
            &data,
            EnhanceOptions {
                auto_crop: true,
                ..EnhanceOptions::default()
            },
        )
        .expect("enhance");
        assert!(out.width >= 165 && out.width < 190, "width {}", out.width);
        assert!(
            out.height >= 135 && out.height < 160,
            "height {}",
            out.height
        );
        let center = ((out.height / 2) * out.width + out.width / 2) as usize * 4;
        assert!(out.bgra[center] > 200, "crop should keep paper");
    }

    #[test]
    fn crop_trims_paper_nearly_filling_frame() {
        let width = 800u32;
        let height = 600u32;
        let mut data = solid(width, height, [70, 60, 50, 255]);
        for y in 8..592 {
            for x in 10..790 {
                let offset = ((y * width + x) * 4) as usize;
                data[offset..offset + 4].copy_from_slice(&[250, 250, 250, 255]);
            }
        }
        let out = enhance(
            width,
            height,
            &data,
            EnhanceOptions {
                auto_crop: true,
                ..EnhanceOptions::default()
            },
        )
        .expect("enhance");
        assert!(out.width < width - 4, "width {}", out.width);
        assert!(out.height < height - 4, "height {}", out.height);
        assert!(out.width + 40 >= width, "width {}", out.width);
        assert!(out.height + 40 >= height, "height {}", out.height);
    }

    #[test]
    fn deskew_corrects_tilted_document_photo() {
        // 模拟一张几乎铺满画面的页面（已经裁过边）再加轻微倾斜。
        // 纠偏应把它还原成轴对齐矩形，而不是把整幅画面旋转。
        let width = 640u32;
        let height = 480u32;
        let mut data = solid(width, height, [90, 80, 70, 255]);
        let angle = 1.2f32.to_radians();
        let (sin, cos) = angle.sin_cos();
        let paper_width = 624.0f32;
        let paper_height = 462.0f32;
        let center_x = width as f32 / 2.0;
        let center_y = height as f32 / 2.0;
        for y in 0..height {
            for x in 0..width {
                let dx = x as f32 - center_x;
                let dy = y as f32 - center_y;
                let px = dx * cos + dy * sin;
                let py = -dx * sin + dy * cos;
                if px.abs() > paper_width / 2.0 || py.abs() > paper_height / 2.0 {
                    continue;
                }
                let mut value = 250u8;
                if ((py + paper_height / 2.0) / 24.0).fract() < 0.18 {
                    value = 20;
                }
                let offset = ((y * width + x) * 4) as usize;
                data[offset..offset + 4].copy_from_slice(&[value, value, value, 255]);
            }
        }
        let out = enhance(
            width,
            height,
            &data,
            EnhanceOptions {
                deskew: true,
                strength: 60,
                ..EnhanceOptions::default()
            },
        )
        .expect("enhance");
        // 透视矩形化后输出应接近纸张本身的 624×462，而不是“把整幅画面旋转
        // 1.2°”得到的更大画布。
        assert!(
            (590..=650).contains(&out.width),
            "unexpected width {}",
            out.width
        );
        assert!(
            (430..=475).contains(&out.height),
            "unexpected height {}",
            out.height
        );
        // 输出四边应基本是纸面（文字行会占少量像素），说明结果保持为完整的
        // 轴对齐矩形，而不是任意旋转后带黑边的画布。
        let mut edge_sum = 0u64;
        let mut edge_count = 0u64;
        for x in 0..out.width as usize {
            for y in [0usize, 1, out.height as usize - 2, out.height as usize - 1] {
                let offset = (y * out.width as usize + x) * 4;
                edge_sum += u64::from(out.bgra[offset]);
                edge_count += 1;
            }
        }
        for y in 0..out.height as usize {
            for x in [0usize, 1, out.width as usize - 2, out.width as usize - 1] {
                let offset = (y * out.width as usize + x) * 4;
                edge_sum += u64::from(out.bgra[offset]);
                edge_count += 1;
            }
        }
        let edge_mean = edge_sum / edge_count.max(1);
        assert!(
            edge_mean > 150,
            "rectified page edges should be paper, mean={edge_mean}"
        );
    }

    #[test]
    fn deskew_does_not_crop_content_out_of_a_cropped_page() {
        // 已经裁好边的页面：底部有一块深色页脚/图片，顶部是纸面文字。
        // 纠偏不能把纸面当成“文档”裁掉页脚。
        let width = 640u32;
        let height = 480u32;
        let mut data = solid(width, height, [248, 248, 248, 255]);
        for y in 400..height {
            for x in 0..width {
                let offset = (y * width + x) as usize * 4;
                data[offset..offset + 4].copy_from_slice(&[30, 30, 30, 255]);
            }
        }
        for y in 80..360 {
            if (y / 16) % 2 == 0 {
                for x in 60..580 {
                    let offset = (y * width + x) as usize * 4;
                    data[offset..offset + 4].copy_from_slice(&[35, 35, 35, 255]);
                }
            }
        }
        let out = enhance(
            width,
            height,
            &data,
            EnhanceOptions {
                deskew: true,
                strength: 60,
                ..EnhanceOptions::default()
            },
        )
        .expect("enhance");
        assert_eq!(
            (out.width, out.height),
            (width, height),
            "deskew must not crop inside an already-cropped page"
        );
        assert_eq!(out.bgra, data);
    }

    #[test]
    fn deskew_never_applies_a_non_right_angle_rotation() {
        // 均匀背景 + 倾斜文字：没有可检测的文档矩形。纠偏必须保持原图，
        // 不能把整幅画面按 7° 旋转（那会留下白边，也不再是矩形）。
        let width = 320u32;
        let height = 240u32;
        let mut data = solid(width, height, [250, 250, 250, 255]);
        let radians = 7.0f32.to_radians();
        let (sin, cos) = radians.sin_cos();
        for line in -4i32..=4 {
            let offset = line as f32 * 20.0;
            for t in -100..=100 {
                let local_x = t as f32;
                let x = width as f32 / 2.0 + local_x * cos - offset * sin;
                let y = height as f32 / 2.0 + local_x * sin + offset * cos;
                for dy in -1..=1 {
                    for dx in -1..=1 {
                        let px = x as isize + dx;
                        let py = y as isize + dy;
                        if px >= 0 && py >= 0 && (px as u32) < width && (py as u32) < height {
                            let offset = (py as u32 * width + px as u32) as usize * 4;
                            data[offset..offset + 4].copy_from_slice(&[20, 20, 20, 255]);
                        }
                    }
                }
            }
        }
        let out = enhance(
            width,
            height,
            &data,
            EnhanceOptions {
                deskew: true,
                strength: 60,
                ..EnhanceOptions::default()
            },
        )
        .expect("enhance");
        assert_eq!((out.width, out.height), (width, height));
        assert_eq!(out.bgra, data, "non-right-angle rotation must not run");
    }

    #[test]
    fn auto_crop_rectifies_a_trapezoid_page() {
        let width = 640u32;
        let height = 480u32;
        let mut data = solid(width, height, [25, 25, 25, 255]);
        let page = [
            (110.0f64, 70.0f64),
            (530.0, 90.0),
            (580.0, 410.0),
            (70.0, 390.0),
        ];
        for y in 0..height as usize {
            for x in 0..width as usize {
                if !point_in_polygon(x as f64 + 0.5, y as f64 + 0.5, &page) {
                    continue;
                }
                let offset = (y * width as usize + x) * 4;
                data[offset..offset + 4].copy_from_slice(&[248, 248, 246, 255]);
            }
        }
        // 页面内的深色文字行，用来模拟真实文档。
        for y in 160..360 {
            for x in 160..480 {
                if (y / 12) % 3 == 0 {
                    let offset = (y * width as usize + x) * 4;
                    data[offset..offset + 4].copy_from_slice(&[40, 40, 40, 255]);
                }
            }
        }
        let out = enhance(
            width,
            height,
            &data,
            EnhanceOptions {
                auto_crop: true,
                strength: 60,
                ..EnhanceOptions::default()
            },
        )
        .expect("enhance");
        assert!(
            out.width > 380 && out.width < 560,
            "unexpected width {}",
            out.width
        );
        assert!(
            out.height > 280 && out.height < 400,
            "unexpected height {}",
            out.height
        );
        // 透视拉直后，四个角都应是纸面而不是黑色背景。
        for (x, y) in [
            (2usize, 2usize),
            (out.width as usize - 3, 2),
            (out.width as usize - 3, out.height as usize - 3),
            (2, out.height as usize - 3),
        ] {
            let offset = (y * out.width as usize + x) * 4;
            assert!(
                out.bgra[offset] > 150,
                "corner ({x},{y}) should be paper, got {}",
                out.bgra[offset]
            );
        }
    }

    #[test]
    fn white_background_keeps_dark_text_dark() {
        let width = 120u32;
        let height = 80u32;
        let mut data = solid(width, height, [225, 225, 225, 255]);
        for y in 30..50 {
            for x in 20..100 {
                let offset = (y * width + x) as usize * 4;
                data[offset..offset + 4].copy_from_slice(&[30, 30, 30, 255]);
            }
        }
        let out = enhance(
            width,
            height,
            &data,
            EnhanceOptions {
                white_background: true,
                strength: 100,
                ..EnhanceOptions::default()
            },
        )
        .expect("enhance");
        let paper = (10 * width + 10) as usize * 4;
        let text = (40 * width + 50) as usize * 4;
        assert!(out.bgra[paper] >= 245, "paper should be white");
        assert!(out.bgra[text] <= 60, "text must stay dark");
    }

    #[test]
    fn white_background_keeps_colored_content() {
        let width = 120u32;
        let height = 80u32;
        let mut data = solid(width, height, [230, 230, 230, 255]);
        for y in 25..55 {
            for x in 35..85 {
                let offset = (y * width + x) as usize * 4;
                data[offset..offset + 4].copy_from_slice(&[200, 60, 40, 255]);
            }
        }
        let out = enhance(
            width,
            height,
            &data,
            EnhanceOptions {
                white_background: true,
                strength: 100,
                ..EnhanceOptions::default()
            },
        )
        .expect("enhance");
        let stamp = (40 * width + 60) as usize * 4;
        assert!(out.bgra[stamp] > 160, "blue content must survive");
        assert!(out.bgra[stamp + 1] < 110, "green content must survive");
        assert!(out.bgra[stamp + 2] < 90, "red content must survive");
    }

    #[test]
    fn white_background_keeps_light_gray_content() {
        let width = 120u32;
        let height = 80u32;
        let mut data = solid(width, height, [245, 245, 245, 255]);
        for y in 25..55 {
            for x in 35..85 {
                let offset = (y * width + x) as usize * 4;
                data[offset..offset + 4].copy_from_slice(&[205, 205, 205, 255]);
            }
        }
        let out = enhance(
            width,
            height,
            &data,
            EnhanceOptions {
                white_background: true,
                strength: 100,
                ..EnhanceOptions::default()
            },
        )
        .expect("enhance");
        let content = (40 * width + 60) as usize * 4;
        assert!(
            out.bgra[content] <= 220,
            "light gray content must not be whitened: {}",
            out.bgra[content]
        );
    }

    #[test]
    fn white_background_keeps_photo_highlights() {
        // 整页照片/深色设计稿：亮部只是内容，不应被当成纸张拉白。
        let width = 120u32;
        let height = 80u32;
        let mut data = solid(width, height, [120, 120, 120, 255]);
        for y in 20..40 {
            for x in 40..80 {
                let offset = (y * width + x) as usize * 4;
                data[offset..offset + 4].copy_from_slice(&[235, 235, 235, 255]);
            }
        }
        let out = enhance(
            width,
            height,
            &data,
            EnhanceOptions {
                white_background: true,
                strength: 100,
                ..EnhanceOptions::default()
            },
        )
        .expect("enhance");
        assert_eq!(out.bgra, data, "content highlights must not be whitened");
    }

    #[test]
    fn deskew_estimates_rotated_content() {
        // 在白色背景上画一条旋转 +6° 的黑色长条。
        let width = 320u32;
        let height = 240u32;
        let mut data = solid(width, height, [255, 255, 255, 255]);
        let radians = 6.0f32.to_radians();
        let (sin, cos) = radians.sin_cos();
        for t in -100..=100 {
            let x = width as f32 / 2.0 + t as f32 * cos;
            let y = height as f32 / 2.0 + t as f32 * sin;
            for dy in -2..=2 {
                for dx in -2..=2 {
                    let px = x as isize + dx;
                    let py = y as isize + dy;
                    if px >= 0 && py >= 0 && (px as u32) < width && (py as u32) < height {
                        let offset = (py as u32 * width + px as u32) as usize * 4;
                        data[offset..offset + 4].copy_from_slice(&[0, 0, 0, 255]);
                    }
                }
            }
        }
        let angle = crate::document::estimate_deskew(width, height, &data).expect("angle");
        assert!(
            (angle + 6.0).abs() < 2.0,
            "expected correction around -6°, got {angle}"
        );
    }
}
