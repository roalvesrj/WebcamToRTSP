//! Backend-independent description of camera controls.
//!
//! Windows exposes controls through DirectShow (`IAMVideoProcAmp` /
//! `IAMCameraControl`) and Linux through V4L2. Both are mapped into this small
//! model so the tray, the dashboard and the configuration file can treat them
//! uniformly.

use serde::{Deserialize, Serialize};

/// Grouping used by the UI to keep related controls together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlGroup {
    /// Image quality (brightness, contrast, ...).
    Image,
    /// Mechanical or sensor controls (pan, tilt, zoom, exposure, ...).
    Camera,
    /// LED, torch or privacy shutter.
    Led,
    /// Anything the backend cannot classify.
    Other,
}

/// One choice in a menu control.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MenuEntry {
    /// Raw value passed back to the backend.
    pub value: i64,
    /// Display label.
    pub label: String,
}

/// Shape and limits of a control.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlKind {
    /// Bounded integer control.
    Integer {
        /// Minimum accepted value.
        min: i64,
        /// Maximum accepted value.
        max: i64,
        /// Step between accepted values (may be zero when the device does not
        /// report one).
        step: i64,
        /// Value the device reports as default.
        default: i64,
    },
    /// On/off control.
    Boolean {
        /// Value the device reports as default.
        default: bool,
    },
    /// Enumerated control; values are integers with human-readable labels.
    Menu {
        /// Available entries.
        entries: Vec<MenuEntry>,
        /// Default raw value.
        default: i64,
    },
    /// Momentary action (for example "reset to defaults").
    Button,
}

/// Description of a control advertised by a camera.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlDesc {
    /// Stable identifier within a camera, e.g. `brightness` or `flash_led_mode`.
    pub id: String,
    /// Display label.
    pub label: String,
    /// UI grouping.
    pub group: ControlGroup,
    /// Range or enum definition.
    pub kind: ControlKind,
    /// The device does not allow writes.
    pub read_only: bool,
    /// The control is currently unavailable (auto mode or hardware switch).
    pub inactive: bool,
}

impl ControlDesc {
    /// Creates a control description with the common defaults.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        label: impl Into<String>,
        group: ControlGroup,
        kind: ControlKind,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            group,
            kind,
            read_only: false,
            inactive: false,
        }
    }

    /// Clamps an integer value to the control range, if it is an integer control.
    #[must_use]
    pub fn clamp(&self, value: i64) -> Option<i64> {
        match &self.kind {
            ControlKind::Integer { min, max, .. } => Some(value.clamp(*min, *max)),
            ControlKind::Boolean { .. } | ControlKind::Button => None,
            ControlKind::Menu { entries, .. } => entries
                .iter()
                .map(|entry| entry.value)
                .find(|candidate| *candidate == value),
        }
    }
}

/// A concrete control value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ControlValue {
    /// Numeric value for integer and menu controls.
    Integer(i64),
    /// Boolean value for switches.
    Boolean(bool),
}

impl ControlValue {
    /// Returns the value as an integer when possible.
    #[must_use]
    pub fn as_i64(self) -> Option<i64> {
        match self {
            Self::Integer(value) => Some(value),
            Self::Boolean(value) => Some(i64::from(value)),
        }
    }

    /// Returns the value as a boolean when possible.
    #[must_use]
    pub fn as_bool(self) -> Option<bool> {
        match self {
            Self::Integer(value) => Some(value != 0),
            Self::Boolean(value) => Some(value),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_integer_controls() {
        let control = ControlDesc::new(
            "brightness",
            "Brightness",
            ControlGroup::Image,
            ControlKind::Integer {
                min: 0,
                max: 100,
                step: 1,
                default: 50,
            },
        );
        assert_eq!(control.clamp(120), Some(100));
        assert_eq!(control.clamp(-4), Some(0));
    }

    #[test]
    fn rejects_unknown_menu_values() {
        let control = ControlDesc::new(
            "power_line",
            "Power line frequency",
            ControlGroup::Image,
            ControlKind::Menu {
                entries: vec![
                    MenuEntry {
                        value: 1,
                        label: "50 Hz".to_owned(),
                    },
                    MenuEntry {
                        value: 2,
                        label: "60 Hz".to_owned(),
                    },
                ],
                default: 1,
            },
        );
        assert_eq!(control.clamp(2), Some(2));
        assert_eq!(control.clamp(3), None);
    }

    #[test]
    fn boolean_values_convert_both_ways() {
        assert_eq!(ControlValue::Boolean(true).as_i64(), Some(1));
        assert_eq!(ControlValue::Integer(0).as_bool(), Some(false));
    }
}
