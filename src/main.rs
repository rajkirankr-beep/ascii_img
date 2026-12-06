use eframe::egui::{self, text::LayoutJob, Color32, FontId, TextFormat};
use image::{imageops::FilterType, DynamicImage};
use std::{path::PathBuf, sync::Arc};

const CHARSETS: [(&str, &str); 4] = [
    ("Classic", " .:-=+*#%@"),
    ("Detailed", " .'`^\",:;Il!i><~+_-?][}{1)(|/tfjrxnuvczXYUJCLQ0OZmwqpdbkhao*#MW&8%B@$"),
    ("Blocks", " ░▒▓█"),
    ("Simple", " .oO@"),
];

struct App {
    source: Option<DynamicImage>,
    file_name: String,
    width: u32,
    contrast: f32,
    brightness: f32,
    invert: bool,
    use_color: bool,
    color_boost: f32,
    sharpen: f32,
    auto_contrast: bool,
    charset: usize,
    char_aspect: f32,
    font_size: f32,
    // converted output
    cells: Vec<(char, [u8; 3])>,
    cols: usize,
    ascii: String,
    // cached rendering
    galley: Option<Arc<egui::Galley>>,
    dirty: bool,
    galley_dirty: bool,
    status: String,
}

impl Default for App {
    fn default() -> Self {
        Self {
            source: None,
            file_name: String::new(),
            width: 160,
            contrast: 1.0,
            brightness: 0.0,
            invert: false,
            use_color: true,
            color_boost: 1.0,
            sharpen: 1.0,
            auto_contrast: true,
            charset: 1,
            char_aspect: 2.0,
            font_size: 6.0,
            cells: Vec::new(),
            cols: 0,
            ascii: String::new(),
            galley: None,
            dirty: false,
            galley_dirty: false,
            status: "Open an image or drop one onto the window.".into(),
        }
    }
}

fn quantize(c: [u8; 3]) -> [u8; 3] {
    [c[0] & 0xF8, c[1] & 0xF8, c[2] & 0xF8]
}

impl App {
    fn load(&mut self, path: PathBuf) {
        match image::open(&path) {
            Ok(img) => {
                self.file_name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.status = format!("Loaded {} ({}x{})", self.file_name, img.width(), img.height());
                self.source = Some(img);
                self.dirty = true;
            }
            Err(e) => self.status = format!("Could not open image: {e}"),
        }
    }

    fn convert(&mut self) {
        let Some(img) = &self.source else { return };
        let chars: Vec<char> = CHARSETS[self.charset].1.chars().collect();
        let n = chars.len();

        let w = self.width.max(1);
        let ratio = img.height() as f32 / img.width() as f32;
        let h = ((w as f32 * ratio) / self.char_aspect).round().max(1.0) as u32;

        // High-quality downscale, then sharpen edges
        let mut small = img.resize_exact(w, h, FilterType::Lanczos3);
        if self.sharpen > 0.0 {
            small = small.unsharpen(self.sharpen, 0);
        }
        let rgb = small.to_rgb8();

        let lumas: Vec<f32> = rgb
            .pixels()
            .map(|p| (0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32) / 255.0)
            .collect();

        // Auto-contrast: stretch 1st..99th percentile to full range
        let (lo, hi) = if self.auto_contrast && lumas.len() > 10 {
            let mut sorted = lumas.clone();
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let lo = sorted[sorted.len() / 100];
            let hi = sorted[sorted.len() * 99 / 100];
            if hi - lo > 0.05 { (lo, hi) } else { (0.0, 1.0) }
        } else {
            (0.0, 1.0)
        };

        self.cells.clear();
        self.ascii.clear();
        self.cols = w as usize;
        let boost_amt = self.color_boost;

        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) as usize;
                let [r, g, b] = rgb.get_pixel(x, y).0;
                let luma = ((lumas[i] - lo) / (hi - lo)).clamp(0.0, 1.0);
                let mut v = ((luma - 0.5) * self.contrast + 0.5 + self.brightness).clamp(0.0, 1.0);
                if self.invert {
                    v = 1.0 - v;
                }
                let ch = chars[(v * (n - 1) as f32).round() as usize];

                let boost = |c: u8| -> u8 {
                    ((c as f32 / 255.0).powf(1.0 / boost_amt).clamp(0.0, 1.0) * 255.0) as u8
                };
                self.cells.push((ch, quantize([boost(r), boost(g), boost(b)])));
                self.ascii.push(ch);
            }
            self.ascii.push('\n');
        }
        self.galley_dirty = true;
    }

    fn rebuild_galley(&mut self, ctx: &egui::Context, default_color: Color32) {
        if self.cells.is_empty() || self.cols == 0 {
            self.galley = None;
            return;
        }
        let font_id = FontId::monospace(self.font_size);
        let fmt = |color: Color32| TextFormat {
            font_id: font_id.clone(),
            color,
            ..Default::default()
        };

        let mut job = LayoutJob::default();
        job.wrap.max_width = f32::INFINITY;

        for row in self.cells.chunks(self.cols) {
            let mut run = String::new();
            let mut run_color = row[0].1;
            for &(ch, col) in row {
                if self.use_color && col != run_color {
                    job.append(&run, 0.0, fmt(Color32::from_rgb(run_color[0], run_color[1], run_color[2])));
                    run.clear();
                    run_color = col;
                }
                run.push(ch);
            }
            let c = if self.use_color {
                Color32::from_rgb(run_color[0], run_color[1], run_color[2])
            } else {
                default_color
            };
            job.append(&run, 0.0, fmt(c));
            job.append("\n", 0.0, fmt(default_color));
        }
        self.galley = Some(ctx.fonts(|f| f.layout_job(job)));
    }

    fn to_html(&self) -> String {
        let esc = |c: char| match c {
            '<' => "&lt;".to_string(),
            '>' => "&gt;".to_string(),
            '&' => "&amp;".to_string(),
            c => c.to_string(),
        };
        let mut s = String::from(
            "<!DOCTYPE html><meta charset=\"utf-8\"><body style=\"background:#000;margin:0\">\
             <pre style=\"font:8px/8px monospace;letter-spacing:0;padding:10px;color:#ddd\">",
        );
        for row in self.cells.chunks(self.cols.max(1)) {
            for &(ch, c) in row {
                if self.use_color {
                    s.push_str(&format!("<span style=\"color:#{:02x}{:02x}{:02x}\">{}</span>", c[0], c[1], c[2], esc(ch)));
                } else {
                    s.push_str(&esc(ch));
                }
            }
            s.push('\n');
        }
        s.push_str("</pre>");
        s
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let dropped = ctx.input(|i| i.raw.dropped_files.first().and_then(|f| f.path.clone()));
        if let Some(path) = dropped {
            self.load(path);
        }

        egui::SidePanel::left("controls").min_width(240.0).show(ctx, |ui| {
            ui.heading("ASCII Converter");
            ui.add_space(6.0);

            if ui.button("📂 Open image…").clicked() {
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter("Images", &["png", "jpg", "jpeg", "bmp", "gif", "webp", "tiff"])
                    .pick_file()
                {
                    self.load(path);
                }
            }
            if !self.file_name.is_empty() {
                ui.label(&self.file_name);
            }

            ui.separator();
            let mut changed = false;
            changed |= ui.add(egui::Slider::new(&mut self.width, 20..=800).text("Width (chars)")).changed();
            changed |= ui.add(egui::Slider::new(&mut self.contrast, 0.2..=3.0).text("Contrast")).changed();
            changed |= ui.add(egui::Slider::new(&mut self.brightness, -0.5..=0.5).text("Brightness")).changed();
            changed |= ui.add(egui::Slider::new(&mut self.char_aspect, 1.0..=3.0).text("Char aspect")).changed();
            changed |= ui.add(egui::Slider::new(&mut self.sharpen, 0.0..=3.0).text("Sharpen")).changed();
            changed |= ui.checkbox(&mut self.auto_contrast, "Auto-contrast").changed();
            changed |= ui.checkbox(&mut self.invert, "Invert").changed();

            ui.add_space(4.0);
            egui::ComboBox::from_label("Character set")
                .selected_text(CHARSETS[self.charset].0)
                .show_ui(ui, |ui| {
                    for (i, (name, _)) in CHARSETS.iter().enumerate() {
                        changed |= ui.selectable_value(&mut self.charset, i, *name).changed();
                    }
                });

            ui.separator();
            if ui.checkbox(&mut self.use_color, "🎨 Colour").changed() {
                self.galley_dirty = true;
            }
            ui.add_enabled_ui(self.use_color, |ui| {
                changed |= ui
                    .add(egui::Slider::new(&mut self.color_boost, 1.0..=3.0).text("Colour boost"))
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
            ui.add_enabled_ui(!self.ascii.is_empty(), |ui| {
                if ui.button("📋 Copy text").clicked() {
                    ctx.copy_text(self.ascii.clone());
                    self.status = "Copied to clipboard.".into();
                }
                if ui.button("💾 Save as .txt…").clicked() {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("Text", &["txt"])
                        .set_file_name("ascii.txt")
                        .save_file()
                    {
                        self.status = match std::fs::write(&path, &self.ascii) {
                            Ok(_) => format!("Saved to {}", path.display()),
                            Err(e) => format!("Save failed: {e}"),
                        };
                    }
                }
                if ui.button("🌈 Save as .html (colour)…").clicked() {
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
