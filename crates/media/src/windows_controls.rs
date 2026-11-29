//! Camera controls through DirectShow property interfaces.
//!
//! Media Foundation does not expose the UVC image/camera properties, but the
//! DirectShow filter for the same device implements `IAMVideoProcAmp` and
//! `IAMCameraControl`. We open the filter on demand (control-only, pins are not
//! connected), describe what the driver advertises, and write values on request.
//!
//! Writes stay on the capture thread: DirectShow COM interfaces are apartment
//! bound and not `Send`, so moving them to a worker would require COM
//! marshalling. Property puts are normally sub-millisecond. V4L2, where a write
//! can block for up to two seconds, uses a dedicated control thread instead.

#![allow(unsafe_code)] // Thin, documented COM wrapper.

use std::collections::HashMap;

use tracing::debug;
use webcam2rtsp_core::slug::slugify_limited;
use webcam2rtsp_core::{ControlDesc, ControlGroup, ControlKind, ControlValue};
use windows::Win32::Media::DirectShow::{
    IAMCameraControl, IAMVideoProcAmp, IBaseFilter, ICreateDevEnum,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, CreateBindCtx,
};
use windows::core::Interface as _;

/// `IAMVideoProcAmp` property ids.
const PROC_PROPERTIES: [(i32, &str, ControlGroup); 10] = [
    (0, "Brightness", ControlGroup::Image),
    (1, "Contrast", ControlGroup::Image),
    (2, "Hue", ControlGroup::Image),
    (3, "Saturation", ControlGroup::Image),
    (4, "Sharpness", ControlGroup::Image),
    (5, "Gamma", ControlGroup::Image),
    (6, "Color enable", ControlGroup::Image),
    (7, "White balance", ControlGroup::Image),
    (8, "Backlight compensation", ControlGroup::Image),
    (9, "Gain", ControlGroup::Image),
];

/// `IAMCameraControl` property ids.
const CAMERA_PROPERTIES: [(i32, &str, ControlGroup); 7] = [
    (0, "Pan", ControlGroup::Camera),
    (1, "Tilt", ControlGroup::Camera),
    (2, "Roll", ControlGroup::Camera),
    (3, "Zoom", ControlGroup::Camera),
    (4, "Exposure", ControlGroup::Camera),
    (5, "Iris", ControlGroup::Camera),
    (6, "Focus", ControlGroup::Camera),
];

const FLAG_AUTO: i32 = 0x0001;
const FLAG_MANUAL: i32 = 0x0002;

/// `CLSID_SYSTEM_DEVICE_ENUM`, which windows-rs does not generate as a constant.
const CLSID_SYSTEM_DEVICE_ENUM: windows::core::GUID =
    windows::core::GUID::from_u128(0x62be5d10_60eb_11d0_bd3b_00a0c911ce86);
/// `CLSID_VIDEO_INPUT_DEVICE_CATEGORY`.
const CLSID_VIDEO_INPUT_DEVICE_CATEGORY: windows::core::GUID =
    windows::core::GUID::from_u128(0x860bb310_5d01_11d0_bd3b_00a0c911ce86);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Interface {
    ProcAmp,
    Camera,
}

struct Binding {
    interface: Interface,
    property: i32,
    auto_toggle: bool,
    manual_value: i32,
}

/// Control-only DirectShow view of one camera.
pub struct DsControls {
    proc_amp: Option<IAMVideoProcAmp>,
    camera: Option<IAMCameraControl>,
    bindings: HashMap<String, Binding>,
    described: Vec<ControlDesc>,
}

impl std::fmt::Debug for DsControls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DsControls")
            .field("proc_amp", &self.proc_amp.is_some())
            .field("camera", &self.camera.is_some())
            .field("controls", &self.described.len())
            .finish()
    }
}

impl DsControls {
    /// Opens the DirectShow filter that matches a Media Foundation device.
    ///
    /// Returns `None` when the device is not present in DirectShow or another
    /// process holds it exclusively.
    pub fn open(device_path: &str, friendly_name: &str) -> Option<Self> {
        let filter = match open_filter(device_path, friendly_name) {
            Ok(filter) => filter,
            Err(error) => {
                debug!(%error, "DirectShow controls unavailable");
                return None;
            }
        };

        let proc_amp: Option<IAMVideoProcAmp> = filter.cast().ok();
        let camera: Option<IAMCameraControl> = filter.cast().ok();
        if proc_amp.is_none() && camera.is_none() {
            return None;
        }

        let mut this = Self {
            proc_amp,
            camera,
            bindings: HashMap::new(),
            described: Vec::new(),
        };
        this.describe();
        Some(this)
    }

    fn describe(&mut self) {
        for (property, label, group) in PROC_PROPERTIES {
            self.describe_one(Interface::ProcAmp, property, label, group);
        }
        for (property, label, group) in CAMERA_PROPERTIES {
            self.describe_one(Interface::Camera, property, label, group);
        }
    }

    fn describe_one(
        &mut self,
        interface: Interface,
        property: i32,
        label: &str,
        group: ControlGroup,
    ) {
        let Some((min, max, step, _default, caps, current, current_flags)) =
            self.range(interface, property)
        else {
            return;
        };
        if min >= max {
            return;
        }

        let id = slugify_limited(label, 64, "control");
        let manual_supported = caps & FLAG_MANUAL != 0;
        let auto_supported = caps & FLAG_AUTO != 0;

        self.described.push(ControlDesc {
            id: id.clone(),
            label: label.to_owned(),
            group,
            kind: ControlKind::Integer {
                min: i64::from(min),
                max: i64::from(max),
                step: i64::from(step.max(0)),
                default: i64::from(current.clamp(min, max)),
            },
            read_only: !manual_supported,
            inactive: false,
        });
        self.bindings.insert(
            id,
            Binding {
                interface,
                property,
                auto_toggle: false,
                manual_value: current,
            },
        );

        if auto_supported {
            let auto_id = format!("{}-auto", slugify_limited(label, 64, "control"));
            // Do not expose the auto toggle for controls where the driver
            // reports no manual mode; those are already effectively automatic.
            if manual_supported {
                self.described.push(ControlDesc {
                    id: auto_id.clone(),
                    label: format!("{label} (auto)"),
                    group,
                    kind: ControlKind::Boolean {
                        default: current_flags & FLAG_AUTO != 0,
                    },
                    read_only: false,
                    inactive: false,
                });
                self.bindings.insert(
                    auto_id,
                    Binding {
                        interface,
                        property,
                        auto_toggle: true,
                        manual_value: current,
                    },
                );
            }
        }
    }

    fn range(
        &self,
        interface: Interface,
        property: i32,
    ) -> Option<(i32, i32, i32, i32, i32, i32, i32)> {
        let mut min = 0_i32;
        let mut max = 0_i32;
        let mut step = 0_i32;
        let mut default = 0_i32;
        let mut caps = 0_i32;
        let mut value = 0_i32;
        let mut flags = 0_i32;

        match interface {
            Interface::ProcAmp => {
                let proc_amp = self.proc_amp.as_ref()?;
                // SAFETY: All pointers refer to initialized stack variables
                // that live for the duration of the call.
                unsafe {
                    proc_amp
                        .GetRange(
                            property,
                            &mut min,
                            &mut max,
                            &mut step,
                            &mut default,
                            &mut caps,
                        )
                        .ok()?;
                    proc_amp.Get(property, &mut value, &mut flags).ok()?;
                }
            }
            Interface::Camera => {
                let camera = self.camera.as_ref()?;
                // SAFETY: Same as above.
                unsafe {
                    camera
                        .GetRange(
                            property,
                            &mut min,
                            &mut max,
                            &mut step,
                            &mut default,
                            &mut caps,
                        )
                        .ok()?;
                    camera.Get(property, &mut value, &mut flags).ok()?;
                }
            }
        }

        Some((min, max, step, default, caps, value, flags))
    }

    /// Describes the controls advertised by the driver.
    #[must_use]
    pub fn controls(&self) -> Vec<ControlDesc> {
        self.described.clone()
    }

    /// Writes one control value.
    ///
    /// # Errors
    ///
    /// Returns a human-readable message when the id is unknown or DirectShow
    /// rejects the value.
    pub fn set(&mut self, id: &str, value: ControlValue) -> Result<(), String> {
        let Some(binding) = self.bindings.get(id) else {
            return Err(format!("unknown control '{id}'"));
        };

        let (flags, raw, is_auto_toggle) = if binding.auto_toggle {
            let auto = value.as_bool().ok_or("expected a boolean")?;
            (
                if auto { FLAG_AUTO } else { FLAG_MANUAL },
                binding.manual_value,
                true,
            )
        } else {
            let raw = value.as_i64().ok_or("expected an integer")?;
            let raw = i32::try_from(raw).map_err(|_| "value out of range")?;
            (FLAG_MANUAL, raw, false)
        };
        let interface = binding.interface;
        let property = binding.property;

        match interface {
            Interface::ProcAmp => {
                let proc_amp = self.proc_amp.as_ref().ok_or("interface went away")?;
                // SAFETY: The interface is alive and the property id came from
                // the set this value was described from.
                unsafe { proc_amp.Set(property, raw, flags) }.map_err(|error| error.to_string())?;
            }
            Interface::Camera => {
                let camera = self.camera.as_ref().ok_or("interface went away")?;
                // SAFETY: Same as above.
                unsafe { camera.Set(property, raw, flags) }.map_err(|error| error.to_string())?;
            }
        }

        if !is_auto_toggle {
            // The manual and the "(auto)" control are separate bindings for
            // the same driver property; keep both cached values in sync.
            for binding in self.bindings.values_mut() {
                if binding.interface == interface && binding.property == property {
                    binding.manual_value = raw;
                }
            }
        }
        Ok(())
    }
}

fn open_filter(device_path: &str, friendly_name: &str) -> windows::core::Result<IBaseFilter> {
    // SAFETY: COM is initialized by the encloser (MF open path). All returned
    // pointers are owned by windows-rs wrappers.
    unsafe {
        let enumerator: ICreateDevEnum =
            CoCreateInstance(&CLSID_SYSTEM_DEVICE_ENUM, None, CLSCTX_INPROC_SERVER)?;
        let mut class_enumerator = None;
        enumerator.CreateClassEnumerator(
            &CLSID_VIDEO_INPUT_DEVICE_CATEGORY,
            &mut class_enumerator,
            0,
        )?;
        let class_enumerator = class_enumerator.ok_or_else(|| {
            windows::core::Error::new(windows::Win32::Foundation::E_FAIL, "no video input devices")
        })?;

        let bind_context = CreateBindCtx(0)?;
        let needle = pnp_key(device_path);
        let name_needle = friendly_name.to_ascii_lowercase();

        loop {
            // SAFETY: `moniker` is a valid one-element out-buffer.
            let moniker = {
                let mut moniker: Option<windows::Win32::System::Com::IMoniker> = None;
                let hr = class_enumerator.Next(std::slice::from_mut(&mut moniker), None);
                if hr.is_err() {
                    break;
                }
                moniker
            };
            let Some(moniker) = moniker else {
                break;
            };

            let display = moniker.GetDisplayName(&bind_context, None).ok();
            let display_text = display
                .map(|value| {
                    let text = value.to_string().unwrap_or_default();
                    if !value.is_null() {
                        CoTaskMemFree(Some(value.as_ptr().cast()));
                    }
                    text
                })
                .unwrap_or_default();

            let key = pnp_key(&display_text);
            let matches = (!needle.is_empty() && key == needle)
                || (!name_needle.is_empty()
                    && display_text.to_ascii_lowercase().contains(&name_needle));
            debug!(%display_text, %needle, %key, matches, "DirectShow device");
            if !matches {
                continue;
            }

            let filter: IBaseFilter = moniker.BindToObject(&bind_context, None)?;
            return Ok(filter);
        }
    }

    Err(windows::core::Error::new(
        windows::Win32::Foundation::E_FAIL,
        "camera not found in DirectShow",
    ))
}

fn pnp_key(value: &str) -> String {
    let cleaned = value
        .trim_start_matches("@device:pnp:")
        .trim_start_matches(r"\\?\");
    let key = cleaned.split("#{").next().unwrap_or(cleaned);
    key.trim_end_matches("\\global").to_ascii_lowercase()
}
