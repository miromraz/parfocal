# A raw camera on mainline Linux

## What the drivers expose

Source review on 31 December 2026, Linux commit `47c71220f554`. Paths below
are under `drivers/media/platform/`. The libcamera 0.7.2 guide
(`Documentation/guides/pipeline-handler.rst`) and Simple handler overview and
device list (`src/libcamera/pipeline/simple/simple.cpp`) describe the linear
path, default routes and bus format propagation. Used for facts only.
This table records driver interfaces. It says nothing about picture quality
or tests on boards.

| Media driver and source | Capture API | Raw storage and constraints |
|---|---|---|
| Allwinner sun6i-csi, `sunxi/sun6i-csi/sun6i_csi_capture.c` | Single | 8, 10/12 in 16. Uses the graph despite lacking IO_MC. Width and height are bounded and aligned. |
| NXP imx7-csi, `nxp/imx7-media-csi.c`, `nxp/imx8mq-mipi-csi2.c` | Single | i.MX7 and i.MX8MQ, 8, 10/12 in 16. Rounds width up to an eight-byte line. |
| Qualcomm qcom-camss, `qcom/camss/camss-{vfe,video}.c` | MPLANE | RDI offers 8 and packed 10/12, VFE-dependent pitch. Some generations have an ISPIF between CSID and VFE. Not every virtual channel or RDI combination works. |
| Rockchip rockchip-cif, `rockchip/rkcif/rkcif-{capture-mipi,capture-dvp,stream}.c` | MPLANE | MIPI has 8, packed and expanded 10/12. DVP has 8 and expanded 10/12. Uses the V4L2 format helper for pitch. |
| TI j721e-csi2rx, `ti/j721e-csi2rx/j721e-csi2rx.c` | Single | 8 or 10 in 16, pitch is width times bytes per sample. Requires an active route through the shim. |
| Renesas rcar_vin, `renesas/rcar-vin/rcar-{core,v4l2,dma}.c` | Single | Only the media-controller configurations with raw support. RAW8 rounds to 32 pixels, 10 in 16 to 16 pixels. Legacy video-node control differs. |

Each row needs a sensor subdevice, transparent links and a streaming capture
node with **one memory plane**. Use the returned bytesperline and sizeimage.
The queues above allow MMAP. The camera exports those buffers with EXPBUF,
so it need not import DMA-BUFs. No dependency on FRAME_SYNC events (available
on some R-Car VIN and NXP CSIS paths). Use the dequeued sequence and timestamp.
Video-only cameras with no sensor graph need different discovery and controls.
The phone paths assume named CSID and VFE pads, packed RAW10, known readout
timing and, optionally, Titan 170. None of those identifies a general receiver.
