use crate::{CameraDescription, Mode};
use pipewire::spa::{
    param::{
        format::{MediaSubtype, MediaType},
        format_utils,
        video::{VideoFlags, VideoInfoRaw},
    },
    pod::{serialize::PodSerializer, Object, Pod, Property, PropertyFlags, Value},
    sys::*,
    utils::{Fraction, Id, Rectangle},
};
use std::{
    io::{self, Cursor},
    mem::size_of,
};

pub(super) fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "unsupported camera format or buffer layout")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Choice {
    pub mode: Mode,
    pub dma: bool,
}

impl Choice {
    fn pixel(self) -> io::Result<u32> {
        match &self.mode.format.fourcc.0.to_le_bytes() {
            b"NV12" => Ok(SPA_VIDEO_FORMAT_NV12),
            b"YUYV" => Ok(SPA_VIDEO_FORMAT_YUY2),
            b"AR24" => Ok(SPA_VIDEO_FORMAT_BGRA),
            b"XR24" => Ok(SPA_VIDEO_FORMAT_BGRx),
            _ => Err(invalid()),
        }
    }

    fn nv12(self) -> bool {
        self.pixel().ok() == Some(SPA_VIDEO_FORMAT_NV12)
    }

    /// Blocks of a buffer. Clients that map it get one for each plane. Those that hand the DMA
    /// buffer on get both planes in one, because hardware video encoders take only that.
    pub fn planes(self) -> u32 {
        if self.nv12() && !self.dma {
            2
        } else {
            1
        }
    }

    /// Offset and bytes of block `i`.
    pub fn block(self, i: u32) -> (u32, u32) {
        let y = self.mode.format.stride * self.mode.format.height;
        match (self.nv12(), self.dma, i) {
            (true, true, _) => (0, y + y / 2),
            (_, _, 0) => (0, y),
            _ => (y, y / 2),
        }
    }

    pub fn data_type(self) -> u32 {
        if self.dma {
            SPA_DATA_DmaBuf
        } else {
            SPA_DATA_MemFd
        }
    }

    fn format(self) -> io::Result<Vec<u8>> {
        let f = self.mode.format;
        let (num, denom) = self.mode.fps;
        let pixel = self.pixel()?;
        let nv12 = pixel == SPA_VIDEO_FORMAT_NV12;
        let yuv = nv12 || pixel == SPA_VIDEO_FORMAT_YUY2;
        let bpp = if nv12 {
            1
        } else if yuv {
            2
        } else {
            4
        };
        let rows = f.height as u64 + if nv12 { f.height as u64 / 2 } else { 0 };
        if [num, denom, f.width, f.height].contains(&0)
            || (yuv && f.width % 2 != 0)
            || (nv12 && f.height % 2 != 0)
            || f.stride < f.width.checked_mul(bpp).ok_or_else(invalid)?
            || f.size > i32::MAX as u32
            || u64::from(f.stride) * rows > u64::from(f.size)
        {
            return Err(invalid());
        }
        let mut properties = vec![
            id(SPA_FORMAT_mediaType, SPA_MEDIA_TYPE_video),
            id(SPA_FORMAT_mediaSubtype, SPA_MEDIA_SUBTYPE_raw),
            id(SPA_FORMAT_VIDEO_format, pixel),
            Property::new(SPA_FORMAT_VIDEO_size, Value::Rectangle(Rectangle { width: f.width, height: f.height })),
            Property::new(SPA_FORMAT_VIDEO_framerate, Value::Fraction(Fraction { num, denom })),
        ];
        if self.dma {
            properties.push(Property {
                key: SPA_FORMAT_VIDEO_modifier,
                flags: PropertyFlags::MANDATORY,
                value: Value::Long(0),
            });
        }
        if yuv {
            properties.extend([
                // As in JPEG. The primaries stay unknown until colour matrices are measured.
                id(SPA_FORMAT_VIDEO_colorRange, SPA_VIDEO_COLOR_RANGE_0_255),
                id(SPA_FORMAT_VIDEO_colorMatrix, SPA_VIDEO_COLOR_MATRIX_BT601),
                id(SPA_FORMAT_VIDEO_transferFunction, SPA_VIDEO_TRANSFER_SRGB),
            ]);
        }
        object(SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat, properties)
    }

    pub fn buffers(self, count: usize) -> io::Result<Vec<Vec<u8>>> {
        let f = self.mode.format;
        Ok(vec![
            object(
                SPA_TYPE_OBJECT_ParamBuffers,
                SPA_PARAM_Buffers,
                vec![
                    int(SPA_PARAM_BUFFERS_buffers, count as i32),
                    int(SPA_PARAM_BUFFERS_blocks, self.planes() as i32),
                    int(SPA_PARAM_BUFFERS_size, f.size as i32),
                    int(SPA_PARAM_BUFFERS_stride, f.stride as i32),
                    int(SPA_PARAM_BUFFERS_dataType, 1 << self.data_type()),
                    int(SPA_PARAM_BUFFERS_metaType, 1 << SPA_META_Busy),
                ],
            )?,
            meta(SPA_META_Header, size_of::<spa_meta_header>())?,
            meta(SPA_META_VideoTransform, size_of::<spa_meta_videotransform>())?,
        ])
    }
}

pub(super) fn id(key: u32, value: u32) -> Property {
    Property::new(key, Value::Id(Id(value)))
}
fn int(key: u32, value: i32) -> Property {
    Property::new(key, Value::Int(value))
}
fn meta(kind: u32, size: usize) -> io::Result<Vec<u8>> {
    object(
        SPA_TYPE_OBJECT_ParamMeta,
        SPA_PARAM_Meta,
        vec![id(SPA_PARAM_META_type, kind), int(SPA_PARAM_META_size, size as i32)],
    )
}
pub(super) fn object(type_: u32, id: u32, properties: Vec<Property>) -> io::Result<Vec<u8>> {
    let value = Value::Object(Object { type_, id, properties });
    let (writer, _) = PodSerializer::serialize(Cursor::new(Vec::new()), &value).map_err(|_| invalid())?;
    Ok(writer.into_inner())
}

pub(super) fn pods(bytes: &[Vec<u8>]) -> io::Result<Vec<&Pod>> {
    bytes.iter().map(|b| Pod::from_bytes(b).ok_or_else(invalid)).collect()
}

/// Whether clients can map pictures of this mode. Only video encoders get enlarged ones: apps
/// would take the largest size for photos, although a smaller one shows more.
fn maps(camera: &CameraDescription, mode: Mode) -> bool {
    camera.mappable && mode.format.width <= camera.area.0 && mode.format.height <= camera.area.1
}

pub(super) fn formats(camera: &CameraDescription) -> io::Result<Vec<Vec<u8>>> {
    if camera.modes.is_empty() || !matches!(camera.rotation, None | Some(0 | 90 | 180 | 270)) {
        return Err(invalid());
    }
    let mut modes = camera.modes.clone();
    modes.sort_by_key(|m| m.format.fourcc.0.to_le_bytes() != *b"NV12");
    let mut result = Vec::new();
    for mode in modes {
        result.push(Choice { mode, dma: true }.format()?);
        if maps(camera, mode) {
            result.push(Choice { mode, dma: false }.format()?);
        }
    }
    Ok(result)
}

pub(super) fn parse(camera: &CameraDescription, pod: &Pod) -> io::Result<Choice> {
    if format_utils::parse_format(pod).ok() != Some((MediaType::Video, MediaSubtype::Raw)) {
        return Err(invalid());
    }
    let mut info = VideoInfoRaw::new();
    info.parse(pod).map_err(|_| invalid())?;
    let dma = info.flags().contains(VideoFlags::MODIFIER);
    if info.modifier() != 0 {
        return Err(invalid());
    }
    let rate = info.framerate();
    for &mode in &camera.modes {
        let choice = Choice { mode, dma };
        if choice.pixel()? == info.format().as_raw()
            && mode.format.width == info.size().width
            && mode.format.height == info.size().height
            && rate.denom != 0
            && mode.fps.0 as u64 * rate.denom as u64 == mode.fps.1 as u64 * rate.num as u64
            && (dma || maps(camera, mode))
        {
            return Ok(choice);
        }
    }
    Err(invalid())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use parfocal_v4l2::{FourCc, PixelFormat};
    pub fn camera() -> CameraDescription {
        let mode = |code: &[u8; 4], stride, size, fps| Mode {
            format: PixelFormat { width: 128, height: 64, fourcc: FourCc(u32::from_le_bytes(*code)), stride, size },
            fps,
        };
        CameraDescription {
            id: "rear".into(),
            name: "Rear".into(),
            rotation: Some(270),
            facing: None,
            area: (128, 64),
            autofocus: true,
            max_gain: 32,
            mappable: true,
            flash: None,
            hdr_video: false,
            modes: vec![
                mode(b"YUYV", 256, 16384, (30, 1)),
                mode(b"NV12", 160, 15360, (30000, 1001)),
                mode(b"AR24", 512, 32768, (24, 1)),
                mode(b"XR24", 512, 32768, (25, 1)),
            ],
        }
    }
    #[test]
    fn round_trip_discrete_modes_and_transports() {
        let camera = camera();
        let bytes = formats(&camera).unwrap();
        let pods = pods(&bytes).unwrap();
        assert_eq!(pods.len(), 8);
        for (pair, i) in pods.chunks_exact(2).zip([1, 0, 2, 3]) {
            for (&pod, dma) in pair.iter().zip([true, false]) {
                let choice = parse(&camera, pod).unwrap();
                assert_eq!(choice, Choice { mode: camera.modes[i], dma });
                assert_eq!(choice.planes(), if i == 1 && !dma { 2 } else { 1 });
                let blocks: Vec<_> = (0..choice.planes()).map(|b| choice.block(b)).collect();
                match (i, dma) {
                    (1, true) => assert_eq!(blocks, [(0, 15360)]),
                    (1, false) => assert_eq!(blocks, [(0, 10240), (10240, 5120)]),
                    _ => assert_eq!(blocks, [(0, camera.modes[i].format.size)]),
                }
                let mut info = VideoInfoRaw::new();
                info.parse(pod).unwrap();
                if i < 2 {
                    assert_eq!(info.color_range(), SPA_VIDEO_COLOR_RANGE_0_255);
                    assert_eq!(info.color_matrix(), SPA_VIDEO_COLOR_MATRIX_BT601);
                }
            }
        }
    }
    #[test]
    fn enlarged_pictures_are_for_encoders() {
        let mut camera = camera();
        let bytes = formats(&camera).unwrap();
        camera.area = (120, 64);
        assert_eq!(formats(&camera).unwrap().len(), 4);
        let accepted = pods(&bytes).unwrap().into_iter().filter_map(|pod| parse(&camera, pod).ok());
        assert_eq!(accepted.map(|choice| choice.dma).collect::<Vec<_>>(), [true; 4]);
    }
    #[test]
    fn reject_unadvertised_rate_or_transport() {
        let mut c = camera();
        let bytes = formats(&c).unwrap();
        let p = pods(&bytes).unwrap();
        c.mappable = false;
        assert!(parse(&c, p[1]).is_err());
        assert_eq!(formats(&c).unwrap().len(), 4);
        c.modes[1].fps = (30, 1);
        assert!(parse(&c, p[0]).is_err());
    }
    #[test]
    fn reject_truncated_oversized_or_odd_nv12() {
        let mut c = camera();
        c.modes[1].format.size -= 1;
        assert!(formats(&c).is_err());
        c.modes[1].format.size += 1;
        c.modes[1].format.width = 127;
        assert!(formats(&c).is_err());
        c.modes[1].format.width = u32::MAX - 1;
        assert!(formats(&c).is_err());
    }
}
