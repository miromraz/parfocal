//! Runs on a phone with free cameras: `hardware --ignored --nocapture`. Takes the
//! directory with the profiles from PARFOCAL_DATA. With PARFOCAL_OUT it saves the last
//! picture of each camera there as raw NV12. With PARFOCAL_GPU the hardware image processor
//! stays unused, with PARFOCAL_OWN_CONTROL the control services, and PARFOCAL_TRACE prints the brightness of every picture. PARFOCAL_SIZE is
//! `WIDTHxHEIGHT` or `photo` for the largest, and PARFOCAL_FPS a rate above 30.

use parfocal_3a::Tuning;
use parfocal_daemon::{
    largest, now_ns, output_modes, CameraStream, Controls, Flash, Mode, Order, SharedDevice, SoftIspCamera, StockTuning,
};
use parfocal_discovery::{MediaGraph, Profiles, Roots};
use parfocal_pipeline::{camss, choice::Wish};
use parfocal_v4l2::MediaDevice;
use std::{
    fs,
    io::{BufRead, BufReader},
    path::Path,
    sync::Arc,
    thread::sleep,
    time::{Duration, Instant},
};

/// Label, stream and raw sizes.
type Found = (String, SoftIspCamera, Vec<(u32, u32)>);

fn cameras() -> Vec<Found> {
    let data = std::env::var("PARFOCAL_DATA").expect("PARFOCAL_DATA is not set");
    let profiles = Profiles::load(Path::new(&data)).unwrap();
    let roots = Roots::default();
    let board = roots.board_compatible().unwrap();
    let mut found = vec![];
    for path in roots.nodes("media").unwrap() {
        let graph = Arc::new(MediaGraph::read(&roots, &path, &MediaDevice::open(&path).unwrap()).unwrap());
        if graph.bridge.info.driver != "qcom-camss" {
            continue;
        }
        let device = SharedDevice::new(path);
        for camera in graph.cameras() {
            let resolved = profiles.resolve(&board, &graph, &camera);
            let services = resolved.services;
            let stock = resolved.tuning.as_ref().map(|t| StockTuning::beside(&t.path));
            let tuning = resolved.tuning.map(|t| Tuning::parse(&fs::read_to_string(t.path).unwrap()).unwrap());
            let sizes = camss::sizes(&graph, &camera).unwrap();
            let name = resolved.label.unwrap_or_else(|| camera.id.clone());
            let area = largest(&sizes).unwrap();
            let mut camera = SoftIspCamera::new(device.clone(), graph.clone(), camera, tuning, area);
            camera.processor = std::env::var_os("PARFOCAL_GPU").is_none();
            camera.stock = stock.filter(|_| std::env::var_os("PARFOCAL_NO_STOCK").is_none()).unwrap_or_default();
            if std::env::var_os("PARFOCAL_OWN_CONTROL").is_none() {
                camera.services = services;
            }
            found.push((name, camera, sizes));
        }
    }
    found
}

/// A client holds some buffers while capture starts over. They stay valid, the others go
/// on being filled, and the picture keeps its brightness.
#[test]
#[ignore = "needs a phone with Qualcomm CAMSS and Vulkan"]
fn capture_restarts_under_a_client() {
    let (name, mut camera, sizes) = cameras().pop().unwrap();
    let mode = output_modes(&sizes)[3];
    camera.start(mode).unwrap();
    let mut held = vec![];
    for round in 0..4 {
        let begin = Instant::now();
        let mut seen = 0;
        while seen < 20 {
            assert!(begin.elapsed() < Duration::from_secs(10), "{name}, round {round}: only {seen} frames");
            for f in camera.process().unwrap() {
                seen += 1;
                assert!(!held.contains(&f.buffer), "a held buffer was filled again");
                if seen == 20 && held.len() < 3 {
                    held.push(f.buffer);
                } else {
                    camera.release(f.buffer).unwrap();
                }
            }
            sleep(Duration::from_millis(1));
        }
        println!("{name}, round {round}: {:?}", camera.status().unwrap());
        let begin = Instant::now();
        camera.restart().unwrap();
        println!("restart took {} ms", begin.elapsed().as_millis());
    }
    for buffer in held {
        camera.release(buffer).unwrap();
        assert!(camera.release(buffer).is_err(), "accepted twice");
    }
}

/// Each camera delivers finished pictures at a steady rate, twice in a row.
#[test]
#[ignore = "needs a phone with Qualcomm CAMSS and Vulkan"]
fn finished_pictures() {
    let wanted = std::env::var("PARFOCAL_SIZE").unwrap_or("1280x720".into());
    let frames: u32 = std::env::var("PARFOCAL_FRAMES").map_or(75, |n| n.parse().unwrap());
    let only = std::env::var("PARFOCAL_CAMERA").ok();
    let trace = std::env::var_os("PARFOCAL_TRACE").is_some();
    let fps = std::env::var("PARFOCAL_FPS").map_or(30, |n| n.parse().unwrap());
    for (name, mut camera, sizes) in cameras() {
        if only.as_ref().is_some_and(|only| *only != name) {
            continue;
        }
        let mut modes = output_modes(&sizes);
        modes.extend(camera.stock.output_modes(&sizes, &camera.services, false));
        let size = |m: &&Mode| (m.format.width, m.format.height);
        let mode = match wanted.as_str() {
            "photo" => modes.iter().step_by(3).max_by_key(size),
            _ => modes.iter().find(|m| {
                wanted == format!("{}x{}", m.format.width, m.format.height) && (fps <= 30 || m.fps == (fps, 1))
            }),
        };
        let mode = *mode.unwrap();
        for round in 0..2 {
            let begin = Instant::now();
            camera.start(mode).unwrap();
            let ready = begin.elapsed();
            let (mut seen, mut first, mut last) = (0, None, None::<parfocal_daemon::Finished>);
            let mut lost = 0;
            while seen < frames {
                assert!(begin.elapsed() < Duration::from_secs(30), "{name}: only {seen} frames");
                for f in camera.process().unwrap() {
                    if let Some(p) = last {
                        lost += f.sequence - p.sequence - 1;
                        assert!(f.timestamp_ns > p.timestamp_ns);
                    }
                    first.get_or_insert((f, begin.elapsed()));
                    last = Some(f);
                    seen += 1;
                    if seen % 25 == 0 {
                        println!("  {:?}", camera.status().unwrap());
                    }
                    if trace {
                        let s = camera.status().unwrap();
                        // SAFETY: the picture is finished and its buffer was not released.
                        let picture = unsafe { camera.buffers()[f.buffer as usize].map() }.unwrap();
                        let luma = picture[..(mode.format.stride * mode.format.height) as usize].iter().step_by(997);
                        let mean = luma.clone().map(|&v| f64::from(v)).sum::<f64>() / luma.len() as f64;
                        println!(
                            "  {} {:.0} us x{:.2} lens {:?} luma {mean:.1}",
                            f.sequence, s.exposure_us, s.gain, s.focus
                        );
                    }
                    if seen < frames {
                        camera.release(f.buffer).unwrap();
                    }
                }
                sleep(Duration::from_millis(1));
            }
            let (Some((first, first_at)), Some(last)) = (first, last) else { panic!("no frames") };
            let ms = (last.timestamp_ns - first.timestamp_ns) as f64 / 1e6 / f64::from(last.sequence - first.sequence);
            println!(
                "{name} round {round}: open {} ms, first picture {} ms, {ms:.2} ms per sensor frame, {lost} skipped",
                ready.as_millis(),
                first_at.as_millis()
            );
            if let (Ok(out), 1) = (std::env::var("PARFOCAL_OUT"), round) {
                // SAFETY: the picture is finished and its buffer was not released.
                let picture = unsafe { camera.buffers()[last.buffer as usize].map() }.unwrap();
                let f = mode.format;
                fs::write(format!("{out}/{name}-{}x{}.nv12", f.width, f.height), &picture[..f.size as usize]).unwrap();
            }
            camera.stop();
            assert!(camera.buffers().is_empty());
        }
    }
}

/// A photo right after the viewfinder keeps the lens and the brightness.
#[test]
#[ignore = "needs a phone with Qualcomm CAMSS and Vulkan"]
fn photo_after_the_viewfinder() {
    for (name, mut camera, sizes) in cameras() {
        let modes = output_modes(&sizes);
        let photo = *modes.iter().step_by(3).max_by_key(|m| (m.format.width, m.format.height)).unwrap();
        let mut take = |mode: Mode, frames: usize| {
            let begin = Instant::now();
            camera.start(mode).unwrap();
            let (mut seen, mut status) = (0, None);
            while seen < frames {
                assert!(begin.elapsed() < Duration::from_secs(10), "{name}: only {seen} frames");
                for f in camera.process().unwrap() {
                    (seen, status) = (seen + 1, camera.status());
                    camera.release(f.buffer).unwrap();
                }
                sleep(Duration::from_millis(1));
            }
            camera.stop();
            status.unwrap()
        };
        let before = take(modes[0], 60);
        let after = take(photo, 1);
        let light = |s: &parfocal_daemon::Status| s.exposure_us * f64::from(s.gain);
        println!("{name}: {before:?}\n  then {after:?}\n  light x{:.2}", light(&after) / light(&before));
        assert_eq!(before.focus, after.focus);
    }
}

/// The picture changes in the frame that is said to have the new settings. Everything that
/// controls the exposure builds on that.
#[test]
#[ignore = "needs a phone with Qualcomm CAMSS and Vulkan"]
fn settings_show_when_they_should() {
    let only = std::env::var("PARFOCAL_CAMERA").ok();
    let mut wrong = 0;
    for (name, mut camera, sizes) in cameras() {
        if only.as_ref().is_some_and(|only| *only != name) {
            continue;
        }
        let wanted = std::env::var("PARFOCAL_SIZE").unwrap_or("1280x720".into());
        let size = |m: &&Mode| wanted == format!("{}x{}", m.format.width, m.format.height);
        camera.start(*output_modes(&sizes).iter().find(size).unwrap()).unwrap();
        // Time and gain change on their own, in short and in long frames.
        let steps = [(20_000, 8.0), (10_000, 8.0), (20_000, 8.0), (20_000, 3.0), (20_000, 8.0), (50_000, 8.0)];
        let steps = steps.into_iter().chain([(50_000, 3.0), (50_000, 8.0), (20_000, 8.0)]);
        let mut seen = vec![];
        for (time, gain) in steps {
            camera.control(Controls { exposure_us: Some(time), gain: Some(gain), ..Default::default() }, false);
            let end = seen.len() + 9;
            let begin = Instant::now();
            while seen.len() < end {
                assert!(begin.elapsed() < Duration::from_secs(10), "{name}: only {} frames", seen.len());
                for f in camera.process().unwrap() {
                    // SAFETY: the picture is finished and its buffer was not released.
                    let picture = unsafe { camera.buffers()[f.buffer as usize].map() }.unwrap();
                    let samples = picture[..picture.len() * 2 / 3].iter().step_by(997);
                    let luma = samples.clone().map(|&v| f64::from(v)).sum::<f64>() / samples.len() as f64;
                    let s = camera.status().unwrap();
                    seen.push((f.sequence, s.exposure_us, s.gain, luma));
                    drop(picture);
                    camera.release(f.buffer).unwrap();
                }
                sleep(Duration::from_millis(1));
            }
        }
        camera.stop();
        for i in 6..seen.len() - 3 {
            let (before, now) = (seen[i - 1], seen[i]);
            // More gain is there at once, because the image processor fills in.
            if (before.1, before.2) == (now.1, now.2) || before.2 < now.2 {
                continue;
            }
            // Between the brightness of three frames before and three frames after.
            let (old, new) = (seen[i - 3].3, seen[i + 3].3);
            let share = |i: usize| (seen[i].3 - old) / (new - old);
            let shares = [i - 1, i, i + 1].map(share);
            let good = shares[0] < 0.2 && shares[1] > 0.8;
            wrong += u32::from(!good);
            println!(
                "{name} frame {}: {:.0} us x{:.2} to {:.0} us x{:.2}, changed by {shares:.2?} from the frame before on{}",
                now.0, before.1, before.2, now.1, now.2, if good { "" } else { " <--" }
            );
        }
    }
    assert_eq!(wrong, 0, "changes in the wrong frame");
}

/// What an app asks for changes the picture, and goes away again.
#[test]
#[ignore = "needs a phone with Qualcomm CAMSS and Vulkan"]
fn controls_change_the_picture() {
    let (name, mut camera, sizes) = cameras().into_iter().find(|c| c.0 == "Main Camera").unwrap();
    camera.start(output_modes(&sizes)[0]).unwrap();
    let mut after = |what: &str, controls: Controls, focus: bool| {
        camera.control(controls, focus);
        let (begin, mut seen, mut luma) = (Instant::now(), 0, 0.0);
        while seen < 45 {
            assert!(begin.elapsed() < Duration::from_secs(10), "{name}: only {seen} frames");
            for f in camera.process().unwrap() {
                // SAFETY: the picture is finished and its buffer was not released.
                let picture = unsafe { camera.buffers()[f.buffer as usize].map() }.unwrap();
                let samples = picture[..picture.len() * 2 / 3].iter().step_by(997);
                luma = samples.clone().map(|&v| f64::from(v)).sum::<f64>() / samples.len() as f64;
                seen += 1;
                drop(picture);
                camera.release(f.buffer).unwrap();
            }
            sleep(Duration::from_millis(1));
        }
        let s = camera.status().unwrap();
        let light = s.exposure_us * f64::from(s.gain);
        println!(
            "{what}: {:.0} us x{:.2}, light {light:.0}, luma {luma:.1}, lens {:?} {:?}",
            s.exposure_us, s.gain, s.focus, s.focus_state
        );
        (light, s)
    };
    let automatic = after("automatic", Controls::default(), false).0;
    let bright = after("+1 stop", Controls { exposure_compensation: 1.0, ..Default::default() }, false).0;
    let dark = after("-1 stop", Controls { exposure_compensation: -1.0, ..Default::default() }, false).0;
    assert!(dark < automatic && automatic < bright, "{dark} {automatic} {bright}");
    after("automatic", Controls::default(), false);
    let locked = Controls { lock_time: true, lock_gain: true, ..Default::default() };
    after("locked", locked, false);
    let spot = Some([0.4, 0.4, 0.2, 0.2]);
    let tapped = after("tap", Controls { window: spot, focus_once: true, ..Default::default() }, true).1;
    assert_ne!(tapped.focus_state, Some(parfocal_3a::FocusState::Scanning));
    after("zoom", Controls { crop: Some([0.25, 0.25, 0.5, 0.5]), ..Default::default() }, false);
    let manual = Controls { exposure_us: Some(10_000), gain: Some(16.0), ..Default::default() };
    let s = after("manual", manual, false).1;
    assert!((s.exposure_us - 10_000.0).abs() < 20.0 && (s.gain / 16.0 - 1.0).abs() < 0.05, "{s:?}");
    after("automatic", Controls::default(), false);
    camera.stop();
}

/// Closing a camera that still starts returns at once, and the next camera gets the
/// hardware, also when both share some.
#[test]
#[ignore = "needs a phone with Qualcomm CAMSS and Vulkan"]
fn closing_during_the_start() {
    let mut all = cameras();
    for first in 0..all.len() {
        for second in [first, (first + 1) % all.len()] {
            let (_, camera, sizes) = &mut all[first];
            camera.start(output_modes(sizes)[3]).unwrap();
            sleep(Duration::from_millis(50));
            let begin = Instant::now();
            camera.stop();
            let closed = begin.elapsed();
            assert!(closed < Duration::from_millis(50), "closing took {closed:?}");

            let (_, camera, sizes) = &mut all[second];
            camera.start(output_modes(sizes)[3]).unwrap();
            while camera.process().unwrap().is_empty() {
                assert!(begin.elapsed() < Duration::from_secs(10), "no picture");
                sleep(Duration::from_millis(1));
            }
            let picture = begin.elapsed().as_millis();
            println!("{} then {}: picture after {picture} ms", all[first].0, all[second].0);
            all[second].1.stop();
        }
    }
}

/// Photos beside a stream, the first one without any preparation. The stream has no gap at the
/// others. With PARFOCAL_FULL, they have all pixels, and it has. PARFOCAL_MODE is hdr, plain or
/// night. PARFOCAL_ZOOM shows the middle so many times larger.
#[test]
#[ignore = "needs a phone with Qualcomm's converters and the manufacturer's tuning"]
fn photos_beside_a_stream() {
    let only = std::env::var("PARFOCAL_CAMERA").ok();
    'cameras: for (name, mut camera, sizes) in cameras() {
        if only.as_ref().is_some_and(|only| *only != name) {
            continue;
        }
        let modes = output_modes(&sizes);
        let wanted = std::env::var("PARFOCAL_SIZE").unwrap_or("1440x1080".into());
        let size = |m: &&Mode| wanted == format!("{}x{}", m.format.width, m.format.height);
        camera.start(*modes.iter().find(size).unwrap_or(&modes[0])).unwrap();
        if let Ok(zoom) = std::env::var("PARFOCAL_ZOOM") {
            let part = 1.0 / zoom.parse::<f64>().unwrap();
            let start = (1.0 - part) / 2.0;
            camera.control(Controls { crop: Some([start, start, part, part]), ..Default::default() }, false);
        }
        let mut last = None;
        let order = if std::env::var_os("PARFOCAL_FULL").is_some() { Order::Full } else { Order::Normal };
        match std::env::var("PARFOCAL_MODE").as_deref() {
            Ok("hdr") => camera.prepare_photos(Wish::HighDynamicRange, 0).unwrap(),
            Ok("plain") => camera.prepare_photos(Wish::Plain, 0).unwrap(),
            Ok("night") => camera.prepare_photos(Wish::Night, 0).unwrap(),
            // An app that changes its mind while the stream runs.
            Ok("change") => {
                for wish in [Wish::HighDynamicRange, Wish::Night, Wish::Plain, Wish::Night] {
                    camera.prepare_photos(wish, 0).unwrap();
                    let mut seen = 0;
                    while seen < 20 {
                        for f in camera.process().unwrap() {
                            camera.release(f.buffer).unwrap();
                            seen += 1;
                        }
                        sleep(Duration::from_millis(1));
                    }
                }
            }
            _ => {}
        }
        for round in 0..3 {
            let (tx, rx) = std::sync::mpsc::channel();
            let (mut asked, mut seen, mut longest) = (None, 0, 0);
            let begin = Instant::now();
            let photo = loop {
                assert!(begin.elapsed() < Duration::from_secs(12), "{name}: no photo");
                for f in camera.process().unwrap() {
                    if let Some(last) = last.filter(|_| asked.is_some()) {
                        longest = longest.max(f.timestamp_ns - last);
                    }
                    last = Some(f.timestamp_ns);
                    camera.release(f.buffer).unwrap();
                    seen += 1;
                    if seen == 30 {
                        let tx = tx.clone();
                        camera.take_photo(order, Flash::Off, Box::new(move |photo| tx.send(photo).unwrap()));
                        asked = Some((Instant::now(), f.timestamp_ns));
                    }
                }
                match rx.try_recv() {
                    Ok(Err(e)) if e.kind() == std::io::ErrorKind::Unsupported => {
                        println!("{name}: {e}");
                        continue 'cameras;
                    }
                    Ok(photo) => break photo.unwrap(),
                    Err(_) => {}
                }
                sleep(Duration::from_millis(1));
            };
            let (at, shown) = asked.unwrap();
            println!(
                "{name} photo {round}: {:?} of {}, {}x{} (enlarged: {}) after {} ms, {} ms from the last picture, longest gap {} ms, {:.0} us x{:.2}, faces {:.3?}",
                photo.kind,
                photo.frames,
                photo.format.width,
                photo.format.height,
                photo.enlarged,
                at.elapsed().as_millis(),
                (photo.timestamp_ns - shown) / 1_000_000,
                longest / 1_000_000,
                photo.exposure_us,
                photo.gain,
                photo.faces,
            );
            if let (Ok(out), 2) = (std::env::var("PARFOCAL_OUT"), round) {
                let (w, h) = (photo.format.width, photo.format.height);
                let mut file = fs::File::create(format!("{out}/{name}-{w}x{h}.nv12")).unwrap();
                std::io::copy(&mut fs::File::from(photo.picture), &mut file).unwrap();
            }
        }
        camera.stop();
    }
}

/// Two photos with flash, but without light: PARFOCAL_LED is an empty directory for pipes in the place of
/// the LED. Prints what gets written there and when. PARFOCAL_FLASH is `auto` instead of `on`, and with
/// PARFOCAL_FULL they should have all pixels.
#[test]
#[ignore = "needs a phone with Qualcomm's converters, the manufacturer's tuning and a control service"]
fn photos_with_flash() {
    let Ok(led) = std::env::var("PARFOCAL_LED") else { return println!("PARFOCAL_LED is not set") };
    let led = fs::canonicalize(led).unwrap();
    assert!(!led.starts_with("/sys") && fs::read_dir(&led).unwrap().next().is_none(), "not an empty directory");
    for (name, most) in [("max_brightness", 8), ("max_flash_brightness", 1_350_000), ("max_flash_timeout", 1_280_000)] {
        fs::write(led.join(name), format!("{most}\n")).unwrap();
    }
    let (tx, writes) = std::sync::mpsc::channel();
    for name in ["brightness", "flash_brightness", "flash_timeout", "flash_strobe"] {
        assert!(std::process::Command::new("mkfifo").arg(led.join(name)).status().unwrap().success());
        // With both ends open, it never ends.
        let pipe = fs::OpenOptions::new().read(true).write(true).open(led.join(name)).unwrap();
        let tx = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(pipe).lines() {
                tx.send((now_ns(), name, line.unwrap().parse::<u32>().unwrap())).unwrap();
            }
        });
    }
    let only = std::env::var("PARFOCAL_CAMERA").unwrap_or("Main Camera".into());
    let (name, mut camera, sizes) = cameras().into_iter().find(|c| c.0 == only).expect("no such camera");
    camera.flash = Some(led);
    let mode = output_modes(&sizes).into_iter().find(|m| (m.format.width, m.format.height) == (1440, 1080)).unwrap();
    let order = if std::env::var_os("PARFOCAL_FULL").is_some() { Order::Full } else { Order::Normal };
    let flash = if std::env::var("PARFOCAL_FLASH").as_deref() == Ok("auto") { Flash::Auto } else { Flash::On };
    camera.start(mode).unwrap();
    camera.prepare_photos(Wish::Automatic, 0).unwrap();
    for round in 0..2 {
        let (tx, rx) = std::sync::mpsc::channel();
        let (mut asked, mut frames) = (None, vec![]);
        let begin = Instant::now();
        let photo = loop {
            assert!(begin.elapsed() < Duration::from_secs(20), "no photo");
            for f in camera.process().unwrap() {
                camera.release(f.buffer).unwrap();
                frames.push(f.timestamp_ns);
                if frames.len() == 45 {
                    let tx = tx.clone();
                    camera.take_photo(order, flash, Box::new(move |photo| tx.send(photo).unwrap()));
                    asked = Some(now_ns());
                }
            }
            if let Ok(photo) = rx.try_recv() {
                break photo.unwrap();
            }
            sleep(Duration::from_millis(1));
        };
        let asked = asked.unwrap();
        let ms = |at: i64| (at - asked) as f64 / 1e6;
        println!(
            "{name} photo {round}: flash {}, {:?} of {}, {}x{} (enlarged: {}) after {:.0} ms, {:.0} us x{:.2}",
            photo.flash,
            photo.kind,
            photo.frames,
            photo.format.width,
            photo.format.height,
            photo.enlarged,
            ms(now_ns()),
            photo.exposure_us,
            photo.gain,
        );
        let mut last = std::collections::HashMap::new();
        let mut strobe = (0, 0);
        for (at, what, value) in writes.try_iter() {
            // The readout of the newest frame that the stream showed.
            let frame = frames.iter().rposition(|start| *start <= at).unwrap();
            let into = (at - frames[frame]) as f64 / 1e6;
            println!("{:8.1} ms  {what} {value}  {into:.1} ms after the start of frame {}", ms(at), frame as i64 - 44);
            last.insert(what, value);
            match (what, value) {
                ("flash_strobe", 1) => strobe.0 = at,
                ("flash_strobe", 0) => strobe.1 = at,
                _ => {}
            }
        }
        // 3468 lines of 9.481 us.
        let light = (photo.timestamp_ns - (photo.exposure_us * 1e3) as i64, photo.timestamp_ns + 32_880_000);
        println!("{:8.1} ms  the photo's first line begins, {:.1} ms its last one ends", ms(light.0), ms(light.1));
        let hidden = frames.windows(2).map(|w| w[1] - w[0]).max().unwrap() as f64 / 1e6;
        println!("longest gap between two pictures {hidden:.0} ms");
        if photo.flash {
            assert!(strobe.0 < light.0 && light.1 < strobe.1, "the LED was not on for all of it");
        }
        assert!(["brightness", "flash_strobe"].iter().all(|name| last.get(name).is_none_or(|v| *v == 0)), "still on");
    }
    camera.stop();
    sleep(Duration::from_millis(100));
    assert!(writes.try_iter().all(|(_, _, value)| value == 0));
}
