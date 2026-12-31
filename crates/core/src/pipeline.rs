//! 压缩流水线：AVI 读帧 →（可选）键控白底 → ffmpeg 编码。
//!
//! CLI 和 GUI 共用这一份实现，进度和取消都通过参数注入。

use std::env;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::avi::AviReader;
use crate::encode::{EncConfig, Encoder};
use crate::keying::{keying_whiten, Shot};

#[derive(Clone, Debug)]
pub struct Options {
    /// 把背景抹成纯白（贴文档用；对体积没有影响）
    pub white_bg: bool,
    pub crf: u32,
    pub preset: String,
    pub codec: String,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            white_bg: true,
            crf: 20,
            preset: "medium".into(),
            codec: "libx264".into(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Progress {
    pub done: usize,
    pub total: usize,
}

#[derive(Clone, Debug)]
pub struct Outcome {
    pub frames: usize,
    pub in_size: u64,
    pub out_size: u64,
    pub bg_fraction: f32,
    pub elapsed: f64,
}

impl Outcome {
    pub fn ratio(&self) -> f64 {
        self.in_size as f64 / self.out_size.max(1) as f64
    }
}

/// 把 `input` 压成 `out`。`progress` 每帧调用一次；`cancel` 置位后尽快中止并返回错误。
pub fn compress(
    input: &Path,
    out: &Path,
    opts: &Options,
    ffmpeg: &Path,
    progress: impl FnMut(Progress),
    cancel: &AtomicBool,
) -> Result<Outcome, Box<dyn Error>> {
    compress_impl(input, out, None, opts, ffmpeg, progress, cancel).map(|(main, _)| main)
}

/// 同 [`compress`]，额外把每帧左右镜像后再编一路，写进 `mirror_out`。
///
/// 一次解码 + 键控，两路编码器并行；取消或任一路出错时两路都中止。
/// 返回 `(主输出, 镜像输出)` 两个 [`Outcome`]。
pub fn compress_with_mirror(
    input: &Path,
    out: &Path,
    mirror_out: &Path,
    opts: &Options,
    ffmpeg: &Path,
    progress: impl FnMut(Progress),
    cancel: &AtomicBool,
) -> Result<(Outcome, Outcome), Box<dyn Error>> {
    compress_impl(input, out, Some(mirror_out), opts, ffmpeg, progress, cancel)
        .map(|(main, mirror)| (main, mirror.expect("mirror_out 非空必有 Outcome")))
}

fn compress_impl(
    input: &Path,
    out: &Path,
    mirror_out: Option<&Path>,
    opts: &Options,
    ffmpeg: &Path,
    mut progress: impl FnMut(Progress),
    cancel: &AtomicBool,
) -> Result<(Outcome, Option<Outcome>), Box<dyn Error>> {
    let mut reader = AviReader::open(input)?;
    let info = reader.info().clone();
    let total = reader.frame_count();

    let mut cfg = EncConfig {
        width: info.width,
        height: info.height,
        fps_num: info.fps_num,
        fps_den: info.fps_den,
        out: out.to_path_buf(),
        crf: opts.crf,
        preset: opts.preset.clone(),
        codec: opts.codec.clone(),
    };
    let mut encoder = Encoder::spawn(ffmpeg, &cfg)?;
    let mut mirror = match mirror_out {
        Some(p) => {
            cfg.out = p.to_path_buf();
            Some(Encoder::spawn(ffmpeg, &cfg)?)
        }
        None => None,
    };

    let started = Instant::now();
    let frame_bytes = info.width as usize * info.height as usize * 3;
    let mut rgb = vec![0u8; frame_bytes];
    let mut rgb_m = vec![0u8; frame_bytes];
    let mut done = 0usize;
    let mut bg_sum = 0f64;

    // 逐帧循环包进闭包：取消或任一路写失败时，把两路编码器都杀掉再返回
    let fed: Result<(), Box<dyn Error>> = (|| {
        while let Some(rgba) = reader.next_frame_rgba()? {
            if cancel.load(Ordering::Relaxed) {
                return Err("已取消".into());
            }
            if opts.white_bg {
                let shot = Shot {
                    width: info.width as i32,
                    height: info.height as i32,
                    rgba,
                };
                let keyed = keying_whiten(&shot, false);
                bg_sum += keyed.bg_fraction as f64;
                pack_rgb(&keyed.rgba, &mut rgb);
            } else {
                pack_rgb(&rgba, &mut rgb);
            }
            encoder.write_frame(&rgb)?;
            if let Some(m) = mirror.as_mut() {
                flip_rgb24(&rgb, &mut rgb_m, info.width as usize);
                m.write_frame(&rgb_m)?;
            }
            done += 1;
            progress(Progress { done, total });
        }
        Ok(())
    })();

    if let Err(e) = fed {
        encoder.abort();
        if let Some(m) = mirror {
            m.abort();
        }
        return Err(e);
    }
    if let Err(e) = encoder.finish() {
        if let Some(m) = mirror {
            m.abort();
        }
        return Err(e.into());
    }
    if let Some(m) = mirror {
        m.finish()?;
    }

    let in_size = fs::metadata(input)?.len();
    let bg_fraction = if done > 0 {
        (bg_sum / done as f64) as f32
    } else {
        0.0
    };
    let elapsed = started.elapsed().as_secs_f64();
    let main = Outcome {
        frames: done,
        in_size,
        out_size: fs::metadata(out)?.len(),
        bg_fraction,
        elapsed,
    };
    let mirror_oc = match mirror_out {
        Some(p) => Some(Outcome {
            frames: done,
            in_size,
            out_size: fs::metadata(p)?.len(),
            bg_fraction,
            elapsed,
        }),
        None => None,
    };
    Ok((main, mirror_oc))
}

fn pack_rgb(rgba: &[u8], rgb: &mut [u8]) {
    for (i, px) in rgba.chunks_exact(4).enumerate() {
        let o = i * 3;
        rgb[o] = px[0];
        rgb[o + 1] = px[1];
        rgb[o + 2] = px[2];
    }
}

/// 把 packed RGB24 帧按行左右镜像，写入 `dst`（与 `src` 等长）。
///
/// 键控按颜色和边界判定、与位置对称，所以“键控后镜像”和“镜像后键控”结果一致，
/// 在 packed 缓冲上翻一遍即可，无需 ffmpeg 滤镜（最小构建没启用 hflip）。
fn flip_rgb24(src: &[u8], dst: &mut [u8], width: usize) {
    let stride = width * 3;
    debug_assert!(stride > 0 && src.len() % stride == 0 && dst.len() == src.len());
    for (srow, drow) in src
        .chunks_exact(stride)
        .zip(dst.chunks_exact_mut(stride))
    {
        for x in 0..width {
            let s = (width - 1 - x) * 3;
            drow[x * 3..x * 3 + 3].copy_from_slice(&srow[s..s + 3]);
        }
    }
}

/// 查找 ffmpeg：环境变量 → 程序目录 → third_party → PATH。
pub fn resolve_ffmpeg() -> Result<PathBuf, String> {
    if let Ok(p) = env::var("CADCOMPRESS_FFMPEG") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Ok(p);
        }
    }

    let exe_dir = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let cwd = env::current_dir().ok();
    let local = env::var("LOCALAPPDATA")
        .ok()
        .map(|d| PathBuf::from(d).join("cadcompress"));
    let mut candidates = Vec::new();
    for base in [exe_dir, cwd, local].into_iter().flatten() {
        candidates.push(base.join("ffmpeg.exe"));
        candidates.push(base.join("third_party").join("ffmpeg").join("ffmpeg.exe"));
    }
    for p in &candidates {
        if p.is_file() {
            return Ok(p.clone());
        }
    }

    for dir in env::split_paths(&env::var("PATH").unwrap_or_default()) {
        let p = dir.join("ffmpeg.exe");
        if p.is_file() {
            return Ok(p);
        }
    }
    Err("找不到 ffmpeg.exe：放到程序目录、third_party/ffmpeg/ 或 PATH，或设置 CADCOMPRESS_FFMPEG".into())
}

/// 默认输出路径：源文件旁边 `<名字>_compressed.mp4`，重名时加序号，不覆盖已有文件。
pub fn default_output(input: &Path) -> PathBuf {
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "output".into());
    let dir = input.parent().unwrap_or_else(|| Path::new("."));
    for n in 1..1000 {
        let name = if n == 1 {
            format!("{stem}_compressed.mp4")
        } else {
            format!("{stem}_compressed_{n}.mp4")
        };
        let p = dir.join(name);
        if !p.exists() {
            return p;
        }
    }
    dir.join(format!("{stem}_compressed.mp4"))
}

/// 给输出路径的文件名主体加后缀，如 `a_compressed.mp4` + `_mirror` → `a_compressed_mirror.mp4`，
/// 重名时加序号，不覆盖已有文件。
pub fn suffixed_output(out: &Path, suffix: &str) -> PathBuf {
    let stem = out
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "output".into());
    let dir = out.parent().unwrap_or_else(|| Path::new("."));
    let ext = out
        .extension()
        .map(|e| e.to_string_lossy().to_string())
        .unwrap_or_else(|| "mp4".into());
    for n in 1..1000 {
        let name = if n == 1 {
            format!("{stem}{suffix}.{ext}")
        } else {
            format!("{stem}{suffix}_{n}.{ext}")
        };
        let p = dir.join(name);
        if !p.exists() {
            return p;
        }
    }
    dir.join(format!("{stem}{suffix}.{ext}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flip_rgb24_even_width() {
        // 宽 2、两行：每行两个像素整体交换
        let src = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let mut dst = vec![0u8; src.len()];
        flip_rgb24(&src, &mut dst, 2);
        assert_eq!(dst, [4, 5, 6, 1, 2, 3, 10, 11, 12, 7, 8, 9]);
    }

    #[test]
    fn flip_rgb24_odd_width_keeps_center() {
        // 宽 3：中间像素不动，两侧交换
        let src = [1u8, 2, 3, 4, 5, 6, 7, 8, 9];
        let mut dst = vec![0u8; src.len()];
        flip_rgb24(&src, &mut dst, 3);
        assert_eq!(dst, [7, 8, 9, 4, 5, 6, 1, 2, 3]);
    }

    #[test]
    fn flip_rgb24_single_pixel_is_identity() {
        let src = [9u8, 8, 7];
        let mut dst = vec![0u8; src.len()];
        flip_rgb24(&src, &mut dst, 1);
        assert_eq!(dst, [9, 8, 7]);
    }

    #[test]
    fn flip_rgb24_twice_roundtrips() {
        let src: Vec<u8> = (0..5 * 4 * 3).map(|i| (i % 251) as u8).collect();
        let mut once = vec![0u8; src.len()];
        let mut twice = vec![0u8; src.len()];
        flip_rgb24(&src, &mut once, 4);
        flip_rgb24(&once, &mut twice, 4);
        assert_eq!(twice, src);
    }

    #[test]
    fn suffixed_output_appends_before_extension() {
        let dir = std::env::temp_dir().join(format!(
            "cadcompress_test_{}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let base = dir.join("a_compressed.mp4");
        let m = suffixed_output(&base, "_mirror");
        assert_eq!(m, dir.join("a_compressed_mirror.mp4"));
        // 重名时加序号
        fs::write(&m, b"x").unwrap();
        let m2 = suffixed_output(&base, "_mirror");
        assert_eq!(m2, dir.join("a_compressed_mirror_2.mp4"));
        fs::remove_dir_all(&dir).unwrap();
    }
}
