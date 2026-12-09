//! Linux: videos decoded by the `ffmpeg` command-line tool (FFmpeg has to be
//! installed). The same calls as Media Foundation's on Windows (see
//! video.rs). Pictures come out of ffmpeg's pipe as PAM images, each with its
//! own size, and their timestamps from the `showinfo` filter on its error
//! output, in the same order. Sound comes out as 16-bit stereo PCM at 48 kHz.
//! An https address is streamed by ffmpeg itself (range requests for seeking);
//! bytes in memory go through a temporary file, since an MP4 whose index is at
//! the end can't be read from a pipe.

use crate::video::{FrameRows, MediaSrc};
use eframe::egui::ColorImage;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

/// Timestamps are in 100 ns units, as Media Foundation's.
const TICKS: f64 = 10_000_000.0;
/// Frames are scaled down to fit this square inside ffmpeg, so a 4K video
/// doesn't push 33 MB a frame through the pipe. Every caller keeps less.
const MAX_SIDE: u32 = 1280;
const RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
/// Sound is handed on in blocks of this many sample frames (~21 ms).
const BLOCK_FRAMES: usize = 1024;

/// A running ffmpeg, killed when dropped.
struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Bytes in memory, written to a file ffmpeg can seek in; removed when dropped.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// What ffmpeg reads: an address or path, and the temporary file behind it.
struct Input {
    arg: String,
    _temp: Option<TempFile>,
    /// A short clip in memory: fewer decoder threads, as many decode at once.
    clip: bool,
}

fn input(src: MediaSrc) -> Result<Input, String> {
    match src {
        MediaSrc::Url(u) => Ok(Input { arg: u.to_string(), _temp: None, clip: false }),
        MediaSrc::Bytes(b) => {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!("rustcord-video-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            std::fs::write(&path, b).map_err(|e| format!("couldn't write a temporary file: {e}"))?;
            Ok(Input { arg: path.to_string_lossy().into_owned(), _temp: Some(TempFile(path)), clip: true })
        }
    }
}

fn spawn(cmd: &mut Command) -> Result<Child, String> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => "ffmpeg isn't installed".to_string(),
        _ => format!("couldn't start ffmpeg: {e}"),
    })
}

/// The common start of every ffmpeg command line, up to and including the input.
fn ffmpeg(input: &Input, start: f64, loglevel: &str) -> Command {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-nostdin", "-hide_banner", "-nostats", "-loglevel", loglevel]);
    if input.clip {
        cmd.args(["-threads", "2"]);
    }
    if start > 0.0 {
        cmd.args(["-ss", &format!("{start:.3}")]);
    }
    cmd.arg("-i").arg(&input.arg);
    cmd
}

/// What ffmpeg's error output says while it decodes pictures.
enum Info {
    Duration(f64),
    /// The next picture's time (seconds from where decoding started).
    Pts(Option<f64>),
    /// Any other line (the last one explains a failure).
    Other(String),
}

fn parse_info(line: &str) -> Info {
    if let Some(rest) = line.trim_start().strip_prefix("Duration: ") {
        let stamp = rest.split(',').next().unwrap_or_default();
        let secs = stamp.split(':').try_fold(0.0, |acc, part| part.trim().parse::<f64>().map(|v| acc * 60.0 + v));
        return match secs {
            Ok(s) if s > 0.0 => Info::Duration(s),
            _ => Info::Other(line.to_string()),
        };
    }
    if line.contains("Parsed_showinfo") {
        if let Some(rest) = line.split("pts_time:").nth(1) {
            return Info::Pts(rest.split_whitespace().next().and_then(|t| t.parse().ok()));
        }
    }
    Info::Other(line.to_string())
}

fn read_info(stderr: ChildStderr) -> Receiver<Info> {
    let (tx, rx) = channel();
    let _ = std::thread::Builder::new().name("rustcord-ffmpeg-log".into()).spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if tx.send(parse_info(&line)).is_err() {
                break;
            }
        }
    });
    rx
}

/// One PAM picture's header from the pipe: (width, height). `None` at the end.
fn read_pam_header(out: &mut BufReader<ChildStdout>) -> Result<Option<(usize, usize)>, String> {
    let (mut w, mut h, mut depth) = (0, 0, 0);
    let mut line = String::new();
    let mut first = true;
    loop {
        line.clear();
        if out.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            return if first { Ok(None) } else { Err("ffmpeg's output ended inside a picture".into()) };
        }
        first = false;
        let mut words = line.split_whitespace();
        match (words.next(), words.next().and_then(|v| v.parse::<usize>().ok())) {
            (Some("ENDHDR"), _) => break,
            (Some("WIDTH"), Some(v)) => w = v,
            (Some("HEIGHT"), Some(v)) => h = v,
            (Some("DEPTH"), Some(v)) => depth = v,
            _ => {}
        }
    }
    if w == 0 || h == 0 || depth != 4 {
        return Err(format!("unexpected picture from ffmpeg ({w}x{h}, {depth} channels)"));
    }
    Ok(Some((w, h)))
}

/// See `video::mp4_frames_ctl`: decodes from the start (or `seek`'s position)
/// to the end, handing each picture to `on_frame` until it returns false.
pub fn mp4_frames_ctl(
    src: MediaSrc,
    scale: &dyn Fn(&FrameRows) -> ColorImage,
    seek: &mut dyn FnMut() -> Option<i64>,
    on_duration: &mut dyn FnMut(i64),
    on_frame: &mut dyn FnMut(i64, ColorImage) -> bool,
) -> Result<(), String> {
    let input = input(src)?;
    let filter = format!("scale=w='min({MAX_SIDE},iw)':h='min({MAX_SIDE},ih)':force_original_aspect_ratio=decrease,showinfo");
    let mut start = seek().map_or(0.0, |t| t.max(0) as f64 / TICKS);
    let mut told_duration = false;
    let mut last_line = String::new();
    let mut buf = Vec::new();
    'run: loop {
        let mut cmd = ffmpeg(&input, start, "info");
        cmd.args(["-map", "0:v:0", "-an", "-sn", "-dn", "-vf", &filter, "-fps_mode", "passthrough", "-pix_fmt", "rgba", "-c:v", "pam", "-f", "image2pipe", "-"]);
        let mut child = spawn(&mut cmd)?;
        let info = read_info(child.stderr.take().ok_or("no ffmpeg log")?);
        let mut out = BufReader::with_capacity(1 << 20, child.stdout.take().ok_or("no ffmpeg output")?);
        let proc = Proc(child);
        let mut frames = 0usize;
        let mut prev = start;
        // Waits for the next picture's time (or drains what's there, at the end).
        let mut next_info = |want_pts: bool, told_duration: &mut bool, last_line: &mut String| -> Option<f64> {
            loop {
                let msg = if want_pts { info.recv_timeout(Duration::from_secs(5)).ok()? } else { info.try_recv().ok()? };
                match msg {
                    Info::Duration(d) if !*told_duration => {
                        *told_duration = true;
                        on_duration((d * TICKS) as i64);
                    }
                    Info::Duration(_) => {}
                    Info::Pts(t) if want_pts => return Some(t.unwrap_or(f64::NAN)),
                    Info::Pts(_) => {}
                    Info::Other(l) => *last_line = l,
                }
            }
        };
        loop {
            if let Some(pos) = seek() {
                start = pos.max(0) as f64 / TICKS;
                drop(proc);
                continue 'run;
            }
            let Some((w, h)) = read_pam_header(&mut out)? else { break };
            buf.resize(w * h * 4, 0);
            out.read_exact(&mut buf).map_err(|e| format!("ffmpeg's output ended inside a picture: {e}"))?;
            let pts = next_info(true, &mut told_duration, &mut last_line).filter(|t| t.is_finite());
            let secs = pts.map_or(prev, |t| start + t);
            prev = secs;
            frames += 1;
            let row = |y: usize, row_out: &mut [u8]| {
                let line = &buf[y * w * 4..(y + 1) * w * 4];
                let n = row_out.len().min(line.len());
                row_out[..n].copy_from_slice(&line[..n]);
            };
            let img = scale(&FrameRows { size: [w, h], row: &row });
            if !on_frame((secs * TICKS) as i64, img) {
                return Ok(());
            }
        }
        let mut proc = proc;
        let status = proc.0.wait().map_err(|e| e.to_string())?;
        while next_info(false, &mut told_duration, &mut last_line).is_some() {}
        // The log thread may still hold the last lines; give it a moment.
        if !status.success() && frames == 0 {
            std::thread::sleep(Duration::from_millis(50));
            while next_info(false, &mut told_duration, &mut last_line).is_some() {}
            let why = last_line.trim();
            return Err(if why.is_empty() { format!("ffmpeg failed ({status})") } else { why.to_string() });
        }
        return Ok(());
    }
}

/// See `video::mp4_first_frame`.
pub fn mp4_first_frame(bytes: &[u8], scale: &dyn Fn(&FrameRows) -> ColorImage) -> Result<Option<ColorImage>, String> {
    let mut first = None;
    mp4_frames_ctl(MediaSrc::Bytes(bytes), scale, &mut || None, &mut |_| {}, &mut |_, img| {
        first = Some(img);
        false
    })?;
    Ok(first)
}

/// The audio stream Discord plays: the first one marked default (an MP4's
/// enabled track), else the first. `Ok(None)`: no audio.
fn audio_stream(input: &Input) -> Result<Option<usize>, String> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "a", "-show_entries", "stream=index:stream_disposition=default", "-of", "csv=p=0"])
        .arg(&input.arg)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => "ffprobe isn't installed".to_string(),
            _ => format!("couldn't start ffprobe: {e}"),
        })?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(err.lines().last().unwrap_or("ffprobe failed").to_string());
    }
    let streams: Vec<(usize, bool)> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut parts = l.trim().split(',');
            Some((parts.next()?.parse().ok()?, parts.next() == Some("1")))
        })
        .collect();
    Ok(streams.iter().find(|s| s.1).or(streams.first()).map(|s| s.0))
}

/// See `video::mp4_audio_stream`.
pub fn mp4_audio_stream(
    src: MediaSrc,
    seek: &mut dyn FnMut() -> Option<i64>,
    on_format: &mut dyn FnMut(u16, u32),
    on_chunk: &mut dyn FnMut(i64, Vec<f32>) -> bool,
) -> Result<bool, String> {
    let input = input(src)?;
    let Some(stream) = audio_stream(&input)? else { return Ok(false) };
    on_format(CHANNELS, RATE);
    let map = format!("0:{stream}");
    let (rate, channels) = (RATE.to_string(), CHANNELS.to_string());
    let mut start = 0.0;
    let mut bytes = vec![0u8; BLOCK_FRAMES * CHANNELS as usize * 2];
    'run: loop {
        let mut cmd = ffmpeg(&input, start, "error");
        cmd.args(["-map", &map, "-vn", "-sn", "-dn", "-ac", &channels, "-ar", &rate, "-f", "s16le", "-"]);
        let mut child = spawn(&mut cmd)?;
        let mut out = child.stdout.take().ok_or("no ffmpeg output")?;
        // Its error output is only read so it can never fill up and stall it.
        if let Some(mut err) = child.stderr.take() {
            let _ = std::thread::Builder::new().name("rustcord-ffmpeg-log".into()).spawn(move || std::io::copy(&mut err, &mut std::io::sink()));
        }
        let _proc = Proc(child);
        let mut played = 0usize;
        loop {
            if let Some(pos) = seek() {
                start = pos.max(0) as f64 / TICKS;
                continue 'run;
            }
            // A full block, or what's left at the end.
            let mut got = 0;
            while got < bytes.len() {
                match out.read(&mut bytes[got..]) {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e.to_string()),
                }
            }
            let usable = got - got % (CHANNELS as usize * 2);
            if usable > 0 {
                let pcm: Vec<f32> = bytes[..usable].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0).collect();
                let ts = start + played as f64 / RATE as f64;
                played += usable / (CHANNELS as usize * 2);
                if !on_chunk((ts * TICKS) as i64, pcm) {
                    return Ok(true);
                }
            }
            if got < bytes.len() {
                break;
            }
        }
        // The end: wait for a replay (or to be told to stop).
        loop {
            if let Some(pos) = seek() {
                start = pos.max(0) as f64 / TICKS;
                continue 'run;
            }
            if !on_chunk(0, Vec::new()) {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_duration_and_picture_times_from_the_log() {
        assert!(matches!(parse_info("  Duration: 00:01:02.50, start: 0.000000, bitrate: 178 kb/s"), Info::Duration(d) if (d - 62.5).abs() < 1e-9));
        assert!(matches!(parse_info("  Duration: N/A, bitrate: N/A"), Info::Other(_)));
        let line = "[Parsed_showinfo_1 @ 0x7f9b30003c80] n:   1 pts:   2048 pts_time:0.2     duration:   2048 duration_time:0.2     fmt:rgba";
        assert!(matches!(parse_info(line), Info::Pts(Some(t)) if (t - 0.2).abs() < 1e-9));
        assert!(matches!(parse_info("[Parsed_showinfo_1 @ 0x1] n: 0 pts: NOPTS pts_time:NOPTS duration: 0"), Info::Pts(None)));
    }

    /// A 1 s, 5 fps, 64x48 clip with two audio tracks, the second one marked
    /// enabled (as an OBS clip with mic and game sound may be). `None`
    /// without ffmpeg.
    fn clip(name: &str) -> Option<PathBuf> {
        let path = std::env::temp_dir().join(format!("rustcord-test-{}-{name}.mp4", std::process::id()));
        let ok = Command::new("ffmpeg")
            .args(["-nostdin", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=d=1:s=64x48:r=5", "-f", "lavfi", "-i", "sine=f=440:d=1", "-f", "lavfi", "-i", "sine=f=880:d=1"])
            .args(["-map", "0", "-map", "1", "-map", "2", "-disposition:a:0", "0", "-disposition:a:1", "default", "-c:v", "mpeg4", "-c:a", "aac"])
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        ok.then_some(path)
    }

    fn whole(f: &FrameRows) -> ColorImage {
        crate::net_images::rgba_into_image(f.size, f.rgba())
    }

    #[test]
    fn decodes_every_picture_with_its_time_and_seeks() {
        let Some(path) = clip("frames") else { return };
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let (mut duration, mut times, mut sizes) = (None, Vec::new(), Vec::new());
        mp4_frames_ctl(MediaSrc::Bytes(&bytes), &whole, &mut || None, &mut |d| duration = Some(d), &mut |ts, img| {
            times.push(ts);
            sizes.push(img.size);
            true
        })
        .unwrap();
        assert_eq!(duration, Some(10_000_000));
        assert_eq!(times, [0, 2_000_000, 4_000_000, 6_000_000, 8_000_000]);
        assert!(sizes.iter().all(|s| *s == [64, 48]));

        // A seek before the first picture: decoding starts there.
        let mut seek = Some(6_000_000);
        let mut after = Vec::new();
        mp4_frames_ctl(MediaSrc::Bytes(&bytes), &whole, &mut || seek.take(), &mut |_| {}, &mut |ts, _| {
            after.push(ts);
            true
        })
        .unwrap();
        assert_eq!(after, [6_000_000, 8_000_000]);

        let first = mp4_first_frame(&bytes, &whole).unwrap().unwrap();
        assert_eq!(first.size, [64, 48]);
        assert!(mp4_first_frame(b"not a video", &whole).is_err());
    }

    #[test]
    fn plays_the_enabled_audio_track() {
        let Some(path) = clip("audio") else { return };
        let input = Input { arg: path.to_string_lossy().into_owned(), _temp: Some(TempFile(path.clone())), clip: false };
        assert_eq!(audio_stream(&input).unwrap(), Some(2));
        let (mut format, mut samples, mut first_ts) = (None, 0usize, None);
        let played = mp4_audio_stream(MediaSrc::Url(&input.arg), &mut || None, &mut |c, r| format = Some((c, r)), &mut |ts, pcm| {
            if pcm.is_empty() {
                return false;
            }
            first_ts.get_or_insert(ts);
            samples += pcm.len();
            true
        })
        .unwrap();
        assert!(played);
        assert_eq!(format, Some((2, 48_000)));
        assert_eq!(first_ts, Some(0));
        // About a second of stereo sound.
        assert!((90_000..=100_000).contains(&samples), "{samples} samples");
    }
}
