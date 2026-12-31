# A raw camera on mainline Linux

## What the drivers expose

Source review on 31 December 2026, Linux commit `47c71220f554`. Paths below
are under `drivers/media/platform/`. The libcamera 0.7.2 guide
(`Documentation/guides/pipeline-handler.rst`) and Simple handler overview and
device list (`src/libcamera/pipeline/simple/simple.cpp`) describe the linear
path, default routes and bus format propagation. Used for facts only.
This table records driver interfaces. It says nothing about picture quality
or tests on boards.

| Media driver and source | Capture API | Raw storage and constraints | Dequeued timestamp in this kernel |
|---|---|---| --- |
| Allwinner sun6i-csi, `sunxi/sun6i-csi/sun6i_csi_capture.c` | Single | 8, 10/12 in 16. Uses the graph despite lacking IO_MC. Width and height are bounded and aligned. | Previous frame at the next VS interrupt, in `sun6i_csi_capture_state_complete`. |
| NXP imx7-csi, `nxp/imx7-media-csi.c`, `nxp/imx8mq-mipi-csi2.c` | Single | i.MX7 and i.MX8MQ, 8, 10/12 in 16. Rounds width up to an eight-byte line. | DMA buffer done interrupt, in `imx7_csi_vb2_buf_done`. |
| Broadcom unicam, `broadcom/bcm2835-unicam.c` | Single | 8, packed and expanded 10/12. 32-byte pitch alignment. Separate metadata node. | First data byte at `UNICAM_FSI`, before buffer completion. |
| Qualcomm qcom-camss, `qcom/camss/camss-{vfe,video}.c` | MPLANE | RDI offers 8 and packed 10/12, VFE-dependent pitch. Some generations have an ISPIF between CSID and VFE. Not every virtual channel or RDI combination works. | Write master completion interrupt, see also `camss-vfe-gen1.c` and `camss-vfe-17x.c`. |
| Rockchip rockchip-cif, `rockchip/rkcif/rkcif-{capture-mipi,capture-dvp,stream}.c` | MPLANE | MIPI has 8, packed and expanded 10/12. DVP has 8 and expanded 10/12. Uses the V4L2 format helper for pitch. | Frame end interrupt in ping-pong mode, in `rkcif_stream_complete_buffer`. |
| TI j721e-csi2rx, `ti/j721e-csi2rx/j721e-csi2rx.c` | Single | 8 or 10 in 16, pitch is width times bytes per sample. Requires an active route through the shim. | DMA completion in `ti_csi2rx_dma_callback`. |
| Renesas rcar_vin, `renesas/rcar-vin/rcar-{core,v4l2,dma}.c` | Single | Only the media-controller configurations with raw support. RAW8 rounds to 32 pixels, 10 in 16 to 16 pixels. Legacy video-node control differs. | Slot completion on `VNINTS_FIS` for progressive frames. Frame sync is a separate event. |

Each row needs a sensor subdevice, transparent links and a streaming capture
node with **one memory plane**. Use the returned bytesperline and sizeimage.
The queues above allow MMAP. The camera exports those buffers with EXPBUF,
so it need not import DMA-BUFs. No dependency on FRAME_SYNC events (available
on some R-Car VIN and NXP CSIS paths). Use the dequeued sequence and timestamp.
Video-only cameras with no sensor graph need different discovery and controls.
The phone paths assume named CSID and VFE pads, packed RAW10, known readout
timing and, optionally, Titan 170. None of those identifies a general receiver.

## Bring up a camera

1. Give the user access to the media, subdevice and video nodes. Stop any
   other program using the camera. From the source tree run

   ```sh
   parfocal-ctl --data data list
   parfocal-ctl dump-graph --device /dev/media0
   ```

   Use the media node and the complete camera ID from the listing. Look for
   `GenericRaw`, a raw bus code on the sensor, and a matching FourCC on the
   video node. The probe checks the endpoints. Starting the stream checks
   every pad between them. The backend uses stream zero and the driver's
   default internal routes. It cannot program a virtual channel, a scaler
   or an ISP. Explicit bridge rules still take priority on the two phones.

2. Set `id` to that camera ID and run

   ```sh
   parfocal-ctl --data data capture-raw --device "$id" --frames 5 --out preview
   parfocal-ctl --data data capture-raw --device "$id" --full --frames 5 --out full
   ```

   Each frame gives a native buffer, TOML metadata and a DNG. Check the
   negotiated size, pitch, byte count, sequence gaps and changes in brightness.
   Repeat after closing the camera. If supported, try `--exposure` in lines
   and `--gain` in driver codes within the limits printed by `dump-graph`.
   Raw capture needs no GPU.

3. For manual sensors, measure under bright steady light with
   `parfocal-ctl --data data measure-delays --device "$id"`. Repeat each
   readout before recording a result. The generic backend preserves the driver
   timestamp. For control timing it uses Unicam's timestamp directly and
   subtracts height times line time from completion timestamps. None of the
   drivers above marks its timestamps as start of exposure. The estimate
   omits interrupt latency and blanking, especially at the next VS on sun6i.
   Verify it against the sensor on hardware.
   Leave uncertain values out. Start `parfocald --data data` and check a
   PipeWire preview, then a second start, including colour and orientation.

4. Only add a `[[module]]` rule in `data/platforms/` for facts missing or
   wrong in the kernel. Use `sensor` and, for board-specific values, `board`
   compatibles. Point `tuning` at a file in `data/tuning/`. A module's
   lens travel requires a measured safe range and a board-specific rule.
   No receiver name list is needed.

## Pixels and GPU

Use progressive Bayer (RGGB, GRBG, GBRG or BGGR) or monochrome. RAW8 takes
one byte per sample. CSI-2 packed RAW10 uses five bytes per four pixels and
RAW12 uses three per pair. Expanded RAW10 and RAW12 are right-aligned in
little-endian 16-bit words. Each row starts at the negotiated byte stride.
Only packed Bayer RAW10 uses the optimized phone kernel. Monochrome skips
demosaic and colour correction.

The live ISP needs Vulkan 1.1 compute, `VK_KHR_external_memory_fd`,
`VK_EXT_external_memory_dma_buf` and importable DMA-BUF storage buffers.
The daemon also needs Vulkan DMA-BUF export. Generic cameras offer only
the DMA-BUF variant to PipeWire until coherent CPU reads are verified.
GPU timestamps, foreign queue family support and sync-file semaphores are
optional. Without sync files it waits on fences. Check the actual driver
capabilities on Mali, Vivante and other GPUs. A missing loader or required
capability produces a diagnostic. There is no separate CPU ISP. The shader
tests on Mesa lavapipe use host memory and do not establish camera DMA-BUF
interoperability.

## Sensor evidence

Here `x` is V4L2 analogue gain, before any register conversion. Driver paths
refer to `drivers/media/i2c/` at the Linux revision above. The additional
reference for gain scales is libcamera 0.7.2
`src/ipa/libipa/camera_sensor_helper.cpp` (facts only).

The helper reports black levels on a 16-bit scale. At 10 bits this gives
64 for IMX219 and IMX258, and 16 for OV5693. These are reference values.
No black level is supplied there for OV13858.

| Sensor | Gain and evidence | Delay evidence in this tree |
|---|---|---|
| IMX219, IMX258 | `imx219.c`, `imx258.c` give the code ranges. The helper gives 256/(256−x) and 512/(512−x). | None |
| IMX355 | `imx355.c`, 1024/(1024−x) | Pixel 4a exposure 2 frames |
| IMX363 | Existing Pixel profile, 512/(512−x). No driver in this kernel tree. | None |
| S5K3L6 | `s5k3l6xx.c` starts at 0x20, existing A52 profile uses x/32 | A52 exposure and gain 2 frames |
| OV5640 | `ov5640.c` defaults to automatic exposure and gain and allows zero lines. Leave controls to the sensor and omit the manual gain profile. | None |
| OV5693 | Unmeasured. Use x because `ov5693.c` shifts x left four bits on write and right four on read. The libcamera helper uses x/16, which disagrees with this driver interface. | None |
| OV13858 | x/128. The default in `ov13858.c` and the helper agree. The ACPI-only driver in this tree cannot select the device tree profile automatically. | None |
| OV8856 | `ov8856.c` gives 128 as minimum and default. This alone does not establish a linear scale. Use the driver default pending measurement. | None |
| GC2145, HI846, IMX519 | No analogue gain control in `gc2145.c`, no verified gain scale in `hi846.c`, no IMX519 driver in this tree. No profiles added. | None |

For a new profile set the reference bit depth and gain law
`(m0*x + c0)/(m1*x + c1)`. Measure black in R, Gr, Gb, B order at that depth.
Missing delays default to two frames. Missing black, shading and colour
correction default to zero black, flat shading and the identity matrix.
An unknown sensor gets a warning, grey-world white balance and the driver's
default analogue gain when manual exposure is available. If timing or
exposure controls are unavailable, the ISP adjusts brightness and leaves
the sensor alone. These defaults provide a starting point for tuning.

## Verification on 31 December 2026

QEMU with TCG and Linux `7.0.0-48-generic` ran the five test binaries in
`crates/parfocal-v4l2/tests/vm/run.sh`. With vimc, both sensors provided raw
frames at 320×240 and 640×360 across restarts. The tests checked contention,
link restoration, sequence and timestamp progress, CLI file output and
daemon discovery. Vivid supplied BA81, RG10, GB12, GREY, Y10 and Y12 via
the video API. Separately, lavapipe ran all 25 raw layouts with padded rows.
No additional board or camera has been tested.

## What to include for review

Give the board, sensor, kernel revision, drivers, sanitized output of
`list` and `dump-graph`, formats and strides, buffer counts, sequence gaps,
control results and restart results. Include the GPU driver and distinguish
raw capture, live preview and calibration. Report how each value was measured
or sourced. Include a regression test when possible. Check any
`dump-graph --raw` fixture for identifiers before sharing. Leave out personal
images, identifiers, vendor files, private tuning and calibration dumps.
