# Running parfocald

Use the user service on a desktop or phone. It publishes the cameras in the
same PipeWire session as the apps and camera portal. Choose only one service
per machine.

## Debian package

`debian/` makes a package for Debian 13. Debian's own crates are too old for parfocal, so the build
uses the versions of `Cargo.lock` from the directory `vendor`, without a network:

    debian/rules vendor                # once, with a network. `orig` also makes the source tarballs
    dpkg-buildpackage -us -uc -b

To build for phones on a PC, add `-aarm64 -Pcross,nocheck` and install `crossbuild-essential-arm64` and
`libc6-dev:arm64` first.

After the installation apps get their cameras from parfocald. A camera that it does not publish
stays with libcamera or V4L2. To choose, as the user of the session:

    parfocal-ctl use libcamera
    parfocal-ctl use parfocal

This takes effect at once and lasts. The cameras of libcamera come back within five seconds, also when
you remove the package. Your choice is a link in `~/.config/systemd/user`, which no package may delete.
Permissions for devices that logind has already given last until the next restart.

`sudo parfocal-ctl import-stock` takes Android's tuning from your phone, see `docs/stock-tuning.md`. It goes
into `/etc/parfocal/tuning`, where you can also put your own. Upgrades never touch files
that the package did not bring, and ask before they replace one that you changed. Both stay when you
remove the package, and your own files even when you purge it.

On the Galaxy A52 the installation also writes what the driver of the photo and video processors loads into
`/usr/lib/firmware/qcom/sm7125`, see `docs/processor-files.md`. Files that exist stay as they are, and these stay when you
remove the package. The firmware `CAMERA_ICP.elf` has to come from your phone.

## Install without a package

Build and stage from the workspace root with Rust 1.85 or newer. Cargo installs executables
alone, so the make target also installs the profiles, units, activation file, device rules and
WirePlumber script.

    cargo build --locked --release -p parfocal-daemon
    make -C packaging install SESSION_DBUS=1 DESTDIR="$PWD/stage"

Use an empty staging directory. Set `SESSION_DBUS=1` only for a session
package built with the `dbus` feature (enabled by default). For a system
appliance or a build with `--no-default-features`, omit that make option to
leave out session activation.

For a cross build pass an absolute `BINDIR` pointing to the target's release
directory. Install the staged tree under `/` through the package manager.
Run `systemd-sysusers` and reload the udev rules at install time. Reboot or
replug the devices to apply the rules. Logind gives the active seat access
to video, subdevice, media and DRM render nodes, and to `/dev/dma_heap/system`.
Without that one, the noise filter of Qualcomm's image processor stays off.

The torch needs separate permission because sysfs attributes have no seat
ACL. `91-parfocal-torch.rules` runs after both `72-feedbackd.rules` and
Debian's `90-feedbackd.rules`. LEDs marked for feedbackd stay with its
group. For other LEDs the rule grants the `parfocal-torch` group write
access only to `brightness`, `flash_brightness`, `flash_timeout` and
`flash_strobe` on `white:flash` and `white:torch`. Photos with flash need all four.
After udev has settled, check the final group and mode with
`ls -l /sys/class/leds/white:*/{brightness,flash_*}` and membership with `id -nG`. Add only
users who need the torch to that group and start a fresh login session.
This group permission continues while the seat is inactive.

## WirePlumber 0.5

WirePlumber publishes cameras of its own through libcamera and V4L2. `wireplumber/parfocal.lua` takes
those away that parfocald publishes too, as soon as they appear, and gives them back five seconds after
parfocald's have gone. It compares the sensor's device tree node with libcamera's name, and the device
numbers of the video nodes with those of V4L2. Everything else stays, such as USB cameras.
WirePlumber loads it in the profiles `main` and `video-capture` and those that inherit them, at its next start.

libcamera and parfocald lock the media device while a camera runs, so close other camera users first.

    systemctl --user daemon-reload
    systemctl --user restart wireplumber.service
    systemctl --user enable --now parfocald.service

For a system-wide PipeWire appliance, use the system unit instead. The
dynamic service user needs the `video` and `render` groups and access to
`/run/pipewire/pipewire-0`. Set `PIPEWIRE_RUNTIME_DIR` and adjust supplementary
groups in a unit override if the server uses another directory or socket
group. Run `systemctl enable --now parfocald.service` after restarting that
WirePlumber instance. The appliance
publishes video without a desktop bus. It exposes no system-bus controls.

## Session D-Bus API

The service and root interface are `local.parfocal.Parfocal1` at
`/local/parfocal/Parfocal1`. The local prefix avoids claiming a public domain.
Session clients can control all published cameras and the torch. The
activation file starts the same user unit. Neither a missing session bus nor
a busy name prevents capture. The daemon retries and republishes cameras
and settings when the bus returns.

Subscribe to ObjectManager's `InterfacesAdded` and `InterfacesRemoved`
before calling `GetManagedObjects`. The first list can be empty during
activation. Track objects by path and enumerate again on a new name owner.

    service=local.parfocal.Parfocal1
    root=/local/parfocal/Parfocal1
    busctl --user call "$service" "$root" org.freedesktop.DBus.ObjectManager GetManagedObjects

Each child implements `local.parfocal.Parfocal1.Camera`. Use the returned
object path for controls, `Id` for preferences, and `NodeName` to select the
PipeWire source. `Name` is the display label. `Facing` is front, back, external
or unknown. `Rotation` is the mounting angle in degrees or −1 if unknown.
`Modes` contains tuples of FourCC, width, height, fps numerator and denominator.

Watch the camera's `Failed(s reason)` signal for a terminal stream error,
including a failed start. Reopen the PipeWire source to try again.
Watch `PropertiesChanged` for `Active` and live readings. While streaming,
changed readings are grouped at about four samples per second.
`ExposureTime` is in microseconds, `Gain` combines sensor and ISP gain,
`WhiteBalance` is an RGB triple and `FocusPosition` uses lens driver units.
`LightIndex` is Android's measure of the light, 23.4 higher for half the light. From 470
on it counts as night. `TooClose` says that the subject is nearer than the lens can
focus, by the rule of Samsung's camera, and `FaceCount` how many faces each of the last
11 pictures had at least. `Faces` is `a(dddd)`: left, top, width and height of each face as
fractions of the picture that the stream shows. All three need a control service.
Idle values are zero except focus, which is −1 when idle or fixed.

| Writable camera property | D-Bus type | Request | Reset |
|---|---|---|---|
| ManualExposureTime | u | 1 to 10000000 µs | 0 |
| ManualGain | d | 1 to 256 | 0 |
| ExposureCompensation | d | −3 to +3 stops | 0 |
| ManualWhiteBalance | (ddd) | 0.1 to 8 per channel | (0, 0, 0) |
| WhiteBalanceShift | (dd) | factors for red and blue, 0.9 to 1.1, on top of automatic white balance | (1, 1) |
| ManualFocusPosition | i | 0 to 65535 | −1 |
| Metering | s | `matrix`, `centre` or `spot`, with a control service that knows them | `auto` |
| ExposureLocked | b | true | false |
| WhiteBalanceLocked | b | true | false |

Settings survive stream stops. The control loop clamps requests to the
sensor mode and lens range. When only time or only gain is set, a control
service that can do it sees to the other. Without one, the other freezes at its
last value. Clear both to resume automatic exposure with compensation.

The stream is never exposed for longer than 0.1 seconds, and gets more gain
instead. Only a photo gets a longer time, as far as the sensor's driver allows it.
The stream stands still for that long and then goes on by itself.
Call `TriggerAutofocus()` on an active camera with a movable lens in automatic
focus mode.

Some apps cannot pass zoom and focus through PipeWire. `Show(dddd)` shows only
a part of the picture, given as left, top, width and height between 0 and 1.
`FocusOn(dddd)` takes a part of the picture without zoom, before the stream one of the
sensor's whole area. It focuses there and measures the light there. `TouchState` then says
`converging`, `done` or `changed`, when the scene there is another one, if the control service
knows it. Four zeros end either. Both can come before the stream and are forgotten once it was off for
two seconds.

If `HdrVideo` is true, the sensor can merge several exposures to one picture for
recordings, for scenes with a bright window. `PrepareVideo(b)` turns that on or off, for streams of
1920x1088, 1280x736 and 1536x1440 with 30 frames per second. It can come before the stream too, and is
forgotten like `Show`. Exposures by hand, `Expose` and photos with flash do not work meanwhile.

PipeWire gives each picture the start of its readout as its time. A program that
steadies videos also needs the exposure. `Exposures() → a(xu)` returns that time
in nanoseconds and the exposure in microseconds for the newest 16 pictures, and
knows each picture before PipeWire delivers it. `Pictures() → a(xud)` adds the
zoom of each one, 1 for the whole picture.

## Photos beside a stream

Cameras also implement `local.parfocal.Parfocal1.Photos`.
`Take(a{sv} options) → (h, a{sv})` returns a photo of this moment with all that
the sensor sees, while the stream goes on. The descriptor is a file with NV12
data without padding. The facts are `Width`, `Height`, `Shown` (the part that
the stream shows, in pixels), `ExposureTime`, `Gain`, `Frames`, `Kind`,
`Enlarged`, `Timestamp` and `Faces`: `a(dddd)`, left, top, width and height of
each face in the stream at that moment, as fractions of the photo. It is empty
without faces, and on phones without a service that finds them. An unknown
option is an error.

Watch `PropertiesChanged` on `.Camera` for the read-only boolean `Collecting`.
It goes true when the camera accepts a `Take` and false as soon as it has the
last frame, also on failure, cancellation, stream restart or stop. Subscribe
before calling. Both changes can come in one poll, even for an older frame.
A burst stays true while any calls still need frames.

Ask again when `Collecting` goes false. Up to three ordinary photos per camera
can be collecting or developing in total. Each call gets its own reply, which
can arrive out of order. Merges take turns. Each multiframe photo keeps a private copy
of its raw frames until developed (about 20 MB per frame on Main). Collection
can wait for a buffer to come back. If the queue is full, the camera is
collecting, or there are too few buffers for the whole photo, the call fails
with `org.freedesktop.DBus.Error.LimitsExceeded`. A burst has its own limits
below and cannot overlap ordinary photos. `Full` and `Flash` other than `off`
need the camera to themselves until the reply, even for an enlarged or unlit
photo.

`Prepare({})` keeps raw frames ready for photos, which takes about 200 MB.
Without that, the first photo restarts the stream. Its option `Mode` chooses
what photos are made of, if the tuning is there and the phone can do it:

| Mode | Photos |
|-|-|
| `auto` | what Android's camera would take: one frame in good light, 3 or 5 merged ones in little, high dynamic range where the scene needs it. Without the unpublished helper, the noise of the sensor at this gain chooses between 1, 3 and 5 equal frames |
| `hdr` | high dynamic range, from frames with several exposures. The viewfinder pauses for it. |
| `plain` | as `auto`, but without high dynamic range |
| `night` | up to 12 merged frames in the dark, which take 100 MB more |

`Kind` says what the photo became: `single`, `merged`, `hdr` or `night`, and
`Frames` from how many frames. An app that sets the exposure gets one frame.
At recording sizes ordinary photos keep the exposure of the stream, so the
video loses no frames to exposure bracketing. An HDR plan then falls back
to `plain`. Check `Kind` and `Frames` on each reply. 1920x1088 and
2432x1088 are recording sizes, 1920x1080 and 2400x1080 are not.

`LightIndex` (d) is that of the camera. `Contrast` (d) is how many times longer Android would expose the shadows than the
highlights in this light, and `WideRange` (b) whether the scene has more range than one
exposure by its rule, also when nobody asked for `hdr`. They are for programs that change the tones later.

With the option `Full` = `true`, the photo has all pixels of a sensor that has
four of them for each colour filter, 64 or 32 megapixels on the Galaxy A52. The
stream pauses for about two seconds. In little light such a photo is worse than
a normal one. So, like Android, the daemon then enlarges a normal one, sets
`Enlarged`, and the stream goes on.

With `Burst` = `true`, the photo is of one frame and belongs to a series: each
call gets a frame at least three after that of the call before. Up to 16 calls may wait
at once. Send new ones for as long as the series goes on.

`Flash` = `on` lights the photo with the phone's LED, and `auto` does it only in little light.
The control service first looks at the scene in the light of the LED as a torch, and the lens
searches in it. That takes about two seconds. Then comes the main flash for one frame, which is the photo.
It never has several frames, and with `Full` it is a normal photo that was enlarged.
The fact `Flash` says whether the photo was lit. Without an LED that parfocal may
use, or without a control service that can plan it, it is an ordinary photo. With an exposure time set by hand,
`auto` counts as `off`.
The camera's property `Flash` (b) says whether the LED is there. After a failure and after ten
seconds the LED goes off, and the photo is an ordinary one. The main flash also has a time limit in the driver,
at most 1.28 seconds. If parfocald gets killed while the LED is a torch, it
stays on until parfocald runs again, two seconds later with the unit here.

This needs hardware that processes the stream and photos, and the
manufacturer's tuning. Other streams answer `NotSupported`.

A program that makes photos of its own can borrow the raw frames.
`Prepare({'Raws': u})` keeps up to 16 of them ready, which takes 15 MB for each
at 12 megapixels, and chooses a mode with all columns of the sensor for the
stream. `Borrow(u count) → (h, a(ha{sv}))` then returns the newest ones, oldest
first. The first descriptor is the loan. Close it soon: only then does the
sensor get the buffers back. The others are DMA-BUFs, so read them between
two `DMA_BUF_IOCTL_SYNC`. Their facts are

| Fact | Type | Content |
|-|-|-|
| `Width`, `Height`, `Stride` | u | `Stride` is in bytes |
| `Format` | s | the V4L2 format, for example `pRAA` |
| `Timestamp` | x | start of the frame in CLOCK_MONOTONIC, in nanoseconds, as in the stream |
| `ReadoutTime` | x | from the first line to the last, in nanoseconds |
| `ExposureTime`, `Gain` | d | microseconds, and the gain that these pixels have |
| `WhiteBalance` | ad | gains for red and blue |
| `ColourMatrix` | ad | from white-balanced sensor colours to sRGB, row by row |
| `Temperature` | d | of the light in kelvin, only with a control service |
| `FocusPosition` | i | the lens position for its driver, only with a lens |
| `Notes` | ad | 16 numbers that a control service leaves for such programs |

The root has two writable properties.

* `DefaultCamera` (s) holds a camera Id or the empty string for no preference.
  The selected node gets `priority.session` 1100. Clearing or moving the
  preference restores the usual value, which is highest for the camera with
  the most pixels. WirePlumber considers this on its next video
  source rescan. A priority change alone need not cause a rescan, and stored
  selections can take precedence. Existing clients keep their links.
* `Torch` (d) controls the board's profiled flash LED from 0 (off) to 1
  (maximum). Reads and writes report an error if it is missing or inaccessible.
  Bus loss and normal shutdown, including SIGTERM and SIGINT, turn off
  a torch lit by parfocald. After SIGKILL, it goes off when parfocald starts again.
  A photo with flash turns the torch off, too.

`cargo test -p parfocal-daemon --lib dbus` needs `dbus-daemon`. It starts a
private bus and uses a fake camera. It never switches on a torch.

AI assistance was used for this implementation, packaging and testing.
