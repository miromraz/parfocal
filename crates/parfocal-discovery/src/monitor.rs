use std::{
    io,
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
};

/// Reports when media or V4L2 devices come and go. It listens to the kernel's uevent
/// socket, so it needs neither udevd nor libudev.
///
/// Add the descriptor to an event loop. When it becomes readable, call
/// [`Monitor::drain`] and read the graphs again.
#[derive(Debug)]
pub struct Monitor(OwnedFd);

impl Monitor {
    pub fn new() -> io::Result<Self> {
        const KERNEL_EVENTS: u32 = 1;
        // SAFETY: plain socket calls. The address lives across bind(), and the new
        // descriptor is owned right after the check.
        unsafe {
            let kind = libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
            let fd = libc::socket(libc::AF_NETLINK, kind, libc::NETLINK_KOBJECT_UEVENT);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = OwnedFd::from_raw_fd(fd);
            let mut address: libc::sockaddr_nl = std::mem::zeroed();
            address.nl_family = libc::AF_NETLINK as _;
            address.nl_groups = KERNEL_EVENTS;
            let len = size_of_val(&address) as libc::socklen_t;
            if libc::bind(fd.as_raw_fd(), (&raw const address).cast(), len) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(fd))
        }
    }

    /// Read all waiting events. Returns whether any of them concerned a camera device.
    pub fn drain(&self) -> io::Result<bool> {
        let mut changed = false;
        // A kernel uevent is at most 2 KiB of variables plus its path.
        let mut buffer = [0u8; 8192];
        loop {
            // SAFETY: both out-pointers refer to live locals of the stated sizes.
            let (received, sender) = unsafe {
                let mut sender: libc::sockaddr_nl = std::mem::zeroed();
                let mut len = size_of_val(&sender) as libc::socklen_t;
                let n = libc::recvfrom(
                    self.0.as_raw_fd(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    0,
                    (&raw mut sender).cast(),
                    &mut len,
                );
                (n, sender)
            };
            if received < 0 {
                let e = io::Error::last_os_error();
                match e.raw_os_error() {
                    Some(libc::EAGAIN) => return Ok(changed),
                    Some(libc::EINTR) => {}
                    // The queue overflowed and events are gone. Assume one was ours.
                    Some(libc::ENOBUFS) => changed = true,
                    _ => return Err(e),
                }
                continue;
            }
            // Only the kernel sends from port 0. Ignore other processes.
            changed |= sender.nl_pid == 0 && is_camera_event(&buffer[..received as usize]);
        }
    }
}

impl AsFd for Monitor {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// `add@/devices/...`, then NUL-separated variables.
fn is_camera_event(message: &[u8]) -> bool {
    message.split(|&b| b == 0).any(|v| matches!(v, b"SUBSYSTEM=media" | b"SUBSYSTEM=video4linux"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_camera_subsystems_count() {
        assert!(is_camera_event(b"add@/devices/x/media0\0ACTION=add\0SUBSYSTEM=media\0SEQNUM=1\0"));
        assert!(is_camera_event(b"remove@/devices/x/video0\0SUBSYSTEM=video4linux\0"));
        assert!(!is_camera_event(b"change@/devices/battery\0SUBSYSTEM=power_supply\0"));
        // A path or another variable that contains the text must not match.
        assert!(!is_camera_event(b"add@/devices/SUBSYSTEM=media\0XSUBSYSTEM=media\0SUBSYSTEM=mediatek\0"));
    }

    #[test]
    fn opens_and_drains_without_privileges() {
        let monitor = Monitor::new().unwrap();
        monitor.drain().unwrap();
    }

    #[test]
    #[ignore = "needs a media device and root, see parfocal-v4l2/tests/vm/run.sh"]
    fn hears_the_kernel_announce_a_device() {
        let monitor = Monitor::new().unwrap();
        // Writing to a `uevent` file makes the kernel send that event again.
        std::fs::write("/sys/class/mem/null/uevent", "change").unwrap();
        assert!(!monitor.drain().unwrap(), "/dev/null is not a camera");
        std::fs::write("/sys/bus/media/devices/media0/uevent", "add").unwrap();
        assert!(monitor.drain().unwrap());
        assert!(!monitor.drain().unwrap(), "the event was already read");
    }
}
