//! Raw buffers stay on the main loop, from add_buffer to remove_buffer.
//! The safe Buffer would requeue on drop, before the ISP has filled that slot.

use super::params::{invalid, Choice};
use parfocal_v4l2::DmaBuf;
use pipewire::{
    properties::PropertiesBox,
    spa::sys::*,
    stream::{Stream, StreamState},
    sys::pw_buffer,
};
use std::{
    io,
    os::fd::{AsFd, AsRawFd},
    ptr,
    sync::atomic::{AtomicU32, Ordering},
    thread,
    time::{Duration, Instant},
};

/// A client that has not looked yet when the next picture comes sees only that one. Slow motion has
/// 4.2 ms from one to the next.
const APART: Duration = Duration::from_micros(2500);
const SUSPEND_AFTER: Duration = Duration::from_millis(500);
/// The same for the first picture, which a recorder may keep until its encoder runs. Suspended, it starts over.
const STARTING: Duration = Duration::from_secs(2);
const SUSPENDS: Duration = Duration::from_millis(1500);
/// The camera goes on for so long while its clients pause, like WirePlumber's own limit.
const IDLE: Duration = Duration::from_secs(5);

struct Slot {
    memory: DmaBuf,
    raw: *mut pw_buffer,
    dequeued: bool,
    sent: Option<u64>,
    busy: *mut u32,
}

impl Slot {
    fn holders(&self) -> u32 {
        if self.busy.is_null() {
            return 0;
        }
        // SAFETY: add_buffer found the aligned shared count, remove_buffer clears it.
        unsafe { AtomicU32::from_ptr(self.busy) }.load(Ordering::Acquire)
    }
}

pub(super) struct Pool {
    choice: Choice,
    slots: Vec<Slot>,
    cycle: u64,
    last_frame: Instant,
    stalled: Option<Instant>,
    returned: bool,
    suspending: bool,
    idle: Option<Instant>,
}

impl Pool {
    pub fn new(choice: Choice, buffers: Vec<DmaBuf>) -> io::Result<Self> {
        if !(3..=64).contains(&buffers.len()) || buffers.iter().any(|b| b.size() < choice.mode.format.size as usize) {
            return Err(invalid());
        }
        let slots = buffers
            .into_iter()
            .map(|memory| Slot { memory, raw: ptr::null_mut(), dequeued: false, sent: None, busy: ptr::null_mut() })
            .collect();
        Ok(Self {
            choice,
            slots,
            cycle: 0,
            last_frame: Instant::now(),
            stalled: None,
            returned: false,
            suspending: false,
            idle: None,
        })
    }

    pub fn add(&mut self, raw: *mut pw_buffer) -> io::Result<()> {
        // use_buffers can replace Busy without a Format change. Old readers still have the memory.
        if self.slots.iter().any(|s| s.raw.is_null() && s.sent.is_some()) {
            return Err(io::Error::other("PipeWire replaced buffers still in use"));
        }
        let slot = self.slots.iter_mut().find(|s| s.raw.is_null()).ok_or_else(invalid)?;
        let f = self.choice.mode.format;
        // SAFETY: add_buffer supplies a live pw_buffer and writable SPA descriptors
        // for the negotiated blocks. The fds stay owned by the pool.
        unsafe {
            let buffer = &mut *(*raw).buffer;
            if buffer.n_datas != self.choice.planes() {
                return Err(invalid());
            }

            for i in 0..buffer.n_metas {
                let meta = &*buffer.metas.add(i as usize);
                if meta.type_ == SPA_META_Busy && meta.size as usize >= size_of::<spa_meta_busy>() {
                    slot.busy = ptr::addr_of_mut!((*meta.data.cast::<spa_meta_busy>()).count);
                }
            }
            if slot.busy.is_null() {
                return Err(io::Error::other("no SPA_META_Busy on camera buffer"));
            }
            for i in 0..buffer.n_datas {
                let data = &mut *buffer.datas.add(i as usize);
                data.type_ = self.choice.data_type();
                data.fd = slot.memory.as_fd().as_raw_fd().into();
                data.flags = SPA_DATA_FLAG_READABLE;
                if !self.choice.dma {
                    data.flags |= SPA_DATA_FLAG_MAPPABLE;
                }
                data.mapoffset = 0;
                data.maxsize = f.size;
                data.data = ptr::null_mut();
                let (offset, size) = self.choice.block(i);
                *data.chunk = spa_chunk { offset, size, stride: f.stride as i32, flags: 0 };
            }
        }
        slot.raw = raw;
        Ok(())
    }

    pub fn remove(&mut self, raw: *mut pw_buffer) {
        if let Some(slot) = self.slots.iter_mut().find(|s| s.raw == raw) {
            slot.raw = ptr::null_mut();
            slot.busy = ptr::null_mut();
            slot.dequeued = false;
        }
    }

    pub fn collect(
        &mut self,
        stream: &Stream,
        core: &pipewire::core::CoreRc,
        mut release: impl FnMut(u32) -> io::Result<()>,
    ) -> io::Result<()> {
        if stream.state() != StreamState::Paused {
            self.idle = None;
        } else if self.idle.get_or_insert_with(Instant::now).elapsed() > IDLE && !self.suspending {
            suspend(core, stream.node_id())?;
            self.suspending = true;
        }
        for _ in 0..self.slots.len() {
            // SAFETY: store only a non-null result from this stream. remove_buffer
            // invalidates the slot before the main loop can publish again.
            let raw = unsafe { stream.dequeue_raw_buffer() };
            if raw.is_null() {
                if io::Error::last_os_error().raw_os_error() == Some(libc::EBUSY) {
                    continue;
                }
                break;
            }
            let slot = self.slots.iter_mut().find(|s| s.raw == raw).ok_or_else(invalid)?;
            slot.dequeued = true;
        }
        // Async links read the previous cycle. On 1.6 the driver can dequeue
        // before a reader even increments Busy. Cross the next cycle, then
        // require the producer's own reference to be the only remaining one.
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if slot.dequeued && slot.sent.is_some_and(|cycle| self.cycle - cycle >= 2) && slot.holders() == 1 {
                if !self.choice.dma {
                    slot.memory.end_read().map_err(io::Error::other)?;
                }
                slot.sent = None;
                self.returned = true;
                release(i as u32)?;
            }
        }
        if self.slots.iter().all(|slot| slot.sent.is_some()) {
            let since = self.stalled.get_or_insert_with(Instant::now);
            let patience = if self.returned { SUSPEND_AFTER } else { STARTING };
            if since.elapsed() > patience + SUSPENDS {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "all camera buffers pinned"));
            }
            if !self.suspending && since.elapsed() > patience {
                let slots =
                    self.slots.iter().map(|s| format!("{}/{}", s.sent.map_or(0, |n| self.cycle - n), s.holders()));
                eprintln!(
                    "parfocald: node {}: taking back all buffers, age/holders {}",
                    stream.node_id(),
                    slots.collect::<Vec<_>>().join(" ")
                );
                suspend(core, stream.node_id())?;
                self.suspending = true;
            }
            if !self.suspending && self.last_frame.elapsed() > Duration::from_millis(50) {
                trigger(stream)?;
                self.cycle += 1;
                self.last_frame = Instant::now();
            }
        } else {
            self.stalled = None;
        }
        Ok(())
    }

    /// False if the caller can immediately reuse the slot.
    pub fn send(&mut self, stream: &Stream, index: u32, sequence: u32, pts: i64, rotation: u32) -> io::Result<bool> {
        // This holds up the main loop, a timer would not.
        thread::sleep(APART.saturating_sub(self.last_frame.elapsed()));
        let slot = self.slots.get_mut(index as usize).ok_or_else(invalid)?;
        if slot.sent.is_some() {
            return Err(io::ErrorKind::ResourceBusy.into());
        }
        if !slot.dequeued || stream.state() != StreamState::Streaming {
            return Ok(false);
        }
        // A new pipewiresrc schedules every frame relative to the first PTS it sees. After a stale one it
        // holds fresh buffers past suspend. Any frame can be a new client's first.
        // SAFETY: the live stream uses CLOCK_MONOTONIC, like the capture timestamps.
        let now = unsafe { pipewire::sys::pw_stream_get_nsec(stream.as_raw_ptr()) } as i64;
        if now.saturating_sub(pts) >= SUSPEND_AFTER.as_nanos() as i64 {
            return Ok(false);
        }
        if !self.choice.dma {
            slot.memory.begin_read().map_err(io::Error::other)?;
        }
        // SAFETY: exclusive dequeue from this stream. The metadata array is valid
        // until queue_buffer. Check each payload size before writing it.
        unsafe {
            let buffer = &*(*slot.raw).buffer;
            for i in 0..buffer.n_metas {
                let meta = &*buffer.metas.add(i as usize);
                match meta.type_ {
                    kind if kind == SPA_META_Header && meta.size as usize >= size_of::<spa_meta_header>() => {
                        let header = &mut *meta.data.cast::<spa_meta_header>();
                        header.seq = sequence.into();
                        header.pts = pts;
                        header.dts_offset = 0;
                        header.flags = 0;
                    }
                    kind if kind == SPA_META_VideoTransform
                        && meta.size as usize >= size_of::<spa_meta_videotransform>() =>
                    {
                        // The mounting rotation counts clockwise, the transform counterclockwise, as in
                        // PipeWire's libcamera plugin.
                        (*meta.data.cast::<spa_meta_videotransform>()).transform = (360 - rotation % 360) / 90 % 4;
                    }
                    _ => {}
                }
            }
            (*slot.raw).size = 1;
            let result = pipewire::sys::pw_stream_queue_buffer(stream.as_raw_ptr(), slot.raw);
            if result < 0 {
                return Err(io::Error::from_raw_os_error(-result));
            }
        }
        slot.dequeued = false;
        self.cycle += 1;
        self.last_frame = Instant::now();
        slot.sent = Some(self.cycle);
        trigger(stream)?;
        Ok(true)
    }
}

/// The server can stop the node before it says so. If nothing starts it again, the pool's own timeout applies.
fn trigger(stream: &Stream) -> io::Result<()> {
    // SAFETY: the stream is live.
    match unsafe { pipewire::sys::pw_stream_trigger_process(stream.as_raw_ptr()) } {
        res if res < 0 && res != -libc::EIO => Err(io::Error::from_raw_os_error(-res)),
        _ => Ok(()),
    }
}

/// A killed client can strand every Busy reference. Retire the entire pool
/// through the server, preserving links. Never clear another client's count.
fn suspend(core: &pipewire::core::CoreRc, node_id: u32) -> io::Result<()> {
    use pipewire::{
        spa::{spa_interface_call_method, sys as spa_sys},
        sys,
    };
    let registry = core.get_registry_rc().map_err(io::Error::other)?;
    let command = spa_command {
        pod: spa_pod { size: size_of::<spa_command_body>() as u32, type_: SPA_TYPE_Object },
        body: spa_command_body {
            body: spa_pod_object_body { type_: SPA_TYPE_COMMAND_Node, id: SPA_NODE_COMMAND_Suspend },
        },
    };
    // SAFETY: bind the output's own global id as a Node. Its method table
    // accepts a complete SPA node command and marshals it before returning.
    // pipewire-rs lacks Node::send_command. Destroy the temporary proxy once.
    unsafe {
        let proxy = spa_interface_call_method!(
            registry.as_raw_ptr(),
            sys::pw_registry_methods,
            bind,
            node_id,
            c"PipeWire:Interface:Node".as_ptr(),
            sys::PW_VERSION_NODE,
            0
        );
        if proxy.is_null() {
            return Err(io::Error::last_os_error());
        }
        let res = spa_interface_call_method!(proxy, sys::pw_node_methods, send_command, &command);
        sys::pw_proxy_destroy(proxy.cast());
        if res < 0 {
            return Err(io::Error::from_raw_os_error(-res));
        }
    }
    Ok(())
}

/// Camera ticks are irregular. Use monotonic time across suspend and renegotiation.
pub(super) fn camera_clock(id: u32, area: *mut libc::c_void, size: u32) {
    if id == SPA_IO_Clock && !area.is_null() && size as usize >= size_of::<spa_io_clock>() {
        // SAFETY: SPA_IO_Clock supplies the driver's writable clock during set_io.
        unsafe {
            (*area.cast::<spa_io_clock>()).flags |= SPA_IO_CLOCK_FLAG_NO_RATE;
        }
    }
}

pub(super) fn update_properties(stream: &Stream, properties: &PropertiesBox) {
    // SAFETY: the stream is live and copies the strings.
    unsafe { pipewire::sys::pw_stream_update_properties(stream.as_raw_ptr(), properties.dict().as_raw_ptr()) };
}

pub(super) fn stream_error(stream: &Stream) {
    // SAFETY: the proxy is live. The fixed format has no arguments. The
    // safe wrapper requires a mutable Stream, unavailable through StreamRc.
    unsafe {
        pipewire::sys::pw_stream_set_error(stream.as_raw_ptr(), -libc::EIO, c"Camera stream failed".as_ptr());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_buffers_without_format_retires_sent_memory() {
        let mode = crate::output_modes(&[(128, 64)])[1];
        let file = std::fs::File::open("/proc/self/exe").unwrap();
        let memory = DmaBuf::from_fd(file.into()).unwrap();
        let buffers = (0..3).map(|_| memory.try_clone().unwrap()).collect();
        let mut pool = Pool::new(Choice { mode, dma: false }, buffers).unwrap();
        // SAFETY: initialise the fields that add_buffer uses below.
        let (mut raw, mut spa, mut busy, mut meta, mut data, mut chunk): (
            pw_buffer,
            spa_buffer,
            spa_meta_busy,
            spa_meta,
            spa_data,
            spa_chunk,
        ) = unsafe { std::mem::zeroed() };
        raw.buffer = &mut spa;
        spa.n_datas = 1;
        spa.datas = &mut data;
        data.chunk = &mut chunk;
        spa.n_metas = 1;
        spa.metas = &mut meta;
        meta.type_ = SPA_META_Busy;
        meta.size = size_of::<spa_meta_busy>() as u32;
        meta.data = ptr::from_mut(&mut busy).cast();
        pool.add(&mut raw).unwrap();
        let count = unsafe { AtomicU32::from_ptr(ptr::addr_of_mut!(busy.count)) };
        count.store(2, Ordering::Release);
        assert_eq!(pool.slots[0].holders(), 2);
        pool.slots[0].sent = Some(1);
        pool.remove(&mut raw);
        assert_eq!(pool.slots[0].holders(), 0);
        assert!(pool.add(&mut raw).is_err());
    }
}
