//! What a camera module has known about itself since the factory: in an EEPROM, or inside the sensor.

use super::{
    chromatix::Result,
    library::{intact, Layout},
};
use std::{
    fs::{self, File},
    io,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    thread::sleep,
    time::Duration,
};

#[derive(Clone, Copy)]
pub enum Place {
    Eeprom,
    S5k3l6,
    Gc5035,
}

pub fn read(layout: &Layout) -> Result<Vec<u8>> {
    match layout.place {
        Place::Eeprom => eeprom(layout),
        Place::S5k3l6 => sensor("s5k3l6", layout, s5k3l6),
        Place::Gc5035 => sensor("gc5035", layout, gc5035),
    }
}

/// Of several sensors of one kind, only the right one has such data.
fn sensor(name: &str, layout: &Layout, read: fn(&Chip) -> Result<Vec<u8>>) -> Result<Vec<u8>> {
    let mut last = Err("its sensor was not found".into());
    for path in fs::read_dir("/sys/bus/i2c/devices").into_iter().flatten().flatten().map(|d| d.path()) {
        if !fs::read_to_string(path.join("name")).is_ok_and(|n| n.starts_with(name)) {
            continue;
        }
        if fs::read_to_string(path.join("power/runtime_status")).is_ok_and(|s| s.trim() != "suspended") {
            return Err("the camera is in use".into());
        }
        last = Chip::wake(&path).and_then(|chip| read(&chip));
        if last.as_ref().is_ok_and(|data| intact(data, layout.parts[0])) {
            break;
        }
    }
    last
}

/// The one whose checksums fit: nothing else says which camera an EEPROM belongs to.
fn eeprom(layout: &Layout) -> Result<Vec<u8>> {
    let end = layout.parts.iter().map(|(start, length)| start + length + 4).max().unwrap_or(0);
    for entry in fs::read_dir("/sys/bus/nvmem/devices").into_iter().flatten().flatten() {
        let Some(chip) = fs::canonicalize(entry.path()).ok().and_then(|p| Some(p.parent()?.to_path_buf())) else {
            continue;
        };
        if !chip.join("name").exists() || device(&chip).is_none() {
            continue;
        }
        let Ok(mut data) = fs::read(entry.path().join("nvmem")) else { continue };
        if !intact(&data, layout.parts[0]) {
            continue;
        }
        if data.len() < end {
            // The device tree can name a smaller chip than there is.
            let chip = Chip::wake(&chip)?;
            for at in (data.len()..end).step_by(8) {
                data.extend(chip.read(&(at as u16).to_be_bytes(), 8)?);
            }
        }
        return Ok(data);
    }
    Err("its EEPROM was not found".into())
}

/// 6 pages of 64 bytes. Showing one needs writes to two registers that forget it without power:
/// the number of the page, and a command: 4 clears, 1 reads, 0 ends. Never 2, which would program it.
fn s5k3l6(chip: &Chip) -> Result<Vec<u8>> {
    let command = |value| chip.write(&[0x0a, 0x00, value]);
    if chip.read(&[0, 0], 2)? != [0x30, 0xc6] {
        return Err("its sensor does not answer".into());
    }
    let page = |page: u8| {
        command(4)?;
        chip.write(&[0x0a, 0x02, page])?;
        command(1)?;
        sleep(Duration::from_millis(1));
        let data = (0..64).step_by(8).map(|i| chip.read(&[0x0a, 0x04 + i], 8)).collect::<Result<Vec<_>>>();
        command(0)?;
        data.map(|d| d.concat())
    };
    // The factory has a second try.
    let first = match page(52)?[0] {
        0 | 1 => 52,
        3 => 58,
        _ => return Err("the memory in its sensor is empty".into()),
    };
    (first..first + 6).map(page).collect::<Result<Vec<_>>>().map(|p| p.concat())
}

/// 256 bytes, each with its own command. Registers and values are from Samsung's gc5035_otp.h: the
/// clocks, then the lists for reading. The sensor forgets them without power.
fn gc5035(chip: &Chip) -> Result<Vec<u8>> {
    #[rustfmt::skip]
    const START: [[u8; 2]; 33] = [
        [0xfc, 0x01], [0xf4, 0x40], [0xf5, 0xe9], [0xf6, 0x14], [0xf8, 0x49], [0xf9, 0x82], [0xfa, 0x00],
        [0xfc, 0x81], [0xfe, 0x00], [0x36, 0x01], [0xd3, 0x87], [0x36, 0x00], [0x33, 0x00], [0xfe, 0x03],
        [0x01, 0xe7], [0xf7, 0x01], [0xfc, 0x8f], [0xfc, 0x8f], [0xfc, 0x8e], [0xfe, 0x00], [0xee, 0x30],
        [0x87, 0x18], [0xfe, 0x01], [0x8c, 0x90], [0xfe, 0x00],
        [0xfa, 0x10], [0xf5, 0xe9], [0xfe, 0x02], [0x67, 0xc0], [0x59, 0x3f], [0x55, 0x80], [0x65, 0x80], [0x66, 0x03],
    ];
    if [chip.read(&[0xf0], 1)?, chip.read(&[0xf1], 1)?].concat() != [0x50, 0x35] {
        return Err("its sensor does not answer".into());
    }
    START.iter().try_for_each(|pair| chip.write(pair))?;
    sleep(Duration::from_millis(10));
    let byte = |at: u16| {
        // In bits.
        let [high, low] = (at * 8).to_be_bytes();
        for pair in [[0x69, high], [0x6a, low], [0xf3, 0x20]] {
            chip.write(&pair)?;
        }
        chip.read(&[0x6c], 1).map(|data| data[0])
    };
    // The factory has four tries. Each one sets a bit more.
    let offset = match byte(0x200)? {
        1 => 0,
        3 => 0x80,
        7 => 0x100,
        15 => 0x180,
        _ => return Err("the memory in its sensor is empty".into()),
    };
    (0x200 + offset..0x300 + offset).map(byte).collect()
}

/// The bus and the address of a chip, from its name in the kernel, such as 9-0050.
fn device(path: &Path) -> Option<(u32, u16)> {
    let (bus, address) = path.file_name()?.to_str()?.split_once('-')?;
    Some((bus.parse().ok()?, u16::from_str_radix(address, 16).ok()?))
}

/// A chip on an I2C bus that has power until this is dropped.
struct Chip {
    bus: File,
    address: u16,
    control: PathBuf,
    before: String,
}

/// The kernel's struct i2c_msg.
#[repr(C)]
struct Message {
    address: u16,
    flags: u16,
    length: u16,
    data: *mut u8,
}

/// The kernel's struct i2c_rdwr_ioctl_data.
#[repr(C)]
struct Messages {
    first: *mut Message,
    count: u32,
}

impl Chip {
    fn wake(path: &Path) -> Result<Self> {
        let failed = |e: io::Error| format!("cannot switch on {}: {e}", path.display());
        let (bus, address) = device(path).ok_or("an I2C chip without an address")?;
        let bus = File::options().read(true).write(true).open(format!("/dev/i2c-{bus}")).map_err(failed)?;
        let control = path.join("power/control");
        let before = fs::read_to_string(&control).map_err(failed)?;
        let chip = Self { bus, address, control, before };
        fs::write(&chip.control, "on").map_err(failed)?;
        sleep(Duration::from_millis(50));
        Ok(chip)
    }

    fn write(&self, data: &[u8]) -> Result<()> {
        self.transfer(&mut [(0, &mut data.to_vec())])
    }

    /// At most 12 bytes, more does not fit into the camera bus of Qualcomm.
    fn read(&self, register: &[u8], count: usize) -> Result<Vec<u8>> {
        const READ: u16 = 1;
        let mut data = vec![0; count];
        self.transfer(&mut [(0, &mut register.to_vec()), (READ, &mut data)])?;
        Ok(data)
    }

    fn transfer(&self, parts: &mut [(u16, &mut [u8])]) -> Result<()> {
        const I2C_RDWR: u32 = 0x0707;
        let message = |(flags, data): &mut (u16, &mut [u8])| Message {
            address: self.address,
            flags: *flags,
            length: data.len() as u16,
            data: data.as_mut_ptr(),
        };
        let mut messages: Vec<Message> = parts.iter_mut().map(message).collect();
        let mut all = Messages { first: messages.as_mut_ptr(), count: messages.len() as u32 };
        // SAFETY: `all` and what it points to live until the call returns, with the right lengths.
        if unsafe { libc::ioctl(self.bus.as_raw_fd(), I2C_RDWR as _, &mut all) } < 0 {
            return Err(format!("the camera module does not answer: {}", io::Error::last_os_error()));
        }
        Ok(())
    }
}

impl Drop for Chip {
    fn drop(&mut self) {
        let _ = fs::write(&self.control, self.before.trim());
    }
}
