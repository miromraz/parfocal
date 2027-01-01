# Android's camera tuning for parfocal

The manufacturer measured every camera of your phone and keeps the results in Android's files. With
them, parfocal sets up the image processors as Android does. This works on the Galaxy A52 4G
(SM-A525F) with the cameras that parfocal has profiles for.

## With Android still on the phone

Linux runs, Android does not have to. Close the camera apps, then:

    sudo parfocal-ctl import-stock
    systemctl --user restart parfocald

Without `sudo`, run the first line as root and the second one as your user.

It takes a few seconds and prints for each camera what it made and what is `MISSING`. Your user has to be
in the group of `/dev/media0`, which is `video` on most systems.

- Android's partition is only read. The view of it is gone when the command ends.
- Nothing is sent anywhere. The files are for this phone only. They belong to the manufacturer, so do
  not pass them on.
- A file appears complete or not at all. What cannot be made keeps its old version.
- You can run it again at any time. A tuning file with your own measurements stays as it is.

The files go beside parfocal's tuning files, in `tuning` below `--data`, by default
`/usr/share/parfocal/tuning`, which the Debian package links to `/etc/parfocal/tuning`. The command needs
`dmsetup` and `mount`.

LineageOS has all files but one: without `libswldc_capture_core.camera.samsung.so`, straight lines near the
edge of ultra-wide photos stay bent. To get that too, use the next section. A later import keeps it.

## Without Android on the phone, or with LineageOS

Take a firmware package for exactly your model. The best one is the version that the phone last ran.
Unpack its `super` image and the partition `vendor` in it, and copy these files into one directory.
Folders below it can stay as they are in `vendor`:

| File | In `vendor` | For |
|-|-|-|
| `com.samsung.tuned.lsi_s5kgw1p.bin` | `lib64/camera` or `lib/camera` | main camera |
| `com.samsung.tuned.lsi_s5k3l6.bin` | the same | ultra-wide camera |
| `com.samsung.tuned.sony_imx616.bin` | the same | front camera |
| `com.samsung.tuned.lsi_gc5035_macro.bin` | the same | macro camera |
| `com.samsung.tuned.lsi_gc5035.bin` | the same | depth camera |
| `com.wrapper.stats.aec.so` | `components` in there | which photos to merge |
| `libswldc_capture_core.camera.samsung.so` | `lib64` or `lib` | straight lines in ultra-wide photos |
| `libsec2qc_conversion.so` | `lib64` or `lib` | lens shading of your camera modules |

Then, on the phone:

    sudo parfocal-ctl import-stock --from DIRECTORY

## What comes from where

- **The phone model**: how its camera app uses the cameras. Which photos it merges comes from
  `com.wrapper.stats.aec.so`. The brightness steps of HDR photos, and the light in which it takes photos with
  all pixels, were recorded on a Galaxy A52 and are in parfocal's source.
- **The sensor and its lens**: colours, noise filters, sharpening, tone curves, exposure plan and the
  lens shading of a typical camera. They come from the file `com.samsung.tuned.*.bin` of that sensor and are the
  same in every phone with it. Two phones of one model can have different sensors.
- **Your one camera module**: how its lens shading differs from the typical one. The factory wrote it
  into the module, so it is not in any firmware package. The command reads it from the chips:

| Camera | Where its module keeps it |
|-|-|
| Main | EEPROM at address 0x50, 16 KiB |
| Front | EEPROM at address 0x51, 8 KiB |
| Ultra-wide | memory inside the sensor S5K3L6 |
| Macro | memory inside the sensor GC5035 |
| Depth | nowhere |

If a module cannot be read, its camera gets the shading of a typical one. Then the corners of the
picture can have a slight tint.

## What else Android has

The command does not fetch these yet. parfocal's helper programs use them, and they are not published. All are
in the partition `vendor` unless the table says `system`:

| For | Files |
|-|-|
| Android's exposure and white balance | `com.qti.stats.aec.so`, `com.qti.stats.awb.so`, `camera.qcom.so`, `libcamxstatscore.so` |
| Its focus | `com.qti.stats.af.so`, `com.qti.stats.haf.so`, `com.qti.stats.pdlib.so`, `com.wrapper.stats.af.so` |
| Lens shading that follows the colours | `libcamxtintlessalgo.so` |
| HDR photos | `libhigh_dynamic_range.arcsoft.so`, `liblow_light_hdr.arcsoft.so` in `system` |
| Night photos | `libarcsoft_super_night_raw.so` in `system` |
| Portraits | `libDualCamBokehCapture.camera.samsung.so`, `libdualcam_refocus_image.so`, `libmpbase.so`, `libBeauty_v4.camera.samsung.so`, and `w_dual_calibration.bin` |

They also need the libraries that they load, such as Android's `libc.so` from `apex/com.android.runtime`.
The helpers call some functions by their offset, so they need exactly the version that they were made for.
