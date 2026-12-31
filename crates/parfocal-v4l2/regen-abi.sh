#!/bin/sh
# Regenerate src/abi.rs from the installed kernel headers. Needs bindgen.
# The layout is the same on every little-endian 64-bit target, and the
# generated size and offset assertions stop the build anywhere else.
set -eu
cd "$(dirname "$0")"
out=${1:-src/abi.rs}
[ $# -gt 0 ] && shift
bindgen abi.h --no-doc-comments --with-derive-default --no-prepend-enum-name --use-core \
	--allowlist-type 'dma_buf_sync|dma_heap_allocation_data|media_(device_info|link_desc|v2_.*)|v4l2_(field|buf_type|memory|subdev_format_whence|subdev_format|subdev_selection|subdev_mbus_code_enum|subdev_frame_size_enum|control|queryctrl|ext_control|ext_controls|capability|fmtdesc|format|requestbuffers|buffer|exportbuffer|plane)' \
	--allowlist-var 'IO_.*|FOURCC_.*|DMA_BUF_SYNC_.*|MEDIA_(ENT_F|LNK_FL|PAD_FL|INTF_T_V4L|BUS_FMT_(S....|Y)(8_1X8|10_1X10|12_1X12)).*|V4L2_(BUF_(FLAG|CAP)_|CAP_|CTRL_(FLAG|WHICH)_|SEL_TGT_).*|V4L2_CID_(EXPOSURE|ANALOGUE_GAIN|DIGITAL_GAIN|VBLANK|HBLANK|LINK_FREQ|PIXEL_RATE|FOCUS_ABSOLUTE|TEST_PATTERN)' \
	-o "$out" -- "$@"
