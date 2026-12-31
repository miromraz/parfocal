//! Photos with the phone's flash. The control service decides on the exposure, the colour and the
//! current. This lights the LED for the frames that it means, and never leaves it on.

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
    fs::{self, OpenOptions},
    io::{self, Write},
    ops::Range,
    path::{Path, PathBuf},
    sync::mpsc::{self, RecvTimeoutError, Sender},
    thread,
    time::{Duration, Instant},
};

const STROBE: &str = "flash_strobe";
const CURRENT: &str = "flash_brightness";
const TIMEOUT: &str = "flash_timeout";
const TORCH: &str = "brightness";
/// Without the picture after this time, the photo is one without flash.
const PATIENCE: Duration = Duration::from_secs(10);
/// So many frames get the exposure of the photo. The LED needs three or four of them.
const FRAMES: usize = 30;

/// Whether a photo is taken with flash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Flash {
    #[default]
    Off,
    /// If the control service finds too little light.
    Auto,
    On,
}

/// Where the kernel has the LED of this name.
pub fn led(name: &str) -> Option<PathBuf> {
    (Path::new(name).file_name()? == name).then(|| Path::new("/sys/class/leds").join(name))
}

/// Whether we may use all of the LED that a photo needs. This changes nothing.
pub fn usable(led: &Path) -> bool {
    [STROBE, CURRENT, TIMEOUT, TORCH].iter().all(|name| OpenOptions::new().write(true).open(led.join(name)).is_ok())
}

/// Switch the LED off when this program starts, because the last one may have been killed while
/// it was on.
pub fn clear(led: &Path) {
    for name in [STROBE, TORCH] {
        if fs::read_to_string(led.join(name)).is_ok_and(|value| value.trim() != "0") {
            eprintln!("the flash was still on");
            write(led, name, 0).unwrap_or_else(|e| eprintln!("flash: {e}"));
        }
    }
}

fn write(led: &Path, name: &str, value: u32) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).truncate(true).open(led.join(name))?;
    file.write_all(format!("{value}\n").as_bytes()).map_err(|e| io::Error::new(e.kind(), format!("{name}: {e}")))
}

/// What the LED driver calls this current of the control service, in microamperes.
fn microamperes(ma: u32) -> u32 {
    // ponytail: the steps of the only LED chip so far, the SM5714 of the Galaxy A52. Samsung's kernel
    // has other names for its registers than ours, 1500 mA for our 1350. Another chip needs its own.
    let step = match ma {
        0..700 => 0,
        700..800 => 1,
        800..900 => 2,
        _ => 3 + (ma - 900) / 50,
    };
    600_000 + 50_000 * step
}

/// The LED as the kernel shows it, a directory with files. It goes off when this is dropped.
pub(crate) struct Led {
    directory: Option<PathBuf>,
    /// While it is on. Another thread switches it off if this one hangs in a driver, and ends when this
    /// is gone.
    on: Option<Sender<()>>,
}

impl Led {
    pub fn new(directory: Option<PathBuf>) -> Self {
        Self { directory, on: None }
    }

    fn directory(&self) -> io::Result<PathBuf> {
        let found = self.directory.clone().filter(|led| usable(led));
        found.ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "no LED that we may use"))
    }

    fn most(led: &Path, name: &str) -> io::Result<u32> {
        fs::read_to_string(led.join(name))?.trim().parse().map_err(io::Error::other)
    }

    /// From now on, it has to go off.
    fn guard(&mut self, led: &Path, longest: Duration) -> io::Result<()> {
        let (on, off) = mpsc::channel();
        let led = led.to_owned();
        thread::Builder::new().name("parfocal-flash".into()).spawn(move || {
            if off.recv_timeout(longest) == Err(RecvTimeoutError::Timeout) {
                eprintln!("the flash was on for too long");
                let _ = (write(&led, STROBE, 0), write(&led, TORCH, 0));
            }
        })?;
        self.on = Some(on);
        Ok(())
    }

    /// Less light for a longer time, as bright as it can. The original asks for 300 mA whatever its
    /// library says, and its kernel makes the most of that, 225 mA.
    fn torch(&mut self) -> io::Result<()> {
        let led = self.directory()?;
        let level = Self::most(&led, "max_brightness")?;
        self.guard(&led, PATIENCE)?;
        write(&led, TORCH, level)
    }

    /// The main flash. Returns when it is on for certain, in CLOCK_MONOTONIC. The driver ends it.
    fn strobe(&mut self, ma: u32, time: Duration) -> io::Result<Range<i64>> {
        let led = self.directory()?;
        let time = (time.as_millis() as u32 * 1000).min(Self::most(&led, "max_flash_timeout")?);
        write(&led, CURRENT, microamperes(ma).min(Self::most(&led, "max_flash_brightness")?))?;
        write(&led, TIMEOUT, time)?;
        self.guard(&led, PATIENCE)?;
        let before = now_ns();
        write(&led, STROBE, 1)?;
        Ok(now_ns()..before + i64::from(time) * 1000)
    }

    #[cfg(test)]
    pub fn is_off(&self) -> bool {
        self.on.is_none()
    }

    pub fn off(&mut self) {
        let (Some(led), true) = (&self.directory, self.on.is_some()) else { return };
        match write(led, STROBE, 0).and(write(led, TORCH, 0)) {
            Ok(()) => self.on = None,
            // The other thread tries again.
            Err(e) => eprintln!("the flash does not go off: {e}"),
        }
    }
}

impl Drop for Led {
    fn drop(&mut self) {
        self.off();
    }
}

/// A photo with flash that somebody waits for.
pub(crate) struct Lighting {
    /// Until the photo waits for its frame.
    wanted: Option<Reply>,
    /// All pixels, if the flash is not needed.
    full: bool,
    always: bool,
    pub since: Instant,
    step: Step,
}

enum Step {
    /// The control service has not heard of it.
    Asked,
    /// It looks at the light of the LED.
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

    /// Whether it has changed anything.
    pub fn began(&self) -> bool {
        !matches!(self.step, Step::Asked)
    }

    /// Whether the photo waits for the main flash.
    pub fn shines(&self) -> bool {
        matches!(self.step, Step::Main { .. })
    }

    /// For a photo without flash, and whether it should have all pixels. `Photos` can have it already.
    pub fn give_up(self) -> Option<(Reply, bool)> {
        self.wanted.zip(Some(self.full))
    }

    /// Call it with the number of each complete frame after the sensor has its new settings, and
    /// without one from time to time. `false` means that the light is enough without flash. After an
    /// error, too, the photo has to be one without flash.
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
                led.directory()?;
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
                        control.series(vec![(0, decision); FRAMES]);
                        photos.ask_lit(self.wanted.take().ok_or_else(gone)?, self.full, faces.to_vec(), decision);
                        self.step = Step::Main { ma: lamp.ma, until: None };
                        return Ok(true);
                    }
                    // A decision without a frame changes nothing.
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
        // The register of Samsung's driver counts from 0 to 15, and the one here is the same.
        let steps = [(100, 0), (699, 0), (700, 1), (800, 2), (900, 3), (949, 3), (1000, 5), (1500, 15)];
        for (ma, step) in steps {
            assert_eq!(microamperes(ma), 600_000 + step * 50_000, "{ma}");
        }
    }

    #[test]
    fn nothing_stays_on() {
        let led = std::env::temp_dir().join(format!("parfocal-{}-led", std::process::id()));
        fs::create_dir(&led).unwrap();
        let light = || [STROBE, TORCH].map(|name| fs::read_to_string(led.join(name)).unwrap().trim().to_string());
        let on = || [STROBE, TORCH].iter().for_each(|name| fs::write(led.join(name), "1\n").unwrap());
        // From a program that was killed.
        on();
        clear(&led);
        assert_eq!(light(), ["0", "0"]);
        // This one hangs in a driver.
        let mut hangs = Led::new(Some(led.clone()));
        hangs.guard(&led, Duration::from_millis(50)).unwrap();
        on();
        thread::sleep(Duration::from_millis(20));
        assert_eq!(light(), ["1", "1"]);
        let begin = Instant::now();
        while light() != ["0", "0"] {
            assert!(begin.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(5));
        }
        // No thread switches off what is not ours any more.
        let mut led_only = Led::new(Some(led.clone()));
        led_only.guard(&led, Duration::from_millis(50)).unwrap();
        led_only.off();
        on();
        thread::sleep(Duration::from_millis(100));
        assert_eq!(light(), ["1", "1"]);
        assert!(!usable(&led), "it has no main flash");
        fs::remove_dir_all(led).unwrap();
    }
}
