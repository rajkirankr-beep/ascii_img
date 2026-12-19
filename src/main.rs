// Image / video -> ASCII converter (egui).
//
// Needs FFmpeg on PATH: `ffmpeg` and `ffprobe` for video, `ffplay` for sound.

use ab_glyph::{point, Font, FontVec, PxScale, ScaleFont};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use eframe::egui::{self, text::LayoutJob, Color32, FontId, TextFormat};
use flate2::{write::GzEncoder, Compression};
use image::{imageops, imageops::FilterType, RgbImage};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, TryRecvError},
        Arc, Mutex,
    },
    time::Duration,
};

const CHARSETS: [(&str, &str); 4] = [
    ("Classic", " .:-=+*#%@"),
    ("Detailed", " .'`^\",:;Il!i><~+_-?][}{1)(|/tfjrxnuvczXYUJCLQ0OZmwqpdbkhao*#MW&8%B@$"),
    ("Blocks", " ░▒▓█"),
    ("Simple", " .oO@"),
];
// Every charset starts with a space, so glyph index 0 is always blank.

const VIDEO_EXTS: [&str; 8] = ["mp4", "mkv", "avi", "mov", "webm", "m4v", "flv", "gif"];
const FPS: f32 = 15.0; // playback / decode frame rate
const MAX_FRAMES: usize = 1800; // ~2 minutes at 15 fps
const MEM_BUDGET: usize = 400 * 1024 * 1024; // decoded frames may use at most this much RAM
const MONO_FG: [u8; 3] = [230, 230, 230]; // text colour in exported video when colour is off

// -------------------------------------------------------------- helpers ----

/// Start an external tool without flashing a console window on Windows.
fn tool(name: &str) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(name);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

fn luma(c: [u8; 3]) -> f32 {
    (0.299 * c[0] as f32 + 0.587 * c[1] as f32 + 0.114 * c[2] as f32) / 255.0
}

fn charset_chars(i: usize) -> Vec<char> {
    CHARSETS[i].1.chars().collect()
}

/// Brightness range that is stretched to the full character scale
/// (1st to 99th percentile, so a few outliers don't wash everything out).
fn percentile_range(l: &[f32]) -> (f32, f32) {
    if l.len() <= 10 {
        return (0.0, 1.0);
    }
    let mut s = l.to_vec();
    s.sort_unstable_by(f32::total_cmp);
    let lo = s[s.len() / 100];
    let hi = s[s.len() * 99 / 100];
    if hi - lo > 0.05 { (lo, hi) } else { (0.0, 1.0) }
}

fn sample_lumas(img: &RgbImage, out: &mut Vec<f32>) {
    for px in img.pixels().step_by(7) {
        out.push(luma(px.0));
    }
}

/// Per-channel lookup: colour boost, then reduce to `bits` bits per channel.
fn colour_lut(boost: f32, bits: u32) -> [u8; 256] {
    let levels = ((1u32 << bits) - 1) as f32;
    let mut t = [0u8; 256];
    for (c, slot) in t.iter_mut().enumerate() {
        let v = (c as f32 / 255.0).powf(1.0 / boost).clamp(0.0, 1.0);
        *slot = ((v * levels).round() / levels * 255.0).round() as u8;
    }
    t
}

// ----------------------------------------------------------- conversion ----

#[derive(Clone)]
struct Params {
    width: u32,
    contrast: f32,
    brightness: f32,
    invert: bool,
    use_color: bool,
    color_boost: f32,
    color_bits: u32,
    sharpen: f32,
    auto_contrast: bool,
    charset: usize,
    char_aspect: f32,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            width: 160,
            contrast: 1.0,
            brightness: 0.0,
            invert: false,
            use_color: true,
            color_boost: 1.0,
            color_bits: 5,
            sharpen: 1.0,
            auto_contrast: true,
            charset: 1,
            char_aspect: 2.0,
        }
    }
}

/// One converted picture: a glyph index (into the charset) and a colour per cell.
struct Frame {
    glyph: Vec<u8>,
    color: Vec<[u8; 3]>,
    cols: usize,
    rows: usize,
    charset: usize,
}

/// `range` is a fixed brightness range (used for video so the exposure doesn't
/// jump from frame to frame). `None` means "work it out from this picture".
fn render_cells(
    img: &RgbImage,
    p: &Params,
    filter: FilterType,
    range: Option<(f32, f32)>,
) -> Frame {
    let n = CHARSETS[p.charset].1.chars().count();
    let w = p.width.max(1);
    let ratio = img.height() as f32 / img.width() as f32;
    let h = ((w as f32 * ratio) / p.char_aspect).round().max(1.0) as u32;

    let mut small = imageops::resize(img, w, h, filter);
    if p.sharpen > 0.0 {
        small = imageops::unsharpen(&small, p.sharpen, 0);
    }

    let lumas: Vec<f32> = small.pixels().map(|px| luma(px.0)).collect();
    let (lo, hi) = if !p.auto_contrast {
        (0.0, 1.0)
    } else if let Some(r) = range {
        r
    } else {
        percentile_range(&lumas)
    };
    let span = (hi - lo).max(1e-3);
    let lut = colour_lut(p.color_boost, p.color_bits);

    let mut glyph = Vec::with_capacity(lumas.len());
    let mut color = Vec::with_capacity(lumas.len());
    for (i, px) in small.pixels().enumerate() {
        let l = ((lumas[i] - lo) / span).clamp(0.0, 1.0);
        let mut v = ((l - 0.5) * p.contrast + 0.5 + p.brightness).clamp(0.0, 1.0);
        if p.invert {
            v = 1.0 - v;
        }
        glyph.push((v * (n - 1) as f32).round() as u8);
        let [r, g, b] = px.0;
        color.push([lut[r as usize], lut[g as usize], lut[b as usize]]);
    }
    Frame { glyph, color, cols: w as usize, rows: h as usize, charset: p.charset }
}

// ---------------------------------------------------------------- video ----

enum Msg {
    Frame(Arc<RgbImage>),
    Done { truncated: bool },
}

/// Owns the running ffmpeg process. Dropping it stops decoding straight away.
struct Decoder {
    cancel: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Ok(mut g) = self.child.lock() {
            if let Some(c) = g.as_mut() {
                let _ = c.kill(); // also unblocks the reader thread
            }
        }
    }
}

struct Video {
    path: PathBuf,
    frames: Vec<Arc<RgbImage>>,
    rx: Receiver<Msg>,
    _decoder: Decoder,
    decoding: bool,
    truncated: bool,
    playing: bool,
    looping: bool,
    scrubbing: bool,
    pos: f32,
    shown: Option<usize>,
    samples: Vec<f32>,
    range: Option<(f32, f32)>,
    resync_audio: bool,
}

fn probe(path: &Path) -> Result<(u32, u32), String> {
    let out = tool("ffprobe")
        .args([
            "-v", "error", "-select_streams", "v:0", "-show_entries",
            "stream=width,height", "-of", "csv=p=0",
        ])
        .arg(path)
        .output()
        .map_err(|e| format!("ffprobe not found ({e}). Install FFmpeg and add it to PATH."))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next().unwrap_or("");
    let mut it = line.trim().split(',');
    let w = it.next().and_then(|v| v.trim().parse::<u32>().ok());
    let h = it.next().and_then(|v| v.trim().parse::<u32>().ok());
    match (w, h) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Ok((w, h)),
        _ => Err("Could not read video size (is this a valid video file?)".into()),
    }
}

fn spawn_decoder(
    path: &Path,
    w: u32,
    h: u32,
    max_frames: usize,
    ctx: egui::Context,
) -> Result<(Decoder, Receiver<Msg>), String> {
    let mut child = tool("ffmpeg")
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .arg("-vf")
        .arg(format!("fps={FPS},scale={w}:{h}:flags=lanczos"))
        .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("ffmpeg not found ({e}). Install FFmpeg and add it to PATH."))?;
    let mut stdout = child.stdout.take().ok_or("Could not read ffmpeg output")?;

    let child = Arc::new(Mutex::new(Some(child)));
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let (t_child, t_cancel) = (child.clone(), cancel.clone());

    std::thread::spawn(move || {
        let size = (w * h * 3) as usize;
        let mut count = 0usize;
        let mut truncated = false;
        loop {
            if t_cancel.load(Ordering::Relaxed) {
                break;
            }
            let mut buf = vec![0u8; size];
            if stdout.read_exact(&mut buf).is_err() {
                break;
            }
            let Some(img) = RgbImage::from_raw(w, h, buf) else { break };
            if tx.send(Msg::Frame(Arc::new(img))).is_err() {
                break;
            }
            ctx.request_repaint();
            count += 1;
            if count >= max_frames {
                // Hit the limit: is there more video after this?
                let mut one = [0u8; 1];
                truncated = matches!(stdout.read(&mut one), Ok(n) if n > 0);
                break;
            }
        }
        if let Ok(mut g) = t_child.lock() {
            if let Some(c) = g.as_mut() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
        if !t_cancel.load(Ordering::Relaxed) {
            let _ = tx.send(Msg::Done { truncated });
            ctx.request_repaint();
        }
    });

    Ok((Decoder { cancel, child }, rx))
}

// ---------------------------------------------------------------- audio ----

/// Sound comes from `ffplay` running next to the preview. It is restarted at the
/// right time offset whenever you play, pause, scrub, loop or change the volume.
struct Audio {
    child: Option<Child>,
    available: bool,
    enabled: bool,
    volume: u8,
}

impl Default for Audio {
    fn default() -> Self {
        Self { child: None, available: true, enabled: true, volume: 80 }
    }
}

impl Audio {
    fn stop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// Returns false if ffplay could not be started.
    fn start(&mut self, path: &Path, secs: f32) -> bool {
        self.stop();
        if !self.enabled || !self.available {
            return true;
        }
        let spawned = tool("ffplay")
            .args(["-v", "quiet", "-nodisp", "-autoexit", "-vn", "-volume"])
            .arg(self.volume.to_string())
            .arg("-ss")
            .arg(format!("{secs:.3}"))
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        match spawned {
            Ok(c) => {
                self.child = Some(c);
                true
            }
            Err(_) => {
                self.available = false;
                false
            }
        }
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        self.stop();
    }
}

// ----------------------------------------------------------- rasterizer ----

/// Draws a converted frame as real pixels (text on black) for MP4 / GIF export.
/// Uses the monospace font that ships inside egui, so no font files are needed.
struct Rasterizer {
    cw: usize,
    ch: usize,
    masks: Vec<Vec<u8>>, // one coverage mask per charset entry; empty = blank
}

impl Rasterizer {
    fn new(cell_w: usize, aspect: f32, charset: usize) -> Result<Self, String> {
        let fonts = egui::FontDefinitions::default();
        let data = fonts.font_data.get("Hack").ok_or("Bundled monospace font not found")?;
        let font = FontVec::try_from_vec(data.font.to_vec())
            .map_err(|e| format!("Could not load font: {e}"))?;

        let cw = cell_w.max(2);
        let ch = ((cw as f32 * aspect).round() as usize).max(2);

        // Stretch the font so one glyph exactly fills one cell.
        let adv = font.as_scaled(PxScale::from(100.0)).h_advance(font.glyph_id('M'));
        let scale = PxScale { x: 100.0 * cw as f32 / adv, y: ch as f32 };
        let ascent = font.as_scaled(scale).ascent();

        let masks = CHARSETS[charset]
            .1
            .chars()
            .map(|c| {
                let id = font.glyph_id(c);
                if c == ' ' || id.0 == 0 {
                    return Vec::new();
                }
                let mut m = vec![0u8; cw * ch];
                let glyph = id.with_scale_and_position(scale, point(0.0, ascent));
                if let Some(og) = font.outline_glyph(glyph) {
                    let b = og.px_bounds();
                    og.draw(|x, y, cov| {
                        let px = b.min.x.floor() as i32 + x as i32;
                        let py = b.min.y.floor() as i32 + y as i32;
                        if px >= 0 && py >= 0 && (px as usize) < cw && (py as usize) < ch {
                            m[py as usize * cw + px as usize] = (cov * 255.0) as u8;
                        }
                    });
                }
                m
            })
            .collect();
        Ok(Self { cw, ch, masks })
    }

    /// Output size in pixels (rounded up to even numbers, which video codecs need).
    fn frame_size(&self, cols: usize, rows: usize) -> (usize, usize) {
        ((cols * self.cw + 1) & !1, (rows * self.ch + 1) & !1)
    }

    fn render(&self, f: &Frame, use_color: bool, w: usize, h: usize, buf: &mut Vec<u8>) {
        buf.clear();
        buf.resize(w * h * 3, 0);
        for (i, &g) in f.glyph.iter().enumerate() {
            let mask = &self.masks[g as usize];
            if mask.is_empty() {
                continue;
            }
            let fg = if use_color { f.color[i] } else { MONO_FG };
            let x0 = (i % f.cols) * self.cw;
            let y0 = (i / f.cols) * self.ch;
            for py in 0..self.ch {
                let y = y0 + py;
                if y >= h {
                    break;
                }
                let row = &mask[py * self.cw..(py + 1) * self.cw];
                for (px, &a) in row.iter().enumerate() {
                    if a == 0 {
                        continue;
                    }
                    let x = x0 + px;
                    if x >= w {
                        break;
                    }
                    let a = a as u32;
                    let o = (y * w + x) * 3;
                    buf[o] = ((fg[0] as u32 * a + 127) / 255) as u8;
                    buf[o + 1] = ((fg[1] as u32 * a + 127) / 255) as u8;
                    buf[o + 2] = ((fg[2] as u32 * a + 127) / 255) as u8;
                }
            }
        }
    }
}

// --------------------------------------------------------------- export ----

#[derive(Clone, Copy, PartialEq)]
enum ExportKind {
    Mp4,
    Gif,
    Html,
}

struct ExportCfg {
    frames: Vec<Arc<RgbImage>>,
    params: Params,
    range: Option<(f32, f32)>,
    src: PathBuf,
    out: PathBuf,
    kind: ExportKind,
    cell_w: usize,
    audio: bool,
}

struct Job {
    label: String,
    progress: Arc<AtomicUsize>,
    total: usize,
    cancel: Arc<AtomicBool>,
    rx: Receiver<Result<String, String>>,
}

fn run_export(
    cfg: &ExportCfg,
    progress: &AtomicUsize,
    cancel: &AtomicBool,
    ctx: &egui::Context,
) -> Result<String, String> {
    if cfg.frames.is_empty() {
        return Err("No frames to export.".into());
    }
    match cfg.kind {
        ExportKind::Html => export_html(cfg, progress, cancel, ctx),
        _ => export_ffmpeg(cfg, progress, cancel, ctx),
    }
}

/// MP4 and GIF: draw every frame as pixels and pipe them into ffmpeg.
fn export_ffmpeg(
    cfg: &ExportCfg,
    progress: &AtomicUsize,
    cancel: &AtomicBool,
    ctx: &egui::Context,
) -> Result<String, String> {
    let p = &cfg.params;
    let first = render_cells(&cfg.frames[0], p, FilterType::Triangle, cfg.range);
    let ras = Rasterizer::new(cfg.cell_w, p.char_aspect, p.charset)?;
    let (w, h) = ras.frame_size(first.cols, first.rows);

    let mut c = tool("ffmpeg");
    c.args(["-y", "-v", "error", "-f", "rawvideo", "-pix_fmt", "rgb24"])
        .arg("-s")
        .arg(format!("{w}x{h}"))
        .arg("-framerate")
        .arg(FPS.to_string())
        .args(["-i", "-"]);
    match cfg.kind {
        ExportKind::Gif => {
            c.args([
                "-vf",
                "split[a][b];[a]palettegen=stats_mode=diff[p];[b][p]paletteuse=dither=bayer:bayer_scale=5",
                "-loop",
                "0",
            ]);
        }
        _ => {
            if cfg.audio {
                c.arg("-i").arg(&cfg.src).args([
                    "-map", "0:v", "-map", "1:a?", "-c:a", "aac", "-b:a", "160k", "-shortest",
                ]);
            } else {
                c.arg("-an");
            }
            c.args([
                "-c:v", "libx264", "-preset", "medium", "-crf", "18", "-pix_fmt", "yuv420p",
                "-movflags", "+faststart",
            ]);
        }
    }
    c.arg(&cfg.out)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = c
        .spawn()
        .map_err(|e| format!("ffmpeg not found ({e}). Install FFmpeg and add it to PATH."))?;
    let mut stdin = child.stdin.take().ok_or("Could not open ffmpeg input")?;
    let mut stderr = child.stderr.take().ok_or("Could not open ffmpeg log")?;
    let log = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });

    let mut buf = Vec::new();
    let mut failed = false;
    for (i, fr) in cfg.frames.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(&cfg.out);
            return Err("Export cancelled.".into());
        }
        let f = render_cells(fr, p, FilterType::Triangle, cfg.range);
        ras.render(&f, p.use_color, w, h, &mut buf);
        if stdin.write_all(&buf).is_err() {
            failed = true;
            break;
        }
        progress.store(i + 1, Ordering::Relaxed);
        ctx.request_repaint();
    }
    drop(stdin);
    let status = child.wait().map_err(|e| e.to_string())?;
    let text = log.join().unwrap_or_default();
    if failed || !status.success() {
        return Err(format!("ffmpeg failed: {}", text.trim()));
    }
    Ok(format!("Saved {} ({w}x{h})", cfg.out.display()))
}

const HTML_PLAYER: &str = r####"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>ASCII video</title>
<style>
html,body{margin:0;height:100%;background:#000;color:#ccc;font:14px system-ui,sans-serif}
body{display:flex;flex-direction:column}
#stage{flex:1;min-height:0;display:flex;align-items:center;justify-content:center;overflow:hidden}
#bar{display:flex;gap:12px;align-items:center;padding:8px 12px;background:#111}
#seek{flex:1}
button{background:#333;color:#eee;border:0;padding:6px 14px;border-radius:4px;cursor:pointer}
label{white-space:nowrap}
</style></head><body>
<div id="stage"><p id="msg">Unpacking video&hellip;</p><canvas id="c"></canvas></div>
<div id="bar">
<button id="pp">Pause</button>
<input id="seek" type="range" min="0" value="0" step="1">
<span id="t"></span>
<label><input id="lp" type="checkbox" checked> Loop</label>
<label id="mutel"><input id="mu" type="checkbox"> Mute</label>
</div>
<script type="application/json" id="meta">__META__</script>
<script type="application/octet-stream" id="d">__DATA__</script>
__AUDIO__
<script>
(async()=>{
const $=id=>document.getElementById(id);
const M=JSON.parse($('meta').textContent);
const cv=$('c'),pp=$('pp'),seek=$('seek'),tl=$('t'),lp=$('lp'),aud=$('a'),stage=$('stage');
if(typeof DecompressionStream==='undefined'){
  $('msg').textContent='This browser cannot unpack the video. Use a recent Chrome, Edge, Firefox or Safari.';return;}
const bin=Uint8Array.from(atob($('d').textContent.trim()),c=>c.charCodeAt(0));
const buf=new Uint8Array(await new Response(
  new Blob([bin]).stream().pipeThrough(new DecompressionStream('gzip'))).arrayBuffer());
const {cols,rows,n,fps,color,aspect}=M;
const cells=cols*rows,fs=cells*(color?4:1);
// frames are stored as differences from the previous frame
for(let f=1;f<n;f++){const a=f*fs,b=a-fs;for(let i=0;i<fs;i++)buf[a+i]^=buf[b+i];}
const chars=M.chars.map(c=>String.fromCodePoint(c));
const FONT='16px "Cascadia Mono",Consolas,"DejaVu Sans Mono",Menlo,monospace';
const g=cv.getContext('2d');
g.font=FONT;
const cw=g.measureText('M').width,chh=cw*aspect;
cv.width=Math.ceil(cols*cw);cv.height=Math.ceil(rows*chh);
g.font=FONT;g.textBaseline='middle';
$('msg').remove();
function fit(){const r=Math.min(stage.clientWidth/cv.width,stage.clientHeight/cv.height);
  cv.style.width=cv.width*r+'px';cv.style.height=cv.height*r+'px';}
addEventListener('resize',fit);fit();

function draw(f){
  g.fillStyle='#000';g.fillRect(0,0,cv.width,cv.height);
  const base=f*fs,cb=base+cells;
  if(!color)g.fillStyle='rgb(230,230,230)';
  for(let y=0;y<rows;y++){
    const r0=y*cols;let x=0;
    while(x<cols){
      let e=x+1,r=0,gr=0,b=0;
      if(color){
        const o=cb+(r0+x)*3;r=buf[o];gr=buf[o+1];b=buf[o+2];
        while(e<cols){const p=cb+(r0+e)*3;if(buf[p]!==r||buf[p+1]!==gr||buf[p+2]!==b)break;e++;}
      }else e=cols;
      let s='',any=false;
      for(let i=x;i<e;i++){const k=buf[base+r0+i];if(k)any=true;s+=chars[k];}
      if(any){if(color)g.fillStyle='rgb('+r+','+gr+','+b+')';g.fillText(s,x*cw,y*chh+chh/2);}
      x=e;
    }
  }
}

let playing=true,basePos=0,t0=performance.now(),cur=-1,drag=false;
seek.max=n-1;
const fmt=s=>Math.floor(s/60)+':'+String(Math.floor(s%60)).padStart(2,'0');
function show(p){
  const f=Math.max(0,Math.min(n-1,p|0));
  if(f!==cur){cur=f;draw(f);if(!drag)seek.value=f;tl.textContent=fmt(f/fps)+' / '+fmt(n/fps);}
}
const pos=()=>(aud&&!aud.paused)?aud.currentTime*fps:basePos+(performance.now()-t0)/1000*fps;
function go(f){basePos=f;t0=performance.now();if(aud)aud.currentTime=f/fps;show(f);}
function play(){playing=true;t0=performance.now();pp.textContent='Pause';
  if(aud){aud.currentTime=basePos/fps;aud.play().catch(()=>{});}}
function pause(){basePos=pos();playing=false;pp.textContent='Play';if(aud)aud.pause();}
pp.onclick=()=>{if(playing)pause();else{if(cur>=n-1)go(0);play();}};
seek.onpointerdown=()=>{drag=true};
addEventListener('pointerup',()=>{drag=false});
seek.oninput=()=>go(+seek.value);
if(aud)$('mu').onchange=e=>{aud.muted=e.target.checked;};else $('mutel').remove();

function tick(){
  if(playing){
    let p=pos();
    if(p>=n||(aud&&aud.ended)){
      if(lp.checked){go(0);if(aud)aud.play().catch(()=>{});p=0;}
      else{pause();basePos=n-1;p=n-1;}
    }
    show(p);
  }
  requestAnimationFrame(tick);
}
go(0);play();requestAnimationFrame(tick);
})();
</script></body></html>
"####;

/// HTML player: frames are stored compactly (glyph + colour per cell, as differences
/// from the previous frame), gzip-compressed and drawn on a canvas by a small script.
fn export_html(
    cfg: &ExportCfg,
    progress: &AtomicUsize,
    cancel: &AtomicBool,
    ctx: &egui::Context,
) -> Result<String, String> {
    let p = &cfg.params;
    let mut enc = GzEncoder::new(Vec::new(), Compression::new(6));
    let mut prev: Vec<u8> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut delta: Vec<u8> = Vec::new();
    let (mut cols, mut rows) = (0usize, 0usize);

    for (i, fr) in cfg.frames.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("Export cancelled.".into());
        }
        let f = render_cells(fr, p, FilterType::Triangle, cfg.range);
        cols = f.cols;
        rows = f.rows;
        cur.clear();
        cur.extend_from_slice(&f.glyph);
        if p.use_color {
            for c in &f.color {
                cur.extend_from_slice(c);
            }
        }
        delta.clear();
        if prev.len() == cur.len() {
            delta.extend(cur.iter().zip(prev.iter()).map(|(a, b)| a ^ b));
        } else {
            delta.extend_from_slice(&cur);
        }
        enc.write_all(&delta).map_err(|e| e.to_string())?;
        std::mem::swap(&mut prev, &mut cur);
        progress.store(i + 1, Ordering::Relaxed);
        ctx.request_repaint();
    }
    let gz = enc.finish().map_err(|e| e.to_string())?;

    let audio_tag = if cfg.audio {
        let secs = cfg.frames.len() as f32 / FPS;
        let out = tool("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&cfg.src)
            .arg("-t")
            .arg(format!("{secs:.2}"))
            .args(["-vn", "-ac", "1", "-c:a", "libmp3lame", "-b:a", "64k", "-f", "mp3", "-"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        match out {
            Ok(o) if o.status.success() && !o.stdout.is_empty() => format!(
                "<audio id=\"a\" preload=\"auto\" src=\"data:audio/mpeg;base64,{}\"></audio>",
                B64.encode(&o.stdout)
            ),
            _ => String::new(),
        }
    } else {
        String::new()
    };

    let codes: Vec<String> =
        charset_chars(p.charset).iter().map(|c| (*c as u32).to_string()).collect();
    let meta = format!(
        "{{\"cols\":{},\"rows\":{},\"n\":{},\"fps\":{},\"color\":{},\"aspect\":{},\"chars\":[{}]}}",
        cols,
        rows,
        cfg.frames.len(),
        FPS,
        p.use_color,
        p.char_aspect,
        codes.join(",")
    );
    let html = HTML_PLAYER
        .replace("__META__", &meta)
        .replace("__DATA__", &B64.encode(&gz))
        .replace("__AUDIO__", &audio_tag);
    std::fs::write(&cfg.out, html).map_err(|e| format!("Save failed: {e}"))?;

    let note = if cfg.audio && audio_tag.is_empty() { " (no audio track found)" } else { "" };
    Ok(format!("Saved {}{note}", cfg.out.display()))
}

fn save_dialog(name: &str, label: &str, ext: &str) -> Option<PathBuf> {
    rfd::FileDialog::new().add_filter(label, &[ext]).set_file_name(name).save_file()
}

// ------------------------------------------------------------------ app ----

struct App {
    source: Option<Arc<RgbImage>>,
    video: Option<Video>,
    audio: Audio,
    job: Option<Job>,
    file_name: String,
    p: Params,
    decode_w: u32,
    export_cell: usize,
    export_audio: bool,
    font_size: f32,
    frame: Option<Frame>,
    galley: Option<Arc<egui::Galley>>,
    dirty: bool,
    galley_dirty: bool,
    status: String,
}

impl Default for App {
    fn default() -> Self {
        Self {
            source: None,
            video: None,
            audio: Audio::default(),
            job: None,
            file_name: String::new(),
            p: Params::default(),
            decode_w: 320,
            export_cell: 6,
            export_audio: true,
            font_size: 6.0,
            frame: None,
            galley: None,
            dirty: false,
            galley_dirty: false,
            status: "Open an image or video, or drop one onto the window.".into(),
        }
    }
}

impl App {
    fn load(&mut self, path: PathBuf, ctx: &egui::Context) {
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        self.file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();

        if VIDEO_EXTS.contains(&ext.as_str()) {
            self.load_video(path, ctx);
        } else {
            match image::open(&path) {
                Ok(img) => {
                    self.audio.stop();
                    self.video = None; // stops any running decoder
                    self.status =
                        format!("Loaded {} ({}x{})", self.file_name, img.width(), img.height());
                    self.source = Some(Arc::new(img.to_rgb8()));
                    self.dirty = true;
                }
                Err(e) => self.status = format!("Could not open image: {e}"),
            }
        }
    }

    fn load_video(&mut self, path: PathBuf, ctx: &egui::Context) {
        let (vw, vh) = match probe(&path) {
            Ok(x) => x,
            Err(e) => {
                self.status = e;
                return;
            }
        };
        let w = (vw.min(self.decode_w) & !1).max(2);
        let h = (((vh as f32 * w as f32 / vw as f32).round() as u32) & !1).max(2);
        // Keep decoded frames inside the memory budget.
        let max_frames = (MEM_BUDGET / (w as usize * h as usize * 3)).clamp(1, MAX_FRAMES);

        let (decoder, rx) = match spawn_decoder(&path, w, h, max_frames, ctx.clone()) {
            Ok(x) => x,
            Err(e) => {
                self.status = e;
                return;
            }
        };

        self.audio.stop();
        self.video = Some(Video {
            path,
            frames: Vec::new(),
            rx,
            _decoder: decoder,
            decoding: true,
            truncated: false,
            playing: true,
            looping: true,
            scrubbing: false,
            pos: 0.0,
            shown: None,
            samples: Vec::new(),
            range: None,
            resync_audio: true,
        });
        self.source = None;
        self.status = format!("Decoding {} ({}x{} → {}x{}, {} fps)…", self.file_name, vw, vh, w, h, FPS);
    }

    fn convert(&mut self) {
        let Some(img) = self.source.clone() else { return };
        let (filter, range) = match &self.video {
            Some(v) => (FilterType::Triangle, v.range), // fast, and the range stays fixed
            None => (FilterType::Lanczos3, None),       // stills: best quality
        };
        self.frame = Some(render_cells(&img, &self.p, filter, range));
        self.galley_dirty = true;
    }

    fn rebuild_galley(&mut self, ctx: &egui::Context, default_color: Color32) {
        let Some(fr) = &self.frame else {
            self.galley = None;
            return;
        };
        if fr.cols == 0 || fr.glyph.is_empty() {
            self.galley = None;
            return;
        }
        let chars = charset_chars(fr.charset);
        let font_id = FontId::monospace(self.font_size);
        let fmt = |color: Color32| TextFormat {
            font_id: font_id.clone(),
            color,
            ..Default::default()
        };
        let rgb = |c: [u8; 3]| Color32::from_rgb(c[0], c[1], c[2]);

        let mut job = LayoutJob::default();
        job.wrap.max_width = f32::INFINITY;

        for r in 0..fr.rows {
            let base = r * fr.cols;
            let mut run = String::new();
            let mut run_color = fr.color[base];
            for x in 0..fr.cols {
                let col = fr.color[base + x];
                if self.p.use_color && col != run_color {
                    job.append(&run, 0.0, fmt(rgb(run_color)));
                    run.clear();
                    run_color = col;
                }
                run.push(chars[fr.glyph[base + x] as usize]);
            }
            let c = if self.p.use_color { rgb(run_color) } else { default_color };
            job.append(&run, 0.0, fmt(c));
            job.append("\n", 0.0, fmt(default_color));
        }
        self.galley = Some(ctx.fonts(|f| f.layout_job(job)));
    }

    fn ascii_text(&self) -> String {
        let Some(fr) = &self.frame else { return String::new() };
        let chars = charset_chars(fr.charset);
        let mut s = String::with_capacity(fr.glyph.len() + fr.rows);
        for row in fr.glyph.chunks(fr.cols.max(1)) {
            for &g in row {
                s.push(chars[g as usize]);
            }
            s.push('\n');
        }
        s
    }

    fn to_html(&self) -> String {
        let Some(fr) = &self.frame else { return String::new() };
        let chars = charset_chars(fr.charset);
        let push_esc = |s: &mut String, c: char| match c {
            '<' => s.push_str("&lt;"),
            '>' => s.push_str("&gt;"),
            '&' => s.push_str("&amp;"),
            c => s.push(c),
        };
        // 8px monospace text is about 4.8px wide; make the lines as tall as
        // "Char aspect" says so the saved picture keeps its proportions.
        let line_h = 8.0 * 0.6 * self.p.char_aspect;
        let mut s = format!(
            "<!DOCTYPE html><meta charset=\"utf-8\"><body style=\"background:#000;margin:0\">\
             <pre style=\"font:8px/{line_h:.2}px monospace;letter-spacing:0;padding:10px;margin:0;color:#ddd\">"
        );
        for r in 0..fr.rows {
            let base = r * fr.cols;
            let mut x = 0;
            while x < fr.cols {
                let c = fr.color[base + x];
                let mut end = x + 1;
                if self.p.use_color {
                    while end < fr.cols && fr.color[base + end] == c {
                        end += 1;
                    }
                    s.push_str(&format!("<span style=\"color:#{:02x}{:02x}{:02x}\">", c[0], c[1], c[2]));
                } else {
                    end = fr.cols;
                }
                for i in x..end {
                    push_esc(&mut s, chars[fr.glyph[base + i] as usize]);
                }
                if self.p.use_color {
                    s.push_str("</span>");
                }
                x = end;
            }
            s.push('\n');
        }
        s.push_str("</pre>");
        s
    }

    fn start_export(&mut self, kind: ExportKind, out: PathBuf, ctx: &egui::Context) {
        let Some(v) = &self.video else { return };
        if v.frames.is_empty() {
            return;
        }
        let cfg = ExportCfg {
            frames: v.frames.clone(), // cheap: frames are shared, not copied
            params: self.p.clone(),
            range: v.range,
            src: v.path.clone(),
            out,
            kind,
            cell_w: self.export_cell,
            audio: self.export_audio,
        };
        let total = cfg.frames.len();
        let name = cfg.out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let progress = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let (t_progress, t_cancel, t_ctx) = (progress.clone(), cancel.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = run_export(&cfg, &t_progress, &t_cancel, &t_ctx);
            let _ = tx.send(r);
            t_ctx.request_repaint();
        });
        self.job = Some(Job { label: format!("Exporting {name}…"), progress, total, cancel, rx });
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let dropped = ctx.input(|i| i.raw.dropped_files.first().and_then(|f| f.path.clone()));
        if let Some(path) = dropped {
            self.load(path, ctx);
        }

        // ---- video: receive decoded frames, advance playback ----
        if let Some(v) = &mut self.video {
            while let Ok(m) = v.rx.try_recv() {
                match m {
                    Msg::Frame(f) => {
                        if v.frames.len() % 6 == 0 {
                            sample_lumas(&f, &mut v.samples);
                        }
                        if v.frames.is_empty() {
                            v.range = Some(percentile_range(&v.samples)); // provisional
                        }
                        v.frames.push(f);
                    }
                    Msg::Done { truncated } => {
                        v.decoding = false;
                        v.truncated = truncated;
                        // One fixed range for the whole clip: no exposure pumping.
                        v.range = Some(percentile_range(&v.samples));
                        v.samples = Vec::new();
                        v.shown = None; // redraw the current frame with the final range
                        self.status = if v.frames.is_empty() {
                            format!("Could not decode any frames from {}.", self.file_name)
                        } else {
                            format!(
                                "{}: {} frames ({:.1} s) ready{}",
                                self.file_name,
                                v.frames.len(),
                                v.frames.len() as f32 / FPS,
                                if truncated { " – clip was cut at the memory limit" } else { "" }
                            )
                        };
                    }
                }
            }
            if v.playing && !v.scrubbing && !v.frames.is_empty() {
                let dt = ctx.input(|i| i.unstable_dt).min(0.1);
                v.pos += dt * FPS;
                let len = v.frames.len() as f32;
                if v.pos >= len {
                    if v.decoding {
                        v.pos = len - 1.0; // wait for more frames
                    } else if v.looping {
                        v.pos = 0.0;
                        v.resync_audio = true;
                    } else {
                        v.pos = len - 1.0;
                        v.playing = false;
                        v.resync_audio = true;
                    }
                }
                ctx.request_repaint();
            }
        }

        let mut start_export: Option<(ExportKind, PathBuf)> = None;

        egui::SidePanel::left("controls").min_width(250.0).show(ctx, |ui| {
            ui.heading("ASCII Converter");
            ui.add_space(6.0);

            if ui.button("📂 Open image or video…").clicked() {
                let mut exts = vec!["png", "jpg", "jpeg", "bmp", "webp", "tiff"];
                exts.extend(VIDEO_EXTS);
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter("Images & videos", &exts)
                    .pick_file()
                {
                    self.load(path, ctx);
                }
            }
            if !self.file_name.is_empty() {
                ui.label(&self.file_name);
            }
            ui.add(egui::Slider::new(&mut self.decode_w, 160..=640).text("Video decode width"))
                .on_hover_text("Applies the next time you open a video. Smaller = longer clips fit in memory.");

            // ---- video controls ----
            if let Some(v) = &mut self.video {
                ui.separator();
                ui.label("🎬 Video");
                ui.horizontal(|ui| {
                    let label = if v.playing { "⏸ Pause" } else { "▶ Play" };
                    if ui.button(label).clicked() {
                        if !v.playing && !v.decoding && v.pos >= v.frames.len().saturating_sub(1) as f32 {
                            v.pos = 0.0;
                        }
                        v.playing = !v.playing;
                        v.resync_audio = true;
                    }
                    ui.checkbox(&mut v.looping, "Loop");
                });
                if v.frames.len() > 1 {
                    let max = (v.frames.len() - 1) as f32;
                    let r = ui.add(egui::Slider::new(&mut v.pos, 0.0..=max).show_value(false).text("Position"));
                    // Playback pauses while you drag, so the slider isn't fighting it.
                    if r.drag_started() {
                        v.scrubbing = true;
                        v.resync_audio = true;
                    }
                    if r.drag_stopped() {
                        v.scrubbing = false;
                        v.resync_audio = true;
                    }
                    if r.changed() && !r.dragged() {
                        v.resync_audio = true;
                    }
                }
                let mb = v
                    .frames
                    .first()
                    .map(|f| f.as_raw().len() * v.frames.len() / (1024 * 1024))
                    .unwrap_or(0);
                ui.label(format!(
                    "{} frames (~{} MB){}",
                    v.frames.len(),
                    mb,
                    if v.decoding { " – decoding…" } else { "" }
                ));
                if v.truncated {
                    ui.colored_label(
                        Color32::YELLOW,
                        "Clip was cut at the memory limit. Lower the decode width to fit more.",
                    );
                }

                // ---- audio ----
                let mut audio_changed = false;
                audio_changed |= ui.checkbox(&mut self.audio.enabled, "🔊 Play audio").changed();
                if self.audio.enabled {
                    audio_changed |= ui
                        .add(egui::Slider::new(&mut self.audio.volume, 0..=100).text("Volume"))
                        .changed();
                }
                if !self.audio.available {
                    ui.colored_label(Color32::YELLOW, "ffplay not found – install FFmpeg (with ffplay) for sound.");
                }
                if audio_changed {
                    v.resync_audio = true;
                }

                // ---- export ----
                ui.separator();
                ui.label("📤 Export full video");
                if let Some(job) = &self.job {
                    let done = job.progress.load(Ordering::Relaxed);
                    ui.add(egui::ProgressBar::new(done as f32 / job.total.max(1) as f32).show_percentage());
                    ui.label(&job.label);
                    if ui.button("✖ Cancel").clicked() {
                        job.cancel.store(true, Ordering::Relaxed);
                    }
                } else {
                    let can = !v.decoding && !v.frames.is_empty();
                    let stem = Path::new(&self.file_name)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "ascii".into());
                    ui.add(egui::Slider::new(&mut self.export_cell, 4..=16).text("Cell width (px)"))
                        .on_hover_text("Size of one character in the MP4 / GIF. Bigger = sharper but larger files.");
                    ui.checkbox(&mut self.export_audio, "Include audio (MP4 / HTML)");
                    ui.add_enabled_ui(can, |ui| {
                        if ui.button("🎞 Save as MP4…").clicked() {
                            if let Some(p) = save_dialog(&format!("{stem}_ascii.mp4"), "MP4 video", "mp4") {
                                start_export = Some((ExportKind::Mp4, p));
                            }
                        }
                        if ui.button("🖼 Save as GIF…").clicked() {
                            if let Some(p) = save_dialog(&format!("{stem}_ascii.gif"), "GIF", "gif") {
                                start_export = Some((ExportKind::Gif, p));
                            }
                        }
                        if ui.button("🌐 Save as HTML player…").clicked() {
                            if let Some(p) = save_dialog(&format!("{stem}_ascii.html"), "HTML", "html") {
                                start_export = Some((ExportKind::Html, p));
                            }
                        }
                    });
                    if !can {
                        ui.label("Available once decoding has finished.");
                    }
                }
            }

            ui.separator();
            let mut changed = false;
            changed |= ui.add(egui::Slider::new(&mut self.p.width, 20..=800).text("Width (chars)")).changed();
            changed |= ui.add(egui::Slider::new(&mut self.p.contrast, 0.2..=3.0).text("Contrast")).changed();
            changed |= ui.add(egui::Slider::new(&mut self.p.brightness, -0.5..=0.5).text("Brightness")).changed();
            changed |= ui.add(egui::Slider::new(&mut self.p.char_aspect, 1.0..=3.0).text("Char aspect")).changed();
            changed |= ui.add(egui::Slider::new(&mut self.p.sharpen, 0.0..=3.0).text("Sharpen")).changed();
            changed |= ui.checkbox(&mut self.p.auto_contrast, "Auto-contrast").changed();
            changed |= ui.checkbox(&mut self.p.invert, "Invert").changed();

            ui.add_space(4.0);
            egui::ComboBox::from_label("Character set")
                .selected_text(CHARSETS[self.p.charset].0)
                .show_ui(ui, |ui| {
                    for (i, (name, _)) in CHARSETS.iter().enumerate() {
                        changed |= ui.selectable_value(&mut self.p.charset, i, *name).changed();
                    }
                });

            ui.separator();
            if ui.checkbox(&mut self.p.use_color, "🎨 Colour").changed() {
                self.galley_dirty = true;
            }
            ui.add_enabled_ui(self.p.use_color, |ui| {
                changed |= ui
                    .add(egui::Slider::new(&mut self.p.color_boost, 1.0..=3.0).text("Colour boost"))
                    .changed();
                changed |= ui
                    .add(egui::Slider::new(&mut self.p.color_bits, 3..=8).text("Colour depth (bits)"))
                    .on_hover_text("Fewer bits = smaller files and faster preview, but visible banding.")
                    .changed();
            });
            if changed {
                self.dirty = true;
            }

            ui.separator();
            if ui.add(egui::Slider::new(&mut self.font_size, 2.0..=30.0).text("Preview zoom")).changed() {
                self.galley_dirty = true;
            }

            ui.separator();
            ui.add_enabled_ui(self.frame.is_some(), |ui| {
                if ui.button("📋 Copy text (current frame)").clicked() {
                    ctx.copy_text(self.ascii_text());
                    self.status = "Copied to clipboard.".into();
                }
                if ui.button("💾 Save frame as .txt…").clicked() {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("Text", &["txt"])
                        .set_file_name("ascii.txt")
                        .save_file()
                    {
                        self.status = match std::fs::write(&path, self.ascii_text()) {
                            Ok(_) => format!("Saved to {}", path.display()),
                            Err(e) => format!("Save failed: {e}"),
                        };
                    }
                }
                if ui.button("🌈 Save frame as .html (colour)…").clicked() {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("HTML", &["html"])
                        .set_file_name("ascii.html")
                        .save_file()
                    {
                        self.status = match std::fs::write(&path, self.to_html()) {
                            Ok(_) => format!("Saved to {}", path.display()),
                            Err(e) => format!("Save failed: {e}"),
                        };
                    }
                }
            });

            ui.separator();
            ui.label(&self.status);
        });

        if let Some((kind, path)) = start_export {
            self.start_export(kind, path, ctx);
        }

        // ---- export progress ----
        let polled = self.job.as_ref().map(|j| j.rx.try_recv());
        match polled {
            Some(Ok(res)) => {
                self.status = match res {
                    Ok(m) => m,
                    Err(e) => e,
                };
                self.job = None;
            }
            Some(Err(TryRecvError::Empty)) => ctx.request_repaint_after(Duration::from_millis(100)),
            Some(Err(TryRecvError::Disconnected)) => {
                self.status = "Export stopped unexpectedly.".into();
                self.job = None;
            }
            None => {}
        }

        // ---- audio follows play / pause / seek; show the frame at the playhead ----
        if let Some(v) = &mut self.video {
            if v.resync_audio {
                v.resync_audio = false;
                if v.playing && !v.scrubbing && !v.frames.is_empty() {
                    if !self.audio.start(&v.path, v.pos / FPS) {
                        self.status = "ffplay not found – install FFmpeg (with ffplay) for sound.".into();
                    }
                } else {
                    self.audio.stop();
                }
            }
            if !v.frames.is_empty() {
                let idx = (v.pos.max(0.0) as usize).min(v.frames.len() - 1);
                if v.shown != Some(idx) {
                    v.shown = Some(idx);
                    self.source = Some(v.frames[idx].clone()); // shared, not copied
                    self.dirty = true;
                }
            }
        }

        if self.dirty {
            self.convert();
            self.dirty = false;
        }
        if self.galley_dirty {
            let default_color = ctx.style().visuals.text_color();
            self.rebuild_galley(ctx, default_color);
            self.galley_dirty = false;
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            let Some(galley) = self.galley.clone() else {
                ui.centered_and_justified(|ui| {
                    ui.label("Your ASCII art will appear here.");
                });
                return;
            };
            egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
                let (rect, _) = ui.allocate_exact_size(galley.size(), egui::Sense::hover());
                ui.painter().galley(rect.min, galley, Color32::WHITE);
            });
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.audio.stop();
        self.video = None; // stops the decoder
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 750.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "Image → ASCII",
        options,
        Box::new(|_cc| Ok(Box::new(App::default()))),
    )
}
