//! Frame container and pixel format conversions.

use std::fmt;
use std::time::Duration;

use crate::error::{MediaError, Result};

/// Pixel layout of a [`VideoFrame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameFormat {
    /// 8-bit luma followed by interleaved half-resolution chroma.
    Nv12,
    /// Three planar 4:2:0 planes.
    I420,
    /// Packed Y0 U Y1 V.
    Yuyv,
    /// A JPEG image, as delivered by many UVC cameras.
    Mjpeg,
    /// A complete Annex-B access unit, passed through without re-encoding.
    H264,
}

impl FrameFormat {
    /// Returns `true` for formats that are already compressed.
    #[must_use]
    pub fn is_encoded(self) -> bool {
        matches!(self, Self::H264 | Self::Mjpeg)
    }

    /// Short lowercase name used in logs and the dashboard.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nv12 => "nv12",
            Self::I420 => "i420",
            Self::Yuyv => "yuyv",
            Self::Mjpeg => "mjpeg",
            Self::H264 => "h264",
        }
    }
}

/// One captured video frame.
///
/// Fields are private: [`VideoFrame::new`] validates the buffer against the
/// declared format, and the conversions below rely on those invariants.
#[derive(Clone)]
pub struct VideoFrame {
    data: Vec<u8>,
    format: FrameFormat,
    width: u32,
    height: u32,
    stride: usize,
    pts: Duration,
}

impl VideoFrame {
    /// Creates a frame after validating the buffer length for uncompressed
    /// formats.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::InvalidFrame`] for zero dimensions, odd dimensions
    /// (H.264 4:2:0 requires even sizes) or a buffer that is too small.
    pub fn new(
        data: Vec<u8>,
        format: FrameFormat,
        width: u32,
        height: u32,
        stride: usize,
        pts: Duration,
    ) -> Result<Self> {
        if width == 0 || height == 0 {
            return Err(MediaError::InvalidFrame("zero-sized frame".to_owned()));
        }
        if format != FrameFormat::H264 {
            if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
                return Err(MediaError::InvalidFrame(format!(
                    "{width}x{height} is not an even size"
                )));
            }
            if !format.is_encoded() {
                let expected = expected_len(format, width, height, stride)?;
                if data.len() < expected {
                    return Err(MediaError::InvalidFrame(format!(
                        "{} buffer has {} bytes, expected at least {expected}",
                        format.as_str(),
                        data.len()
                    )));
                }
            }
        }
        Ok(Self {
            data,
            format,
            width,
            height,
            stride,
            pts,
        })
    }

    /// Raw pixels, or the Annex-B access unit for [`FrameFormat::H264`].
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Pixel layout.
    #[must_use]
    pub fn format(&self) -> FrameFormat {
        self.format
    }

    /// Visible width in pixels.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Visible height in pixels.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Bytes per row for planar formats (0 for packed/encoded formats).
    #[must_use]
    pub fn stride(&self) -> usize {
        self.stride
    }

    /// Presentation timestamp relative to the start of capture.
    #[must_use]
    pub fn pts(&self) -> Duration {
        self.pts
    }

    /// Consumes the frame, returning the raw buffer and its description.
    #[must_use]
    pub fn into_parts(self) -> (Vec<u8>, FrameFormat, u32, u32, usize, Duration) {
        (
            self.data,
            self.format,
            self.width,
            self.height,
            self.stride,
            self.pts,
        )
    }

    /// Converts the frame to tightly packed I420 planes for encoding.
    ///
    /// ### Errors
    ///
    /// Returns [`MediaError::Unsupported`] for compressed or packed formats
    /// that cannot be converted without a decoder.
    pub fn to_i420(&self) -> Result<I420Frame> {
        match self.format {
            FrameFormat::I420 => self.copy_i420(),
            FrameFormat::Nv12 => self.nv12_to_i420(),
            FrameFormat::Yuyv => self.yuyv_to_i420(),
            FrameFormat::Mjpeg => self.mjpeg_to_i420(),
            FrameFormat::H264 => Err(MediaError::Unsupported(
                "cannot convert an encoded frame to I420".to_owned(),
            )),
        }
    }

    fn copy_i420(&self) -> Result<I420Frame> {
        let width = self.width as usize;
        let height = self.height as usize;
        let stride = self.stride.max(width);
        let chroma_stride = (stride / 2).max(width / 2);
        let luma_len = height * stride;
        let chroma_len = (height / 2) * chroma_stride;
        if self.data.len() < luma_len + 2 * chroma_len {
            return Err(MediaError::InvalidFrame("truncated I420 buffer".to_owned()));
        }

        let y = pack_plane(&self.data, 0, stride, width, height);
        let u = pack_plane(&self.data, luma_len, chroma_stride, width / 2, height / 2);
        let v = pack_plane(
            &self.data,
            luma_len + chroma_len,
            chroma_stride,
            width / 2,
            height / 2,
        );
        I420Frame::new(y, u, v, self.width, self.height)
    }

    fn nv12_to_i420(&self) -> Result<I420Frame> {
        let width = self.width as usize;
        let height = self.height as usize;
        let stride = self.stride.max(width);
        let y_len = height * stride;
        let uv_len = (height / 2) * stride;
        if self.data.len() < y_len + uv_len {
            return Err(MediaError::InvalidFrame("truncated NV12 buffer".to_owned()));
        }

        let y = pack_plane(&self.data, 0, stride, width, height);
        let chroma_len = (height / 2) * (width / 2);
        let mut u = Vec::with_capacity(chroma_len);
        let mut v = Vec::with_capacity(chroma_len);
        for row in 0..height / 2 {
            let start = y_len + row * stride;
            let line = &self.data[start..start + width];
            for pair in line.as_chunks::<2>().0 {
                u.push(pair[0]);
                v.push(pair[1]);
            }
        }
        I420Frame::new(y, u, v, self.width, self.height)
    }

    fn yuyv_to_i420(&self) -> Result<I420Frame> {
        let width = self.width as usize;
        let height = self.height as usize;
        let stride = self.stride.max(width * 2);
        let y_len = height * stride;
        if self.data.len() < y_len {
            return Err(MediaError::InvalidFrame("truncated YUYV buffer".to_owned()));
        }

        let mut y = Vec::with_capacity(width * height);
        let mut u = Vec::with_capacity((width / 2) * (height / 2));
        let mut v = Vec::with_capacity((width / 2) * (height / 2));

        // Chroma is subsampled by averaging each 2x2 block.
        for row_pair in (0..height).step_by(2) {
            let row0 = &self.data[row_pair * stride..row_pair * stride + width * 2];
            let row1 = if row_pair + 1 < height {
                &self.data[(row_pair + 1) * stride..(row_pair + 1) * stride + width * 2]
            } else {
                row0
            };
            for column in (0..width).step_by(2) {
                let p0 = &row0[column * 2..column * 2 + 4];
                let p1 = &row1[column * 2..column * 2 + 4];
                y.push(p0[0]);
                y.push(p0[2]);
                y.push(p1[0]);
                y.push(p1[2]);
                u.push(((u16::from(p0[1]) + u16::from(p1[1])) / 2) as u8);
                v.push(((u16::from(p0[3]) + u16::from(p1[3])) / 2) as u8);
            }
        }

        I420Frame::new(y, u, v, self.width, self.height)
    }

    fn mjpeg_to_i420(&self) -> Result<I420Frame> {
        let mut decoder = jpeg_decoder::Decoder::new(std::io::Cursor::new(&self.data));
        let rgb = decoder
            .decode()
            .map_err(|error| MediaError::InvalidFrame(format!("JPEG decode failed: {error}")))?;
        let info = decoder
            .info()
            .ok_or_else(|| MediaError::InvalidFrame("JPEG has no frame info".to_owned()))?;
        let width = usize::from(info.width);
        let height = usize::from(info.height);
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(MediaError::InvalidFrame(format!(
                "JPEG frame {width}x{height} is not an even non-zero size"
            )));
        }

        match info.pixel_format {
            jpeg_decoder::PixelFormat::RGB24 => {
                if rgb.len() < width * height * 3 {
                    return Err(MediaError::InvalidFrame(
                        "JPEG decoder returned a short RGB buffer".to_owned(),
                    ));
                }
                rgb_to_i420(&rgb, width, height)
            }
            jpeg_decoder::PixelFormat::L8 => {
                if rgb.len() < width * height {
                    return Err(MediaError::InvalidFrame(
                        "JPEG decoder returned a short luma buffer".to_owned(),
                    ));
                }
                gray_to_i420(&rgb, width, height)
            }
            other => Err(MediaError::Unsupported(format!(
                "JPEG pixel format {other:?} is not supported"
            ))),
        }
    }
}

/// Converts packed RGB24 to 4:2:0 using BT.601 studio-range coefficients.
fn rgb_to_i420(rgb: &[u8], width: usize, height: usize) -> Result<I420Frame> {
    let mut y_plane = vec![16_u8; width * height];
    let mut u_plane = vec![128_u8; (width / 2) * (height / 2)];
    let mut v_plane = vec![128_u8; (width / 2) * (height / 2)];

    for row in 0..height {
        for column in 0..width {
            let offset = (row * width + column) * 3;
            let (r, g, b) = (rgb[offset], rgb[offset + 1], rgb[offset + 2]);
            y_plane[row * width + column] = clamp_u8(
                ((66 * i32::from(r) + 129 * i32::from(g) + 25 * i32::from(b) + 128) >> 8) + 16,
            );
        }
    }

    for row in (0..height).step_by(2) {
        for column in (0..width).step_by(2) {
            let mut r = 0_u32;
            let mut g = 0_u32;
            let mut b = 0_u32;
            for dy in 0..2 {
                for dx in 0..2 {
                    let offset = ((row + dy) * width + column + dx) * 3;
                    r += u32::from(rgb[offset]);
                    g += u32::from(rgb[offset + 1]);
                    b += u32::from(rgb[offset + 2]);
                }
            }
            let r = (r / 4) as i32;
            let g = (g / 4) as i32;
            let b = (b / 4) as i32;
            let index = (row / 2) * (width / 2) + column / 2;
            u_plane[index] = clamp_u8(((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128);
            v_plane[index] = clamp_u8(((112 * r - 94 * g - 18 * b + 128) >> 8) + 128);
        }
    }

    I420Frame::new(
        y_plane,
        u_plane,
        v_plane,
        u32::try_from(width).unwrap_or(0),
        u32::try_from(height).unwrap_or(0),
    )
}

fn gray_to_i420(luma: &[u8], width: usize, height: usize) -> Result<I420Frame> {
    let y_plane = luma.to_vec();
    let u_plane = vec![128_u8; (width / 2) * (height / 2)];
    let v_plane = vec![128_u8; (width / 2) * (height / 2)];
    I420Frame::new(
        y_plane,
        u_plane,
        v_plane,
        u32::try_from(width).unwrap_or(0),
        u32::try_from(height).unwrap_or(0),
    )
}

fn clamp_u8(value: i32) -> u8 {
    u8::try_from(value.clamp(0, 255)).unwrap_or(0)
}

/// Copies a plane row by row, dropping any padding between rows.
fn pack_plane(data: &[u8], offset: usize, stride: usize, width: usize, height: usize) -> Vec<u8> {
    let mut plane = Vec::with_capacity(width * height);
    for row in 0..height {
        let start = offset + row * stride;
        plane.extend_from_slice(&data[start..start + width]);
    }
    plane
}

impl fmt::Debug for VideoFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VideoFrame")
            .field("format", &self.format)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("stride", &self.stride)
            .field("bytes", &self.data.len())
            .field("pts", &self.pts)
            .finish()
    }
}

/// Tightly packed I420 planes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct I420Frame {
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    width: u32,
    height: u32,
}

impl I420Frame {
    /// Builds a tightly packed frame, validating plane sizes.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::InvalidFrame`] when a plane length does not match
    /// the declared geometry. This guard runs in release builds too: the result
    /// feeds a C library, where a short plane would be read out of bounds.
    pub(crate) fn new(y: Vec<u8>, u: Vec<u8>, v: Vec<u8>, width: u32, height: u32) -> Result<Self> {
        let expected_y = width as usize * height as usize;
        let expected_chroma = (width as usize / 2) * (height as usize / 2);
        if y.len() != expected_y || u.len() != expected_chroma || v.len() != expected_chroma {
            return Err(MediaError::InvalidFrame(format!(
                "I420 planes do not match {width}x{height}: y={} u={} v={}",
                y.len(),
                u.len(),
                v.len()
            )));
        }
        Ok(Self {
            y,
            u,
            v,
            width,
            height,
        })
    }

    /// Luma plane.
    #[must_use]
    pub fn y(&self) -> &[u8] {
        &self.y
    }

    /// Blue-difference chroma plane.
    #[must_use]
    pub fn u(&self) -> &[u8] {
        &self.u
    }

    /// Red-difference chroma plane.
    #[must_use]
    pub fn v(&self) -> &[u8] {
        &self.v
    }

    /// Frame width.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Frame height.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }
}

fn expected_len(format: FrameFormat, width: u32, height: u32, stride: usize) -> Result<usize> {
    let width = width as usize;
    let height = height as usize;
    let len = match format {
        FrameFormat::Nv12 => {
            let stride = stride.max(width);
            stride * height + stride * (height / 2)
        }
        FrameFormat::I420 => {
            let stride = stride.max(width);
            let chroma_stride = (stride / 2).max(width / 2);
            stride * height + 2 * chroma_stride * (height / 2)
        }
        FrameFormat::Yuyv => stride.max(width * 2) * height,
        FrameFormat::H264 | FrameFormat::Mjpeg => return Ok(0),
    };
    Ok(len)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nv12(width: u32, height: u32) -> VideoFrame {
        let y = vec![16_u8; (width * height) as usize];
        let uv = vec![128_u8; (width * height) as usize / 2];
        let mut data = y;
        data.extend_from_slice(&uv);
        VideoFrame::new(
            data,
            FrameFormat::Nv12,
            width,
            height,
            width as usize,
            Duration::ZERO,
        )
        .expect("valid frame")
    }

    #[test]
    fn nv12_converts_to_i420() {
        let frame = nv12(4, 2);
        let i420 = frame.to_i420().expect("convert");
        assert_eq!(i420.y().len(), 8);
        assert_eq!(i420.u().len(), 2);
        assert_eq!(i420.v().len(), 2);
        assert!(i420.u().iter().all(|&value| value == 128));
    }

    #[test]
    fn rejects_truncated_buffers() {
        assert!(VideoFrame::new(vec![0; 10], FrameFormat::Nv12, 4, 4, 4, Duration::ZERO).is_err());
    }

    #[test]
    fn rejects_odd_dimensions() {
        assert!(VideoFrame::new(vec![0; 64], FrameFormat::Nv12, 3, 3, 3, Duration::ZERO).is_err());
    }

    #[test]
    fn rejects_inconsistent_i420_planes() {
        assert!(I420Frame::new(vec![0; 8], vec![0; 2], vec![0; 1], 4, 2).is_err());
    }

    #[test]
    fn nv12_with_padding_is_repacked() {
        let width = 4_usize;
        let height = 2_usize;
        let stride = width + 4;
        let mut data = vec![0_u8; stride * height + stride * (height / 2)];
        for row in 0..height {
            for column in 0..width {
                data[row * stride + column] = (row * 10 + column) as u8;
            }
        }
        for row in 0..height / 2 {
            for column in 0..width {
                data[height * stride + row * stride + column] = (60 + row * 4 + column) as u8;
            }
        }

        let frame = VideoFrame::new(
            data,
            FrameFormat::Nv12,
            width as u32,
            height as u32,
            stride,
            Duration::ZERO,
        )
        .expect("frame");
        let i420 = frame.to_i420().expect("convert");
        assert_eq!(i420.y(), &[0, 1, 2, 3, 10, 11, 12, 13]);
        assert_eq!(i420.u(), &[60, 62]);
        assert_eq!(i420.v(), &[61, 63]);
    }

    #[test]
    fn packed_i420_is_accepted() {
        let width = 4_u32;
        let height = 2_u32;
        let mut data = vec![16_u8; (width * height) as usize];
        data.extend(std::iter::repeat_n(80_u8, 2));
        data.extend(std::iter::repeat_n(160_u8, 2));
        let frame = VideoFrame::new(
            data,
            FrameFormat::I420,
            width,
            height,
            width as usize,
            Duration::ZERO,
        )
        .expect("packed I420 must be accepted");
        let i420 = frame.to_i420().expect("convert");
        assert_eq!(i420.u(), &[80, 80]);
        assert_eq!(i420.v(), &[160, 160]);
    }

    #[test]
    fn yuyv_is_downsampled() {
        // Two rows of two pixels: Y0 U0 Y1 V0 / Y2 U0 Y3 V0.
        let mut data = vec![16_u8; 8];
        data[0] = 50;
        data[1] = 100;
        data[2] = 60;
        data[3] = 150;
        data[4] = 70;
        data[5] = 100;
        data[6] = 80;
        data[7] = 150;
        let frame =
            VideoFrame::new(data, FrameFormat::Yuyv, 2, 2, 4, Duration::ZERO).expect("valid");
        let i420 = frame.to_i420().expect("convert");
        assert_eq!(i420.y()[0], 50);
        assert_eq!(i420.y()[1], 60);
        assert_eq!(i420.u()[0], 100);
        assert_eq!(i420.v()[0], 150);
    }

    #[test]
    fn encoded_frames_are_accessible_without_conversion() {
        let frame = VideoFrame::new(
            vec![0, 0, 0, 1, 0x65],
            FrameFormat::H264,
            640,
            360,
            0,
            Duration::from_millis(33),
        )
        .expect("h264 frame");
        assert_eq!(frame.format(), FrameFormat::H264);
        assert_eq!(frame.data(), &[0, 0, 0, 1, 0x65]);
        assert_eq!(frame.pts(), Duration::from_millis(33));
        assert!(frame.to_i420().is_err());
        let (data, format, _, _, _, _) = frame.into_parts();
        assert_eq!(data.len(), 5);
        assert_eq!(format, FrameFormat::H264);
    }
}
