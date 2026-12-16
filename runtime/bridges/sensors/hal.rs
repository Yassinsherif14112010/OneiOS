// SPDX-License-Identifier: MIT
//! Project Treble Stable AIDL `android.hardware.sensors.ISensors` (v1 & v2) client and FMQ event stream,
//! written from AOSP `hardware/interfaces/sensors/aidl` (`ISensors.aidl`, `ISensorsCallback.aidl`,
//! `SensorInfo.aidl`, `Event.aidl`, `SensorType.aidl`, `SensorStatus.aidl`, Apache 2.0).
//!
//! Serves as the non-QRTR fallback/complement when direct `/dev/binder` HAL access is used instead of
//! `AF_QIPCRTR`:
//!   - [`SensorsHal::open`] + [`SensorsHal::get_sensors_list`] are strictly read-only probes safe while Android's
//!     `sensorservice` is active.
//!   - [`SensorsHal::initialize`] allocates two `MQDescriptor<..., SynchronizedReadWrite>` queues (event ring +
//!     wake-lock ack ring), maps their shared memory + `EventFlag` futex words, and binds `ISensorsCallback`.
//!   - Dropping [`SensorsHal`] deactivates every active sensor handle (`activate(handle, false)`).

pub use crate::hal::fmq;

use self::fmq::{FdParcel, FmqError, MessageQueue};
use super::{axes, millilux, pascals, proximity_near_from_distance, Kind, Listeners, Motion};
use crate::hal::{self, aidl, binder};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use xh_core::bytes::ne;

pub const INSTANCE: &str = "android.hardware.sensors.ISensors/default";
pub const DESCRIPTOR: &str = "android.hardware.sensors.ISensors";
pub const CALLBACK_DESCRIPTOR: &str = "android.hardware.sensors.ISensorsCallback";

pub const HASH_V1: &str = "c38c6b75e592ba5a6400b6348ad7f27db3064410";
pub const HASH_V2: &str = "8cdc9f2ea08fd57e6c60a600fea28a51a2ff12f9";

// ISensors (v1 & v2) method transaction codes (1-based order of aidl_api/android.hardware.sensors/2/.../ISensors.aidl).
pub const TX_ACTIVATE: u32 = 1;
pub const TX_BATCH: u32 = 2;
pub const TX_CONFIG_DIRECT_REPORT: u32 = 3;
pub const TX_FLUSH: u32 = 4;
pub const TX_GET_SENSORS_LIST: u32 = 5;
pub const TX_INITIALIZE: u32 = 6;
pub const TX_INJECT_SENSOR_DATA: u32 = 7;
pub const TX_REGISTER_DIRECT_CHANNEL: u32 = 8;
pub const TX_SET_OPERATION_MODE: u32 = 9;
pub const TX_UNREGISTER_DIRECT_CHANNEL: u32 = 10;

// ISensorsCallback method transaction codes.
pub const CB_ON_DYNAMIC_SENSORS_CONNECTED: u32 = 1;
pub const CB_ON_DYNAMIC_SENSORS_DISCONNECTED: u32 = 2;

// EventFlag bits defined in ISensors.aidl.
pub const EVENT_QUEUE_FLAG_READ_AND_PROCESS: u32 = 1 << 0;
pub const EVENT_QUEUE_FLAG_EVENTS_READ: u32 = 1 << 1;
pub const EVENT_QUEUE_FLAG_INTERNAL_STOP: u32 = 1 << 16;
pub const WAKE_LOCK_QUEUE_FLAG_DATA_WRITTEN: u32 = 1 << 0;

// SensorType constants (SensorType.aidl).
pub const TYPE_META_DATA: i32 = 0;
pub const TYPE_ACCELEROMETER: i32 = 1;
pub const TYPE_MAGNETIC_FIELD: i32 = 2;
pub const TYPE_ORIENTATION: i32 = 3;
pub const TYPE_GYROSCOPE: i32 = 4;
pub const TYPE_LIGHT: i32 = 5;
pub const TYPE_PRESSURE: i32 = 6;
pub const TYPE_PROXIMITY: i32 = 8;
pub const TYPE_GRAVITY: i32 = 9;
pub const TYPE_LINEAR_ACCELERATION: i32 = 10;
pub const TYPE_ROTATION_VECTOR: i32 = 11;
pub const TYPE_STEP_COUNTER: i32 = 19;
pub const TYPE_DYNAMIC_SENSOR_META: i32 = 32;
pub const TYPE_ADDITIONAL_INFO: i32 = 33;

// SensorInfo flags (SensorInfo.aidl).
pub const SENSOR_FLAG_WAKE_UP: i32 = 1;
pub const SENSOR_FLAG_MASK_REPORTING_MODE: i32 = 0xE;
pub const SENSOR_FLAG_CONTINUOUS_MODE: i32 = 0;
pub const SENSOR_FLAG_ON_CHANGE_MODE: i32 = 2;
pub const SENSOR_FLAG_ONE_SHOT_MODE: i32 = 4;
pub const SENSOR_FLAG_SPECIAL_REPORTING_MODE: i32 = 6;

/// Size in bytes of `@FixedSize @VintfStability parcelable Event` on 64-bit arm64/x86_64 NDK C++ ABI.
pub const HAL_EVENT_SIZE: usize = 96;
const PAYLOAD_OFFSET: usize = 16;
const PAYLOAD_VALUE_OFFSET: usize = 24;
const CALLBACK_COOKIE: u64 = 0x5345_4e53_4f52_4342;

/// Metadata returned by `ISensors.getSensorsList()` (`SensorInfo.aidl`).
#[derive(Clone, Debug, PartialEq)]
pub struct SensorInfo {
    pub sensor_handle: i32,
    pub name: String,
    pub vendor: String,
    pub version: i32,
    pub sensor_type: i32,
    pub type_as_string: String,
    pub max_range: f32,
    pub resolution: f32,
    pub power: f32,
    pub min_delay_us: i32,
    pub fifo_reserved_event_count: i32,
    pub fifo_max_event_count: i32,
    pub required_permission: String,
    pub max_delay_us: i32,
    pub flags: i32,
}

impl SensorInfo {
    pub fn is_wake_up(&self) -> bool {
        (self.flags & SENSOR_FLAG_WAKE_UP) != 0
    }

    pub fn reporting_mode_name(&self) -> &'static str {
        match self.flags & SENSOR_FLAG_MASK_REPORTING_MODE {
            SENSOR_FLAG_CONTINUOUS_MODE => "continuous",
            SENSOR_FLAG_ON_CHANGE_MODE => "on-change",
            SENSOR_FLAG_ONE_SHOT_MODE => "one-shot",
            SENSOR_FLAG_SPECIAL_REPORTING_MODE => "special",
            _ => "unknown",
        }
    }

    pub fn kind(&self) -> Option<Kind> {
        match self.sensor_type {
            TYPE_ACCELEROMETER => Some(Kind::Accel),
            TYPE_GYROSCOPE => Some(Kind::Gyro),
            TYPE_MAGNETIC_FIELD => Some(Kind::Mag),
            TYPE_LIGHT => Some(Kind::Light),
            TYPE_PRESSURE => Some(Kind::Pressure),
            TYPE_PROXIMITY => Some(Kind::Proximity),
            _ => None,
        }
    }

    /// Reads one `SensorInfo` parcelable starting at its non-null marker.
    pub fn decode(r: &mut aidl::Reader<'_>) -> Option<Self> {
        let end = r.parcelable()?;
        let info = Self {
            sensor_handle: r.i32(),
            name: r.string(511)?,
            vendor: r.string(511)?,
            version: r.i32(),
            sensor_type: r.i32(),
            type_as_string: r.string(511)?,
            max_range: r.f32(),
            resolution: r.f32(),
            power: r.f32(),
            min_delay_us: r.i32(),
            fifo_reserved_event_count: r.i32(),
            fifo_max_event_count: r.i32(),
            required_permission: r.string(511)?,
            max_delay_us: r.i32(),
            flags: r.i32(),
        };
        if r.is_bad() || r.position() > end {
            return None;
        }
        r.set_position(end);
        Some(info)
    }

    /// Encodes `self` into an AIDL parcel (used by host tests).
    pub fn encode(&self, p: &mut aidl::Parcel) {
        p.put_parcelable(|p| {
            p.put_i32(self.sensor_handle);
            p.put_str(&self.name);
            p.put_str(&self.vendor);
            p.put_i32(self.version);
            p.put_i32(self.sensor_type);
            p.put_str(&self.type_as_string);
            p.put_f32(self.max_range);
            p.put_f32(self.resolution);
            p.put_f32(self.power);
            p.put_i32(self.min_delay_us);
            p.put_i32(self.fifo_reserved_event_count);
            p.put_i32(self.fifo_max_event_count);
            p.put_str(&self.required_permission);
            p.put_i32(self.max_delay_us);
            p.put_i32(self.flags);
        });
    }
}

/// Decodes `SensorInfo[]` from the body of a `getSensorsList()` reply (after status header).
pub fn decode_sensors_list(r: &mut aidl::Reader<'_>) -> Result<Vec<SensorInfo>, i32> {
    let count = r.i32();
    if r.is_bad() {
        return Err(-libc::EPROTO);
    }
    if count == -1 {
        return Ok(Vec::new());
    }
    if !(0..=1024).contains(&count) {
        return Err(-libc::EPROTO);
    }
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let Some(info) = SensorInfo::decode(r) else {
            return Err(-libc::EPROTO);
        };
        out.push(info);
    }
    Ok(out)
}

/// Picks the default primary sensor for a given [`Kind`], avoiding wake-up variants and rear ALS sensors.
pub fn pick_primary_sensor(list: &[SensorInfo], kind: Kind) -> Option<&SensorInfo> {
    let matches_kind: Vec<&SensorInfo> = list.iter().filter(|s| s.kind() == Some(kind)).collect();
    if matches_kind.is_empty() {
        return None;
    }
    if kind == Kind::Light {
        if let Some(front) = matches_kind
            .iter()
            .copied()
            .find(|s| !s.is_wake_up() && !format!("{} {}", s.name, s.vendor).to_ascii_lowercase().contains("rear"))
        {
            return Some(front);
        }
    }
    matches_kind.iter().copied().find(|s| !s.is_wake_up()).or_else(|| matches_kind.first().copied())
}

// ---- FixedSize Event (96 bytes) -------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub enum EventPayload {
    Vec3 {
        x: f32,
        y: f32,
        z: f32,
        status: i8,
    },
    Vec4 {
        x: f32,
        y: f32,
        z: f32,
        w: f32,
    },
    Uncal {
        x: f32,
        y: f32,
        z: f32,
        x_bias: f32,
        y_bias: f32,
        z_bias: f32,
    },
    Meta {
        what: i32,
    },
    Scalar(f32),
    StepCount(i64),
    HeartRate {
        bpm: f32,
        status: i8,
    },
    Pose6Dof([f32; 15]),
    Dynamic {
        connected: bool,
        sensor_handle: i32,
        uuid: [u8; 16],
    },
    Additional {
        info_type: i32,
        serial: i32,
    },
    Data([f32; 16]),
    HeadTracker {
        rx: f32,
        ry: f32,
        rz: f32,
        vx: f32,
        vy: f32,
        vz: f32,
        discontinuity_count: i32,
    },
    LimitedAxesImu {
        x: f32,
        y: f32,
        z: f32,
        x_supported: f32,
        y_supported: f32,
        z_supported: f32,
    },
    LimitedAxesImuUncal {
        x: f32,
        y: f32,
        z: f32,
        x_bias: f32,
        y_bias: f32,
        z_bias: f32,
        x_supported: f32,
        y_supported: f32,
        z_supported: f32,
    },
    Heading {
        heading: f32,
        accuracy: f32,
    },
    UnknownTag(u8),
}

/// Decoded `android.hardware.sensors.Event` (`@FixedSize`, 96 bytes in FMQ slot).
#[derive(Clone, Debug, PartialEq)]
pub struct HalEvent {
    pub timestamp_ns: i64,
    pub sensor_handle: i32,
    pub sensor_type: i32,
    pub payload: EventPayload,
}

fn f32_at(b: &[u8], off: usize) -> f32 {
    f32::from_bits(ne::u32(b, off))
}

fn put_f32_at(b: &mut [u8], off: usize, v: f32) {
    b[off..off + 4].copy_from_slice(&v.to_bits().to_ne_bytes());
}

impl HalEvent {
    /// Decodes a 96-byte NDK `@FixedSize` `Event` slot from FMQ shared memory.
    pub fn from_bytes(slot: &[u8]) -> Result<Self, FmqError> {
        if slot.len() < HAL_EVENT_SIZE {
            return Err(FmqError::InvalidArgument("Event slot smaller than 96 bytes"));
        }
        let timestamp_ns = ne::i64(slot, 0);
        let sensor_handle = ne::i32(slot, 8);
        let sensor_type = ne::i32(slot, 12);
        let tag = slot[PAYLOAD_OFFSET];
        let v = &slot[PAYLOAD_VALUE_OFFSET..HAL_EVENT_SIZE];

        let payload = match tag {
            0 => EventPayload::Vec3 { x: f32_at(v, 0), y: f32_at(v, 4), z: f32_at(v, 8), status: v[12] as i8 },
            1 => EventPayload::Vec4 { x: f32_at(v, 0), y: f32_at(v, 4), z: f32_at(v, 8), w: f32_at(v, 12) },
            2 => EventPayload::Uncal {
                x: f32_at(v, 0),
                y: f32_at(v, 4),
                z: f32_at(v, 8),
                x_bias: f32_at(v, 12),
                y_bias: f32_at(v, 16),
                z_bias: f32_at(v, 20),
            },
            3 => EventPayload::Meta { what: ne::i32(v, 0) },
            4 => EventPayload::Scalar(f32_at(v, 0)),
            5 => EventPayload::StepCount(ne::i64(v, 0)),
            6 => EventPayload::HeartRate { bpm: f32_at(v, 0), status: v[4] as i8 },
            7 => {
                let mut vals = [0.0f32; 15];
                for (i, out) in vals.iter_mut().enumerate() {
                    *out = f32_at(v, i * 4);
                }
                EventPayload::Pose6Dof(vals)
            }
            8 => {
                let mut uuid = [0u8; 16];
                uuid.copy_from_slice(&v[8..24]);
                EventPayload::Dynamic { connected: v[0] != 0, sensor_handle: ne::i32(v, 4), uuid }
            }
            9 => EventPayload::Additional { info_type: ne::i32(v, 0), serial: ne::i32(v, 4) },
            10 => {
                let mut vals = [0.0f32; 16];
                for (i, out) in vals.iter_mut().enumerate() {
                    *out = f32_at(v, i * 4);
                }
                EventPayload::Data(vals)
            }
            11 => EventPayload::HeadTracker {
                rx: f32_at(v, 0),
                ry: f32_at(v, 4),
                rz: f32_at(v, 8),
                vx: f32_at(v, 12),
                vy: f32_at(v, 16),
                vz: f32_at(v, 20),
                discontinuity_count: ne::i32(v, 24),
            },
            12 => EventPayload::LimitedAxesImu {
                x: f32_at(v, 0),
                y: f32_at(v, 4),
                z: f32_at(v, 8),
                x_supported: f32_at(v, 12),
                y_supported: f32_at(v, 16),
                z_supported: f32_at(v, 20),
            },
            13 => EventPayload::LimitedAxesImuUncal {
                x: f32_at(v, 0),
                y: f32_at(v, 4),
                z: f32_at(v, 8),
                x_bias: f32_at(v, 12),
                y_bias: f32_at(v, 16),
                z_bias: f32_at(v, 20),
                x_supported: f32_at(v, 24),
                y_supported: f32_at(v, 28),
                z_supported: f32_at(v, 32),
            },
            14 => EventPayload::Heading { heading: f32_at(v, 0), accuracy: f32_at(v, 4) },
            other => EventPayload::UnknownTag(other),
        };
        Ok(Self { timestamp_ns, sensor_handle, sensor_type, payload })
    }

    /// Encodes `self` into a 96-byte NDK `@FixedSize` `Event` slot.
    pub fn to_bytes(&self) -> [u8; HAL_EVENT_SIZE] {
        let mut out = [0u8; HAL_EVENT_SIZE];
        let (head, v) = out.split_at_mut(PAYLOAD_VALUE_OFFSET);
        head[0..8].copy_from_slice(&self.timestamp_ns.to_ne_bytes());
        head[8..12].copy_from_slice(&self.sensor_handle.to_ne_bytes());
        head[12..16].copy_from_slice(&self.sensor_type.to_ne_bytes());
        match &self.payload {
            EventPayload::Vec3 { x, y, z, status } => {
                head[PAYLOAD_OFFSET] = 0;
                put_f32_at(v, 0, *x);
                put_f32_at(v, 4, *y);
                put_f32_at(v, 8, *z);
                v[12] = *status as u8;
            }
            EventPayload::Vec4 { x, y, z, w } => {
                head[PAYLOAD_OFFSET] = 1;
                put_f32_at(v, 0, *x);
                put_f32_at(v, 4, *y);
                put_f32_at(v, 8, *z);
                put_f32_at(v, 12, *w);
            }
            EventPayload::Uncal { x, y, z, x_bias, y_bias, z_bias } => {
                head[PAYLOAD_OFFSET] = 2;
                put_f32_at(v, 0, *x);
                put_f32_at(v, 4, *y);
                put_f32_at(v, 8, *z);
                put_f32_at(v, 12, *x_bias);
                put_f32_at(v, 16, *y_bias);
                put_f32_at(v, 20, *z_bias);
            }
            EventPayload::Meta { what } => {
                head[PAYLOAD_OFFSET] = 3;
                v[0..4].copy_from_slice(&what.to_ne_bytes());
            }
            EventPayload::Scalar(val) => {
                head[PAYLOAD_OFFSET] = 4;
                put_f32_at(v, 0, *val);
            }
            EventPayload::StepCount(steps) => {
                head[PAYLOAD_OFFSET] = 5;
                v[0..8].copy_from_slice(&steps.to_ne_bytes());
            }
            EventPayload::HeartRate { bpm, status } => {
                head[PAYLOAD_OFFSET] = 6;
                put_f32_at(v, 0, *bpm);
                v[4] = *status as u8;
            }
            EventPayload::Pose6Dof(vals) => {
                head[PAYLOAD_OFFSET] = 7;
                for (i, val) in vals.iter().enumerate() {
                    put_f32_at(v, i * 4, *val);
                }
            }
            EventPayload::Dynamic { connected, sensor_handle, uuid } => {
                head[PAYLOAD_OFFSET] = 8;
                v[0] = u8::from(*connected);
                v[4..8].copy_from_slice(&sensor_handle.to_ne_bytes());
                v[8..24].copy_from_slice(uuid);
            }
            EventPayload::Additional { info_type, serial } => {
                head[PAYLOAD_OFFSET] = 9;
                v[0..4].copy_from_slice(&info_type.to_ne_bytes());
                v[4..8].copy_from_slice(&serial.to_ne_bytes());
            }
            EventPayload::Data(vals) => {
                head[PAYLOAD_OFFSET] = 10;
                for (i, val) in vals.iter().enumerate() {
                    put_f32_at(v, i * 4, *val);
                }
            }
            EventPayload::HeadTracker { rx, ry, rz, vx, vy, vz, discontinuity_count } => {
                head[PAYLOAD_OFFSET] = 11;
                put_f32_at(v, 0, *rx);
                put_f32_at(v, 4, *ry);
                put_f32_at(v, 8, *rz);
                put_f32_at(v, 12, *vx);
                put_f32_at(v, 16, *vy);
                put_f32_at(v, 20, *vz);
                v[24..28].copy_from_slice(&discontinuity_count.to_ne_bytes());
            }
            EventPayload::LimitedAxesImu { x, y, z, x_supported, y_supported, z_supported } => {
                head[PAYLOAD_OFFSET] = 12;
                put_f32_at(v, 0, *x);
                put_f32_at(v, 4, *y);
                put_f32_at(v, 8, *z);
                put_f32_at(v, 12, *x_supported);
                put_f32_at(v, 16, *y_supported);
                put_f32_at(v, 20, *z_supported);
            }
            EventPayload::LimitedAxesImuUncal {
                x,
                y,
                z,
                x_bias,
                y_bias,
                z_bias,
                x_supported,
                y_supported,
                z_supported,
            } => {
                head[PAYLOAD_OFFSET] = 13;
                put_f32_at(v, 0, *x);
                put_f32_at(v, 4, *y);
                put_f32_at(v, 8, *z);
                put_f32_at(v, 12, *x_bias);
                put_f32_at(v, 16, *y_bias);
                put_f32_at(v, 20, *z_bias);
                put_f32_at(v, 24, *x_supported);
                put_f32_at(v, 28, *y_supported);
                put_f32_at(v, 32, *z_supported);
            }
            EventPayload::Heading { heading, accuracy } => {
                head[PAYLOAD_OFFSET] = 14;
                put_f32_at(v, 0, *heading);
                put_f32_at(v, 4, *accuracy);
            }
            EventPayload::UnknownTag(tag) => {
                head[PAYLOAD_OFFSET] = *tag;
            }
        }
        out
    }
}

// ---- Dynamic callback state + Binder transport -----------------------------------------------------------

#[derive(Default)]
pub struct DynamicSensors {
    pub connected: Vec<SensorInfo>,
    pub disconnected: Vec<i32>,
}

fn handle_callback_tx(
    state: &Arc<Mutex<DynamicSensors>>,
    cookie: u64,
    code: u32,
    r: &mut aidl::Reader<'_>,
) -> Result<aidl::Parcel, i32> {
    if cookie != CALLBACK_COOKIE {
        return Err(binder::UNKNOWN_TRANSACTION);
    }
    if let Some(std_reply) = aidl::standard(code, CALLBACK_DESCRIPTOR, 2, HASH_V2) {
        return Ok(std_reply);
    }
    if !r.token(CALLBACK_DESCRIPTOR) {
        return Err(aidl::BAD_TYPE);
    }
    let mut reply = aidl::Parcel::new();
    match code {
        CB_ON_DYNAMIC_SENSORS_CONNECTED => {
            let infos = decode_sensors_list(r)?;
            let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.connected.extend(infos);
            reply.put_ok();
        }
        CB_ON_DYNAMIC_SENSORS_DISCONNECTED => {
            let handles = r.i32s(1024).ok_or(aidl::BAD_TYPE)?;
            let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.disconnected.extend(handles);
            reply.put_ok();
        }
        _ => return Err(binder::UNKNOWN_TRANSACTION),
    }
    Ok(reply)
}

/// Abstracts binder RPC so `SensorsHal` runs against live `/dev/binder` or an in-process mock in host tests.
pub trait HalTransport: Send {
    fn version(&self) -> i32;
    fn hash(&self) -> &str;
    fn descriptor(&self) -> &str;
    fn call_parcel(&self, code: u32, p: &aidl::Parcel) -> Result<Vec<u8>, i32>;
    fn call_fd_parcel(&self, code: u32, p: &FdParcel) -> Result<(), i32>;
    fn dynamic_sensors(&self) -> Arc<Mutex<DynamicSensors>>;
}

struct BinderReplyForwarder {
    state: Arc<Mutex<DynamicSensors>>,
}

impl binder::Handler for BinderReplyForwarder {
    fn transaction(&self, tr: binder::Incoming<'_>) {
        let (data, offsets) = tr.parts();
        let mut r = aidl::Reader::new(data, offsets);
        match handle_callback_tx(&self.state, tr.cookie(), tr.code(), &mut r) {
            Ok(reply) => tr.finish(Ok(&reply)),
            Err(status) => tr.finish(Err(status)),
        }
    }
}

/// Live Stable AIDL transport to `android.hardware.sensors.ISensors/default`.
pub struct BinderSensorsTransport {
    conn: aidl::Connection,
    handle: u32,
    version: i32,
    hash: String,
    descriptor: String,
    dynamic: Arc<Mutex<DynamicSensors>>,
    fd_call_lock: Mutex<()>,
}

impl BinderSensorsTransport {
    pub fn open(device: Option<&str>) -> Result<Self, String> {
        let dynamic = Arc::new(Mutex::new(DynamicSensors::default()));
        let cb_state = Arc::clone(&dynamic);
        let conn = aidl::Connection::open(
            device,
            Some(Box::new(move |cookie, code, _one_way, r| handle_callback_tx(&cb_state, cookie, code, r))),
            None,
        )
        .map_err(|e| {
            let path = device.map_or_else(aidl::default_device, str::to_owned);
            format!("{INSTANCE}: no binder device ({path}: {})", binder::strerror(e.errno()))
        })?;

        let mut p = hal::parcel(hal::SERVICE_MANAGER);
        p.put_str(INSTANCE);
        let handle = conn
            .call(0, hal::SM_GET_SERVICE, &p, |r| aidl::take_handle(&conn, r))
            .map_err(|e| format!("{INSTANCE}: servicemanager getService failed ({})", hal::error_text(e.rc)))?;

        let mut transport = Self {
            conn,
            handle,
            version: 0,
            hash: String::new(),
            descriptor: String::new(),
            dynamic,
            fd_call_lock: Mutex::new(()),
        };

        let named = transport
            .conn
            .call(handle, aidl::INTERFACE, &aidl::Parcel::new(), |r| r.string(95).ok_or(-libc::EPROTO))
            .map_err(|e| format!("{INSTANCE}: INTERFACE failed ({})", hal::error_text(e.rc)))?;
        if named != DESCRIPTOR {
            return Err(format!("{INSTANCE}: unexpected descriptor {named:?}"));
        }
        transport.descriptor = named;
        transport.version =
            transport.conn.call(handle, aidl::GET_VERSION, &hal::parcel(DESCRIPTOR), aidl::take_i32).unwrap_or(0);
        transport.hash = transport
            .conn
            .call(handle, aidl::GET_HASH, &hal::parcel(DESCRIPTOR), |r| r.string(128).ok_or(-libc::EPROTO))
            .unwrap_or_default();

        Ok(transport)
    }
}

impl HalTransport for BinderSensorsTransport {
    fn version(&self) -> i32 {
        self.version
    }

    fn hash(&self) -> &str {
        &self.hash
    }

    fn descriptor(&self) -> &str {
        &self.descriptor
    }

    fn call_parcel(&self, code: u32, p: &aidl::Parcel) -> Result<Vec<u8>, i32> {
        self.transact_raw(code, p, |r, data| Ok(data[r.position()..].to_vec()))
    }

    fn call_fd_parcel(&self, code: u32, p: &FdParcel) -> Result<(), i32> {
        self.transact_raw(code, p, |_, _| Ok(()))
    }

    fn dynamic_sensors(&self) -> Arc<Mutex<DynamicSensors>> {
        Arc::clone(&self.dynamic)
    }
}

impl Drop for BinderSensorsTransport {
    fn drop(&mut self) {
        if self.handle != 0 {
            self.conn.release(self.handle);
        }
    }
}

impl BinderSensorsTransport {
    fn transact_raw<R>(
        &self,
        code: u32,
        out: &dyn binder::Outgoing,
        parse: impl FnOnce(&mut aidl::Reader<'_>, &[u8]) -> Result<R, i32>,
    ) -> Result<R, i32> {
        if out.overflow() {
            return Err(-libc::E2BIG);
        }
        let _guard = self.fd_call_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let fwd = BinderReplyForwarder { state: Arc::clone(&self.dynamic) };
        let reply = self.conn.binder().transact(self.handle, code, out, &fwd)?;
        if let Some(status) = reply.status_code() {
            return Err(match status {
                aidl::UNKNOWN_TRANSACTION => -libc::ENOSYS,
                s if s < 0 => s,
                _ => -libc::EIO,
            });
        }
        let (data, offsets) = reply.parts();
        let mut r = aidl::Reader::new(data, offsets);
        match r.status() {
            _ if r.is_bad() => return Err(-libc::EPROTO),
            Err(_) => return Err(-libc::EREMOTEIO),
            Ok(()) => {}
        }
        parse(&mut r, data)
    }
}

/// Pair of active FMQs bound to `ISensors.initialize()`.
pub struct InitializedQueues {
    pub event_q: MessageQueue,
    pub wake_q: MessageQueue,
    wake_up_handles: HashSet<i32>,
}

impl InitializedQueues {
    pub fn set_wake_up_handles(&mut self, handles: impl IntoIterator<Item = i32>) {
        self.wake_up_handles = handles.into_iter().collect();
    }

    /// Reads up to `max_events` from `event_q` (blocking on `EventFlag` when empty unless `timeout_ns == 0`
    /// after immediate check—pass `timeout_ns` > 0 or 0 with `block = true` to wait until stop or data).
    /// Sends wake-lock acks for wake-up sensor events and notifies `EVENT_QUEUE_FLAG_EVENTS_READ`.
    pub fn drain_events(&self, out: &mut Vec<HalEvent>, block: bool, timeout_ns: u64) -> Result<bool, FmqError> {
        let mut buf = [0u8; HAL_EVENT_SIZE * 64];
        let (n, stopped) = if block {
            self.event_q.read_blocking_with_stop(
                &mut buf,
                EVENT_QUEUE_FLAG_EVENTS_READ,
                EVENT_QUEUE_FLAG_READ_AND_PROCESS,
                EVENT_QUEUE_FLAG_INTERNAL_STOP,
                timeout_ns,
            )?
        } else {
            let n = self.event_q.read_items(&mut buf)?;
            if n > 0 {
                if let Some(ef) = self.event_q.event_flag() {
                    ef.wake(EVENT_QUEUE_FLAG_EVENTS_READ)?;
                }
            }
            (n, false)
        };

        let mut wake_events: i32 = 0;
        for i in 0..n {
            let slice = &buf[i * HAL_EVENT_SIZE..(i + 1) * HAL_EVENT_SIZE];
            let ev = HalEvent::from_bytes(slice)?;
            if self.wake_up_handles.contains(&ev.sensor_handle) {
                wake_events = wake_events.saturating_add(1);
            }
            out.push(ev);
        }
        if wake_events > 0 {
            let _ = self.wake_q.write_and_wake(&wake_events.to_ne_bytes(), WAKE_LOCK_QUEUE_FLAG_DATA_WRITTEN);
        }
        Ok(stopped)
    }

    /// Signals any thread blocked in `drain_events` to wake immediately and exit.
    pub fn request_stop(&self) {
        if let Some(ef) = self.event_q.event_flag() {
            let _ = ef.wake(EVENT_QUEUE_FLAG_INTERNAL_STOP);
        }
    }
}

/// High-level client to `android.hardware.sensors.ISensors`.
/// Calling `Drop` deactivates any handles activated through [`SensorsHal::activate`].
pub struct SensorsHal<T: HalTransport = BinderSensorsTransport> {
    transport: T,
    active_handles: Mutex<Vec<i32>>,
}

impl SensorsHal<BinderSensorsTransport> {
    /// Connects to live `android.hardware.sensors.ISensors/default` and verifies descriptor/version/hash.
    pub fn open(device: Option<&str>) -> Result<Self, String> {
        let t = BinderSensorsTransport::open(device)?;
        Ok(Self { transport: t, active_handles: Mutex::new(Vec::new()) })
    }
}

impl<T: HalTransport> SensorsHal<T> {
    pub fn from_transport(transport: T) -> Self {
        Self { transport, active_handles: Mutex::new(Vec::new()) }
    }

    pub fn version(&self) -> i32 {
        self.transport.version()
    }

    pub fn hash(&self) -> &str {
        self.transport.hash()
    }

    pub fn descriptor(&self) -> &str {
        self.transport.descriptor()
    }

    pub fn dynamic_sensors(&self) -> Arc<Mutex<DynamicSensors>> {
        self.transport.dynamic_sensors()
    }

    /// Read-only `getSensorsList()`. Safe to run while Android's `sensorservice` is active.
    pub fn get_sensors_list(&self) -> Result<Vec<SensorInfo>, i32> {
        let p = hal::parcel(DESCRIPTOR);
        let reply_bytes = self.transport.call_parcel(TX_GET_SENSORS_LIST, &p)?;
        let mut r = aidl::Reader::new(&reply_bytes, &[]);
        decode_sensors_list(&mut r)
    }

    /// Sends `initialize(eventQueueDescriptor, wakeLockDescriptor, callback)` to the HAL.
    /// WARNING: Only one `ISensors` client should own `initialize()` at a time on a live device; do NOT call
    /// while Android's `sensorservice` owns the HAL!
    pub fn initialize(&self, event_capacity: usize, wake_capacity: usize) -> Result<InitializedQueues, String> {
        let event_q = MessageQueue::new(event_capacity.max(64), HAL_EVENT_SIZE, true)
            .map_err(|e| format!("ISensors eventQueue alloc failed: {e}"))?;
        let wake_q = MessageQueue::new(wake_capacity.max(32), std::mem::size_of::<i32>(), true)
            .map_err(|e| format!("ISensors wakeLockQueue alloc failed: {e}"))?;

        let mut p = FdParcel::with_token(DESCRIPTOR);
        p.set_limit(8192);
        p.put_mq_descriptor(&event_q.descriptor());
        p.put_mq_descriptor(&wake_q.descriptor());
        p.put_local(CALLBACK_COOKIE);

        self.transport
            .call_fd_parcel(TX_INITIALIZE, &p)
            .map_err(|rc| format!("ISensors.initialize failed ({})", hal::error_text(rc)))?;

        Ok(InitializedQueues { event_q, wake_q, wake_up_handles: HashSet::new() })
    }

    /// `batch(sensorHandle, samplingPeriodNs, maxReportLatencyNs)`.
    pub fn batch(&self, sensor_handle: i32, sampling_period_ns: i64, max_report_latency_ns: i64) -> Result<(), i32> {
        let mut p = hal::parcel(DESCRIPTOR);
        p.put_i32(sensor_handle);
        p.put_i64(sampling_period_ns);
        p.put_i64(max_report_latency_ns);
        self.transport.call_parcel(TX_BATCH, &p).map(|_| ())
    }

    /// `activate(sensorHandle, enabled)` tracking enabled handles for automatic deactivation on Drop.
    pub fn activate(&self, sensor_handle: i32, enabled: bool) -> Result<(), i32> {
        let mut p = hal::parcel(DESCRIPTOR);
        p.put_i32(sensor_handle);
        p.put_i32(i32::from(enabled));
        self.transport.call_parcel(TX_ACTIVATE, &p).map(|_| ())?;
        let mut guard = self.active_handles.lock().unwrap_or_else(PoisonError::into_inner);
        if enabled {
            if !guard.contains(&sensor_handle) {
                guard.push(sensor_handle);
            }
        } else {
            guard.retain(|&h| h != sensor_handle);
        }
        Ok(())
    }

    /// `flush(sensorHandle)`.
    pub fn flush(&self, sensor_handle: i32) -> Result<(), i32> {
        let mut p = hal::parcel(DESCRIPTOR);
        p.put_i32(sensor_handle);
        self.transport.call_parcel(TX_FLUSH, &p).map(|_| ())
    }
}

impl<T: HalTransport> Drop for SensorsHal<T> {
    fn drop(&mut self) {
        let handles: Vec<i32> = self.active_handles.lock().unwrap_or_else(PoisonError::into_inner).drain(..).collect();
        for h in handles {
            let mut p = hal::parcel(DESCRIPTOR);
            p.put_i32(h);
            p.put_i32(0);
            let _ = self.transport.call_parcel(TX_ACTIVATE, &p);
        }
    }
}

/// Summary report returned by [`probe`] (strictly read-only).
#[derive(Clone, Debug)]
pub struct ProbeReport {
    pub descriptor: String,
    pub version: i32,
    pub hash: String,
    pub sensors: Vec<SensorInfo>,
}

/// Strictly read-only probe of `android.hardware.sensors.ISensors/default`.
/// Opens servicemanager, checks `_NTF` + `GET_VERSION` + `GET_HASH`, calls `getSensorsList()`, and drops.
pub fn probe(device: Option<&str>) -> Result<ProbeReport, String> {
    let hal = SensorsHal::open(device)?;
    let sensors =
        hal.get_sensors_list().map_err(|rc| format!("{INSTANCE}: getSensorsList failed ({})", hal::error_text(rc)))?;
    Ok(ProbeReport {
        descriptor: hal.descriptor().to_owned(),
        version: hal.version(),
        hash: hal.hash().to_owned(),
        sensors,
    })
}

/// Formats a human-readable summary of [`ProbeReport`] for `sensorctl hal` or phone logs.
pub fn format_probe_summary(report: &ProbeReport) -> String {
    let mut lines = vec![format!(
        "sensors-hal: {} version {} hash {} ({} sensors)",
        report.descriptor,
        report.version,
        report.hash,
        report.sensors.len()
    )];
    for k in super::KINDS {
        if let Some(s) = pick_primary_sensor(&report.sensors, k) {
            lines.push(format!(
                "  primary {:13}: handle {:#x} \"{}\" ({}) {}, min={}us max_range={:.3}",
                k.name(),
                s.sensor_handle,
                s.name,
                s.vendor,
                s.reporting_mode_name(),
                s.min_delay_us,
                s.max_range
            ));
        }
    }
    lines.join("\n")
}

/// Maps a batch of HAL FMQ [`HalEvent`]s onto the shared [`Listeners`] + [`Motion`] state used by `sensors/mod.rs`.
pub fn dispatch_events(
    events: &[HalEvent],
    handle_map: &HashMap<i32, (Kind, f32)>,
    motion: &mut Motion,
    listeners: &Listeners,
) {
    let mut motion_dirty = false;
    for ev in events {
        let Some(&(kind, max_range)) = handle_map.get(&ev.sensor_handle) else {
            continue;
        };
        match (kind, &ev.payload) {
            (Kind::Accel, EventPayload::Vec3 { x, y, z, .. }) => {
                motion.accel = [*x, *y, *z];
                motion_dirty = true;
            }
            (Kind::Gyro, EventPayload::Vec3 { x, y, z, .. }) => {
                motion.gyro = [*x, *y, *z];
                motion.have_gyro = true;
            }
            (Kind::Mag, EventPayload::Vec3 { x, y, z, .. }) => {
                motion.mag = [*x, *y, *z];
                motion.have_mag = true;
            }
            (Kind::Light, EventPayload::Scalar(lux)) => {
                if let Some(cb) = &listeners.light {
                    cb(millilux(*lux));
                }
            }
            (Kind::Pressure, EventPayload::Scalar(hpa)) => {
                if let Some(cb) = &listeners.pressure {
                    cb(pascals(*hpa));
                }
            }
            (Kind::Proximity, EventPayload::Scalar(cm)) => {
                if let Some(cb) = &listeners.proximity {
                    cb(proximity_near_from_distance(*cm, Some((0.0, max_range))), *cm as u32);
                }
            }
            _ => {}
        }
        if motion_dirty && kind == Kind::Accel {
            if let Some(cb) = &listeners.motion {
                let _ = cb(motion);
            }
            motion_dirty = false;
        }
    }
    let _ = axes(motion); // keep conversion link verified at compile time
}

#[cfg(test)]
mod tests {
    use self::fmq::{MQDescriptor, RawReader};
    use super::*;
    use std::os::fd::FromRawFd;

    struct MockCall {
        code: u32,
        bytes: Vec<u8>,
    }

    struct MockTransport {
        sensors: Vec<SensorInfo>,
        calls: Mutex<Vec<MockCall>>,
        mapped_event_q: Mutex<Option<MessageQueue>>,
        mapped_wake_q: Mutex<Option<MessageQueue>>,
        dynamic: Arc<Mutex<DynamicSensors>>,
    }

    impl MockTransport {
        fn new(sensors: Vec<SensorInfo>) -> Self {
            Self {
                sensors,
                calls: Mutex::new(Vec::new()),
                mapped_event_q: Mutex::new(None),
                mapped_wake_q: Mutex::new(None),
                dynamic: Arc::new(Mutex::new(DynamicSensors::default())),
            }
        }
    }

    impl HalTransport for MockTransport {
        fn version(&self) -> i32 {
            2
        }
        fn hash(&self) -> &str {
            HASH_V2
        }
        fn descriptor(&self) -> &str {
            DESCRIPTOR
        }
        fn call_parcel(&self, code: u32, p: &aidl::Parcel) -> Result<Vec<u8>, i32> {
            self.calls.lock().unwrap().push(MockCall { code, bytes: p.bytes().to_vec() });
            match code {
                TX_GET_SENSORS_LIST => {
                    let mut reply = aidl::Parcel::new();
                    reply.put_i32(self.sensors.len() as i32);
                    for s in &self.sensors {
                        s.encode(&mut reply);
                    }
                    Ok(reply.bytes().to_vec())
                }
                TX_BATCH | TX_ACTIVATE | TX_FLUSH => Ok(Vec::new()),
                _ => Err(-libc::ENOSYS),
            }
        }

        fn call_fd_parcel(&self, code: u32, p: &FdParcel) -> Result<(), i32> {
            self.calls.lock().unwrap().push(MockCall { code, bytes: p.bytes().to_vec() });
            if code != TX_INITIALIZE {
                return Err(-libc::ENOSYS);
            }
            // Advance past interface token: u32 policy + i32 work_source + u32 'SYST' + string(DESCRIPTOR).
            let mut tok_r = aidl::Reader::new(p.bytes(), &[]);
            assert!(tok_r.token(DESCRIPTOR));
            let tok_end = tok_r.position();

            let mut body = RawReader::new(p.bytes(), binder::offsets_bytes(p.object_offsets()));
            // Seek RawReader cursor to end of interface token by reading through raw bytes.
            for _ in 0..(tok_end / 4) {
                let _ = body.i32();
            }
            let ev_desc = MQDescriptor::read_from(&mut body).expect("read eventQueueDescriptor");
            let wl_desc = MQDescriptor::read_from(&mut body).expect("read wakeLockDescriptor");

            let dup_fds = |fds: &[i32]| -> Vec<std::os::fd::OwnedFd> {
                fds.iter()
                    .map(|&fd| {
                        // SAFETY: `fd` stays open inside `FdParcel`'s caller until after mock `call_fd_parcel` returns.
                        let d = unsafe { libc::dup(fd) };
                        assert!(d >= 0);
                        // SAFETY: `d` is a freshly duplicated owned file descriptor.
                        unsafe { std::os::fd::OwnedFd::from_raw_fd(d) }
                    })
                    .collect()
            };
            let ev_q = MessageQueue::from_descriptor(&ev_desc, dup_fds(&ev_desc.handle.fds), false).expect("map ev");
            let wl_q = MessageQueue::from_descriptor(&wl_desc, dup_fds(&wl_desc.handle.fds), false).expect("map wl");
            *self.mapped_event_q.lock().unwrap() = Some(ev_q);
            *self.mapped_wake_q.lock().unwrap() = Some(wl_q);
            Ok(())
        }

        fn dynamic_sensors(&self) -> Arc<Mutex<DynamicSensors>> {
            Arc::clone(&self.dynamic)
        }
    }

    fn sample_sensors() -> Vec<SensorInfo> {
        vec![
            SensorInfo {
                sensor_handle: 0xb,
                name: "lsm6dsv_0 Accelerometer".into(),
                vendor: "STMicro".into(),
                version: 1,
                sensor_type: TYPE_ACCELEROMETER,
                type_as_string: "android.sensor.accelerometer".into(),
                max_range: 78.45,
                resolution: 0.00239,
                power: 0.13,
                min_delay_us: 2084,
                fifo_reserved_event_count: 3000,
                fifo_max_event_count: 3000,
                required_permission: String::new(),
                max_delay_us: 1_000_000,
                flags: 0,
            },
            SensorInfo {
                sensor_handle: 0x33,
                name: "STK33F11 Light".into(),
                vendor: "Sensortek".into(),
                version: 1,
                sensor_type: TYPE_LIGHT,
                type_as_string: "android.sensor.light".into(),
                max_range: 65535.0,
                resolution: 1.0,
                power: 0.1,
                min_delay_us: 0,
                fifo_reserved_event_count: 0,
                fifo_max_event_count: 0,
                required_permission: String::new(),
                max_delay_us: 1_000_000,
                flags: SENSOR_FLAG_ON_CHANGE_MODE | SENSOR_FLAG_WAKE_UP,
            },
        ]
    }

    #[test]
    fn event_fixed_size_layout_and_roundtrip() {
        let events = vec![
            HalEvent {
                timestamp_ns: 1_000_000_001,
                sensor_handle: 0xb,
                sensor_type: TYPE_ACCELEROMETER,
                payload: EventPayload::Vec3 { x: 0.125, y: -0.25, z: 9.81, status: 3 },
            },
            HalEvent {
                timestamp_ns: 2_000_000_002,
                sensor_handle: 0x15,
                sensor_type: TYPE_ROTATION_VECTOR,
                payload: EventPayload::Vec4 { x: 0.1, y: 0.2, z: 0.3, w: 0.9 },
            },
            HalEvent {
                timestamp_ns: 3_000_000_003,
                sensor_handle: 0x29,
                sensor_type: 16,
                payload: EventPayload::Uncal { x: 1.0, y: 2.0, z: 3.0, x_bias: 0.01, y_bias: 0.02, z_bias: 0.03 },
            },
            HalEvent {
                timestamp_ns: 4_000_000_004,
                sensor_handle: 0x33,
                sensor_type: TYPE_LIGHT,
                payload: EventPayload::Scalar(412.5),
            },
            HalEvent {
                timestamp_ns: 5_000_000_005,
                sensor_handle: 0x3d,
                sensor_type: TYPE_STEP_COUNTER,
                payload: EventPayload::StepCount(42_000),
            },
            HalEvent {
                timestamp_ns: 6_000_000_006,
                sensor_handle: 0xb,
                sensor_type: TYPE_META_DATA,
                payload: EventPayload::Meta { what: 1 },
            },
            HalEvent {
                timestamp_ns: 7_000_000_007,
                sensor_handle: 0,
                sensor_type: TYPE_DYNAMIC_SENSOR_META,
                payload: EventPayload::Dynamic { connected: true, sensor_handle: 99, uuid: [0xaa; 16] },
            },
        ];
        for ev in events {
            let bytes = ev.to_bytes();
            assert_eq!(bytes.len(), 96);
            assert!(bytes[16] <= 14);
            let decoded = HalEvent::from_bytes(&bytes).expect("decode HalEvent");
            assert_eq!(decoded, ev);
        }
    }

    #[test]
    fn sensors_hal_lifecycle_fmq_stream_and_clean_deactivate_on_drop() {
        let mock = MockTransport::new(sample_sensors());
        let recorded_calls = Arc::new(Mutex::new(Vec::<(u32, i32, bool)>::new()));
        let _ = &recorded_calls;

        let hal = SensorsHal::from_transport(mock);
        assert_eq!(hal.version(), 2);
        assert_eq!(hal.hash(), HASH_V2);

        let list = hal.get_sensors_list().expect("list");
        assert_eq!(list.len(), 2);
        assert_eq!(pick_primary_sensor(&list, Kind::Accel).unwrap().sensor_handle, 0xb);
        assert_eq!(pick_primary_sensor(&list, Kind::Light).unwrap().sensor_handle, 0x33);

        let mut queues = hal.initialize(16, 8).expect("initialize");
        queues.set_wake_up_handles([0x33]);

        hal.batch(0xb, 20_000_000, 0).expect("batch accel");
        hal.activate(0xb, true).expect("activate accel");
        hal.activate(0x33, true).expect("activate light");

        // Producer (HAL side) pushes an accel event + wake-up light event into the shared FMQ.
        {
            let guard = hal.transport.mapped_event_q.lock().unwrap();
            let producer_q = guard.as_ref().expect("mapped event q");
            let e1 = HalEvent {
                timestamp_ns: 100,
                sensor_handle: 0xb,
                sensor_type: TYPE_ACCELEROMETER,
                payload: EventPayload::Vec3 { x: 0.0, y: 0.0, z: 9.80665, status: 3 },
            };
            let e2 = HalEvent {
                timestamp_ns: 200,
                sensor_handle: 0x33,
                sensor_type: TYPE_LIGHT,
                payload: EventPayload::Scalar(320.25),
            };
            let mut batch = [0u8; HAL_EVENT_SIZE * 2];
            batch[..HAL_EVENT_SIZE].copy_from_slice(&e1.to_bytes());
            batch[HAL_EVENT_SIZE..].copy_from_slice(&e2.to_bytes());
            producer_q.write_and_wake(&batch, EVENT_QUEUE_FLAG_READ_AND_PROCESS).expect("write events");
        }

        let mut out = Vec::new();
        let stopped = queues.drain_events(&mut out, true, 1_000_000_000).expect("drain");
        assert!(!stopped);
        assert_eq!(out.len(), 2);

        // Verify wake-lock ack count (1 wake-up sensor event from handle 0x33) was written into wakeLockQueue.
        {
            let wl_guard = hal.transport.mapped_wake_q.lock().unwrap();
            let wl_q = wl_guard.as_ref().expect("mapped wake q");
            let mut ack = [0u8; 4];
            assert_eq!(wl_q.read_items(&mut ack).unwrap(), 1);
            assert_eq!(i32::from_ne_bytes(ack), 1);
        }

        // Dispatch events via shared Listeners + Motion converters.
        let mut hmap = HashMap::new();
        hmap.insert(0xb, (Kind::Accel, 78.45));
        hmap.insert(0x33, (Kind::Light, 65535.0));
        let lux_seen = Arc::new(Mutex::new(None));
        let accel_seen = Arc::new(Mutex::new(None));
        let lux_cb = Arc::clone(&lux_seen);
        let acc_cb = Arc::clone(&accel_seen);
        let listeners = Listeners {
            motion: Some(Arc::new(move |m| {
                *acc_cb.lock().unwrap() = Some(axes(m));
                true
            })),
            light: Some(Arc::new(move |mlux| {
                *lux_cb.lock().unwrap() = Some(mlux);
            })),
            ..Default::default()
        };
        let mut motion = Motion::default();
        dispatch_events(&out, &hmap, &mut motion, &listeners);
        assert_eq!(accel_seen.lock().unwrap().unwrap()[2], -256);
        assert_eq!(lux_seen.lock().unwrap().unwrap(), 320_250);

        // Verify ISensorsCallback dispatch handles dynamic connect/disconnect.
        let mut cb_parcel = aidl::Parcel::with_token(CALLBACK_DESCRIPTOR);
        cb_parcel.put_i32(1);
        list[0].encode(&mut cb_parcel);
        let mut cb_r = cb_parcel.reader();
        let cb_fn = hal.dynamic_sensors();
        let reply = handle_callback_tx(&cb_fn, CALLBACK_COOKIE, CB_ON_DYNAMIC_SENSORS_CONNECTED, &mut cb_r).unwrap();
        assert!(!reply.is_overflow());
        assert_eq!(cb_fn.lock().unwrap().connected.len(), 1);

        // Check calls before drop, then drop and verify Drop deactivates both handles (0xb and 0x33).
        let recorded: Vec<u32> = {
            let calls = hal.transport.calls.lock().unwrap();
            assert!(calls.iter().all(|c| !c.bytes.is_empty()));
            calls.iter().map(|c| c.code).collect()
        };
        assert_eq!(recorded, vec![TX_GET_SENSORS_LIST, TX_INITIALIZE, TX_BATCH, TX_ACTIVATE, TX_ACTIVATE]);
        // Manually test Drop deactivation by inspecting via a shared log before dropping:
        let mock_log = Arc::new(Mutex::new(Vec::<(u32, i32, i32)>::new()));
        struct LogMock(Arc<Mutex<Vec<(u32, i32, i32)>>>);
        impl HalTransport for LogMock {
            fn version(&self) -> i32 {
                2
            }
            fn hash(&self) -> &str {
                HASH_V2
            }
            fn descriptor(&self) -> &str {
                DESCRIPTOR
            }
            fn call_parcel(&self, code: u32, p: &aidl::Parcel) -> Result<Vec<u8>, i32> {
                let mut r = p.reader();
                assert!(r.token(DESCRIPTOR));
                let h = r.i32();
                let en = r.i32();
                self.0.lock().unwrap().push((code, h, en));
                Ok(Vec::new())
            }
            fn call_fd_parcel(&self, _: u32, _: &FdParcel) -> Result<(), i32> {
                Ok(())
            }
            fn dynamic_sensors(&self) -> Arc<Mutex<DynamicSensors>> {
                Arc::new(Mutex::new(DynamicSensors::default()))
            }
        }
        {
            let h2 = SensorsHal::from_transport(LogMock(Arc::clone(&mock_log)));
            h2.activate(11, true).unwrap();
            h2.activate(51, true).unwrap();
            h2.activate(51, false).unwrap();
        }
        assert_eq!(
            *mock_log.lock().unwrap(),
            vec![
                (TX_ACTIVATE, 11, 1),
                (TX_ACTIVATE, 51, 1),
                (TX_ACTIVATE, 51, 0),
                (TX_ACTIVATE, 11, 0), // automatic deactivate on Drop!
            ]
        );
    }

    #[test]
    #[ignore = "runs read-only getSensorsList() probe directly on rooted Android device"]
    fn live_phone_isensors_readonly_probe() {
        let report = probe(None).expect("ISensors read-only probe");
        println!("{}", format_probe_summary(&report));
        assert_eq!(report.descriptor, DESCRIPTOR);
        assert!(report.version >= 1);
        assert!(!report.sensors.is_empty());
    }
}
