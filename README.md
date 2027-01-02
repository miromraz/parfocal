# parfocal

A camera stack for phones and embedded boards that run mainline Linux. It talks to the
kernel's Media Controller and V4L2 interfaces directly and does not use libcamera.

**Status on 1 January 2027**

You can build parfocal, but you cannot repeat the phone results from published sources yet. Both phones
need camera drivers that mainline Linux does not have, and the kernel sources published so far do not match
the kernels tested here.

- **Samsung Galaxy A52 4G** (SM-A525F, `a52q`): parfocal has replaced libcamera here. GNOME Snapshot takes
  photos and records 1080p video with sound from four cameras at about 30 frames per second. On 1 January 2027,
  in a dark room, our own app recorded 130 seconds in 1080p and 110 seconds in 4K without losing picture or
  sound. That app is not published yet.
- **Google Pixel 4a** (`sunfish`, not the 4a 5G): on 1 January 2027 a trial app took 12-megapixel photos and
  recorded 1080p at 30 and 60 frames per second, 4K at 30, and slow motion at 120 and 240. The app and its
  control service are not published. The phone's normal camera app still uses libcamera.
- **Other boards**: the generic path has only seen virtual drivers and the sensors' test bars on a Galaxy A40, see
  [porting](docs/porting.md).

With the camera drivers alone you get raw capture and pictures made by the GPU, with approximate colours and no
noise reduction. The hardware noise filter and full-size photos through the image processors also need Qualcomm's
camera firmware from your own phone and [files that parfocal makes](docs/processor-files.md). Samsung's tuning tables
are optional on the Galaxy A52. Flash and Android's own exposure control need helper programs that
are not published. Nobody has installed all of this on a fresh system yet.

AI assistants wrote most of the code.

| Part | State |
|-|-|
| Qualcomm CAMSS | Runs all five cameras of the Galaxy A52 4G and both of the Pixel 4a, see [phone results](#tested-on). If a driver lacks the nodes or controls for the image processor, parfocal uses the GPU. That switch was tested only on recorded media graphs |
| Other raw camera receivers | Single-stream paths on sun6i-csi, imx7-csi, Unicam, rkcif, J721E, R-Car VIN and other CAMSS generations should work under [these conditions](docs/porting.md). None of these has been tested on hardware. On a Galaxy A40 (Exynos 7885) with its own kernel driver, GNOME Snapshot took photos of the test bars from both rear sensors this way |
| Virtual drivers | Tested raw capture and restart with vimc, and raw video formats with vivid in QEMU. |
| Image processing with Vulkan (demosaic, white balance, gamma, NV12, YUYV, BGRA) | Works on Adreno 618: on the Galaxy A52, all five cameras ran without a lost frame at 13 to 48 ms per picture, depending on the clock of the GPU. Every raw layout passed on Mesa lavapipe. |
| Exposure, white balance and focus control | Work. On statistics recorded by day, parfocal's [own control](docs/own-control.md) differs from Android's by 0.03 to 0.16 stops on average in photos of the five A52 cameras and by about 1 % in red and blue, 4 % on the front camera. Its focus takes 23 to 28 pictures, Android's 7 to 18 |
| Zoom, tap to focus, exposure and focus lock, manual exposure from apps | Work in Snapshot on the Galaxy A52 |
| Metering modes, exposure and white balance lock, measuring light at a chosen point, and a signal when the scene there changes | Work over D-Bus on the Galaxy A52 with Android's own exposure control |
| Noise reduction | The GPU filter needs a noise measurement for the current readout. A scalar version cut temporal noise by 50–61% on five pairs of dark A52 frames. The shader passed on software Vulkan. Adreno speed and daylight detail remain unmeasured |
| PipeWire cameras, several apps per camera, power-down when unused | Work on both phones |
| D-Bus control of manual settings | Works on both phones |
| Torch over D-Bus | Not tried on a phone |
| Merged photos, HDR, night photos and bursts | On the Galaxy A52, parfocal [merges](docs/own-tuning.md#merged-photos) 3 or 5 equal frames itself in little light, in 0.4 to 1.4 seconds while the viewfinder goes on, and for the night mode up to 12 in 1.2 to 2.5 seconds. A photo asked for with the first picture of the stream waits up to 1.5 seconds for the exposure. Its [HDR photos](docs/own-tuning.md#hdr-photos) take 1 to 1.9 seconds, `auto` makes one when the picture has white and dark parts, and they were only tried on a lamp in a dark room. Neither is compared with Android's yet. Android's ways and its choice of frames need a separate program that runs Samsung's libraries and is not published. With it, until the file is saved, merged photos take 1.3 seconds, HDR 2 to 3 and night 3 to 4. Bursts reach 7 to 11 photos per second, Android's 10 |
| HDR video | The front sensor of the Galaxy A52 merges the exposures itself, in 1080p, 720p and square videos with 30 pictures per second and photos beside them. Tested only in a dark room so far, where the sensor has nothing to merge. |
| Android's own exposure, white balance, focus, lens shading and face detection | Work on the Galaxy A52 through a service that runs the phone's own libraries. The service is not published, its protocol is in [control services](docs/control-service.md). Without them parfocal uses its own control and does not look for faces |
| Colour matrices and lens shading | The GPU and Titan IFE can interpolate between two measured lights. The public profiles still need flat fields and chart readings. On the A52, all cameras but the depth camera have a simple lens falloff, and the main and ultra-wide cameras one matrix fitted on photos |
| Image processor of the Snapdragon 720G (Titan 170) | Works on all five cameras of the Galaxy A52, with a kernel driver that is not in mainline yet. Uses crop, scaling, black level, lens shading, white balance, colour matrix, gamma and the brightness and focus statistics |
| Its noise and sharpening processor (IPE), with the motion estimator (LRME) | Works for preview and video up to 1920x1088 on all five cameras of the Galaxy A52, and for 3840x2176 on the three large ones, at 30 frames per second. The same for six sizes from 1536x864 to 3264x1840 that Samsung's library for steady video takes. Needs drivers that are not in mainline yet, and [files that parfocal makes](docs/processor-files.md). Uses the phone's [stock tuning](#stock-tuning) or [our own settings](docs/own-tuning.md#own-settings-for-bps-and-ipe) |
| Video with 60 frames per second and slow motion | On the Galaxy A52, the main and front cameras deliver 1920x1088 at 60 frames per second. For slow motion they deliver 1280x736, the main camera at 240 and the front camera at 120. Slow motion has no noise reduction by the IPE and uses parfocal's own exposure and focus |
| The two photo processors (BPS and IPE) | Work for full-size photos of a single frame on all five cameras of the Galaxy A52, about 7 per second at 16 megapixels. Same drivers and files needed |
| Photos beside a running stream | Work on the Galaxy A52 with these processors, over D-Bus. 0.15 to 0.3 seconds from the request to the picture, and the stream goes on |
| Photos with 64 and 32 megapixels | Work on the main and front cameras of the Galaxy A52, over D-Bus, with 1 to 1.7 seconds from the request to the picture. In little light they are normal photos that the image processor enlarges, as in Android, after 0.3 to 0.45 seconds, or 1.2 to 2.2 if parfocal merges them itself. [Compared](docs/own-tuning.md#photos-with-64-and-32-megapixels) with Android's settings on raw frames, not with Android's own photos |
| Photos with flash | Work on the main camera of the Galaxy A52, over D-Bus, with Android's own exposure control. Tested on 1 January 2027, also with exposure time or gain set by hand. 64 MP flash photos are enlarged from normal ones. `auto` does not fire in a lit room. If parfocal is killed while the LED is on, the LED stays on until the service restarts, about 2.5 seconds later. Exposure and colour in a dark room are not compared with Android's yet |

## Try it

You need Rust 1.85 or newer, libclang, pkgconf and the PipeWire development files. On Debian these are
`libclang-dev`, `pkgconf` and `libpipewire-0.3-dev`. Running it needs a Vulkan driver.

    cargo build --release
    sudo target/release/parfocal-ctl --data data list
    sudo target/release/parfocal-ctl dump-graph

`list` shows each camera with the backend, profile and tuning file it matched. `dump-graph`
shows every entity and link, the active formats of the subdevices and the sensor modes. Both
only read. Without `sudo`, your user needs access to the media, video and subdevice nodes.

For the next step install the [device rules](packaging/README.md#install-without-a-package), so that your user
may open the cameras, the GPU and the DMA heap. Close other camera programs.

    target/release/parfocald --data data

This publishes the cameras in your PipeWire session until you stop it. Then open Snapshot,
or run `gst-launch-1.0 pipewiresrc ! videoconvert ! autovideosink`.
[packaging](packaging/README.md) has the systemd service, the device rules, the D-Bus
interface, a Debian package and how to switch between parfocal and libcamera.

    sudo target/release/parfocal-ctl --data data capture-raw --device "Main Camera" --frames 5 --out raw

This saves each frame as the sensor sent it (`.bin`), its settings (`.toml`) and a `.dng`
for raw converters. It reports the time, sequence number and lost frames. `--device` takes
a label or id from `list`. `--full` uses the largest sensor mode. Exposure and gain stay
where the driver has them unless you set them, see `parfocal-ctl --help`. The driver shortens
an exposure that does not fit into the frame time, and choosing the sensor mode can already
do that.

The `.dng` writer does not embed colour matrices. Raw converters need a separate profile.

For calibration, stop other camera clients and work on a writable copy of `data`.

    target/release/parfocal-ctl --data data calibrate-noise --device "Main Camera"

This measures black level and noise from a covered lens and evenly lit paper, and updates the matching
TOML file. It needs a 10-bit sensor with a profile. Nobody has completed the procedure on a phone yet. See
[the calibration guide](docs/own-tuning.md#procedure) for the other cameras and the two lights needed for colour.

## Tested on

The measurements in this section are from 29 December 2026 or earlier. Both phones have run newer builds
since, the Pixel 4a on kernel 7.4.0-sm7150-sunfish-loom17.

| Phone | Kernel | Result |
|-|-|-|
| Google Pixel 4a | 7.4.0-sm7150-sunfish-review17 | Both cameras, also at the same time |
| Samsung Galaxy A52 4G | 7.4.0-sm7125-a52q-review27, review32, review33 and review34 | All five cameras, two of them at the same time. The pairs main and ultra-wide, and main and front, recorded 1920x1088 together on 2 January 2027 with newer camera drivers that are not published yet |

On 29 December 2026 `parfocald` delivered every frame that the sensors sent in runs of 25 to
130 frames, at 1280x720 and 1920x1080. It used 7 to 8% of one processor core. The GPU needed
6 to 29 ms per 1280x720 picture. All camera devices were closed 0.1 seconds after the last
app stopped.

With the image processor of the A52 the GPU only scales and converts the finished picture:
0.7 ms at 1440x1080 instead of 8 to 28 ms, and 1.5 to 3.5 ms at 1920x1080. The first picture
of the main camera comes after 1.1 instead of 2 seconds. Fine noise is higher, up to twice as
much on the front camera, because the sensor no longer averages neighbouring pixels.

Raw capture ran at 30 frames per second on every camera and also delivered the largest modes:
4032x3024 and 3280x2464 on the Pixel, and 9248x6936 (main), 6528x4896 (front), 4000x3000
(ultrawide) and 2600x1944 (depth, macro) on the Galaxy A52.

Known limits:

- The main camera of the A52 needs one to two seconds to start. Its driver sends about 2000 register
  writes one by one.
- The ultrawide and macro cameras of the A52 share a receiver, so only one of them can run.
- An app gets no error when its camera fails, for example because a driver hangs. Its picture
  stands still until it opens the camera again. GStreamer's `pipewiresrc` has
  `on-disconnect=error` for this, and D-Bus clients get a `Failed` signal.
- In the dark the frame rate drops to 15 per second, also for apps that asked for 30. The sizes for
  recordings keep their rate.
- parfocal and libcamera cannot use the same phone's cameras at the same time. Whichever comes
  second gets an error.
- Plasma Camera 26.08 uses libcamera directly and does not see PipeWire cameras.

## Crates

| Crate | Purpose |
|-|-|
| `parfocal-v4l2` | Safe wrappers for the media, subdevice, video, DMA-BUF and request ioctls |
| `parfocal-discovery` | Media graph, device tree matching, profiles, hotplug events |
| `parfocal-pipeline` | `PipelineBackend` and `HardwareIspBackend` traits, generic raw capture, Qualcomm CAMSS and its Titan 170 image processor |
| `parfocal-softisp` | `SoftIsp` trait and its Vulkan compute implementation |
| `parfocal-3a` | Exposure, white balance and focus control, tuning file format |
| `parfocal-daemon` | `parfocald` with its PipeWire and D-Bus sides, and `parfocal-ctl` |

## Profiles

`data/platforms/*.toml` holds three kinds of rule:

- `[[bridge]]` picks a backend by the camera interface's `compatible`. Devices without a
  device tree node, such as USB cameras, match by driver name.
- `[platform]` names a board and its flash LED.
- `[[module]]` sets the label, tuning file and corrections for a sensor.

Module rules are tried in this order: board and sensor, SoC and sensor, family and sensor,
sensor alone. Each setting comes from the first rule that has it. A sensor without any
tuning gets the built-in generic settings. Without a bridge rule, parfocal looks for
a raw path from each sensor through the media graph. See [porting](docs/porting.md)
for the commands, supported layouts and defaults.

The lens moves only within the `lens` range of the tuning file, because a motor can reach
further than its lens. Without that range there is no focus control.

Identical sensors need an `at` selector with an `of_node` ending, an `i2c_address` or a
`csiphy` number. The Galaxy A52 has two GC5035 sensors on one bus.

Facing and rotation come from the device tree. A profile should set them only to correct
a wrong value.

## Stock tuning

Android's camera software computes the settings of the Titan 170 image processors from tables
that the manufacturer made for each camera. `crates/parfocal-pipeline/src/stock` does the same
calculation. In 555 cases recorded on Android on a Galaxy A52, it gives the same values, bit for
bit. About 32,000 more cases were compared with our own earlier port of the calculation, which shows
that the two ports agree and nothing about Android. Neither set is published.

The tables belong to the manufacturer and are not in this repository. On the Galaxy A52 4G,
`sudo target/release/parfocal-ctl --data data import-stock` takes them from the Android on your own phone, see
[the guide](docs/stock-tuning.md). There is no import for the Pixel 4a yet. The result is a `.tree` file for
each sensor and use, such as `samsung,s5kgw1p.tree` for the viewfinder and `samsung,s5kgw1p-photo.tree` for
photos. parfocal looks for them next to the sensor's tuning file, which is in `/etc/parfocal/tuning` if
parfocal came as a Debian package. Without the file, parfocal sets up the first processor (IFE) itself. For the
five cameras of the Galaxy A52 it also has [settings of its own](docs/own-tuning.md#own-settings-for-bps-and-ipe)
for the other two (BPS and IPE). Their colours are still weaker than Android's in some light, and 4K on the
front camera still needs the `.tree` files. On other phones the two stay off.

A tuning file can also have an `[exposure]` plan: how time and gain take turns, and how bright
the picture should be in which light. Android trades noise for sharper motion there, so parfocal
follows the plan only while the noise filters run.

With the RAW filter off, in a dark room at 720p, fine noise in the flattest parts of the picture was 0.1 to 1.6 with
stock tuning and 0.7 to 1.8 with GPU processing. Only the macro camera got noisier, because its
plan exposes for 50 instead of 66 ms. In room light, full-size photos had 0.3 to 1.0 with the photo
processors and 0.9 to 3.9 with GPU processing.

Small tables of the image processors themselves, such as the meaning of the gain codes, were
[measured on the chip](docs/titan170-tables.md).

The correction of the lens shading in photos was checked with seven photos recorded on Android,
from the main, ultra-wide, front and macro cameras. All 1024 values are equal in each of them.

On 31 December 2026 the main and macro cameras photographed the same daylight scene with both
systems. Brightness differed by at most 0.1 stops, grey parts by at most 3.3 % in red and blue.
Clips of the main camera were 0.09 stops brighter in 1080p and up to 0.15 in 4K. With the exposure
that Android uses for a photo, 1/50 s, detail and noise of the main camera's photos were within
about 10 %. In that light the viewfinder can run at 1/100 s with twice the gain. Photos of several
frames took that exposure until this comparison, and now take the one for photos. The ultra-wide
camera and photos with high dynamic range have not been compared this way.

## What the kernel has to provide

- Subdevice nodes and a raw capture node on the same media graph. The specialized
  phone backend uses a `[[bridge]]` rule to match the interface. The Galaxy A52's
  SM7125 uses `qcom,sc7180-camss`. The `qcom,sc7180-camss` and `qcom,sm7150-camss` drivers
  are in the phone kernels. Mainline had neither on 20 December 2026.
- `lens-focus` on the sensor node. Without it or without a `lens` range in the tuning file,
  parfocal treats the camera as fixed focus.
- `orientation` and `rotation` on the sensor node.
- For settings that apply to an exact frame: Request API support in the capture driver.
  CAMSS reports none on either phone, so settings are written directly to the sensor.

Not measured yet: colour matrices and lens shading for every sensor, the control delays of the
IMX363 and the gain delay of the IMX355. The files in `data/tuning/` leave them out. A missing
delay counts as two frames. `parfocal-ctl measure-delays --device Rear` measures it and needs a
bright, steady scene.

## Tests

`cargo test` needs no camera. It runs discovery on media graphs recorded from both phones. The
image tests need a Vulkan driver, for which Mesa's lavapipe is enough, and the D-Bus tests need
`dbus-daemon`. To add a device, record its graph with `parfocal-ctl dump-graph --raw`.

`crates/parfocal-daemon/tests/pipewire.sh` checks the PipeWire side with a test source instead
of a camera.

`crates/parfocal-v4l2/tests/vm/run.sh` runs the remaining tests in a VM on the kernel's
`vivid` and `vimc` drivers. They cover streaming, DMA-BUF export, requests, links,
hotplug, raw format negotiation and restarting both vimc sensors.

The `tests/hardware.rs` programs of `parfocal-pipeline` and `parfocal-daemon` run on a phone. They
start the cameras, alone and together, and check for lost frames and for a clean restart.

`crates/parfocal-v4l2/src/abi.rs` is generated. Run `crates/parfocal-v4l2/regen-abi.sh` after changing `abi.h` beside it.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Code written with AI assistants is welcome if a person
answers for it.

## License

GPL-3.0-or-later, see [LICENSE](LICENSE).
