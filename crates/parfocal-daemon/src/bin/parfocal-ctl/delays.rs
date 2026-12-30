//! `parfocal-ctl measure-delays`: how many frames a sensor needs to apply a setting. They count
//! from the frame that the sensor sends when the setting arrives.

use crate::{
    capture::{find, means, open, wait},
    dng, Args, Result,
};
use parfocal_daemon::now_ns;
use parfocal_pipeline::{
    camss::CamssBackend, FrameControls, HardwareIspBackend, PipelineBackend, StreamConfig, StreamUse,
};
use parfocal_v4l2::DmaBuf;
use std::io::Write;

/// Frames per level. Longer than any plausible delay.
const HOLD: usize = 12;
const STEPS: usize = 8;

/// Returns false when the picture was too dark or unsteady for a result.
pub fn run(out: &mut impl Write, args: &Args) -> Result<bool> {
    let found = find(args)?;
    let (mut backend, config, buffers) = open(&found, StreamUse::Preview { min_size: (1280, 720) }, 6)?;
    let state = backend.sensor_state()?;
    // As bright as the frame rate allows, to work in a dim room too.
    let (long, high) = (state.exposure_lines.max, state.analogue_gain.max);
    let base = FrameControls { exposure_lines: Some(long), analogue_gain: Some(high), ..Default::default() };
    for index in 0..buffers.len() {
        backend.queue_request(index as u32, &base)?;
    }
    backend.start()?;
    let mut complete = true;
    let mut stream = Stream { backend: &mut backend, config: &config, buffers: &buffers, last: None, written: 0 };
    let gain = FrameControls { analogue_gain: Some(state.analogue_gain.min), ..Default::default() };
    for (name, low, high) in [
        ("exposure_delay", FrameControls { exposure_lines: Some(long / 8), ..Default::default() }, base),
        ("gain_delay", gain, base),
    ] {
        match measure(&mut stream, low, high)? {
            Some(delays) if delays.iter().all(|d| *d == delays[0]) => {
                writeln!(out, "{name} = {} ({} of {} steps agree)", delays[0], delays.len(), STEPS)?;
            }
            Some(delays) => {
                writeln!(out, "{name}: steps disagree, {delays:?}")?;
                complete = false;
            }
            None => {
                writeln!(out, "{name}: the scene is too dark or its light changes")?;
                complete = false;
            }
        }
    }
    backend.teardown()?;
    Ok(complete)
}

struct Stream<'a> {
    backend: &'a mut CamssBackend,
    config: &'a StreamConfig,
    buffers: &'a [DmaBuf],
    /// Sequence number of the last frame.
    last: Option<u32>,
    /// When the last controls had arrived.
    written: i64,
}

impl Stream<'_> {
    /// Brightness of the next frame, and when it started. The controls are written as soon as it
    /// is complete.
    fn next(&mut self, controls: &FrameControls) -> Result<(f64, i64)> {
        let frame = wait(self.backend)?;
        self.backend.set_controls(controls)?;
        let written = now_ns();
        if *controls != FrameControls::default() {
            self.written = written;
        }
        let start = self.backend.captured().ok_or("no time of the frame")?.1;
        let short = frame.bytes_used < self.config.format.stride * self.config.format.height;
        if frame.corrupt || short || self.last.is_some_and(|last| frame.sequence != last + 1) {
            return Err("a frame was lost or damaged, try again".into());
        }
        self.last = Some(frame.sequence);
        let format = &self.config.format;
        let sum: f64 = {
            // SAFETY: the frame is complete, and the mapping ends before the buffer is queued again.
            let data = unsafe { self.buffers[frame.index as usize].map() }?;
            let bayer = self.config.bayer.ok_or("not a raw stream")?;
            let (width, height, stride) = (format.width, format.height, format.stride);
            means(&dng::Raw { data: &data, width, height, stride, bayer, black: None, model: "" }).iter().sum()
        };
        self.backend.queue_request(frame.index, &FrameControls::default())?;
        Ok((sum, start))
    }
}

fn measure(stream: &mut Stream, low: FrameControls, high: FrameControls) -> Result<Option<Vec<usize>>> {
    for _ in 0..HOLD {
        stream.next(&high)?;
    }
    let mut delays = vec![];
    for step in 0..STEPS {
        // The write follows this complete frame, so the next one is number 1.
        let (before, _) = stream.next(if step % 2 == 0 { &low } else { &high })?;
        let frames = (0..HOLD).map(|_| stream.next(&FrameControls::default())).collect::<Result<Vec<_>>>()?;
        let started = frames.iter().take_while(|(_, start)| *start <= stream.written).count();
        let levels: Vec<_> = frames.into_iter().map(|(level, _)| level).collect();
        let after = levels[HOLD - 1];
        let noise = levels[HOLD - 4..].iter().map(|l| (l - after).abs()).fold(0.0, f64::max);
        if (before - after).abs() < 0.2 + 4.0 * noise {
            return Ok(None);
        }
        let changed = levels.iter().position(|l| (l - before).abs() > (after - before).abs() / 2.0);
        delays.push(changed.ok_or("no change found")? + 1 - started);
    }
    Ok(Some(delays))
}
