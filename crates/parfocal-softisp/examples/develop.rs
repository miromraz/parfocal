//! Develops a parfocal-ctl capture with the GPU pipeline used by live streams.

mod support;

use parfocal_softisp::{output_format, Demosaic, IspParams, SoftIsp, VulkanIsp, ARGB8888};
use parfocal_v4l2::{FourCc, PixelFormat, RawFormat};
use serde::Deserialize;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::os::fd::AsRawFd;

#[derive(Deserialize)]
struct Capture {
    width: u32,
    height: u32,
    stride: u32,
    bayer: String,
    bit_depth: u32,
    fourcc: String,
    sequence: u32,
    black_level: Option<[u16; 4]>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().collect();
    if !matches!(args.len(), 5 | 6 | 9) {
        return Err("usage: develop INPUT.bin INPUT.toml WIDTHxHEIGHT OUT.ppm [GAIN [R G B]]".into());
    }
    let meta: Capture = toml::from_str(&fs::read_to_string(&args[2])?)?;
    let fourcc = FourCc(u32::from_le_bytes(meta.fourcc.as_bytes().try_into()?));
    let layout = RawFormat::from_fourcc(fourcc).ok_or("unsupported raw format")?;
    let bayer = layout.bayer.map_or_else(|| "mono".to_string(), |b| format!("{b:?}"));
    if meta.bit_depth != layout.packing.bits() || meta.bayer != bayer {
        return Err("fourcc does not match the bit depth or Bayer order".into());
    }
    let size = meta.stride.checked_mul(meta.height).ok_or("frame size overflow")?;
    let raw = PixelFormat { width: meta.width, height: meta.height, stride: meta.stride, size, fourcc };
    let (w, h) = args[3].split_once('x').ok_or("expected WIDTHxHEIGHT")?;
    let output = output_format(w.parse()?, h.parse()?, ARGB8888)?;
    let params = IspParams {
        black_level: meta.black_level.unwrap_or([0; 4]).map(|b| f32::from(b) / ((1u32 << meta.bit_depth) - 1) as f32),
        digital_gain: args.get(5).map(|s| s.parse()).transpose()?.unwrap_or(1.),
        white_balance: if args.len() == 9 { [args[6].parse()?, args[7].parse()?, args[8].parse()?] } else { [1.; 3] },
        demosaic: Demosaic::Malvar,
        ..Default::default()
    };
    if meta.black_level.is_none() {
        eprintln!("No black level in capture metadata. Using zero.");
    }
    let mut isp = VulkanIsp::new()?;
    eprintln!("{}  {}x{} {bayer:?} stride {} to {}", isp.device_name(), raw.width, raw.height, raw.stride, args[3]);
    let input = isp.allocate_dmabuf(size)?;
    let bytes = fs::read(&args[1])?;
    support::write_dma(&input, bytes.get(..size as usize).ok_or("short raw file")?)?;
    drop(bytes);
    isp.import_sensor(&[input], raw, layout.bayer)?;
    let buffers = isp.allocate_output(1, output)?;
    isp.submit(meta.sequence, 0, 0, &params)?;
    let stats = loop {
        let mut poll =
            libc::pollfd { fd: isp.poll_fd().ok_or("no pending frame")?.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid descriptor, borrowed for the duration of poll.
        match unsafe { libc::poll(&mut poll, 1, 10000) } {
            0 => return Err("GPU timeout".into()),
            n if n < 0 => return Err(std::io::Error::last_os_error().into()),
            _ => {}
        }
        if let Some(stats) = isp.finish()? {
            break stats;
        }
    };
    eprintln!(
        "GPU {:?} ms, mean linear RGB {:?}, luma {:.6}, sharpness {:.6}",
        isp.last_gpu_ms(),
        stats.mean_rgb,
        stats.mean_luma().unwrap_or_default(),
        stats.sharpness
    );
    // SAFETY: the GPU has finished.
    let image = unsafe { buffers[0].map() }?;
    let mut file = BufWriter::new(File::create(&args[4])?);
    writeln!(file, "P6\n{} {}\n255", output.width, output.height)?;
    for bgra in image[..output.size as usize].chunks_exact(4) {
        file.write_all(&[bgra[2], bgra[1], bgra[0]])?;
    }
    Ok(file.flush()?)
}
