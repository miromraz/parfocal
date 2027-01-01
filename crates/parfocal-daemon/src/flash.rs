//! Photos with the phone's flash. The control service decides on the exposure and the current. This
//! lights the LED for the frames that it means, and never leaves it on.

use crate::{
    now_ns,
    photos::Photos,
    service::{COMPLETE, LENS, PHOTO},
    session::Session,
    Part, Reply,
};
use parfocal_3a::ControlLoop;
use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io,
    ops::Range,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    sync::{
        mpsc::{self, Sender},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

const STROBE: &str = "flash_strobe";
const CURRENT: &str = "flash_brightness";
const TIMEOUT: &str = "flash_timeout";
const TORCH: &str = "brightness";
/// Without the picture after this time, the photo is one without flash.
const PATIENCE: Duration = Duration::from_secs(10);
/// Frames with the exposure of the photo. The LED needs three or four of them.
const FRAMES: usize = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Flash {
    #[default]
    Off,
    Auto,
    On,
}

pub fn led(name: &str) -> Option<PathBuf> {
    (Path::new(name).file_name()? == name).then(|| Path::new("/sys/class/leds").join(name))
}

/// Does not change the LED.
pub fn usable(led: &Path) -> bool {
    Files::open(led).is_ok()
}

/// For the start of this program: the last one may have been killed while the LED was on.
pub fn clear(led: &Path) {
    for name in [STROBE, TORCH] {
        if fs::read_to_string(led.join(name)).is_ok_and(|value| value.trim() != "0") {
            eprintln!("the flash was still on");
            fs::write(led.join(name), "0\n").unwrap_or_else(|e| eprintln!("flash: {name}: {e}"));
        }
    }
}

/// Stays open: each time the LED goes off the kernel tells udev, whose rules then take away the
/// permission to open these files for a moment.
struct Files([(&'static str, File); 4]);

impl Files {
    fn open(led: &Path) -> io::Result<Self> {
        let open = |name| {
            let file = OpenOptions::new().write(true).open(led.join(name));
            file.map(|file| (name, file)).map_err(|e| io::Error::new(e.kind(), format!("{name} of the LED: {e}")))
        };
        Ok(Self([open(STROBE)?, open(CURRENT)?, open(TIMEOUT)?, open(TORCH)?]))
    }

    fn write(&self, name: &str, value: u32) -> io::Result<()> {
        let (_, file) = self.0.iter().find(|(known, _)| *known == name).ok_or(io::ErrorKind::NotFound)?;
        let _ = file.set_len(0); // Only matters for the ordinary files of the tests.
        file.write_all_at(format!("{value}\n").as_bytes(), 0)
            .map_err(|e| io::Error::new(e.kind(), format!("{name}: {e}")))
    }

    fn off(&self) -> io::Result<()> {
        self.write(STROBE, 0).and(self.write(TORCH, 0))
    }
}

/// What the LED driver calls this current of the control service, in microamperes.
fn microamperes(ma: u32) -> u32 {
    // The steps of the SM5714 in the Galaxy A52. Samsung's kernel has other names for its registers
    // than ours, 1500 mA for our 1350. Another chip needs its own.
    let step = match ma {
        0..700 => 0,
        700..800 => 1,
        800..900 => 2,
        _ => 3 + (ma - 900) / 50,
    };
    600_000 + 50_000 * step
}

/// The LED goes off when this is dropped.
pub(crate) struct Led {
    directory: Option<PathBuf>,
    files: Option<Arc<Files>>,
    /// Another thread switches the LED off if this one hangs in a driver, and ends when this is gone.
    on: Option<Sender<()>>,
}

impl Led {
    pub fn new(directory: Option<PathBuf>) -> Self {
        Self { directory, files: None, on: None }
    }

    fn files(&mut self) -> io::Result<Arc<Files>> {
        if let Some(files) = &self.files {
            return Ok(files.clone());
        }
        let led = self.directory.as_ref().ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "no flash LED"))?;
        Ok(self.files.insert(Arc::new(Files::open(led)?)).clone())
    }

    fn most(&self, name: &str) -> io::Result<u32> {
        let led = self.directory.as_ref().ok_or(io::ErrorKind::Unsupported)?;
        fs::read_to_string(led.join(name))?.trim().parse().map_err(io::Error::other)
    }

    /// From now on, it has to go off.
    fn guard(&mut self, longest: Duration) -> io::Result<Arc<Files>> {
        let (files, (on, off)) = (self.files()?, mpsc::channel());
        let same = files.clone();
        thread::Builder::new().name("parfocal-flash".into()).spawn(move || {
            if off.recv_timeout(longest).is_err() {
                eprintln!("the flash did not switch off");
                let _ = same.off();
            }
        })?;
        self.on = Some(on);
        Ok(files)
    }

    /// As bright as the torch can. The original asks for 300 mA whatever its library says, and its
    /// kernel makes 225 mA of that.
    fn torch(&mut self) -> io::Result<()> {
        let level = self.most("max_brightness")?;
        self.guard(PATIENCE)?.write(TORCH, level)
    }

    /// Returns when the main flash is on for certain, in CLOCK_MONOTONIC. The driver ends it.
    fn strobe(&mut self, ma: u32, time: Duration) -> io::Result<Range<i64>> {
        if ma > 1500 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "flash current exceeds 1500 mA"));
        }
        let time = (time.as_millis() as u32 * 1000).min(self.most("max_flash_timeout")?);
        let current = microamperes(ma).min(self.most("max_flash_brightness")?);
        let files = self.guard(PATIENCE)?;
        files.write(CURRENT, current)?;
        files.write(TIMEOUT, time)?;
        let before = now_ns();
        files.write(STROBE, 1)?;
        Ok(now_ns()..before + i64::from(time) * 1000)
    }

    #[cfg(test)]
    pub fn is_off(&self) -> bool {
        self.on.is_none()
    }

    pub fn off(&mut self) {
        let (Some(files), Some(on)) = (&self.files, &self.on) else { return };
        match files.off() {
            Ok(()) => {
                let _ = on.send(());
                self.on = None;
            }
            // The other thread tries again.
            Err(e) => {
                eprintln!("the flash does not go off: {e}");
                self.files = None;
            }
        }
    }
}

impl Drop for Led {
    fn drop(&mut self) {
        self.off();
    }
}

pub(crate) struct Lighting {
    wanted: Option<Reply>,
    full: bool,
    always: bool,
    pub since: Instant,
    step: Step,
}

enum Step {
    /// The control service has not heard of it.
    Asked,
    /// The service looks at the light of the LED.
    Settling {
        /// Frames from which on the LED is on or off.
        changes: VecDeque<(u32, bool)>,
        focus: Focus,
    },
    /// The next frames get the exposure of the photo. The LED is on until this time, once one has it.
    Main { ma: u32, until: Option<i64> },
}

#[derive(PartialEq)]
enum Focus {
    Before,
    Searching,
    Over,
}

impl Lighting {
    pub fn new(reply: Reply, full: bool, flash: Flash) -> Self {
        Self { wanted: Some(reply), full, always: flash == Flash::On, since: Instant::now(), step: Step::Asked }
    }

    pub fn began(&self) -> bool {
        !matches!(self.step, Step::Asked)
    }

    pub fn shines(&self) -> bool {
        matches!(self.step, Step::Main { .. })
    }

    /// For a photo without flash, and whether it should have all pixels.
    pub fn give_up(self) -> Option<(Reply, bool)> {
        self.wanted.zip(Some(self.full))
    }

    /// Call it with the number of each complete frame after the sensor has its new settings, and
    /// without one from time to time. After `false` or an error, take the photo without flash.
    pub fn advance(
        &mut self,
        led: &mut Led,
        session: Option<&mut Session>,
        control: &mut ControlLoop,
        photos: &mut Photos,
        newest: Option<u32>,
        faces: &[Part],
    ) -> io::Result<bool> {
        if self.since.elapsed() > PATIENCE {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "it takes too long"));
        }
        let Some(newest) = newest else { return Ok(true) };
        let gone = || io::Error::other("no control service");
        match &mut self.step {
            Step::Asked => {
                led.files()?;
                session.ok_or_else(gone)?.flash(self.always, control)?;
                self.step = Step::Settling { changes: VecDeque::new(), focus: Focus::Before };
            }
            Step::Settling { changes, focus } => {
                let session = session.ok_or_else(gone)?;
                for (decision, lamp) in session.lamps() {
                    if lamp.state == PHOTO {
                        led.off();
                        if lamp.ma == 0 {
                            return Ok(false);
                        }
                        let decision = control.by_hand(decision).unwrap_or(decision);
                        control.series(vec![(0, decision); FRAMES]);
                        photos.ask_lit(self.wanted.take().ok_or_else(gone)?, self.full, faces.to_vec(), decision);
                        self.step = Step::Main { ma: lamp.ma, until: None };
                        return Ok(true);
                    }
                    if decision.frame > 0 {
                        changes.push_back((decision.frame, lamp.ma > 0 && lamp.state != COMPLETE));
                    }
                    if lamp.state == LENS && *focus == Focus::Before {
                        session.trigger_focus();
                        *focus = Focus::Searching;
                    }
                }
                if *focus == Focus::Searching && session.focus_rests() {
                    session.focused();
                    *focus = Focus::Over;
                }
                // The next frame is on its way to memory, and the one after it begins now.
                let mut on = led.on.is_some();
                while let Some((_, change)) = changes.front().copied().filter(|(frame, _)| *frame <= newest + 2) {
                    on = change;
                    changes.pop_front();
                }
                match (on, led.on.is_some()) {
                    (true, false) => led.torch()?,
                    (false, true) => led.off(),
                    _ => {}
                }
            }
            Step::Main { ma, until: until @ None } => {
                // Frames that are lit in part have to be of the series, too, because nobody sees that.
                if control.processing(newest + 1).series.is_some() {
                    let frame = Duration::from_nanos(control.frame_ns(newest + 2) as u64);
                    let lit = led.strobe(*ma, 4 * frame + Duration::from_millis(50))?;
                    *until = Some(lit.end);
                    photos.light(lit);
                }
            }
            // The last frame needs some time to get here.
            Step::Main { until: Some(until), .. } if now_ns() > *until + 100_000_000 => {
                return Err(io::Error::other("no frame had all of its light"));
            }
            Step::Main { .. } => {}
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn currents_are_those_of_the_original() {
        let steps = [(100, 0), (699, 0), (700, 1), (800, 2), (900, 3), (949, 3), (1000, 5), (1500, 15)];
        for (ma, step) in steps {
            assert_eq!(microamperes(ma), 600_000 + step * 50_000, "{ma}");
        }
    }

    #[test]
    fn nothing_stays_on() {
        let led = std::env::temp_dir().join(format!("parfocal-{}-led", std::process::id()));
        fs::create_dir(&led).unwrap();
        [CURRENT, TIMEOUT].iter().for_each(|name| fs::write(led.join(name), "0\n").unwrap());
        let light = || [STROBE, TORCH].map(|name| fs::read_to_string(led.join(name)).unwrap().trim().to_string());
        let on = || [STROBE, TORCH].iter().for_each(|name| fs::write(led.join(name), "1\n").unwrap());
        on();
        clear(&led);
        assert_eq!(light(), ["0", "0"]);
        let mut hangs = Led::new(Some(led.clone()));
        fs::write(led.join("max_flash_timeout"), "1280000\n").unwrap();
        fs::write(led.join("max_flash_brightness"), "1350000\n").unwrap();
        let error = hangs.strobe(u32::MAX, Duration::from_millis(100)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(light(), ["0", "0"]);
        hangs.guard(Duration::from_millis(50)).unwrap();
        on();
        thread::sleep(Duration::from_millis(20));
        assert_eq!(light(), ["1", "1"]);
        let begin = Instant::now();
        while light() != ["0", "0"] {
            assert!(begin.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(5));
        }
        let mut led_only = Led::new(Some(led.clone()));
        led_only.guard(Duration::from_millis(50)).unwrap();
        led_only.off();
        on();
        thread::sleep(Duration::from_millis(100));
        assert_eq!(light(), ["1", "1"]);
        let mut lost = Led::new(Some(led.clone()));
        let guard = lost.guard(PATIENCE).unwrap();
        let mut failed = Files::open(&led).unwrap();
        failed.0[3].1 = File::open(led.join(TORCH)).unwrap();
        lost.files = Some(Arc::new(failed));
        drop(lost);
        let begin = Instant::now();
        while Arc::strong_count(&guard) > 1 {
            assert!(begin.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(light(), ["0", "0"]);
        assert!(usable(&led));
        fs::remove_file(led.join(TIMEOUT)).unwrap();
        assert!(!usable(&led), "it has no main flash");
        fs::remove_dir_all(led).unwrap();
    }
}
