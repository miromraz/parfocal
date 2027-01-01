//! Runs the manufacturer's own libraries for photos of several frames, in a program that is private
//! to the owner of the phone. One connection is one photo.

use crate::{Error, Result};
use parfocal_v4l2::{DmaBuf, PixelFormat};
use std::{
    fs::File,
    io::{self, Read, Write},
    mem::size_of,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd},
        unix::{fs::FileExt, net::UnixStream},
    },
    time::Duration,
};

const SOCKET: &str = "/run/a52q-3a/mf.sock";
const BUFFERS: usize = 5;
const WORDS: usize = 16;

pub(crate) struct Helper(UnixStream);

#[derive(Debug, Clone, Copy)]
pub(crate) struct Light {
    pub camera: u32,
    pub seconds: f32,
    pub iso: f32,
    /// Red and blue.
    pub white_balance: [f32; 2],
    pub lux: u32,
}

impl Light {
    fn request(&self, name: u8, count: usize, format: PixelFormat) -> [u32; WORDS] {
        let mut request = [0; WORDS];
        request[..5].copy_from_slice(&[name.into(), count as u32, format.width, format.height, format.stride]);
        let [red, blue] = self.white_balance;
        request[5..9].copy_from_slice(&[self.seconds, self.iso, red, blue].map(f32::to_bits));
        (request[9], request[15]) = (self.lux, self.camera);
        request
    }
}

impl Helper {
    pub fn connect() -> Result<Self> {
        parfocal_discovery::ControlService::connect(SOCKET.as_ref(), Duration::from_secs(2))
            .map(Self)
            .map_err(|e| failed("connection", e))
    }

    /// Where the second picture shows the points of the first. Both have one byte for each pixel.
    pub fn align(&mut self, pictures: [&DmaBuf; 2], (width, height): (u32, u32)) -> Result<[f32; 9]> {
        let mut request = [0; WORDS];
        request[0] = u32::from(b'R');
        request[2..5].copy_from_slice(&[width, height, width]);
        let answer = self.call(&request, &pictures, Duration::from_secs(2))?;
        Ok(std::array::from_fn(|i| f32::from_bits(answer[7 + i])))
    }

    pub fn night(&mut self, light: &Light, raw: PixelFormat, frames: &[&DmaBuf], merged: &DmaBuf) -> Result<()> {
        // It takes a tenth of a second for each frame, and a second for the end.
        let mut call = |name, buffers: &[&DmaBuf], seconds| {
            let request = light.request(name, frames.len(), raw);
            self.call(&request, buffers, Duration::from_secs(seconds))
        };
        call(b'N', &[], 3)?;
        for frame in frames {
            call(b'F', &[frame], 2)?;
        }
        call(b'E', &[merged], 20).map(drop)
    }

    /// The faces in the pictures that `hdr` merges next, as fractions of them.
    pub fn faces(&mut self, light: &Light, picture: PixelFormat, faces: &[[f64; 4]]) -> Result<()> {
        let (width, height) = (f64::from(picture.width), f64::from(picture.height));
        for [left, top, w, h] in faces.iter().take(10) {
            let sides = [left * width, top * height, (left + w) * width, (top + h) * height].map(|v| v as u32);
            // The helper ends on any other, and there would be no photo.
            if sides[0] < sides[2] && sides[1] < sides[3] && sides[2] <= picture.width && sides[3] <= picture.height {
                let mut request = [0; WORDS];
                (request[0], request[15]) = (b'P'.into(), light.camera);
                request[1..5].copy_from_slice(&sides);
                self.call::<File>(&request, &[], Duration::from_secs(2))?;
            }
        }
        Ok(())
    }

    /// With corrections of the exposure in stops. The first picture is the reference.
    pub fn hdr(
        &mut self,
        light: &Light,
        low_light: bool,
        format: PixelFormat,
        pictures: &[(&DmaBuf, f32)],
        photo: &DmaBuf,
    ) -> Result<()> {
        let mut request = light.request(b'H', pictures.len(), format);
        request[10] = if low_light { 10 } else { 6 };
        for (word, (_, stops)) in request[11..15].iter_mut().zip(pictures) {
            *word = stops.to_bits();
        }
        let size = format.stride as usize * format.height as usize * 3 / 2;
        let copy = |what: &str, e| failed(&format!("copy of {what}"), e);
        // The libraries write to the pictures, too, and a DMA-BUF has no private mappings.
        let mut memory = vec![];
        for (picture, _) in pictures {
            // SAFETY: the processors are finished with it.
            let data = unsafe { picture.map()? };
            memory.push(shared(&data[..size]).map_err(|e| copy("a picture", e))?);
        }
        memory.push(
            shared(&[]).and_then(|file| file.set_len(size as u64).map(|()| file)).map_err(|e| copy("nothing", e))?,
        );
        let buffers: Vec<&File> = memory.iter().collect();
        self.call(&request, &buffers, Duration::from_secs(8))?;
        let data = read_photo(&memory[pictures.len()], size).map_err(|e| copy("the photo", e))?;
        // SAFETY: nobody else knows it yet.
        unsafe { photo.write(&data)? };
        Ok(())
    }

    fn call<B: AsFd>(&mut self, request: &[u32; WORDS], buffers: &[B], patience: Duration) -> Result<[u32; WORDS]> {
        let what = format!("request {}", char::from(request[0] as u8));
        let limits = self.0.set_write_timeout(Some(patience)).and_then(|()| self.0.set_read_timeout(Some(patience)));
        let mut answer = [0; 4 * WORDS];
        let buffers: Vec<_> = buffers.iter().map(AsFd::as_fd).collect();
        limits
            .and_then(|()| send(&self.0, &request.map(u32::to_ne_bytes).concat(), &buffers))
            .and_then(|()| self.0.read_exact(&mut answer))
            .map_err(|e| failed(&what, e))?;
        let mut words = answer.chunks_exact(4).map(|b| u32::from_ne_bytes(b.try_into().expect("four bytes")));
        let words = std::array::from_fn(|_| words.next().expect("sixteen words"));
        match words[0] as i32 {
            0 => Ok(words),
            code => Err(Error::Unsupported(format!("photo helper, {what}: the library answers {code}"))),
        }
    }
}

fn read_photo(result: &File, size: usize) -> io::Result<Vec<u8>> {
    if result.metadata()?.len() != size as u64 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = vec![0; size];
    result.read_exact_at(&mut data, 0)?;
    Ok(data)
}

fn failed(what: &str, e: io::Error) -> Error {
    match e.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Error::HelperTimeout(what.into()),
        _ => Error::Unsupported(format!("photo helper, {what}: {e}")),
    }
}

fn shared(data: &[u8]) -> io::Result<File> {
    // SAFETY: static, nul-terminated name. The new descriptor belongs to nobody else.
    let mut file = unsafe {
        match libc::memfd_create(c"parfocal-picture".as_ptr(), libc::MFD_CLOEXEC) {
            -1 => return Err(io::Error::last_os_error()),
            fd => File::from_raw_fd(fd),
        }
    };
    file.write_all(data)?;
    Ok(file)
}

fn send(socket: &UnixStream, data: &[u8], buffers: &[BorrowedFd]) -> io::Result<()> {
    assert!(buffers.len() <= BUFFERS);
    let fds: Vec<libc::c_int> = buffers.iter().map(AsRawFd::as_raw_fd).collect();
    let bytes = (fds.len() * size_of::<libc::c_int>()) as u32;
    let mut part = libc::iovec { iov_base: data.as_ptr().cast_mut().cast(), iov_len: data.len() };
    // In units of 8 bytes, because the header has to be aligned.
    let mut room = [0u64; 8];
    // SAFETY: all zeros is a valid msghdr.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut part;
    message.msg_iovlen = 1;
    if !fds.is_empty() {
        // SAFETY: `room` is aligned and has space for a header and BUFFERS descriptors, which
        // is 40 bytes. The macros stay within `msg_controllen`.
        unsafe {
            message.msg_control = room.as_mut_ptr().cast();
            message.msg_controllen = libc::CMSG_SPACE(bytes) as _;
            let header = libc::CMSG_FIRSTHDR(&message);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(bytes) as _;
            std::ptr::copy_nonoverlapping(fds.as_ptr().cast(), libc::CMSG_DATA(header), bytes as usize);
        }
    }
    // SAFETY: `message` points to `part`, `data` and `room`, which outlive the call.
    match unsafe { libc::sendmsg(socket.as_raw_fd(), &message, libc::MSG_NOSIGNAL) } {
        sent if sent == data.len() as isize => Ok(()),
        -1 => Err(io::Error::last_os_error()),
        _ => Err(io::ErrorKind::WriteZero.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, thread};

    #[test]
    fn a_helper_cannot_change_the_size_of_the_photo() {
        let photo = shared(&[1, 2, 3]).unwrap();
        assert_eq!(read_photo(&photo, 3).unwrap(), [1, 2, 3]);
        for size in [4, 2] {
            photo.set_len(size).unwrap();
            assert!(read_photo(&photo, 3).is_err());
        }
    }

    #[test]
    fn a_stalled_helper_loses_only_its_photo() {
        let (first, _silent) = UnixStream::pair().unwrap();
        let (second, mut answering) = UnixStream::pair().unwrap();
        let request = [0; WORDS];
        let patience = Duration::from_millis(30);
        assert!(matches!(Helper(first).call::<File>(&request, &[], patience), Err(Error::HelperTimeout(_))));
        answering.write_all(&[0; 4 * WORDS]).unwrap();
        assert_eq!(Helper(second).call::<File>(&request, &[], patience).unwrap(), [0; WORDS]);
    }

    #[test]
    fn requests_and_answers_have_the_helpers_layout() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || {
            let mut request = [0; 64];
            theirs.read_exact(&mut request).unwrap();
            let mut answer = [0u32; WORDS];
            answer[7..].copy_from_slice(&[1.0, 0.0, 3.5, 0.0, 1.0, -2.0, 0.0, 0.0, 1.0].map(f32::to_bits));
            theirs.write_all(&answer.map(u32::to_ne_bytes).concat()).unwrap();
            theirs.read_exact(&mut [0; 64]).unwrap();
            answer[0] = 7;
            theirs.write_all(&answer.map(u32::to_ne_bytes).concat()).unwrap();
            request
        });
        let mut helper = Helper(ours);
        let mut request = [0; WORDS];
        request[..5].copy_from_slice(&[u32::from(b'R'), 0, 1600, 1216, 1600]);
        let answer = helper.call::<File>(&request, &[], Duration::from_secs(5)).unwrap();
        assert_eq!(f32::from_bits(answer[9]), 3.5);
        assert!(helper
            .call::<File>(&request, &[], Duration::from_secs(5))
            .is_err_and(|e| e.to_string().contains("answers 7")));
        assert_eq!(server.join().unwrap()[8..12], 1600u32.to_ne_bytes());
    }

    #[test]
    fn faces_have_the_helpers_layout() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let mut helper = Helper(ours);
        let light = Light { camera: 2, seconds: 0.01, iso: 100.0, white_balance: [1.0; 2], lux: 200 };
        let photo = PixelFormat { width: 4624, height: 3468, fourcc: parfocal_v4l2::FourCc(0), stride: 4672, size: 0 };
        let faces = [[0.25, 0.5, 0.125, 0.25], [0.1, 0.1, 1e-6, 0.1], [0.75, 0.75, 0.25, 0.25]];
        theirs.write_all(&[0; 2 * 4 * WORDS]).unwrap();
        helper.faces(&light, photo, &faces).unwrap();
        drop(helper);
        let mut got = vec![];
        theirs.read_to_end(&mut got).unwrap();
        let words: Vec<_> = got.chunks_exact(4).map(|b| u32::from_ne_bytes(b.try_into().unwrap())).collect();
        let want = |sides: [u32; 4]| [&[u32::from(b'P')], &sides[..], &[0; 10], &[2]].concat();
        assert_eq!(words, [want([1156, 1734, 1734, 2601]), want([3468, 2601, 4624, 3468])].concat());
    }
}
