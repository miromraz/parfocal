# parfocal

A camera stack for phones and embedded boards that run mainline Linux. It talks to the
kernel's Media Controller and V4L2 interfaces directly and does not use libcamera.

**Status on 1 January 2027**

parfocal builds from source, but there is no ready-made phone setup yet. It has run on two phones, the
Samsung Galaxy A52 4G (SM-A525F, `a52q`) and the Google Pixel 4a (`sunfish`, not the 4a 5G). Both need
camera drivers that mainline Linux does not have, and the kernel sources published so far do not match
the kernels tested here. With those drivers alone you get raw capture and pictures made by the GPU.
The hardware noise filter, full-size photos through the image processors and Android's own exposure
control also need firmware, tuning tables or libraries from your own phone. `parfocal-ctl import-stock`
fetches the [tuning tables](docs/stock-tuning.md). The tools for the rest are not published yet.

On the Galaxy A52 the camera apps of our Linux port, A52 Photo and A52 Video, run on this revision.
On 1 January 2027, in a dark room, a 130-second recording in 1080p and a 110-second one in 4K lost no
picture and no sound. The Pixel 4a results are from before the generic raw backend and the shader changes.

The daemon `parfocald` gives the cameras of a Pixel 4a and a
Galaxy A52 4G to apps through PipeWire. On the A52 it has replaced libcamera for desktop apps:
GNOME Snapshot takes photos and records 1080p video with sound from four cameras at about
30 frames per second. On the Pixel, Snapshot 51 streamed from it in a test.
The public profiles leave RAW noise reduction off. Colours are still approximate.
[Measuring your camera](docs/own-tuning.md) explains how to calibrate it with a chart and a flat.
AI assistants wrote most of the code.

| Part | State |
|-|-|
| Qualcomm CAMSS | Current build tested on all five cameras of the Galaxy A52 4G, an earlier one on the Pixel 4a. See [phone results](#tested-on). If a driver lacks the nodes or controls for the image processor, the GPU makes the pictures. Tested without a phone, on recorded media graphs |
| Other raw camera receivers | Single-stream paths on sun6i-csi, imx7-csi, Unicam, rkcif, J721E, R-Car VIN and other CAMSS generations should work under [these conditions](docs/porting.md). Untested on hardware. |
| Virtual drivers | Tested raw capture and restart with vimc, and raw video formats with vivid in QEMU. |
| Image processing with Vulkan (demosaic, white balance, gamma, NV12, YUYV, BGRA) | Works on Adreno 618: on the Galaxy A52, all five cameras ran without a lost frame at 13 to 48 ms per picture, depending on the clock of the GPU. Every raw layout passed on Mesa lavapipe. |
| Exposure, white balance and focus control | Work. On statistics recorded by day, parfocal's [own control](docs/own-control.md) differs from Android's by 0.03 to 0.16 stops on average in photos of the five A52 cameras and by about 1 % in red and blue, 4 % on the front camera. Its focus takes 23 to 28 pictures, Android's 7 to 18 |
| Zoom, tap to focus, exposure and focus lock, manual exposure from apps | Work in Snapshot on the Galaxy A52 |
| Metering modes, locked exposure and white balance, a place of its own to measure the light, and word when the scene under a touch has changed | Work over D-Bus on the Galaxy A52 with Android's own exposure control |
| Noise reduction | The GPU filter needs a noise measurement for the current readout. A scalar version cut temporal noise by 50–61% on five pairs of dark A52 frames. The shader passed on software Vulkan. Adreno speed and daylight detail remain unmeasured |
| PipeWire cameras, several apps per camera, power-down when unused | Work on both phones |
| D-Bus control of manual settings | Works on both phones |
| Torch over D-Bus | Not tried on a phone |
| Merged photos, HDR, night photos and bursts | Work on the Galaxy A52 with the photo processors, the phone's own tuning and a separate program that runs Samsung's libraries. That program is not published. Without it you get a photo of one frame. Merged photos take 1.3 seconds until the file is saved, HDR 2 to 3 and night 3 to 4. A burst has 7 to 11 photos per second, Android's has 10. The ultra-wide camera's lines are straightened |
| HDR video | The front sensor of the Galaxy A52 merges the exposures itself, in 1080p, 720p and square videos with 30 pictures per second and photos beside them. Tested only in a dark room so far, where the sensor has nothing to merge. |
| Android's own exposure, white balance, focus, lens shading and face detection | Work on the Galaxy A52 through a service that runs the phone's own libraries. The service is not published, its protocol is in [control services](docs/control-service.md). Without them parfocal uses its own control and does not look for faces |
| Colour matrices and lens shading | The GPU and Titan IFE can interpolate between two measured lights. The public profiles still need flat fields and chart readings |
| Image processor of the Snapdragon 720G (Titan 170) | Works on all five cameras of the Galaxy A52, with a kernel driver that is not in mainline yet. Uses crop, scaling, black level, lens shading, white balance, colour matrix, gamma and the brightness and focus statistics |
| Its noise and sharpening processor (IPE), with the motion estimator (LRME) | Works for preview and video up to 1920x1088 on all five cameras of the Galaxy A52, and for 3840x2176 on the three large ones, at 30 frames per second. The same for six sizes from 1536x864 to 3264x1840 that Samsung's library for steady video takes. Needs drivers that are not in mainline yet and the phone's own tuning, see [stock tuning](#stock-tuning) |
| Video with 60 frames per second and slow motion | On the Galaxy A52, the main and front cameras deliver 1920x1088 at 60 frames per second. For slow motion they deliver 1280x736, the main camera at 240 and the front camera at 120. Slow motion has no noise reduction by the IPE and uses parfocal's own exposure and focus |
| The two photo processors (BPS and IPE) | Work for full-size photos of a single frame on all five cameras of the Galaxy A52, about 7 per second at 16 megapixels. Same drivers and tuning needed |
| Photos beside a running stream | Work on the Galaxy A52 with these processors, over D-Bus. 0.15 to 0.3 seconds from the request to the picture, and the stream goes on |
| Photos with 64 and 32 megapixels | Work on the main and front cameras of the Galaxy A52, over D-Bus, with 1 to 1.7 seconds from the request to the picture. In little light they are normal photos that the image processor enlarges, as in Android, after 0.3 to 0.45 seconds. Not compared with Android's yet |
| Photos with flash | Works on the main camera of the Galaxy A52, over D-Bus, with Android's own exposure control. Tested with real light on 1 January 2027: photos, 64 MP, and exposure time or gain or both by hand. `auto` stays off in a lit room. If parfocal is killed while the LED is on, the restarted service switches it off after 2.5 s. From the raw data, white balance and lens shading of one recorded Samsung flash photo, parfocal makes the same brightness in all 16 million pixels. Exposure and colour it chooses itself in a dark room are not compared yet |

## Try it

You need Rust 1.85 or newer, libclang, pkgconf and the PipeWire development files. On Debian these are
`libclang-dev`, `pkgconf` and `libpipewire-0.3-dev`. Running it needs a Vulkan driver.

    cargo build --release
    sudo target/release/parfocal-ctl --data data list
    sudo target/release/parfocal-ctl dump-graph

`list` shows each camera with the backend, profile and tuning file it matched. `dump-graph`
shows every entity and link, the active formats of the subdevices and the sensor modes. Both
only read. The user at the screen usually does not need `sudo`, see
[packaging](packaging/README.md).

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

This measures black level and noise from a covered lens and evenly lit paper. It updates
the matching TOML file. See [the calibration guide](docs/own-tuning.md#procedure)
for the other cameras and the two lights needed for colour.

## Tested on

The measurements in this section are from 29 December 2026 or earlier, before the generic raw changes.
The Galaxy A52 has moved to the current revision since.

| Phone | Kernel | Result |
|-|-|-|
| Google Pixel 4a | 7.4.0-sm7150-sunfish-review17 | Both cameras, also at the same time |
| Samsung Galaxy A52 4G | 7.4.0-sm7125-a52q-review27, review32 and review33 | All five cameras, two of them at the same time |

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
that the manufacturer made for each camera. `parfocal-pipeline/src/stock` does the same
calculation. In 555 cases recorded on Android on a Galaxy A52, it gives the same values, bit for
bit. About 32,000 more cases were compared with our own earlier port of the calculation, which shows
that the two ports agree and nothing about Android. Neither set is published.

The tables belong to the manufacturer and are not in this repository. `sudo parfocal-ctl import-stock`
takes them from the Android on your own phone, see [the guide](docs/stock-tuning.md). The result is a
`.tree` file for each use. parfocal looks for them next to the sensor's tuning file,
which is in `/etc/parfocal/tuning` if parfocal came as a Debian package:
`samsung,s5kgw1p.tree`, `samsung,s5kgw1p-video.tree` for recordings,
`samsung,s5kgw1p-video4k.tree` for those in 4K if they have other settings,
`samsung,s5kgw1p-video60.tree` for 60 frames per second, `samsung,s5kgw1p-slow.tree` for slow motion,
`sony,imx616-videohdr.tree` for recordings with merged exposures,
`samsung,s5k3l6xx-supersteady.tree` for 3264x1840, from which a library cuts very steady video,
`samsung,s5kgw1p-photo.tree` for photos, and `samsung,s5kgw1p-photo-full.tree` for those with
all pixels. Without the file, parfocal sets up the first processor (IFE) itself and
leaves out the second (IPE).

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

`crates/parfocal-v4l2/src/abi.rs` is generated. Run `regen-abi.sh` after changing `abi.h`.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Code written with AI assistants is welcome if a person
answers for it.

## License

GPL-3.0-or-later, see [LICENSE](LICENSE).
