# ASCII Image and Video Converter

A desktop application for converting images and videos into ASCII art. It
provides a live preview, adjustable conversion settings, colour output, and
export options for text and HTML.

## Features

- Open images with a file picker or drag them onto the window
- Convert videos and animated GIFs to ASCII art
- Adjust output width, contrast, brightness, character aspect, and sharpening
- Choose from Classic, Detailed, Blocks, or Simple character sets
- Toggle automatic contrast, inversion, and colour
- Preview and scrub through decoded video frames
- Copy the current frame to the clipboard
- Save the current frame as `.txt` or colour-preserving `.html`

## Supported Formats

The file picker supports:

- Images: PNG, JPEG, BMP, WebP, and TIFF
- Videos: MP4, MKV, AVI, MOV, WebM, M4V, FLV, and GIF

Video decoding requires `ffmpeg` and `ffprobe` to be installed and available on
your `PATH`.

## Requirements

- Rust and Cargo (edition 2021)
- FFmpeg/FFprobe for video and GIF conversion

## Build and Run

From the repository root:

```powershell
cargo run --release
```

To build the executable without running it:

```powershell
cargo build --release
```

The release executable is written to `target\release\ascii-gui.exe` on Windows.

## Usage

1. Click **Open image or video...** or drag a supported file onto the window.
2. Adjust the conversion controls in the left panel.
3. Use the preview panel to inspect the generated ASCII art.
4. For videos, use the play/pause, loop, and position controls to select a frame.
5. Copy the current frame or save it as text or HTML.

The width control sets the number of ASCII characters across the output.
`Char aspect` compensates for the difference between character height and width.

## Video Limits

- Video frames are decoded at 15 FPS.
- Frames are decoded at a maximum width of 480 pixels.
- Decoding stops after 1,800 frames (approximately two minutes at 15 FPS).

## Dependencies

- [eframe](https://crates.io/crates/eframe) for the native GUI
- [image](https://crates.io/crates/image) for image loading and processing
- [rfd](https://crates.io/crates/rfd) for native file dialogs
