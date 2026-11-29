//! Windows capture through Media Foundation's `IMFSourceReader`.

// This module is a thin, documented wrapper over COM. Every `unsafe` block is
// justified next to the call it guards.
#![allow(unsafe_code)]

use std::ptr::null_mut;
use std::sync::OnceLock;
use std::time::Duration;

use tracing::{debug, warn};
use webcam2rtsp_core::{Backend, CameraDescriptor, ControlDesc, ControlValue};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFActivate, IMFAttributes, IMFMediaSource, IMFMediaType, IMFSample,
    IMFSourceReader, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM,
    MF_SOURCE_READERF_ERROR, MF_VERSION, MFCreateAttributes, MFCreateMediaType,
    MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources, MFMediaType_Video, MFSTARTUP_LITE,
    MFStartup, MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::core::{GUID, Interface as _, PWSTR};

use crate::capture::{CameraOptions, VideoSource};
use crate::error::{MediaError, Result};
use crate::frame::{FrameFormat, VideoFrame};
use crate::windows_controls::DsControls;

/// Media Foundation can be started once per process.
static MF_READY: OnceLock<std::result::Result<(), String>> = OnceLock::new();

fn init_media_foundation() -> Result<()> {
    let result = MF_READY.get_or_init(|| {
        // SAFETY: MFStartup has no preconditions; the library stays loaded for
        // the whole process, so the missing MFShutdown is intentional.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.map_err(|error| error.to_string())
    });
    result.clone().map_err(MediaError::Device)
}

/// Initializes COM for the calling thread. MTA is the apartment expected by
/// Media Foundation capture devices.
fn init_com() {
    // SAFETY: CoInitializeEx accepts a null reserved pointer. S_FALSE and
    // RPC_E_CHANGED_MODE both mean COM is already available on this thread.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

fn device_error(context: &str, error: windows::core::Error) -> MediaError {
    MediaError::Device(format!("{context}: {error}"))
}

fn set_attribute_guid(attributes: &IMFAttributes, key: &GUID, value: &GUID) -> Result<()> {
    // SAFETY: Both GUID pointers are valid for the call; the attribute store
    // is owned by this process.
    unsafe { attributes.SetGUID(key, value) }.map_err(|error| device_error("set GUID", error))
}

fn set_attribute_u32(attributes: &IMFAttributes, key: &GUID, value: u32) -> Result<()> {
    // SAFETY: The attribute store is valid; the GUID is a valid key.
    unsafe { attributes.SetUINT32(key, value) }.map_err(|error| device_error("set UINT32", error))
}

fn set_attribute_u64(attributes: &IMFAttributes, key: &GUID, value: u64) -> Result<()> {
    // SAFETY: The attribute store is valid; the GUID is a valid key.
    unsafe { attributes.SetUINT64(key, value) }.map_err(|error| device_error("set UINT64", error))
}

fn get_attribute_guid(attributes: &IMFAttributes, key: &GUID) -> Result<GUID> {
    // SAFETY: The attribute store is valid; the GUID is a valid key.
    unsafe { attributes.GetGUID(key) }.map_err(|error| device_error("get GUID", error))
}

fn get_attribute_u64(attributes: &IMFAttributes, key: &GUID) -> Result<u64> {
    // SAFETY: The attribute store is valid; the GUID is a valid key.
    unsafe { attributes.GetUINT64(key) }.map_err(|error| device_error("get UINT64", error))
}

fn attribute_string(attributes: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut value = PWSTR::null();
    let mut length = 0_u32;
    // SAFETY: The buffer is allocated by COM and returned through `value`.
    let result = unsafe { attributes.GetAllocatedString(key, &mut value, &mut length) };
    let text = if result.is_ok() && !value.is_null() {
        // SAFETY: COM returned a null-terminated UTF-16 string.
        unsafe { value.to_string() }.ok()
    } else {
        None
    };
    if !value.is_null() {
        // SAFETY: `value` came from the COM task allocator.
        unsafe { CoTaskMemFree(Some(value.as_ptr().cast())) };
    }
    text
}

fn with_activates<T>(f: impl FnOnce(&[Option<IMFActivate>]) -> Result<T>) -> Result<T> {
    let mut attributes: Option<IMFAttributes> = None;
    // SAFETY: Out-parameter is valid and initialized to null.
    unsafe { MFCreateAttributes(&mut attributes, 1) }
        .map_err(|error| device_error("create attributes", error))?;
    let attributes = attributes
        .ok_or_else(|| MediaError::Device("MFCreateAttributes returned null".to_owned()))?;

    set_attribute_guid(
        &attributes,
        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    )?;

    let mut devices: *mut Option<IMFActivate> = null_mut();
    let mut count = 0_u32;
    // SAFETY: `devices`/`count` are valid out-parameters. On success COM
    // allocates an array of `count` interface pointers with the task allocator.
    unsafe { MFEnumDeviceSources(&attributes, &mut devices, &mut count) }
        .map_err(|error| device_error("enumerate devices", error))?;

    if devices.is_null() || count == 0 {
        if !devices.is_null() {
            // SAFETY: Array came from the COM task allocator.
            unsafe { CoTaskMemFree(Some(devices.cast())) };
        }
        return f(&[]);
    }

    // Take ownership of every interface pointer, then free only the array.
    // Dropping the Vec releases each IMFActivate.
    let mut owned = Vec::with_capacity(count as usize);
    for index in 0..count as usize {
        // SAFETY: The array contains `count` initialized Option<IMFActivate>.
        owned.push(unsafe { std::ptr::read(devices.add(index)) });
    }
    // SAFETY: Array came from the COM task allocator; interfaces were moved out.
    unsafe { CoTaskMemFree(Some(devices.cast())) };

    f(&owned)
}

fn activate_source(activate: &IMFActivate) -> Result<IMFMediaSource> {
    // SAFETY: The activation object refers to a video capture device and MF
    // returns an IMFMediaSource after a successful QI.
    unsafe { activate.ActivateObject() }.map_err(|error| device_error("activate camera", error))
}

pub fn enumerate_cameras() -> Result<Vec<CameraDescriptor>> {
    init_media_foundation()?;
    init_com();

    with_activates(|devices| {
        let mut cameras = Vec::with_capacity(devices.len());
        for activate in devices.iter().flatten() {
            let name = attribute_string(activate, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
                .unwrap_or_else(|| "Camera".to_owned());
            let path = attribute_string(
                activate,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
            )
            .unwrap_or_default();
            if path.is_empty() {
                warn!(%name, "camera has no symbolic link; skipping");
                continue;
            }
            cameras.push(CameraDescriptor::new(
                name,
                path.clone(),
                path,
                Backend::MediaFoundation,
            ));
        }
        Ok(cameras)
    })
}

struct MfSource {
    reader: IMFSourceReader,
    descriptor: CameraDescriptor,
    format: FrameFormat,
    width: u32,
    height: u32,
    fps: u32,
    controls: Option<DsControls>,
}

impl MfSource {
    fn open(descriptor: &CameraDescriptor, options: &CameraOptions) -> Result<Self> {
        init_media_foundation()?;
        init_com();

        with_activates(|devices| {
            let activate = devices
                .iter()
                .flatten()
                .find(|activate| {
                    attribute_string(
                        activate,
                        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                    )
                    .is_some_and(|path| path == descriptor.path)
                })
                .or_else(|| {
                    devices.iter().flatten().find(|activate| {
                        attribute_string(activate, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
                            .is_some_and(|name| name == descriptor.name)
                    })
                })
                .ok_or_else(|| MediaError::NotFound(descriptor.name.clone()))?;

            let source = activate_source(activate)?;

            let mut reader_attributes: Option<IMFAttributes> = None;
            // SAFETY: Out-parameter is valid.
            unsafe { MFCreateAttributes(&mut reader_attributes, 2) }
                .map_err(|error| device_error("create reader attributes", error))?;
            let reader_attributes = reader_attributes
                .ok_or_else(|| MediaError::Device("MFCreateAttributes returned null".to_owned()))?;
            set_attribute_u32(
                &reader_attributes,
                &MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
                1,
            )?;

            // SAFETY: `source` is a valid media source and attributes are ours.
            let reader =
                unsafe { MFCreateSourceReaderFromMediaSource(&source, &reader_attributes) }
                    .map_err(|error| device_error("create source reader", error))?;

            let format = configure_reader(&reader, options)?;
            let (width, height, fps) = negotiate_format(&reader, options, format)?;
            let controls = DsControls::open(&descriptor.path, &descriptor.name);

            debug!(camera = %descriptor.name, width, height, fps, format = format.as_str(), "camera opened");
            Ok(Self {
                reader,
                descriptor: descriptor.clone(),
                format,
                width,
                height,
                fps,
                controls,
            })
        })
    }
}

fn configure_reader(reader: &IMFSourceReader, options: &CameraOptions) -> Result<FrameFormat> {
    // SAFETY: Constants and a valid reader are passed in.
    unsafe {
        reader
            .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
            .map_err(|error| device_error("disable streams", error))?;
        reader
            .SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true)
            .map_err(|error| device_error("select video stream", error))?;
    }

    let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

    if options.prefer_native_h264 {
        let h264 = h264_type()?;
        // SAFETY: `h264` is a fully initialized media type.
        match unsafe { reader.SetCurrentMediaType(stream, None, &h264) } {
            Ok(()) => return Ok(FrameFormat::H264),
            Err(error) => {
                debug!(
                    %error,
                    "camera rejected native H.264 output; falling back to NV12"
                );
            }
        }
    }

    let full = requested_type(options.width, options.height, options.fps)?;

    // SAFETY: `full` is a fully initialized media type.
    let applied = unsafe { reader.SetCurrentMediaType(stream, None, &full) };
    if applied.is_ok() {
        return Ok(FrameFormat::Nv12);
    }
    debug!(
        width = options.width,
        height = options.height,
        error = %applied.err().map_or_else(String::new, |error| error.to_string()),
        "requested geometry rejected; falling back to native geometry"
    );

    let basic = nv12_type()?;
    // SAFETY: `basic` declares NV12 and lets the reader pick geometry.
    unsafe { reader.SetCurrentMediaType(stream, None, &basic) }
        .map_err(|error| device_error("set NV12 output type", error))?;
    Ok(FrameFormat::Nv12)
}

fn nv12_type() -> Result<IMFMediaType> {
    video_type(&MFVideoFormat_NV12)
}

fn h264_type() -> Result<IMFMediaType> {
    video_type(&MFVideoFormat_H264)
}

fn video_type(subtype: &GUID) -> Result<IMFMediaType> {
    // SAFETY: Factory allocates and returns a valid media type.
    let media_type =
        unsafe { MFCreateMediaType() }.map_err(|error| device_error("create media type", error))?;
    set_attribute_guid(&media_type, &MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    set_attribute_guid(&media_type, &MF_MT_SUBTYPE, subtype)?;
    Ok(media_type)
}

fn requested_type(width: u32, height: u32, fps: u32) -> Result<IMFMediaType> {
    let media_type = nv12_type()?;
    set_attribute_u64(
        &media_type,
        &MF_MT_FRAME_SIZE,
        (u64::from(width) << 32) | u64::from(height),
    )?;
    set_attribute_u64(&media_type, &MF_MT_FRAME_RATE, (u64::from(fps) << 32) | 1)?;
    set_attribute_u32(
        &media_type,
        &MF_MT_INTERLACE_MODE,
        MFVideoInterlace_Progressive.0 as u32,
    )?;
    Ok(media_type)
}

fn negotiate_format(
    reader: &IMFSourceReader,
    options: &CameraOptions,
    format: FrameFormat,
) -> Result<(u32, u32, u32)> {
    let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    // SAFETY: The stream was selected and the reader is valid.
    let current = unsafe { reader.GetCurrentMediaType(stream) }
        .map_err(|error| device_error("read negotiated type", error))?;

    let subtype = get_attribute_guid(&current, &MF_MT_SUBTYPE)?;
    let expected = match format {
        FrameFormat::H264 => MFVideoFormat_H264,
        _ => MFVideoFormat_NV12,
    };
    if subtype != expected {
        return Err(MediaError::Unsupported(
            "camera did not accept the negotiated output type".to_owned(),
        ));
    }

    let size = get_attribute_u64(&current, &MF_MT_FRAME_SIZE)?;
    let width = u32::try_from(size >> 32).unwrap_or(options.width);
    let height = u32::try_from(size & 0xffff_ffff).unwrap_or(options.height);
    let rate = get_attribute_u64(&current, &MF_MT_FRAME_RATE)
        .unwrap_or((u64::from(options.fps) << 32) | 1);
    let numerator = u32::try_from(rate >> 32).unwrap_or(options.fps);
    let denominator = u32::try_from(rate & 0xffff_ffff).unwrap_or(1).max(1);
    let fps = (numerator / denominator).max(1);

    if width == 0 || height == 0 {
        return Err(MediaError::Device(
            "camera reported a zero frame size".to_owned(),
        ));
    }

    Ok((width, height, fps))
}

fn read_sample(reader: &IMFSourceReader) -> Result<Option<(IMFSample, Duration)>> {
    let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    loop {
        let mut flags = 0_u32;
        let mut timestamp = 0_i64;
        let mut sample: Option<IMFSample> = None;

        // SAFETY: All out-parameters are valid; ReadSample blocks until a
        // frame arrives or the stream ends.
        unsafe {
            reader.ReadSample(
                stream,
                0,
                None,
                Some(&mut flags),
                Some(&mut timestamp),
                Some(&mut sample),
            )
        }
        .map_err(|error| device_error("read sample", error))?;

        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            return Ok(None);
        }
        if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
            return Err(MediaError::Device(
                "Media Foundation reported a source error".to_owned(),
            ));
        }
        if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
            return Err(MediaError::Device(
                "camera changed its media type mid-stream; restarting capture".to_owned(),
            ));
        }

        if let Some(sample) = sample {
            let micros = u64::try_from(timestamp.max(0)).unwrap_or(0) / 10;
            return Ok(Some((sample, Duration::from_micros(micros))));
        }
        // Stream tick without a sample; keep waiting.
    }
}

fn sample_to_frame(
    sample: &IMFSample,
    format: FrameFormat,
    width: u32,
    height: u32,
    pts: Duration,
) -> Result<VideoFrame> {
    // SAFETY: The sample is valid and owns at least one buffer.
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }
        .map_err(|error| device_error("contiguous buffer", error))?;

    // SAFETY: The buffer is valid.
    let mut length = unsafe {
        buffer
            .GetCurrentLength()
            .map_err(|error| device_error("buffer length", error))?
    };

    if format == FrameFormat::H264 {
        return copy_h264_buffer(&buffer, width, height, pts);
    }

    if let Some((bytes, stride)) = copy_2d_buffer(&buffer, height, length)? {
        return VideoFrame::new(bytes, FrameFormat::Nv12, width, height, stride, pts);
    }

    let mut data_ptr: *mut u8 = null_mut();
    // SAFETY: Lock returns a pointer valid until Unlock, called below.
    unsafe { buffer.Lock(&mut data_ptr, None, Some(&mut length)) }
        .map_err(|error| device_error("lock buffer", error))?;

    if data_ptr.is_null() || length == 0 {
        // SAFETY: Buffer was locked above.
        unsafe { buffer.Unlock() }.ok();
        return Err(MediaError::Device(
            "camera returned an empty buffer".to_owned(),
        ));
    }

    let height_usize = height as usize;
    let y_len = height_usize * 3 / 2;
    if y_len == 0 || !(length as usize).is_multiple_of(y_len) {
        // SAFETY: Paired with Lock above.
        unsafe { buffer.Unlock() }.ok();
        return Err(MediaError::Device(format!(
            "NV12 buffer has unexpected padding ({} bytes for {width}x{height})",
            length
        )));
    }
    let stride = length as usize / y_len;
    let needed = stride.saturating_mul(y_len);
    let copy_len = needed.min(length as usize);

    // SAFETY: `data_ptr` points to `length` readable bytes while locked.
    let bytes = unsafe { std::slice::from_raw_parts(data_ptr, copy_len) }.to_vec();
    // SAFETY: Paired with Lock above.
    unsafe { buffer.Unlock() }.ok();

    VideoFrame::new(bytes, FrameFormat::Nv12, width, height, stride, pts)
}

/// Copies one native H.264 access unit. The buffer is passed through untouched;
/// AVCC-to-Annex-B normalization happens in the pipeline.
fn copy_h264_buffer(
    buffer: &windows::Win32::Media::MediaFoundation::IMFMediaBuffer,
    width: u32,
    height: u32,
    pts: Duration,
) -> Result<VideoFrame> {
    let mut data_ptr: *mut u8 = null_mut();
    let mut length = 0_u32;
    // SAFETY: Lock returns a pointer valid until Unlock, called below.
    unsafe { buffer.Lock(&mut data_ptr, None, Some(&mut length)) }
        .map_err(|error| device_error("lock H.264 buffer", error))?;

    if data_ptr.is_null() || length == 0 {
        // SAFETY: Buffer was locked above.
        unsafe { buffer.Unlock() }.ok();
        return Err(MediaError::Device(
            "camera returned an empty H.264 buffer".to_owned(),
        ));
    }

    // SAFETY: `data_ptr` points to `length` readable bytes while locked.
    let bytes = unsafe { std::slice::from_raw_parts(data_ptr, length as usize) }.to_vec();
    // SAFETY: Paired with Lock above.
    unsafe { buffer.Unlock() }.ok();

    VideoFrame::new(bytes, FrameFormat::H264, width, height, 0, pts)
}

/// Uses the authoritative row pitch from `IMF2DBuffer` when the driver exposes
/// it, avoiding stride guessing on the contiguous fallback.
fn copy_2d_buffer(
    buffer: &windows::Win32::Media::MediaFoundation::IMFMediaBuffer,
    height: u32,
    length: u32,
) -> Result<Option<(Vec<u8>, usize)>> {
    let Ok(buffer_2d) = buffer.cast::<IMF2DBuffer>() else {
        return Ok(None);
    };

    let mut scanline: *mut u8 = null_mut();
    let mut pitch = 0_i32;
    // SAFETY: Out-parameters are valid and unlocked in the same scope.
    if unsafe { buffer_2d.Lock2D(&mut scanline, &mut pitch) }.is_err() {
        return Ok(None);
    }

    let result = if pitch > 0 {
        let stride = pitch as usize;
        let needed = stride * height as usize * 3 / 2;
        if scanline.is_null() || (length as usize) < needed {
            None
        } else {
            // SAFETY: The buffer is locked and reports at least `needed` bytes.
            Some((
                unsafe { std::slice::from_raw_parts(scanline, needed) }.to_vec(),
                stride,
            ))
        }
    } else {
        None
    };

    // SAFETY: Paired with Lock2D.
    unsafe { buffer_2d.Unlock2D() }.ok();
    Ok(result)
}

impl VideoSource for MfSource {
    fn descriptor(&self) -> &CameraDescriptor {
        &self.descriptor
    }

    fn format(&self) -> FrameFormat {
        self.format
    }

    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn frame_rate(&self) -> u32 {
        self.fps
    }

    fn read_frame(&mut self) -> Result<Option<VideoFrame>> {
        let Some((sample, pts)) = read_sample(&self.reader)? else {
            return Ok(None);
        };
        sample_to_frame(&sample, self.format, self.width, self.height, pts).map(Some)
    }

    fn controls(&mut self) -> Result<Vec<ControlDesc>> {
        Ok(self
            .controls
            .as_ref()
            .map(DsControls::controls)
            .unwrap_or_default())
    }

    fn set_control(&mut self, id: &str, value: ControlValue) -> Result<()> {
        match &mut self.controls {
            Some(controls) => controls.set(id, value).map_err(MediaError::Control),
            None => Err(MediaError::Control(
                "this camera does not expose DirectShow controls".to_owned(),
            )),
        }
    }
}

impl std::fmt::Debug for MfSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MfSource")
            .field("camera", &self.descriptor.name)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("fps", &self.fps)
            .finish_non_exhaustive()
    }
}

pub fn open_camera(
    descriptor: &CameraDescriptor,
    options: &CameraOptions,
) -> Result<Box<dyn VideoSource>> {
    Ok(Box::new(MfSource::open(descriptor, options)?))
}
