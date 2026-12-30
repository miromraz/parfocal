use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};
use zbus::fdo::{Error, Result};

pub(super) struct Torch {
    led: PathBuf,
    owned: bool,
}

impl Torch {
    #[cfg(test)]
    pub fn fake(led: PathBuf) -> Self {
        Self { led, owned: false }
    }

    pub fn new(name: &str) -> Option<Self> {
        if Path::new(name).file_name()? != name {
            return None;
        }
        Some(Self { led: Path::new("/sys/class/leds").join(name), owned: false })
    }

    fn error(&self, e: io::Error) -> Error {
        let detail = format!("torch {}: {e}", self.led.display());
        match e.kind() {
            io::ErrorKind::NotFound => Error::NotSupported(detail),
            io::ErrorKind::PermissionDenied => Error::AccessDenied(detail),
            _ => Error::Failed(detail),
        }
    }

    fn read(&self, attr: &str) -> Result<u32> {
        fs::read_to_string(self.led.join(attr))
            .map_err(|e| self.error(e))?
            .trim()
            .parse()
            .map_err(|_| Error::Failed(format!("invalid LED {attr}")))
    }

    fn maximum(&self) -> Result<f64> {
        match self.read("max_brightness")? {
            0 => Err(Error::NotSupported("LED has no brightness range".into())),
            n => Ok(n.into()),
        }
    }

    pub fn get(&self) -> Result<f64> {
        // Check write access without changing the brightness.
        OpenOptions::new().write(true).open(self.led.join("brightness")).map_err(|e| self.error(e))?;
        Ok(f64::from(self.read("brightness")?) / self.maximum()?)
    }

    pub fn set(&mut self, value: f64) -> Result<()> {
        if !(0.0..=1.0).contains(&value) {
            return Err(Error::InvalidArgs("expected torch brightness from 0 to 1".into()));
        }
        let level = if value == 0.0 { 0 } else { (value * self.maximum()?).round().max(1.0) as u32 };
        let mut file = OpenOptions::new().write(true).open(self.led.join("brightness")).map_err(|e| self.error(e))?;
        file.write_all(format!("{level}\n").as_bytes()).map_err(|e| self.error(e))?;
        self.owned = level > 0;
        Ok(())
    }

    pub fn turn_off(&mut self) {
        if self.owned {
            if let Err(e) = self.set(0.0) {
                eprintln!("parfocald: failed to turn off torch: {e}");
            }
        }
    }
}

impl Drop for Torch {
    fn drop(&mut self) {
        self.turn_off();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_only_clears_a_torch_we_own() {
        let led = std::env::temp_dir().join(format!("parfocal-led-{}", std::process::id()));
        fs::create_dir(&led).unwrap();
        let brightness = led.join("brightness");
        fs::write(&brightness, "x\n").unwrap();
        drop(Torch { led: led.clone(), owned: false });
        assert_eq!(fs::read_to_string(&brightness).unwrap(), "x\n");
        drop(Torch { led: led.clone(), owned: true });
        assert_eq!(fs::read_to_string(&brightness).unwrap(), "0\n");
        fs::remove_file(brightness).unwrap();
        fs::remove_dir(led).unwrap();
    }

    #[test]
    fn only_a_single_led_name_and_finite_brightness() {
        for name in ["", "..", "a/b", "/absolute"] {
            assert!(Torch::new(name).is_none());
        }
        let mut torch = Torch::new("nonexistent:test").unwrap();
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.01, 1.01] {
            assert!(matches!(torch.set(bad), Err(Error::InvalidArgs(_))));
        }
    }
}
