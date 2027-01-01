//! The files of Android: from the partition "vendor" of this phone, or from a directory.

use super::chromatix::{bytes, text, u32_at, u64_at, Result, FILE_LIMIT};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// Where a vendor partition has them. A directory can also have all of them side by side.
const PLACES: [&str; 7] =
    ["lib64/camera", "lib64/camera/components", "lib64", "lib/camera", "lib/camera/components", "lib", ""];
const MAPPING: &str = "parfocal-import";
const SECTOR: u64 = 512;

pub type Files = HashMap<String, Vec<u8>>;

pub fn from_directory(root: &Path, names: &[String]) -> Result<Files> {
    let roots = [root.join("vendor"), root.into()];
    let mut files = Files::new();
    for (name, file) in roots.iter().rev().flat_map(|root| open(root, names)) {
        files.insert(name, contents(file)?);
    }
    Ok(files)
}

pub fn from_phone(names: &[String]) -> Result<Files> {
    let why = |e| {
        format!("cannot read Android's partition \"super\": {e}. Run this as root, or name a directory with --from")
    };
    let path = fs::canonicalize("/dev/disk/by-partlabel/super").map_err(why)?;
    let mut disk = File::open(&path).map_err(why)?;
    let table = mapping(&mut disk, &path.to_string_lossy())?;
    // Open files keep the mapping alive, so it ends with them, even if this program is killed.
    let opened = {
        let vendor = Vendor::mount(&table)?;
        open(&vendor.0, names)
    };
    let files = opened.into_iter().map(|(name, file)| Ok((name, contents(file)?))).collect::<Result<Files>>()?;
    for _ in 0..50 {
        if !mapped() {
            return Ok(files);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    Err(format!("the mapping {MAPPING} is still there, remove it with: dmsetup remove {MAPPING}"))
}

fn open(root: &Path, names: &[String]) -> Vec<(String, File)> {
    let file = |path: PathBuf| {
        let file = File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?;
        file.metadata().is_ok_and(|m| m.is_file()).then_some(file)
    };
    let found = |name: &String| PLACES.iter().find_map(|place| file(root.join(place).join(name)));
    names.iter().filter_map(|name| Some((name.clone(), found(name)?))).collect()
}

fn contents(file: File) -> Result<Vec<u8>> {
    let mut data = vec![];
    file.take(FILE_LIMIT as u64 + 1).read_to_end(&mut data).map_err(|e| format!("cannot read Android's files: {e}"))?;
    if data.len() > FILE_LIMIT {
        Err("a file of Android is too large".into())
    } else {
        Ok(data)
    }
}

fn mapped() -> bool {
    let names = fs::read_dir("/sys/block").into_iter().flatten().flatten();
    names.filter_map(|block| fs::read_to_string(block.path().join("dm/name")).ok()).any(|name| name.trim() == MAPPING)
}

/// The mount point. Both it and the mapping go when this is dropped.
struct Vendor(PathBuf);

impl Vendor {
    fn mount(table: &str) -> Result<Self> {
        run("dmsetup", &["create", "--readonly", MAPPING], table)?;
        let vendor = Self(format!("/run/{MAPPING}").into());
        let device = format!("/dev/mapper/{MAPPING}");
        let mut head = [0; 2048];
        File::open(&device).and_then(|mut f| f.read_exact(&mut head)).map_err(|e| format!("{device}: {e}"))?;
        let options = match bytes(&head, 1080)?.map(u32::from) {
            [0x53, 0xef] => ["ext4", "ro,noload,nosuid,nodev,noexec"],
            _ if u32_at(&head, 1024)? == 0xe0f5_e1e2 => ["erofs", "ro,nosuid,nodev,noexec"],
            _ => return Err("Android's partition \"vendor\" has an unknown file system".into()),
        };
        fs::DirBuilder::new().mode(0o700).create(&vendor.0).map_err(|e| format!("{}: {e}", vendor.0.display()))?;
        run("mount", &["-t", options[0], "-o", options[1], &device, &vendor.0.to_string_lossy()], "")?;
        Ok(vendor)
    }
}

impl Drop for Vendor {
    fn drop(&mut self) {
        // Without a mount, after an error, this fails.
        let _ = run("umount", &["--lazy", &self.0.to_string_lossy()], "");
        let _ = fs::remove_dir(&self.0);
        if let Err(e) = run("dmsetup", &["remove", "--deferred", MAPPING], "") {
            eprintln!("parfocal-ctl: {e}");
        }
    }
}

fn run(program: &str, args: &[&str], input: &str) -> Result<()> {
    let failed = |e| format!("cannot run {program}: {e}");
    let mut command = Command::new(program);
    command.args(args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(failed)?;
    child.stdin.take().expect("it is piped").write_all(input.as_bytes()).map_err(failed)?;
    let done = child.wait_with_output().map_err(failed)?;
    if done.status.success() {
        Ok(())
    } else {
        Err(format!("{program}: {}", String::from_utf8_lossy(&done.stderr).trim()))
    }
}

/// The table for dmsetup that maps the partition "vendor" of `disk`, which is called `path`.
/// The format is in AOSP's liblp, metadata_format.h. Checksums are not checked: the table is only for reading.
pub fn mapping(disk: &mut (impl Read + Seek), path: &str) -> Result<String> {
    const WRONG: &str = "the table of Android's partitions is damaged";
    const SLOTS: u64 = 12288;
    let mut read = |at: u64, size: usize| {
        let mut data = vec![0; size];
        disk.seek(SeekFrom::Start(at)).and_then(|_| disk.read_exact(&mut data)).map_err(|e| format!("{WRONG}: {e}"))?;
        Ok::<_, String>(data)
    };
    let geometry = read(4096, 64)?;
    let (slot, slots) = (u32_at(&geometry, 40)?, u32_at(&geometry, 44)?);
    if u32_at(&geometry, 0)? != 0x616c_4467 || !(512..=1 << 20).contains(&slot) || !(1..=4).contains(&slots) {
        return Err(WRONG.into());
    }
    for number in 0..slots {
        let data = read(SLOTS + u64::from(number * slot), slot as usize)?;
        if u32_at(&data, 0)? != 0x414c_5030 || data[4..6] != [10, 0] {
            continue;
        }
        let part = |descriptor: usize, at_least: usize| {
            let [start, count, size] = [0, 4, 8].map(|i| u32_at(&data, descriptor + i).map(|v| v as usize));
            let (start, count, size) = (u32_at(&data, 8)? as usize + start?, count?, size?);
            let end = count.checked_mul(size).and_then(|n| n.checked_add(start));
            let entries = end.and_then(|end| data.get(start..end)).filter(|_| size >= at_least).ok_or(WRONG)?;
            Ok::<Vec<&[u8]>, String>(entries.chunks_exact(size).collect())
        };
        let (partitions, extents, disks) = (part(80, 52)?, part(92, 24)?, part(116, 64)?);
        let [disk] = disks[..] else { return Err("Android's partitions are spread over several places".into()) };
        let (first, size) = (u64_at(disk, 0)?, u64_at(disk, 16)? / SECTOR);
        for entry in partitions {
            let name = text(&entry[..36])?;
            let (start, count) = (u32_at(entry, 40)? as usize, u32_at(entry, 44)? as usize);
            if !["vendor", "vendor_a", "vendor_b"].contains(&name) || count == 0 {
                continue;
            }
            let extents = start.checked_add(count).and_then(|end| extents.get(start..end)).ok_or(WRONG)?;
            let (mut table, mut at) = (String::new(), 0u64);
            for extent in extents {
                let (length, kind) = (u64_at(extent, 0)?, u32_at(extent, 8)?);
                let (from, source) = (u64_at(extent, 12)?, u32_at(extent, 20)?);
                let end = from.checked_add(length).filter(|end| *end <= size && from >= first && length > 0);
                if kind != 0 || source != 0 || end.is_none() {
                    return Err(WRONG.into());
                }
                table += &format!("{at} {length} linear {path} {from}\n");
                at += length;
            }
            return Ok(table);
        }
    }
    Err("there is no partition \"vendor\" in Android's partition \"super\"".into())
}
