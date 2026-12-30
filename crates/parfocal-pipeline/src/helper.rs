//! The program that runs the manufacturer's own libraries for photos of several frames, in a
//! closed environment. It is private to the owner of the phone. Without it, photos have a
//! single frame.
//!
//! One connection is one photo. A request can carry buffers, and each gets one answer.

use crate::{Error, Result};
use parfocal_v4l2::DmaBuf;
use std::{
    io::{self, Read},
    mem::size_of,
    os::{
        fd::{AsFd, AsRawFd},
        unix::net::UnixStream,
    },
    time::Duration,
};

const SOCKET: &str = "/run/a52q-3a/mf.sock";
/// Buffers of one request.
const BUFFERS: usize = 5;
const WORDS: usize = 16;

pub(crate) struct Helper(UnixStream);

impl Helper {
    pub fn connect() -> Result<Self> {
        UnixStream::connect(SOCKET).map(Self).map_err(|e| failed("connection", e))
    }

    /// Where the second picture shows the points of the first, which both have this size. Both
    /// have one byte for each pixel.
    pub fn align(&mut self, pictures: [&DmaBuf; 2], (width, height): (u32, u32)) -> Result<[f32; 9]> {
        let mut request = [0; WORDS];
        request[0] = u32::from(b'R');
        request[2..5].copy_from_slice(&[width, height, width]);
        let answer = self.call(&request, &pictures, Duration::from_secs(2))?;
        Ok(std::array::from_fn(|i| f32::from_bits(answer[7 + i])))
    }

    /// The answer starts with a status, which this checks, and the time it took.
    fn call(&mut self, request: &[u32; WORDS], buffers: &[&DmaBuf], patience: Duration) -> Result<[u32; WORDS]> {
        let what = format!("request {}", char::from(request[0] as u8));
        let limits = self.0.set_write_timeout(Some(patience)).and_then(|()| self.0.set_read_timeout(Some(patience)));
        let mut answer = [0; 4 * WORDS];
        limits
            .and_then(|()| send(&self.0, &request.map(u32::to_ne_bytes).concat(), buffers))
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

fn failed(what: &str, e: io::Error) -> Error {
    Error::Unsupported(format!("photo helper, {what}: {e}"))
}

/// Send bytes and descriptors in one message.
fn send(socket: &UnixStream, data: &[u8], buffers: &[&DmaBuf]) -> io::Result<()> {
    assert!(buffers.len() <= BUFFERS);
    let fds: Vec<libc::c_int> = buffers.iter().map(|b| b.as_fd().as_raw_fd()).collect();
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
        let answer = helper.call(&request, &[], Duration::from_secs(5)).unwrap();
        assert_eq!(f32::from_bits(answer[9]), 3.5);
        assert!(helper.call(&request, &[], Duration::from_secs(5)).is_err_and(|e| e.to_string().contains("answers 7")));
        assert_eq!(server.join().unwrap()[8..12], 1600u32.to_ne_bytes());
    }
}
