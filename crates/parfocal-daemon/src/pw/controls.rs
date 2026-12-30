//! Camera settings as properties of the node. Names, values and coordinates are those of
//! libcamera, because that is what camera apps already know.

use super::params::{id, object};
use crate::{CameraDescription, Controls, Part};
use pipewire::spa::{
    pod::{deserialize::PodDeserializer, ChoiceValue, Pod, Property, Value, ValueArray},
    sys::*,
    utils::{Choice, ChoiceEnum, ChoiceFlags},
};
use std::io;

const CROP: u32 = SPA_PROP_START_CUSTOM + 1;
const EXPOSURE_MODE: u32 = SPA_PROP_START_CUSTOM + 2;
const EXPOSURE_TIME: u32 = SPA_PROP_START_CUSTOM + 3;
const GAIN_MODE: u32 = SPA_PROP_START_CUSTOM + 4;
const GAIN: u32 = SPA_PROP_START_CUSTOM + 5;
const EXPOSURE_VALUE: u32 = SPA_PROP_START_CUSTOM + 6;
const WINDOWS: u32 = SPA_PROP_START_CUSTOM + 7;
const METERING: u32 = SPA_PROP_START_CUSTOM + 8;
const FOCUS_MODE: u32 = SPA_PROP_START_CUSTOM + 9;
const FOCUS_TRIGGER: u32 = SPA_PROP_START_CUSTOM + 10;

const MANUAL: i32 = 1;
const METERING_WINDOWS: i32 = 1;
const FOCUS_ONCE: i32 = 1;
const FOCUS_CONTINUOUS: i32 = 2;
const TRIGGER_START: i32 = 0;

/// What clients set. `ExposureTime` and `AnalogueGain` only count in manual mode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Properties {
    crop: Option<Part>,
    windows: Option<Part>,
    metering: i32,
    exposure_mode: i32,
    exposure_us: Option<u32>,
    gain_mode: i32,
    gain: Option<f32>,
    exposure_value: f32,
    focus_mode: i32,
}

impl Default for Properties {
    fn default() -> Self {
        Self {
            crop: None,
            windows: None,
            metering: 0,
            exposure_mode: 0,
            exposure_us: None,
            gain_mode: 0,
            gain: None,
            exposure_value: 0.0,
            focus_mode: FOCUS_CONTINUOUS,
        }
    }
}

impl Properties {
    pub fn controls(&self) -> Controls {
        Controls {
            crop: self.crop,
            window: self.windows.filter(|_| self.metering == METERING_WINDOWS),
            exposure_us: self.exposure_us,
            gain: self.gain,
            exposure_compensation: self.exposure_value,
            // Manual without a value keeps the present one.
            lock_time: self.exposure_mode == MANUAL,
            lock_gain: self.gain_mode == MANUAL,
            focus_once: self.focus_mode == FOCUS_ONCE,
        }
    }

    /// Take over the properties in `pod`. Returns whether to search the focus now. Unknown
    /// properties and useless values change nothing.
    pub fn update(&mut self, camera: &CameraDescription, pod: &Pod) -> bool {
        let mut trigger = false;
        let Ok((_, Value::Object(props))) = PodDeserializer::deserialize_any_from(pod.as_bytes()) else {
            return false;
        };
        for p in props.properties {
            match (p.key, p.value) {
                (CROP, Value::ValueArray(ValueArray::Int(v))) => self.crop = part(&v, camera.area).or(self.crop),
                (WINDOWS, Value::ValueArray(ValueArray::Int(v))) => {
                    self.windows = part(&v, camera.area).or(self.windows)
                }
                (METERING, Value::Int(v)) => self.metering = v,
                (EXPOSURE_MODE, Value::Int(v)) => self.exposure_mode = v,
                (EXPOSURE_TIME, Value::Int(v)) if v > 0 => self.exposure_us = Some(v as u32),
                (GAIN_MODE, Value::Int(v)) => self.gain_mode = v,
                (GAIN, Value::Float(v)) if v.is_finite() && v >= 1.0 => self.gain = Some(v),
                (EXPOSURE_VALUE, Value::Float(v)) if v.is_finite() => self.exposure_value = v.clamp(-3.0, 3.0),
                (FOCUS_MODE, Value::Int(v)) => self.focus_mode = v,
                (FOCUS_TRIGGER, Value::Int(TRIGGER_START)) => trigger = true,
                _ => {}
            }
        }
        // A later lock keeps what automatic control reached, not an old value.
        self.exposure_us = self.exposure_us.filter(|_| self.exposure_mode == MANUAL);
        self.gain = self.gain.filter(|_| self.gain_mode == MANUAL);
        trigger
    }
}

/// The first rectangle of a list. Apps with several windows mean the first one most.
fn part(v: &[i32], (width, height): (u32, u32)) -> Option<Part> {
    let &[x, y, w, h, ..] = v else { return None };
    let part = [(x, width), (y, height), (w, width), (h, height)].map(|(v, all)| f64::from(v) / f64::from(all));
    (x >= 0 && y >= 0 && w > 0 && h > 0 && part.iter().all(|p| p.is_finite())).then_some(part)
}

/// The coordinates of `ScalerCrop` and `AfWindows`, a property of the node.
pub(super) fn area(camera: &CameraDescription) -> String {
    format!("0,0,{},{}", camera.area.0, camera.area.1)
}

pub(super) fn infos(camera: &CameraDescription) -> io::Result<Vec<Vec<u8>>> {
    let whole = |key, name: &str, default, min, max| {
        let range = Choice(ChoiceFlags::empty(), ChoiceEnum::Range { default, min, max });
        info(key, name, Value::Choice(ChoiceValue::Int(range)), false)
    };
    let real = |key, name: &str, default, min, max| {
        let range = Choice(ChoiceFlags::empty(), ChoiceEnum::Range { default, min, max });
        info(key, name, Value::Choice(ChoiceValue::Float(range)), false)
    };
    let rectangle = |key, name: &str| {
        let max = camera.area.0.max(camera.area.1) as i32;
        let range = Choice(ChoiceFlags::empty(), ChoiceEnum::Range { default: 0, min: 0, max });
        info(key, name, Value::Choice(ChoiceValue::Int(range)), true)
    };
    let mut infos = vec![
        rectangle(CROP, "ScalerCrop"),
        whole(EXPOSURE_MODE, "ExposureTimeMode", 0, 0, 1),
        // Limits that the known sensors reach in every mode.
        whole(EXPOSURE_TIME, "ExposureTime", 10_000, 250, 32_000),
        whole(GAIN_MODE, "AnalogueGainMode", 0, 0, 1),
        real(GAIN, "AnalogueGain", 1.0, 1.0, camera.max_gain.max(1) as f32),
        real(EXPOSURE_VALUE, "ExposureValue", 0.0, -3.0, 3.0),
        // Also for fixed focus, because the brightness is measured there too.
        rectangle(WINDOWS, "AfWindows"),
        whole(METERING, "AfMetering", 0, 0, 1),
    ];
    if camera.autofocus {
        infos.push(whole(FOCUS_MODE, "AfMode", FOCUS_CONTINUOUS, FOCUS_ONCE, FOCUS_CONTINUOUS));
    }
    // Apps send it with every window, also to a camera with fixed focus.
    infos.push(whole(FOCUS_TRIGGER, "AfTrigger", 0, 0, 1));
    infos.into_iter().collect()
}

fn info(key: u32, name: &str, kind: Value, array: bool) -> io::Result<Vec<u8>> {
    let mut properties = vec![
        id(SPA_PROP_INFO_id, key),
        Property::new(SPA_PROP_INFO_description, Value::String(name.into())),
        Property::new(SPA_PROP_INFO_type, kind),
    ];
    if array {
        properties.push(id(SPA_PROP_INFO_container, SPA_TYPE_Array));
    }
    object(SPA_TYPE_OBJECT_PropInfo, SPA_PARAM_PropInfo, properties)
}

#[cfg(test)]
mod tests {
    use super::super::params::{pods, tests::camera};
    use super::*;

    fn set(p: &mut Properties, values: Vec<(u32, Value)>) -> bool {
        let values = values.into_iter().map(|(key, value)| Property::new(key, value)).collect();
        let bytes = [object(SPA_TYPE_OBJECT_Props, SPA_PARAM_Props, values).unwrap()];
        p.update(&camera(), pods(&bytes).unwrap()[0])
    }

    fn rectangle(v: [i32; 4]) -> Value {
        Value::ValueArray(ValueArray::Int(v.into()))
    }

    #[test]
    fn a_tap_a_lock_and_back() {
        let mut p = Properties::default();
        assert_eq!(p.controls(), Controls::default());
        let tap = vec![(WINDOWS, rectangle([32, 16, 64, 16])), (METERING, Value::Int(1)), (FOCUS_MODE, Value::Int(1))];
        assert!(!set(&mut p, tap));
        assert!(set(&mut p, vec![(FOCUS_TRIGGER, Value::Int(0))]));
        let tapped = Controls { window: Some([0.25, 0.25, 0.5, 0.25]), focus_once: true, ..Default::default() };
        assert_eq!(p.controls(), tapped);
        set(&mut p, vec![(EXPOSURE_MODE, Value::Int(1)), (GAIN_MODE, Value::Int(1))]);
        assert_eq!(p.controls(), Controls { lock_time: true, lock_gain: true, ..tapped });
        set(&mut p, vec![(EXPOSURE_TIME, Value::Int(500)), (GAIN, Value::Float(2.0))]);
        assert_eq!((p.controls().exposure_us, p.controls().gain), (Some(500), Some(2.0)));
        let auto = [(EXPOSURE_MODE, 0), (GAIN_MODE, 0), (METERING, 0), (FOCUS_MODE, 2)];
        set(&mut p, auto.map(|(key, v)| (key, Value::Int(v))).into());
        assert_eq!(p.controls(), Controls::default());
        // The next lock must not bring the old values back.
        set(&mut p, vec![(EXPOSURE_MODE, Value::Int(1))]);
        assert_eq!(p.controls(), Controls { lock_time: true, ..Default::default() });
        // The order within one message does not matter.
        set(&mut p, vec![(EXPOSURE_MODE, Value::Int(0)), (GAIN, Value::Float(3.0)), (GAIN_MODE, Value::Int(1))]);
        assert_eq!(p.controls(), Controls { lock_gain: true, gain: Some(3.0), ..Default::default() });
    }

    #[test]
    fn useless_values_change_nothing() {
        let mut p = Properties::default();
        for v in [[-1, 0, 10, 10], [0, 0, 0, 10], [0, 0, 10, -5]] {
            set(&mut p, vec![(CROP, rectangle(v)), (WINDOWS, rectangle(v))]);
        }
        set(&mut p, vec![(CROP, Value::Int(3)), (GAIN, Value::Float(f32::NAN)), (EXPOSURE_TIME, Value::Int(-1))]);
        set(&mut p, vec![(EXPOSURE_VALUE, Value::Float(f32::INFINITY)), (1, Value::Int(9))]);
        assert_eq!(p, Properties::default());
    }
}
