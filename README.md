# opencam

A camera stack for phones and embedded boards that run mainline Linux. It talks to the
kernel's Media Controller and V4L2 interfaces directly and does not use libcamera.

**Status:** phase 1 of 5. opencam finds cameras and describes them. It does not capture
images yet. AI assistants wrote most of the code.

| Phase | Content | State |
|-|-|-|
| 1 | Kernel interface, discovery, `opencam-ctl` | Done on 29 December 2026 |
| 2 | Raw capture on Qualcomm CAMSS | Not started |
| 3 | Image processing with Vulkan | Not started |
| 4 | Exposure, white balance and focus control | Not started, apart from the exposure calculation |
| 5 | Daemon and PipeWire nodes | Not started |

## Try it

    cargo build --release
    sudo target/release/opencam-ctl --data data list
    sudo target/release/opencam-ctl dump-graph

`list` shows each camera with the backend, profile and tuning file it matched. `dump-graph`
shows every entity, link and active format. Both only read. Members of the `video` group
do not need `sudo`.

## Tested on

| Phone | Kernel | Result |
|-|-|-|
| Google Pixel 4a | 7.4.0-sm7150-sunfish-review17 | Both cameras found, rear focus motor linked |
| Samsung Galaxy A52 4G | 7.4.0-sm7125-a52q-review27 | All five cameras found, main focus motor linked |

## Crates

| Crate | Purpose |
|-|-|
| `opencam-v4l2` | Safe wrappers for the media, subdevice, video, DMA-BUF and request ioctls |
| `opencam-discovery` | Media graph, device tree matching, profiles, hotplug events |
| `opencam-pipeline` | `PipelineBackend` trait. The CAMSS backend comes in phase 2. |
| `opencam-softisp` | `SoftIsp` trait. The Vulkan code comes in phase 3. |
| `opencam-3a` | Exposure calculation, tuning file format, white balance and focus traits |
| `opencam-daemon` | `opencam-ctl` and the `Frontend` trait. The daemon comes in phase 5. |

## Profiles

`data/platforms/*.toml` holds three kinds of rule:

- `[[bridge]]` picks a backend by the camera interface's `compatible`. Devices without a
  device tree node, such as USB cameras, match by driver name.
- `[platform]` names a board and its flash LED.
- `[[module]]` sets the label, tuning file and corrections for a sensor.

Module rules are tried in this order: board and sensor, SoC and sensor, family and sensor,
sensor alone. Each setting comes from the first rule that has it. A sensor without any
tuning gets the built-in generic settings.

Identical sensors need an `at` selector with an `of_node` ending, an `i2c_address` or a
`csiphy` number. The Galaxy A52 has two GC5035 sensors on one bus.

Facing and rotation come from the device tree. A profile should set them only to correct
a wrong value.

## What the kernel has to provide

- A `compatible` for the camera interface that a `[[bridge]]` rule lists. The Galaxy A52's
  SM7125 uses `qcom,sc7180-camss`. The `qcom,sc7180-camss` and `qcom,sm7150-camss` drivers
  are in the phone kernels, and our October 2026 mainline checkout has neither.
- `lens-focus` on the sensor node. Without it, opencam treats the camera as fixed focus.
- `orientation` and `rotation` on the sensor node.
- For settings that apply to an exact frame: Request API support in the capture driver.
  CAMSS reports none on either phone, so settings will be written directly to the sensor.

Not measured yet: colour matrices, lens shading and control delays for every sensor. The
files in `data/tuning/` leave them out.

## Tests

`cargo test` needs no camera. It runs discovery on media graphs recorded from both phones.
To add a device, record its graph with `opencam-ctl dump-graph --raw`.

`crates/opencam-v4l2/tests/vm/run.sh` runs the remaining tests in a VM on the kernel's
`vivid` and `vimc` drivers. They cover streaming, DMA-BUF export, requests, links and hotplug.

`crates/opencam-v4l2/src/abi.rs` is generated. Run `regen-abi.sh` after changing `abi.h`.

## License

GPL-3.0-or-later, see [LICENSE](LICENSE).
