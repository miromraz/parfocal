# Publishing a camera

The frontend runs on the thread that calls `dispatch`. Poll `poll_fd()` for
readability, and set a timeout of one frame period while streaming. Keep a
timeout during outages too. The descriptor survives a server restart. PipeWire
may create its own data loop for graph scheduling. The frontend installs no
real-time process callback.

Register the same ID with `Daemon::register` and `Frontend::add_camera`.
Give cameras that need the same hardware a common resource name. A poll loop
can keep the owner and frontend side by side.

```rust,ignore
let mut cameras = Daemon::default();
cameras.register(description.id.clone(), vec!["camss0".into()], backend)?;
let cameras = Rc::new(RefCell::new(cameras));
let owner = cameras.clone();
let mut frontend = PipeWireFrontend::new(move |event| owner.borrow_mut().handle(event))?;
frontend.add_camera(description)?;
```

In parfocald the backend is a `Worker` per camera. Dispatch allocates the
output buffers and polls the worker's socket. The worker polls the driver,
applies controls and prepares CPU access for MemFd frames. If it stops
responding for two seconds, dispatch ends that stream. An ioctl may still be
running. Its camera remains reserved until teardown finishes.

Startup has its own eight-second deadline, with extra time for full-resolution
exposures. Cancelling a start never waits for the driver. A new start on the
same sensor waits within its own deadline for the old job to finish.

* On Format, the synchronous Start handler supplies 3–64 **fresh** output
  DMA-BUFs. Sensor startup can run separately. Eight buffers are a useful
  starting point. The frontend duplicates the descriptors before the callback
  returns, so it can negotiate the actual count. With ALLOC_BUFFERS the
  add_buffer callback supplies those descriptors directly. The sensor's
  Bayer pool is separate.
* Advertise discrete modes the processor can deliver. NV12 has a Y block
  followed by a UV block on the same descriptor at stride times height.
  Both have the same pitch. YUYV, AR24 and XR24 are single blocks. YUV uses
  full-range BT.601 with the sRGB curve, like JPEG. The explicit DMA-BUF modifier is linear. Enable
  `mappable` only for output that `DMA_BUF_IOCTL_SYNC` makes readable. The plain raw variant
  then exports the same memory as MemFd. A consumer can choose to copy.
* Wait for the ISP fence and publish with the capture timestamp in
  `CLOCK_MONOTONIC` nanoseconds. Drop the borrow of `cameras` first. The
  frontend can immediately return a frame during negotiation or when it is
  stale. Reuse an output index only after Released. When no slot is available,
  skip processing the incoming raw frame and keep polling.
* Stop retires all outstanding slots. Cancel any pending work for that
  generation and close the devices. On a capture or publish error, call
  `end_stream` outside the owner borrow. This reports an error on the node,
  removes its links, drops the pool and publishes a new node. A failing
  handler takes this path automatically. Log dispatch errors and continue
  polling. Dispatch retries missing nodes, including an idle node removed
  by the server. A connection reset stops all streams and starts reconnect
  attempts.

## Controls

Each node describes its controls as PropInfo params and takes values for them
in Props. Names, enum values and pixel coordinates are libcamera's, since apps
already use those: `ScalerCrop`, `AfWindows`, `AfMetering`, `AfMode`,
`AfTrigger`, `ExposureTime`, `ExposureTimeMode`, `AnalogueGain`,
`AnalogueGainMode` and `ExposureValue`. Here `AfWindows` selects where to
measure the brightness too, also on cameras with fixed focus. There is no
`LensPosition`, because no lens here is calibrated in dioptres.

The property `api.libcamera.scaler-crop-maximum` gives the coordinates of the
two rectangles. `api.libcamera.af-state` is `scanning`, `focused` or `failed`,
and empty while the camera is off or has no autofocus.

With `ExposureTimeMode` or `AnalogueGainMode` set to manual, the other one stays
automatic. Manual without a value keeps the present one. Setting a mode back to
automatic forgets its value.

The frontend forgets the controls when a stream starts more than two seconds
after the last one ended. A photo keeps the zoom, focus and colours of its
preview that way, and the next app starts without them. Whatever an app sets
before its own stream starts still counts. Settings made over D-Bus stay, and
they win. There, a manual time or gain freezes the other.

1920x1088 exists for video encoders, which work in steps of 16 lines. This
mode keeps 30 frames per second in the dark. The others slow down to 15.

## Shared output

PipeWire 1.4.2 and 1.6.12 fan out one negotiated format and buffer set per
port. A second link must accept that format and transport. One subscription
in the daemon covers all links. Clearing Format after the last disconnect
closes the camera. See `tee_process` in PipeWire's `src/pipewire/impl-port.c`
and `impl_node_process_input`, `pw_stream_dequeue_buffer` and
`pw_stream_queue_buffer` in `src/pipewire/stream.c`.

The tee forwards buffer indices. PipeWire streams increment shared Busy
counts. An asynchronous input can take its reference a cycle late. The
frontend checks for exclusive ownership after two further graph triggers
and skips busy slots. This depends on clients respecting SPA_META_Busy.
The metadata cannot fence an arbitrary client that keeps reading after
returning a buffer.

PipeWire's `impl_port_use_buffers` can replace the buffers without another
Format event. If a removed slot still has a frame outstanding, its new Busy
counter says nothing about the old readers. End the stream and negotiate
fresh memory.

NV12 has two blocks where the client maps the memory, one for each plane. A
client that negotiates the DMA_DRM format gets both planes in one block, with
the usual offset between them. GStreamer's `v4l2h264enc` hands each memory to
the driver as it is, and encoders such as Venus take a single one.

Any frame can be a new client's first. GStreamer's `pipewiresrc` passes the
header PTS to `GstBaseSrc`, which schedules later frames relative to that
first timestamp. If capture backs up during startup, this can leave the client
waiting on fresh frames while the entire pool fills. Renegotiating buffers
preserves that offset. The frontend therefore returns frames already 500 ms
old (the suspend interval) before queueing them. Fresh frames keep their
original timestamps.

A killed process can strand references indefinitely. When all slots remain
pinned for half a second, or for two seconds before the first one comes
back, the frontend asks the server to suspend this one node. The old pool is
discarded and the surviving links renegotiate against fresh memory. Expect a gap and a Stop/Start pair. A client configured to
exit on buffer removal may need to reopen. If suspension itself hangs,
the stream ends 1.5 seconds later. No timeout grants write access to
a busy slot.

## Desktop clients

Replacing a failed node does not guarantee an error or EOS on the old
client. GStreamer's `pipewiresrc` can wait forever for the next frame.
Check `gst-inspect-1.0 pipewiresrc` for `on-disconnect`. Where available,
set `on-disconnect=error` and reopen on error. This also reports buffer
removal during a recoverable suspension. Otherwise monitor node removal
or the camera's D-Bus `Failed(s reason)` signal and use a frame timeout.

Snapshot 51.0 uses Aperture's PipeWire GStreamer provider. Its
`device_provider.rs` and `lib.rs` require Video/Source with plain
video/x-raw or image/jpeg intersecting 0–30 fps. Offer a mapped mode such
as NV12 1280×720 at 30/1. It filters GRAY8-only cameras and names with an
IR word. In `utils.rs` the preference is the largest exact 16:9 mode
at least 640 pixels wide and 480–1080 high, then other fitting modes up to
16:9, then the first mode. I420, BGRx, RGBx, xBGR and xRGB are preferred.
`camera.rs` uses api.libcamera.location and `viewfinder.rs` treats every
location except back as front. The frontend sets that property and
api.libcamera.rotation following PipeWire's libcamera device plugin. The
actual orientation travels as VideoTransform and becomes a GStreamer
image-orientation tag. The application must apply it.

Kamoso 26.12 uses GstDeviceMonitor. Plasma Camera 26.08.2 uses libcamera
directly and cannot use this node through that path. The XDG camera portal
1.22.1 checks media.class Video/Source and media.role Camera. AccessCamera
consults the devices/camera permission for the calling application. After
approval, OpenPipeWireRemote gives it a filtered connection through the
session manager. Run the publisher in the same user's session.

## Private regression test

Build `cargo build -p parfocal-daemon --example pipewire_test_source` and run
`crates/parfocal-daemon/tests/pipewire.sh` from the workspace. An optional
argument names a cross-built executable. The test needs PipeWire, pw-dump, pw-cli,
WirePlumber 0.5, dbus-run-session, GStreamer with pipewiresrc and Python 3.
It runs a private session with the policy profile and no camera monitors.
By default memfds stand in for camera memory and only the mapped path is
tested. With `UDMABUF=1` it uses /dev/udmabuf and also checks explicit
DMA_DRM NV12 import. The example dates the first four synthetic frames two
seconds in the past to reproduce a backlog during another camera's startup.
The test also opens a second pool of the same format and suspends one reader
across several triggers while another keeps receiving frames.

AI assistance was used to develop this frontend and the tests.
