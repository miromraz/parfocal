//! Run normally on lavapipe, or with PARFOCAL_TEST_DMA=1 on a DRM device.

use super::*;
use std::os::fd::AsRawFd;

fn device() -> VulkanIsp {
    let isp = if std::env::var_os("PARFOCAL_TEST_DMA").is_some() {
        VulkanIsp::new()
    } else {
        VulkanIsp::open(Gpu::open(false).unwrap())
    }
    .unwrap();
    eprintln!(
        "{} DMA={} sync_fd={} foreign={} timestamp_bits={}",
        isp.device_name(),
        isp.gpu.memory_fd.is_some(),
        isp.gpu.sync_fd.is_some(),
        isp.gpu.foreign == ash::vk::QUEUE_FAMILY_FOREIGN_EXT,
        isp.gpu.timestamp_bits
    );
    isp
}

fn raw_format(w: u32, h: u32, padding: u32, bayer: BayerOrder) -> PixelFormat {
    let stride = w.div_ceil(4) * 5 + padding;
    PixelFormat { width: w, height: h, stride, size: stride * h, fourcc: bayer.packed() }
}

#[path = "../../examples/support/mod.rs"]
mod support;

fn input(isp: &mut VulkanIsp, f: PixelFormat, bayer: BayerOrder, bytes: &[u8], count: usize) {
    if isp.gpu.memory_fd.is_some() {
        let mut buffers = vec![];
        for _ in 0..count {
            let dma = isp.allocate_dmabuf(f.size).unwrap();
            support::write_dma(&dma, bytes).unwrap();
            buffers.push(dma);
        }
        isp.import_raw(&buffers, f, bayer).unwrap();
        let same = [buffers[0].try_clone().unwrap(), buffers[0].try_clone().unwrap()];
        assert!(isp.import_raw(&same, f, bayer).is_err());
        assert!(isp.import_raw(&buffers, f, BayerOrder::ALL[(bayer as usize + 1) % 4]).is_err());
    } else {
        let buffers = (0..count)
            .map(|_| {
                let mut b = Buffer::new(&isp.gpu, f.size as usize, Memory::Host).unwrap();
                b.write(bytes).unwrap();
                b
            })
            .collect();
        isp.raw = Some(Pool { buffers, format: f, code: raw_code(f, Some(bayer)).unwrap() });
        isp.crop = None;
    }
}

/// The same samples in 16-bit words.
fn words(f: PixelFormat, bayer: BayerOrder, packed: &[u8]) -> (PixelFormat, Vec<u8>) {
    let code = [b"RG10", b"BA10", b"GB10", b"BG10"][bayer as usize];
    let stride = f.width * 2 + 4;
    let to = PixelFormat { stride, size: stride * f.height, fourcc: FourCc(u32::from_le_bytes(*code)), ..f };
    let mut bytes = vec![0; to.size as usize];
    for (line, out) in packed.chunks_exact(f.stride as usize).zip(bytes.chunks_exact_mut(stride as usize)) {
        for x in 0..f.width {
            let v = Packing::Packed10.sample(line, x as usize);
            out[x as usize * 2..][..2].copy_from_slice(&v.to_le_bytes());
        }
    }
    (to, bytes)
}

fn output(isp: &mut VulkanIsp, f: PixelFormat, count: u32, import: bool) {
    check_output(f).unwrap();
    if isp.gpu.memory_fd.is_some() {
        let buffers = isp.allocate_output(count, f).unwrap();
        if import {
            isp.import_output(&buffers, f).unwrap();
        }
    } else {
        let buffers = (0..count).map(|_| Buffer::new(&isp.gpu, f.size as usize, Memory::Host).unwrap()).collect();
        isp.output = Some(Pool { buffers, format: f, code: output_code(f.fourcc).unwrap() });
    }
}

fn pixels(isp: &VulkanIsp, i: usize) -> Vec<u8> {
    let pool = isp.output.as_ref().unwrap();
    let buf = &pool.buffers[i];
    let len = pool.format.size as usize;
    if let Some(dma) = &buf.dma {
        // SAFETY: the GPU has finished.
        unsafe { dma.map() }.unwrap()[..len].to_vec()
    } else {
        let mut words = vec![0; len.div_ceil(4)];
        buf.read(&mut words).unwrap();
        words.into_iter().flat_map(u32::to_ne_bytes).take(len).collect()
    }
}

fn finish(isp: &mut VulkanIsp) -> FrameStats {
    let mut p = libc::pollfd { fd: isp.poll_fd().unwrap().as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: p points to one live descriptor for the whole call.
    assert_eq!(unsafe { libc::poll(&mut p, 1, 10000) }, 1);
    assert_eq!(p.revents, libc::POLLIN);
    let start = std::time::Instant::now();
    loop {
        if let Some(stats) = isp.finish().unwrap() {
            return stats;
        }
        assert!(start.elapsed().as_secs() < 2);
        std::thread::yield_now();
    }
}

#[test]
fn two_in_flight() {
    let mut isp = device();
    let order = BayerOrder::GBRG;
    let f = raw_format(64, 48, 3, order);
    input(&mut isp, f, order, &vec![255; f.size as usize], 2);
    let out = output_format(64, 48, NV12).unwrap();
    output(&mut isp, out, 2, false);
    let p = IspParams { white_balance: [2., 1., 1.6], ..Default::default() };
    assert!(isp.finish().unwrap().is_none());
    assert!(isp.submit(0, 0, 9, &p).is_err());
    isp.submit(u32::MAX, 0, 0, &p).unwrap();
    assert!(isp.submit(0, 1, 0, &p).is_err());
    assert!(isp.submit(0, 0, 1, &p).is_err());
    isp.set_crop(Some(Rect { left: 3, top: 5, width: 4, height: 3 })).unwrap();
    isp.submit(0, 1, 1, &p).unwrap();
    isp.set_crop(None).unwrap();
    assert!(isp.submit(1, 0, 0, &p).is_err());
    assert!(isp.set_lens_shading(None).is_err());
    let first = finish(&mut isp);
    assert_eq!(first.sequence, u32::MAX);
    assert_eq!(first.luma_histogram[255], 32 * 24);
    isp.submit(1, 0, 0, &p).unwrap();
    let zoomed = finish(&mut isp);
    assert_eq!(zoomed.sequence, 0);
    assert_eq!(zoomed.luma_histogram[255], 2);
    let stats = finish(&mut isp);
    assert_eq!(stats.sequence, 1);
    assert_eq!(stats.luma_histogram[255], 32 * 24);
    assert_eq!(stats.mean_rgb, [0.; 3]);
    assert!(isp.poll_fd().is_none());
    let image = pixels(&isp, 0);
    assert!(image[..64 * 48].iter().all(|&b| b == 255), "{:?}", &image[..10]);
    assert!(image[64 * 48..].iter().all(|&b| b == 128));
    output(&mut isp, out, 1, true);
    isp.submit(2, 0, 0, &p).unwrap();
    assert_eq!(finish(&mut isp), FrameStats { sequence: 2, ..stats });
    assert_eq!(pixels(&isp, 0), image);
}

#[test]
#[ignore = "full resolution GPU timings, run on the target"]
fn benchmark() {
    let mut isp = device();
    for (w, h) in [(2016, 1512), (4032, 3024)] {
        let order = BayerOrder::RGGB;
        let f = raw_format(w, h, 0, order);
        let mut bytes = vec![0; f.size as usize];
        let mut state = 0x12345678u32;
        for b in &mut bytes {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            *b = (state >> 24) as u8;
        }
        input(&mut isp, f, order, &bytes, 1);
        let still = w == 4032;
        let p = IspParams {
            black_level: [64. / 1023.; 4],
            white_balance: [1.6, 1., 1.7],
            demosaic: if still { Demosaic::Malvar } else { Demosaic::Bilinear },
            ..Default::default()
        };
        let sizes = if still {
            vec![(w, h, ARGB8888)]
        } else {
            vec![(w, h, NV12), (1280, 960, NV12), (1440, 1080, NV12), (w, h, YUYV), (w, h, ARGB8888)]
        };
        for (ow, oh, code) in sizes {
            output(&mut isp, output_format(ow, oh, code).unwrap(), 1, false);
            let mut times = Vec::new();
            for frame in 0..if still { 6 } else { 30 } {
                isp.submit(frame, 0, 0, &p).unwrap();
                assert_eq!(finish(&mut isp).sequence, frame);
                if frame >= if still { 1 } else { 5 } {
                    times.push(isp.last_gpu_ms().unwrap());
                }
            }
            times.sort_by(f64::total_cmp);
            eprintln!(
                "{w}x{h} to {ow}x{oh} {code} {:?} n={} min {:.2} median {:.2} max {:.2} ms",
                p.demosaic,
                times.len(),
                times[0],
                times[times.len() / 2],
                times.last().unwrap()
            );
        }
    }
}

#[test]
fn shaders_match_sources() {
    use std::process::Command;
    if let Err(e) = Command::new("glslangValidator").arg("--version").output() {
        assert_eq!(e.kind(), ErrorKind::NotFound);
        return;
    }
    for shader in ["isp", "stats", "convert"] {
        let path = std::env::temp_dir().join(format!("parfocal-{}-{shader}.spv", std::process::id()));
        let result = Command::new("glslangValidator")
            .current_dir("shaders")
            .args(["-V", "--target-env", "vulkan1.1", "-o"])
            .arg(&path)
            .arg(format!("{shader}.comp"))
            .output()
            .unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stdout));
        let built = std::fs::read(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        let checked = std::fs::read(format!("shaders/{shader}.spv")).unwrap();
        assert!(built == checked, "regenerate {shader}.spv with shaders/regen.sh (glslang 15.2.0)");
    }
}

fn picture(isp: &mut VulkanIsp, f: PixelFormat, bytes: &[u8]) {
    if isp.gpu.memory_fd.is_some() {
        let dma = isp.allocate_dmabuf(f.size).unwrap();
        support::write_dma(&dma, bytes).unwrap();
        isp.import_processed(&[dma], f).unwrap();
    } else {
        let mut b = Buffer::new(&isp.gpu, f.size as usize, Memory::Host).unwrap();
        b.write(bytes).unwrap();
        (isp.raw, isp.crop) = (Some(Pool { buffers: vec![b], format: f, code: PROCESSED }), None);
    }
}

#[test]
fn finished_pictures_are_converted() {
    let mut isp = device();
    let f = output_format(64, 48, NV12).unwrap();
    let mut bytes = vec![];
    (0..48).for_each(|y| bytes.extend((0..64).map(|x| (3 * x + y) as u8)));
    (0..24).for_each(|y| bytes.extend((0..32).flat_map(|x| [100 + x as u8, 100 + 2 * y as u8])));
    picture(&mut isp, f, &bytes);

    output(&mut isp, f, 1, false);
    isp.submit(7, 0, 0, &IspParams::default()).unwrap();
    let stats = finish(&mut isp);
    assert_eq!((stats.sequence, stats.mean_luma()), (7, None));
    assert_eq!(pixels(&isp, 0), bytes);

    // Enlarged twice, every value is where a linear ramp has it. (0, 0) shows (8, 8).
    isp.set_crop(Some(Rect { left: 8, top: 8, width: 32, height: 24 })).unwrap();
    let near = |got: u8, want: f32| assert!((f32::from(got) - want).abs() <= 0.51, "{got} instead of {want}");
    let luma = |x: usize, y: usize| 3.0 * (7.75 + x as f32 / 2.0) + 7.75 + y as f32 / 2.0;
    let blue = |x: f32| 100.0 + ((8.0 + x / 2.0) - 1.0) / 2.0;
    let red = |y: f32| 100.0 + 2.0 * ((8.0 + y / 2.0) - 1.0) / 2.0;
    let run = |isp: &mut VulkanIsp, fourcc| {
        output(isp, output_format(64, 48, fourcc).unwrap(), 1, false);
        isp.submit(8, 0, 0, &IspParams::default()).unwrap();
        finish(isp);
        pixels(isp, 0)
    };
    let (nv12, yuyv, argb) = (run(&mut isp, NV12), run(&mut isp, YUYV), run(&mut isp, ARGB8888));
    for (x, y) in [(0, 0), (6, 2), (30, 16), (62, 46)] {
        near(nv12[y * 64 + x], luma(x, y));
        near(nv12[(48 + y / 2) * 64 + x], blue(x as f32 + 1.0));
        near(nv12[(48 + y / 2) * 64 + x + 1], red(y as f32 + 1.0));
        let pair = &yuyv[y * 128 + 2 * x..][..4];
        near(pair[0], luma(x, y));
        near(pair[1], blue(x as f32 + 1.0));
        near(pair[2], luma(x + 1, y));
        near(pair[3], red(y as f32 + 0.5));
        let (l, b, r) = (luma(x, y), blue(x as f32 + 0.5) - 128.0, red(y as f32 + 0.5) - 128.0);
        let pixel = &argb[(y * 64 + x) * 4..][..4];
        near(pixel[0], (l + 1.772 * b).clamp(0.0, 255.0));
        near(pixel[1], (l - 0.344136 * b - 0.714136 * r).clamp(0.0, 255.0));
        near(pixel[2], (l + 1.402 * r).clamp(0.0, 255.0));
        assert_eq!(pixel[3], 255);
    }
}

mod reference;

#[test]
fn gpu_matches_scalar() {
    let mut isp = device();
    let grid = LensShading {
        columns: 3,
        rows: 2,
        r: vec![1.2, 1.1, 1.3, 1.1, 1., 1.4],
        gr: vec![1., 1.1, 1., 1.2, 1., 1.1],
        gb: vec![1.1, 1., 1.2, 1., 1.1, 1.],
        b: vec![1.4, 1.1, 1.3, 1.2, 1., 1.3],
    };
    let mut seq = 0;
    for (order, wide) in BayerOrder::ALL.into_iter().flat_map(|o| [(o, false), (o, true)]) {
        let f = raw_format(68, 48, 4, order);
        let scene = reference::Scene::new(f, order);
        if wide {
            let (f, bytes) = words(f, order, &scene.packed);
            input(&mut isp, f, order, &bytes, 1);
        } else {
            input(&mut isp, f, order, &scene.packed, 1);
        }
        let full = Rect { left: 0, top: 0, width: 68, height: 48 };
        let crop = Rect { left: 3, top: 5, width: 61, height: 41 };
        for demosaic in [Demosaic::Bilinear, Demosaic::Malvar] {
            let p = IspParams {
                black_level: reference::BLACK.map(|v| v as f32 / 1023.),
                digital_gain: 1.04,
                white_balance: [1.52, 1., 1.37],
                colour_matrix: [[1.12, -0.05, -0.07], [-0.06, 1.14, -0.08], [-0.1, -0.04, 1.14]],
                demosaic,
                ..Default::default()
            };
            for code in [NV12, YUYV, ARGB8888] {
                for (area, w, h, shading, padding) in [
                    (full, 68, 48, None, 3),
                    (crop, 38, 26, Some(&grid), 1),
                    (full, 68, 48, None, 0),
                    (crop, 40, 28, None, 0),
                    (full, 18, 12, None, 1),
                    (full, 12, 8, None, 0),
                    (full, 6, 4, None, 1),
                ] {
                    seq += 1;
                    isp.set_crop(Some(area)).unwrap();
                    isp.set_lens_shading(shading).unwrap();
                    let mut o = output_format(w, h, code).unwrap();
                    let bytes = o.stride;
                    let rows = o.size / o.stride;
                    o.stride += padding;
                    o.size = rows * o.stride;
                    output(&mut isp, o, 1, seq % 2 == 1);
                    isp.submit(seq, 0, 0, &p).unwrap();
                    let stats = finish(&mut isp);
                    let expected = scene.stats(area, seq, 2, false);
                    assert_eq!(stats, expected, "frame {seq}, {order:?}");
                    let got = pixels(&isp, 0);
                    if code == ARGB8888 && w == 68 {
                        let white = (5 * o.stride + 52 * 4) as usize;
                        assert_eq!(&got[white..white + 4], &[255; 4]);
                    }
                    let want = scene.render(area, o, &p, shading);
                    for row in 0..rows {
                        for i in 0..bytes {
                            let j = (row * o.stride + i) as usize;
                            assert!(
                                got[j].abs_diff(want[j]) <= 1,
                                "frame {seq} {order:?} words {wide} {demosaic:?} {o:?} row {row} byte {i}: {} vs {}",
                                got[j],
                                want[j]
                            );
                        }
                    }
                }
            }
        }
    }
    assert_eq!(seq, 336);
}

#[test]
fn raw10_partial_group_reflects_the_right_edge() {
    let mut isp = device();
    let order = BayerOrder::RGGB;
    let f = raw_format(22, 24, 2, order);
    let scene = reference::Scene::new(f, order);
    input(&mut isp, f, order, &scene.packed, 1);
    let area = Rect { left: 0, top: 0, width: f.width, height: f.height };
    let out = output_format(f.width, f.height, ARGB8888).unwrap();
    output(&mut isp, out, 1, false);
    for demosaic in [Demosaic::Bilinear, Demosaic::Malvar] {
        let p = IspParams { demosaic, black_level: reference::BLACK.map(|v| v as f32 / 1023.), ..Default::default() };
        isp.submit(1, 0, 0, &p).unwrap();
        assert_eq!(finish(&mut isp), scene.stats(area, 1, 2, false));
        let want = scene.render(area, out, &p, None);
        for (i, (&a, b)) in pixels(&isp, 0).iter().zip(want).enumerate() {
            assert!(a.abs_diff(b) <= 1, "{demosaic:?} byte {i}: {a} vs {b}");
        }
    }
}

#[test]
fn enlargement_matches_scalar() {
    let mut isp = device();
    let order = BayerOrder::GBRG;
    let f = raw_format(68, 48, 3, order);
    let scene = reference::Scene::new(f, order);
    input(&mut isp, f, order, &scene.packed, 1);
    let p = IspParams { black_level: reference::BLACK.map(|v| v as f32 / 1023.), ..Default::default() };
    for (crop, w, h) in [
        (Rect { left: 0, top: 0, width: 18, height: 13 }, 180, 130),
        (Rect { left: 49, top: 35, width: 19, height: 13 }, 190, 130),
        (Rect { left: 0, top: 29, width: 17, height: 19 }, 272, 304),
        (Rect { left: 31, top: 0, width: 37, height: 11 }, 80, 36),
        (Rect { left: 0, top: 1, width: 68, height: 32 }, 136, 2),
    ] {
        isp.set_crop(Some(crop)).unwrap();
        let out = output_format(w, h, NV12).unwrap();
        output(&mut isp, out, 1, false);
        isp.submit(1, 0, 0, &p).unwrap();
        assert_eq!(finish(&mut isp), scene.stats(crop, 1, 2, false));
        let want = scene.render(crop, out, &p, None);
        for (i, (&a, b)) in pixels(&isp, 0).iter().zip(want).enumerate() {
            assert!(a.abs_diff(b) <= 1, "{crop:?} to {w}x{h}, byte {i}: {a} vs {b}");
        }
        let malvar = IspParams { demosaic: Demosaic::Malvar, ..p };
        assert!(isp.submit(2, 0, 0, &malvar).unwrap_err().to_string().contains("Malvar"));
    }
    output(&mut isp, output_format(64, 48, NV12).unwrap(), 1, false);
    for (width, height) in [(3, 3), (4, 2)] {
        isp.set_crop(Some(Rect { left: 0, top: 0, width, height })).unwrap();
        assert!(isp.submit(3, 0, 0, &p).is_err());
    }
}

#[test]
fn meter_window() {
    let mut isp = device();
    let order = BayerOrder::BGGR;
    let f = raw_format(672, 480, 3, order);
    let scene = reference::Scene::new(f, order);
    input(&mut isp, f, order, &scene.packed, 1);
    output(&mut isp, output_format(64, 48, NV12).unwrap(), 1, false);
    let crop = Rect { left: 9, top: 11, width: 640, height: 432 };
    isp.set_crop(Some(crop)).unwrap();
    let large = Rect { left: 21, top: 17, width: 620, height: 425 };
    let medium = Rect { width: 310, height: 240, ..large };
    let small = Rect { width: 37, height: 35, ..large };
    let corner = Rect { left: 617, top: 411, width: 55, height: 60 };
    let p = IspParams { black_level: reference::BLACK.map(|v| v as f32 / 1023.), ..Default::default() };
    isp.submit(0, 0, 0, &p).unwrap();
    assert_eq!(finish(&mut isp), scene.stats(crop, 0, 8, false));
    let image = pixels(&isp, 0);
    for (meter, area, step, window) in [
        (large, large, 8, true),
        (medium, medium, 4, true),
        (small, small, 2, true),
        (corner, Rect { width: 32, height: 32, ..corner }, 2, true),
        (Rect { left: 618, ..corner }, crop, 8, false),
        (Rect { top: 412, ..corner }, crop, 8, false),
        (Rect { left: -100, ..small }, crop, 8, false),
        (Rect { left: i32::MIN, top: -1, width: u32::MAX, height: u32::MAX }, crop, 8, true),
    ] {
        isp.submit(1, 0, 0, &IspParams { meter: Some(meter), ..p }).unwrap();
        assert_eq!(finish(&mut isp), scene.stats(area, 1, step, window), "{meter:?}");
        assert_eq!(pixels(&isp, 0), image, "{meter:?}");
    }
}

#[test]
#[ignore = "large DMA-BUF allocations, run on the target"]
fn large_modes() {
    let mut isp = device();
    eprintln!("maxStorageBufferRange = {}", isp.gpu.max_range);
    for (w, h, padding) in [(6528, 4896, 0), (9248, 6936, 8)] {
        let order = BayerOrder::RGGB;
        let f = raw_format(w, h, padding, order);
        input(&mut isp, f, order, &vec![255; f.size as usize], 1);
        let mut out = output_format(w, h, ARGB8888).unwrap();
        if out.size > isp.gpu.max_range {
            let error = isp.allocate_output(1, out).unwrap_err();
            assert!(error.to_string().contains(&out.size.to_string()));
            eprintln!("{w}x{h}: {error}");
            out = output_format(w, h, NV12).unwrap();
        }
        let buffers = isp.allocate_output(1, out).unwrap();
        isp.submit(42, 0, 0, &IspParams { demosaic: Demosaic::Malvar, ..Default::default() }).unwrap();
        let stats = finish(&mut isp);
        assert_eq!(stats.luma_histogram[255], w.div_ceil(8) * h.div_ceil(8));
        // SAFETY: the GPU has finished.
        let image = unsafe { buffers[0].map() }.unwrap();
        let end = out.size as usize;
        let last = if out.fourcc == NV12 { 128 } else { 255 };
        assert_eq!(&image[..4], &[255; 4]);
        assert_eq!(&image[end - 4..end], &[last; 4]);
        eprintln!("{w}x{h} pitch {} Malvar {} {:?} ms", f.stride, out.fourcc, isp.last_gpu_ms());
    }
}

#[test]
fn rejects_bad_layouts() {
    let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
    assert!(buffer::check_dma(file.as_fd()).is_err());
    assert!(output_format(100, 31, NV12).is_err());
    assert!(output_format(35, 42, YUYV).is_err());
    assert!(output_format(16385, 12, ARGB8888).is_err());
    let mut f = output_format(640, 480, NV12).unwrap();
    f.size -= 1;
    assert!(check_output(f).is_err());
    f.stride = u32::MAX;
    assert!(check_output(f).is_err());
    assert_eq!(output_format(13, 15, ARGB32).unwrap().size, 780);
}

#[test]
fn raw_layouts_and_monochrome() {
    let mut isp = device();
    for row in [
        [b"RGGB", b"GRBG", b"GBRG", b"BA81", b"GREY"],
        [b"pRAA", b"pgAA", b"pGAA", b"pBAA", b"Y10P"],
        [b"pRCC", b"pgCC", b"pGCC", b"pBCC", b"Y12P"],
        [b"RG10", b"BA10", b"GB10", b"BG10", b"Y10 "],
        [b"RG12", b"BA12", b"GB12", b"BG12", b"Y12 "],
    ] {
        for (phase, code) in row.into_iter().enumerate() {
            let fourcc = FourCc(u32::from_le_bytes(*code));
            let raw = RawFormat::from_fourcc(fourcc).unwrap();
            let stride = raw.packing.line_bytes(20) + 3;
            let f = PixelFormat { width: 20, height: 12, stride, size: 12 * stride, fourcc };
            let bayer = BayerOrder::ALL.get(phase).copied();
            let code = raw_code(f, bayer).unwrap();
            assert!(raw_code(PixelFormat { stride: stride - 4, ..f }, bayer).is_err());
            let mut bytes = vec![0; f.size as usize];
            let white = (1 << raw.packing.bits()) - 1;
            let values = [white / 2 + 1, white / 3, white / 3, white / 5];
            for (y, line) in bytes.chunks_exact_mut(stride as usize).enumerate() {
                for x in 0..20 {
                    let v: u16 = if phase == 4 {
                        if x % 2 == 0 {
                            0
                        } else {
                            white
                        }
                    } else {
                        values[phase ^ (x % 2 + 2 * (y % 2))]
                    };
                    match raw.packing {
                        Packing::Eight => line[x] = v as u8,
                        Packing::Packed10 => {
                            line[x / 4 * 5 + x % 4] = (v >> 2) as u8;
                            line[x / 4 * 5 + 4] |= ((v & 3) << (x % 4 * 2)) as u8;
                        }
                        Packing::Packed12 => {
                            line[x / 2 * 3 + x % 2] = (v >> 4) as u8;
                            line[x / 2 * 3 + 2] |= ((v & 15) << (x % 2 * 4)) as u8;
                        }
                        _ => line[x * 2..x * 2 + 2].copy_from_slice(&v.to_le_bytes()),
                    }
                }
            }
            if isp.gpu.memory_fd.is_some() {
                let dma = isp.allocate_dmabuf(f.size).unwrap();
                support::write_dma(&dma, &bytes).unwrap();
                isp.import_sensor(&[dma], f, bayer).unwrap();
            } else {
                let mut buf = Buffer::new(&isp.gpu, f.size as usize, Memory::Host).unwrap();
                buf.write(&bytes).unwrap();
                isp.raw = Some(Pool { buffers: vec![buf], format: f, code });
            }
            output(&mut isp, output_format(20, 12, ARGB8888).unwrap(), 1, false);
            let mut params = IspParams::default();
            if bayer.is_none() {
                params.white_balance = [2., 1., 0.5];
            }
            isp.submit(7, 0, 0, &params).unwrap();
            let stats = finish(&mut isp);
            let image = pixels(&isp, 0);
            if bayer.is_none() {
                assert!(image.chunks_exact(8).all(|p| p == [0, 0, 0, 255, 255, 255, 255, 255]), "{fourcc}");
                assert_eq!(stats.mean_rgb, [stats.mean_rgb[0]; 3]);
            } else {
                for (i, c) in [0, 1, 3].into_iter().enumerate() {
                    let v = f32::from(values[c]) / f32::from(white);
                    let expected = (v * 1023.).round() / 1023.;
                    assert!((stats.mean_rgb[i] - expected).abs() < 0.00001, "{fourcc} {stats:?}");
                    let gamma = ((1.055 * v.powf(1. / 2.4) - 0.055) * 255.).round() as u8;
                    assert!(image.chunks_exact(4).all(|p| p[2 - i].abs_diff(gamma) <= 1), "{fourcc}");
                }
            }
        }
    }
}

#[test]
fn mixes_two_flats_per_frame() {
    let mut isp = device();
    let f = raw_format(64, 48, 0, BayerOrder::RGGB);
    input(&mut isp, f, BayerOrder::RGGB, &vec![32; f.size as usize], 1);
    output(&mut isp, output_format(64, 48, ARGB8888).unwrap(), 1, false);
    let grid = |gain| LensShading {
        columns: 2,
        rows: 2,
        r: vec![gain; 4],
        gr: vec![gain; 4],
        gb: vec![gain; 4],
        b: vec![gain; 4],
    };
    isp.set_shading_pair(Some(&grid(1.)), Some(&grid(3.)), [0., 0., 1., 1.]).unwrap();
    isp.submit(0, 0, 0, &IspParams { shading_mix: 0.5, ..Default::default() }).unwrap();
    finish(&mut isp);
    let mixed = pixels(&isp, 0);
    isp.set_lens_shading(Some(&grid(2.))).unwrap();
    isp.submit(1, 0, 0, &IspParams::default()).unwrap();
    finish(&mut isp);
    assert_eq!(mixed, pixels(&isp, 0));
    let slope = |a, b| LensShading { r: vec![a, a, b, b], ..grid(1.) };
    isp.set_shading_pair(Some(&slope(1., 3.)), None, [0., 0.125, 1., 0.75]).unwrap();
    isp.submit(2, 0, 0, &IspParams::default()).unwrap();
    finish(&mut isp);
    let cropped = pixels(&isp, 0);
    isp.set_lens_shading(Some(&slope(1.25, 2.75))).unwrap();
    isp.submit(3, 0, 0, &IspParams::default()).unwrap();
    finish(&mut isp);
    assert_eq!(cropped, pixels(&isp, 0));
}

#[test]
fn computed_noise_filter_matches_scalar_at_tile_edges() {
    let mut isp = device();
    let f = raw_format(68, 48, 4, BayerOrder::GRBG);
    let scene = reference::Scene::new(f, BayerOrder::GRBG);
    input(&mut isp, f, BayerOrder::GRBG, &scene.packed, 1);
    let full = Rect { left: 0, top: 0, width: 68, height: 48 };
    let grid = LensShading {
        columns: 2,
        rows: 2,
        r: vec![1.5; 4],
        gr: vec![1.; 4],
        gb: vec![1.; 4],
        b: vec![1.4, 1.1, 1.2, 1.3],
    };
    for (w, h, shading) in [(68, 48, None), (36, 24, None), (36, 24, Some(&grid)), (12, 8, None), (6, 4, None)] {
        isp.set_lens_shading(shading).unwrap();
        let o = output_format(w, h, ARGB8888).unwrap();
        output(&mut isp, o, 1, false);
        for demosaic in [Demosaic::Bilinear, Demosaic::Malvar] {
            let p = IspParams {
                black_level: reference::BLACK.map(|b| b as f32 / 1023.),
                noise: [0.0001, 0.002],
                demosaic,
                ..Default::default()
            };
            isp.submit(1, 0, 0, &p).unwrap();
            assert_eq!(finish(&mut isp), scene.stats(full, 1, 2, false));
            let want = scene.render(full, o, &p, shading);
            for (i, (a, b)) in pixels(&isp, 0).iter().zip(want).enumerate() {
                assert!(a.abs_diff(b) <= 1, "{w} {demosaic:?} byte {i}: {a} versus {b}");
            }
        }
    }
}
