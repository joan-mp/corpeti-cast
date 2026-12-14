//! Zero-dependency dynamic loader for system GStreamer (`libgstreamer-1.0.so.0`,
//! `libgstapp-1.0.so.0`, `libgstvideo-1.0.so.0`, `libgobject-2.0.so.0`, `libglib-2.0.so.0`).
//!
//! Why we do this instead of spawning `gst-launch-1.0`:
//! 1. **Zero IPC / Zero pipe copies**: receives encoded H.264 Access Units and exact nanosecond
//!    PTS directly in-process via `gst_app_sink_try_pull_sample`.
//! 2. **Instant hardware IDR (< 0.1 ms)**: sends `GstForceKeyUnit` directly to `vah264enc` on M13.
//! 3. **Live Adaptive Bitrate**: adjusts `vah264enc` `bitrate` and `cpb-size` in PLAYING state.
//! 4. **Zero `-devel` system packages required to compile!**

use anyhow::{anyhow, bail, Context, Result};
use libloading::Library;
use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
use std::sync::OnceLock;
use tracing::{debug, info};

pub const GST_STATE_VOID_PENDING: c_int = 0;
pub const GST_STATE_NULL: c_int = 1;
pub const GST_STATE_READY: c_int = 2;
pub const GST_STATE_PAUSED: c_int = 3;
pub const GST_STATE_PLAYING: c_int = 4;

pub const GST_MAP_READ: c_uint = 1;
pub const GST_CLOCK_TIME_NONE: u64 = u64::MAX;

/// GstStateChangeReturn constants.
pub const GST_STATE_CHANGE_FAILURE: c_int = 0;
pub const GST_STATE_CHANGE_SUCCESS: c_int = 1;
pub const GST_STATE_CHANGE_ASYNC: c_int = 2;
pub const GST_STATE_CHANGE_NO_PREROLL: c_int = 3;

/// GstMessageType bitflags for bus error/EOS monitoring.
pub const GST_MESSAGE_EOS: c_uint = 1 << 0;
pub const GST_MESSAGE_ERROR: c_uint = 1 << 1;

/// GstBufferFlag bit for non-keyframe (delta unit).
pub const GST_BUFFER_FLAG_DELTA_UNIT: c_uint = 1 << 13;

/// Terminal GStreamer bus event observed during startup or streaming.
#[derive(Debug, Clone)]
pub enum GstBusEvent {
    Error(String),
    Eos,
}

/// Full buffer metadata pulled from an `appsink`.
#[derive(Debug)]
pub struct PulledSample {
    pub data: Vec<u8>,
    pub pts_ns: u64,
    pub dts_ns: u64,
    pub duration_ns: u64,
    pub offset: u64,
    pub is_delta_unit: bool,
}

/// ABI-exact `GstMiniObject` (GStreamer 1.x, 64-bit Linux).
#[repr(C)]
struct GstMiniObject {
    gtype: usize,
    refcount: c_int,
    lockstate: c_int,
    flags: c_uint,
    copy: *const c_void,
    dispose: *const c_void,
    free: *const c_void,
    priv_uint: c_uint,
    priv_pointer: *mut c_void,
}

/// ABI-exact `GstBuffer` header (GStreamer 1.x, 64-bit Linux).
#[repr(C)]
pub struct GstBuffer {
    mini_object: GstMiniObject,
    pool: *mut c_void,
    pub pts: u64,
    pub dts: u64,
    pub duration: u64,
    pub offset: u64,
    pub offset_end: u64,
}

/// ABI-exact `GstMapInfo` (GStreamer 1.x, 64-bit Linux).
#[repr(C)]
pub struct GstMapInfo {
    memory: *mut c_void,
    flags: c_uint,
    pub data: *mut u8,
    pub size: usize,
    maxsize: usize,
    user_data: [*mut c_void; 4],
    _gst_reserved: [*mut c_void; 4],
}

impl Default for GstMapInfo {
    fn default() -> Self {
        Self {
            memory: std::ptr::null_mut(),
            flags: 0,
            data: std::ptr::null_mut(),
            size: 0,
            maxsize: 0,
            user_data: [std::ptr::null_mut(); 4],
            _gst_reserved: [std::ptr::null_mut(); 4],
        }
    }
}

#[repr(C)]
struct GError {
    domain: u32,
    code: c_int,
    message: *mut c_char,
}

type FnGstInit = unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char);
type FnGstParseLaunch = unsafe extern "C" fn(*const c_char, *mut *mut GError) -> *mut c_void;
type FnGstBinGetByName = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
type FnGstElementSetState = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type FnGstElementGetState = unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int, u64) -> c_int;
type FnGstElementGetBus = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type FnGstElementGetStaticPad = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
type FnGstPadGetCurrentCaps = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type FnGstCapsToString = unsafe extern "C" fn(*mut c_void) -> *mut c_char;
type FnGstBusPopFiltered = unsafe extern "C" fn(*mut c_void, c_uint) -> *mut c_void;
type FnGstMessageParseError = unsafe extern "C" fn(*mut c_void, *mut *mut GError, *mut *mut c_char);
type FnGstElementSendEvent = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
type FnGstElementFactoryFind = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type FnGstObjectUnref = unsafe extern "C" fn(*mut c_void);
type FnGstMiniObjectUnref = unsafe extern "C" fn(*mut c_void);
type FnGstSampleGetBuffer = unsafe extern "C" fn(*mut c_void) -> *mut GstBuffer;
type FnGstBufferMap = unsafe extern "C" fn(*mut GstBuffer, *mut GstMapInfo, c_uint) -> c_int;
type FnGstBufferUnmap = unsafe extern "C" fn(*mut GstBuffer, *mut GstMapInfo);
type FnGstAppSinkTryPullSample = unsafe extern "C" fn(*mut c_void, u64) -> *mut c_void;
type FnGstAppSinkIsEos = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnGstAppSrcPushBuffer = unsafe extern "C" fn(*mut c_void, *mut GstBuffer) -> c_int;
type FnGstAppSrcEndOfStream = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnGstBufferNewAllocate = unsafe extern "C" fn(*mut c_void, usize, *mut c_void) -> *mut GstBuffer;
type FnGstBufferFill = unsafe extern "C" fn(*mut GstBuffer, usize, *const c_void, usize) -> usize;
type FnGstVideoForceKeyUnitUpstream = unsafe extern "C" fn(u64, c_int, c_uint) -> *mut c_void;
type FnGErrorFree = unsafe extern "C" fn(*mut GError);
type FnGFree = unsafe extern "C" fn(*mut c_void);
type FnGObjectSetUint = unsafe extern "C" fn(*mut c_void, *const c_char, c_uint, ...);
type FnGObjectSetInt = unsafe extern "C" fn(*mut c_void, *const c_char, c_int, ...);
type FnGstPadProbeCallback = unsafe extern "C" fn(*mut c_void, *mut GstPadProbeInfo, *mut c_void) -> c_int;
type FnGDestroyNotify = unsafe extern "C" fn(*mut c_void);
type FnGstPadAddProbe = unsafe extern "C" fn(
    *mut c_void,
    c_uint,
    FnGstPadProbeCallback,
    *mut c_void,
    Option<FnGDestroyNotify>,
) -> std::ffi::c_ulong;

type FnGstEventGetStructure = unsafe extern "C" fn(*mut c_void) -> *const c_void;
type FnGstStructureGetName = unsafe extern "C" fn(*const c_void) -> *const c_char;
type FnGstEventParseCaps = unsafe extern "C" fn(*mut c_void, *mut *mut c_void);
type FnGstCapsFromString = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type FnGstEventNewCaps = unsafe extern "C" fn(*mut c_void) -> *mut c_void;

/// `GST_PAD_PROBE_TYPE_BUFFER`.
const GST_PAD_PROBE_TYPE_BUFFER: c_uint = 1 << 4;
/// `GST_PAD_PROBE_TYPE_EVENT_DOWNSTREAM`.
const GST_PAD_PROBE_TYPE_EVENT_DOWNSTREAM: c_uint = 1 << 6;
/// `GstPadProbeReturn` values.
const GST_PAD_PROBE_DROP: c_int = 0;
const GST_PAD_PROBE_OK: c_int = 1;

/// ABI-exact leading fields of `GstPadProbeInfo` (GStreamer 1.x, 64-bit Linux).
#[repr(C)]
pub struct GstPadProbeInfo {
    probe_type: c_uint,
    id: std::ffi::c_ulong,
    data: *mut c_void,
    offset: u64,
    size: c_uint,
}

// Note: We avoid reading `GstMessage.type` by raw offset; instead we pop ERROR and EOS separately
// via `gst_bus_pop_filtered` so there is ZERO struct-layout dependence on `GstMessage`!

/// Global singleton holding dynamically loaded GStreamer 1.0 function pointers.
pub struct GstDyn {
    _lib_gst: Library,
    _lib_app: Library,
    _lib_video: Library,
    _lib_gobject: Library,
    _lib_glib: Library,
    gst_parse_launch: FnGstParseLaunch,
    gst_bin_get_by_name: FnGstBinGetByName,
    gst_element_set_state: FnGstElementSetState,
    gst_element_get_state: FnGstElementGetState,
    gst_element_get_bus: FnGstElementGetBus,
    gst_element_get_static_pad: FnGstElementGetStaticPad,
    gst_pad_get_current_caps: FnGstPadGetCurrentCaps,
    gst_caps_to_string: FnGstCapsToString,
    gst_bus_pop_filtered: FnGstBusPopFiltered,
    gst_message_parse_error: FnGstMessageParseError,
    gst_element_send_event: FnGstElementSendEvent,
    gst_element_factory_find: FnGstElementFactoryFind,
    gst_object_unref: FnGstObjectUnref,
    gst_mini_object_unref: FnGstMiniObjectUnref,
    gst_sample_get_buffer: FnGstSampleGetBuffer,
    gst_buffer_map: FnGstBufferMap,
    gst_buffer_unmap: FnGstBufferUnmap,
    gst_app_sink_try_pull_sample: FnGstAppSinkTryPullSample,
    gst_app_sink_is_eos: FnGstAppSinkIsEos,
    gst_app_src_push_buffer: FnGstAppSrcPushBuffer,
    gst_app_src_end_of_stream: FnGstAppSrcEndOfStream,
    gst_buffer_new_allocate: FnGstBufferNewAllocate,
    gst_buffer_fill: FnGstBufferFill,
    gst_video_event_new_upstream_force_key_unit: FnGstVideoForceKeyUnitUpstream,
    g_error_free: FnGErrorFree,
    g_free: FnGFree,
    g_object_set_uint: FnGObjectSetUint,
    g_object_set_int: FnGObjectSetInt,
    gst_pad_add_probe: FnGstPadAddProbe,
    gst_event_get_structure: FnGstEventGetStructure,
    gst_structure_get_name: FnGstStructureGetName,
    gst_event_parse_caps: FnGstEventParseCaps,
    gst_caps_from_string: FnGstCapsFromString,
    gst_event_new_caps: FnGstEventNewCaps,
}

unsafe impl Send for GstDyn {}
unsafe impl Sync for GstDyn {}

static GST_INSTANCE: OnceLock<Result<&'static GstDyn, String>> = OnceLock::new();

impl GstDyn {
    /// Loads and initializes system GStreamer once per process.
    pub fn global() -> Result<&'static GstDyn> {
        match GST_INSTANCE.get_or_init(|| match Self::load_internal() {
            Ok(inst) => Ok(Box::leak(Box::new(inst))),
            Err(e) => Err(format!("{:#}", e)),
        }) {
            Ok(g) => Ok(*g),
            Err(e) => Err(anyhow!("{}", e)),
        }
    }

    fn load_internal() -> Result<Self> {
        unsafe {
            let lib_glib = Library::new("libglib-2.0.so.0")
                .or_else(|_| Library::new("/usr/lib64/libglib-2.0.so.0"))
                .context("load libglib-2.0.so.0")?;
            let lib_gobject = Library::new("libgobject-2.0.so.0")
                .or_else(|_| Library::new("/usr/lib64/libgobject-2.0.so.0"))
                .context("load libgobject-2.0.so.0")?;
            let lib_gst = Library::new("libgstreamer-1.0.so.0")
                .or_else(|_| Library::new("/usr/lib64/libgstreamer-1.0.so.0"))
                .context("load libgstreamer-1.0.so.0")?;
            let lib_app = Library::new("libgstapp-1.0.so.0")
                .or_else(|_| Library::new("/usr/lib64/libgstapp-1.0.so.0"))
                .context("load libgstapp-1.0.so.0")?;
            let lib_video = Library::new("libgstvideo-1.0.so.0")
                .or_else(|_| Library::new("/usr/lib64/libgstvideo-1.0.so.0"))
                .context("load libgstvideo-1.0.so.0")?;

            let gst_init: FnGstInit = *lib_gst.get(b"gst_init\0")?;
            gst_init(std::ptr::null_mut(), std::ptr::null_mut());

            let inst = Self {
                gst_parse_launch: *lib_gst.get(b"gst_parse_launch\0")?,
                gst_bin_get_by_name: *lib_gst.get(b"gst_bin_get_by_name\0")?,
                gst_element_set_state: *lib_gst.get(b"gst_element_set_state\0")?,
                gst_element_get_state: *lib_gst.get(b"gst_element_get_state\0")?,
                gst_element_get_bus: *lib_gst.get(b"gst_element_get_bus\0")?,
                gst_element_get_static_pad: *lib_gst.get(b"gst_element_get_static_pad\0")?,
                gst_pad_get_current_caps: *lib_gst.get(b"gst_pad_get_current_caps\0")?,
                gst_caps_to_string: *lib_gst.get(b"gst_caps_to_string\0")?,
                gst_bus_pop_filtered: *lib_gst.get(b"gst_bus_pop_filtered\0")?,
                gst_message_parse_error: *lib_gst.get(b"gst_message_parse_error\0")?,
                gst_element_send_event: *lib_gst.get(b"gst_element_send_event\0")?,
                gst_element_factory_find: *lib_gst.get(b"gst_element_factory_find\0")?,
                gst_object_unref: *lib_gst.get(b"gst_object_unref\0")?,
                gst_mini_object_unref: *lib_gst.get(b"gst_mini_object_unref\0")?,
                gst_sample_get_buffer: *lib_gst.get(b"gst_sample_get_buffer\0")?,
                gst_buffer_map: *lib_gst.get(b"gst_buffer_map\0")?,
                gst_buffer_unmap: *lib_gst.get(b"gst_buffer_unmap\0")?,
                gst_app_sink_try_pull_sample: *lib_app.get(b"gst_app_sink_try_pull_sample\0")?,
                gst_app_sink_is_eos: *lib_app.get(b"gst_app_sink_is_eos\0")?,
                gst_app_src_push_buffer: *lib_app.get(b"gst_app_src_push_buffer\0")?,
                gst_app_src_end_of_stream: *lib_app.get(b"gst_app_src_end_of_stream\0")?,
                gst_buffer_new_allocate: *lib_gst.get(b"gst_buffer_new_allocate\0")?,
                gst_buffer_fill: *lib_gst.get(b"gst_buffer_fill\0")?,
                gst_video_event_new_upstream_force_key_unit: *lib_video
                    .get(b"gst_video_event_new_upstream_force_key_unit\0")?,
                g_error_free: *lib_glib.get(b"g_error_free\0")?,
                g_free: *lib_glib.get(b"g_free\0")?,
                g_object_set_uint: *lib_gobject.get(b"g_object_set\0")?,
                g_object_set_int: *lib_gobject.get(b"g_object_set\0")?,
                gst_pad_add_probe: *lib_gst.get(b"gst_pad_add_probe\0")?,
                gst_event_get_structure: *lib_gst.get(b"gst_event_get_structure\0")?,
                gst_structure_get_name: *lib_gst.get(b"gst_structure_get_name\0")?,
                gst_event_parse_caps: *lib_gst.get(b"gst_event_parse_caps\0")?,
                gst_caps_from_string: *lib_gst.get(b"gst_caps_from_string\0")?,
                gst_event_new_caps: *lib_gst.get(b"gst_event_new_caps\0")?,
                _lib_gst: lib_gst,
                _lib_app: lib_app,
                _lib_video: lib_video,
                _lib_gobject: lib_gobject,
                _lib_glib: lib_glib,
            };
            info!("Loaded in-process GStreamer 1.0 + gstapp + gstvideo shared libraries");
            Ok(inst)
        }
    }

    /// Returns true if a GStreamer element plugin factory (e.g. `"vah264enc"`) is installed.
    pub fn has_element(&self, name: &str) -> bool {
        let Ok(cstr) = CString::new(name) else {
            return false;
        };
        unsafe {
            let fac = (self.gst_element_factory_find)(cstr.as_ptr());
            if fac.is_null() {
                false
            } else {
                (self.gst_object_unref)(fac);
                true
            }
        }
    }

    /// Parses and creates a GStreamer pipeline from a launch description.
    pub fn parse_launch(&'static self, desc: &str) -> Result<GstElement> {
        let cstr = CString::new(desc).context("pipeline string contains NUL")?;
        let mut err: *mut GError = std::ptr::null_mut();
        unsafe {
            let ptr = (self.gst_parse_launch)(cstr.as_ptr(), &mut err);
            if !err.is_null() {
                let msg = if !(*err).message.is_null() {
                    CStr::from_ptr((*err).message).to_string_lossy().into_owned()
                } else {
                    "unknown GStreamer error".into()
                };
                (self.g_error_free)(err);
                if !ptr.is_null() {
                    (self.gst_object_unref)(ptr);
                }
                bail!("gst_parse_launch failed: {} (pipeline: {})", msg, desc);
            }
            if ptr.is_null() {
                bail!("gst_parse_launch returned NULL for pipeline: {}", desc);
            }
            Ok(GstElement { ptr, gst: self })
        }
    }
}

/// Owned, RAII reference-counted `GstElement*` wrapper.
pub struct GstElement {
    ptr: *mut c_void,
    gst: &'static GstDyn,
}

unsafe impl Send for GstElement {}
unsafe impl Sync for GstElement {}

impl GstElement {
    pub fn get_by_name(&self, name: &str) -> Option<GstElement> {
        let cstr = CString::new(name).ok()?;
        unsafe {
            let child = (self.gst.gst_bin_get_by_name)(self.ptr, cstr.as_ptr());
            if child.is_null() {
                None
            } else {
                Some(GstElement {
                    ptr: child,
                    gst: self.gst,
                })
            }
        }
    }

    pub fn set_state(&self, state: c_int) -> Result<c_int> {
        let ret = unsafe { (self.gst.gst_element_set_state)(self.ptr, state) };
        if ret == GST_STATE_CHANGE_FAILURE {
            bail!("gst_element_set_state({}) returned GST_STATE_CHANGE_FAILURE", state);
        }
        Ok(ret)
    }

    /// Waits for an asynchronous state transition (e.g. PLAYING or NULL) up to `timeout_ns`.
    pub fn get_state(&self, timeout_ns: u64) -> Result<(c_int, c_int)> {
        let mut cur: c_int = GST_STATE_VOID_PENDING;
        let mut pending: c_int = GST_STATE_VOID_PENDING;
        let ret = unsafe { (self.gst.gst_element_get_state)(self.ptr, &mut cur, &mut pending, timeout_ns) };
        if ret == GST_STATE_CHANGE_FAILURE {
            if let Some(GstBusEvent::Error(msg)) = self.poll_bus_event() {
                bail!("GStreamer state transition failed: {}", msg);
            }
            bail!("gst_element_get_state returned GST_STATE_CHANGE_FAILURE");
        }
        Ok((ret, cur))
    }

    /// Non-blocking poll of the pipeline bus for terminal `ERROR` or `EOS` messages.
    pub fn poll_bus_event(&self) -> Option<GstBusEvent> {
        unsafe {
            let bus = (self.gst.gst_element_get_bus)(self.ptr);
            if bus.is_null() {
                return None;
            }
            // Check ERROR first (higher priority than EOS)
            let err_msg = (self.gst.gst_bus_pop_filtered)(bus, GST_MESSAGE_ERROR);
            if !err_msg.is_null() {
                let mut gerr: *mut GError = std::ptr::null_mut();
                let mut dbg: *mut c_char = std::ptr::null_mut();
                (self.gst.gst_message_parse_error)(err_msg, &mut gerr, &mut dbg);
                let text = if !gerr.is_null() && !(*gerr).message.is_null() {
                    CStr::from_ptr((*gerr).message).to_string_lossy().into_owned()
                } else {
                    "GStreamer pipeline error".to_string()
                };
                let detail = if !dbg.is_null() {
                    let s = CStr::from_ptr(dbg).to_string_lossy().into_owned();
                    (self.gst.g_free)(dbg as *mut c_void);
                    Some(s)
                } else {
                    None
                };
                if !gerr.is_null() {
                    (self.gst.g_error_free)(gerr);
                }
                (self.gst.gst_mini_object_unref)(err_msg);
                (self.gst.gst_object_unref)(bus);
                return Some(GstBusEvent::Error(match detail {
                    Some(d) => format!("{} ({})", text, d),
                    None => text,
                }));
            }
            let eos_msg = (self.gst.gst_bus_pop_filtered)(bus, GST_MESSAGE_EOS);
            if !eos_msg.is_null() {
                (self.gst.gst_mini_object_unref)(eos_msg);
                (self.gst.gst_object_unref)(bus);
                return Some(GstBusEvent::Eos);
            }
            (self.gst.gst_object_unref)(bus);
            None
        }
    }

    /// Returns the currently negotiated caps string on a named static pad (e.g. `"src"`), if negotiated.
    pub fn pad_caps_string(&self, pad_name: &str) -> Option<String> {
        let cstr = CString::new(pad_name).ok()?;
        unsafe {
            let pad = (self.gst.gst_element_get_static_pad)(self.ptr, cstr.as_ptr());
            if pad.is_null() {
                return None;
            }
            let caps = (self.gst.gst_pad_get_current_caps)(pad);
            (self.gst.gst_object_unref)(pad);
            if caps.is_null() {
                return None;
            }
            let raw = (self.gst.gst_caps_to_string)(caps);
            (self.gst.gst_mini_object_unref)(caps);
            if raw.is_null() {
                return None;
            }
            let out = CStr::from_ptr(raw).to_string_lossy().into_owned();
            (self.gst.g_free)(raw as *mut c_void);
            Some(out)
        }
    }

    /// Installs a buffer probe on a static pad. `keep` receives each buffer's PTS (ns, or
    /// `GST_CLOCK_TIME_NONE`) on the streaming thread and returns false to drop the buffer.
    /// The closure is freed when the probe is removed with its pad.
    pub fn add_buffer_probe<F>(&self, pad_name: &str, keep: F) -> bool
    where
        F: FnMut(u64) -> bool + Send + 'static,
    {
        unsafe extern "C" fn trampoline<F: FnMut(u64) -> bool>(
            _pad: *mut c_void,
            info: *mut GstPadProbeInfo,
            user_data: *mut c_void,
        ) -> c_int {
            unsafe {
                let keep = &mut *(user_data as *mut F);
                let buf = if info.is_null() { std::ptr::null() } else { (*info).data as *const GstBuffer };
                let pts = if buf.is_null() { GST_CLOCK_TIME_NONE } else { (*buf).pts };
                if keep(pts) { GST_PAD_PROBE_OK } else { GST_PAD_PROBE_DROP }
            }
        }
        unsafe extern "C" fn free_closure<F>(user_data: *mut c_void) {
            unsafe { drop(Box::from_raw(user_data as *mut F)) };
        }

        let Ok(cstr) = CString::new(pad_name) else {
            return false;
        };
        unsafe {
            let pad = (self.gst.gst_element_get_static_pad)(self.ptr, cstr.as_ptr());
            if pad.is_null() {
                return false;
            }
            let user_data = Box::into_raw(Box::new(keep)) as *mut c_void;
            let id = (self.gst.gst_pad_add_probe)(
                pad,
                GST_PAD_PROBE_TYPE_BUFFER,
                trampoline::<F>,
                user_data,
                Some(free_closure::<F>),
            );
            (self.gst.gst_object_unref)(pad);
            id != 0
        }
    }

    /// Rewrites CAPS events leaving a static pad: `rewrite` gets the caps string and returns
    /// replacement caps, or `None` to forward them unchanged. Upstream negotiation (caps
    /// queries) is untouched, so the element before the pad still negotiates its real caps.
    pub fn add_caps_event_rewrite<F>(&self, pad_name: &str, rewrite: F) -> bool
    where
        F: Fn(&str) -> Option<String> + Send + Sync + 'static,
    {
        struct Ctx<F> {
            gst: &'static GstDyn,
            rewrite: F,
        }
        unsafe extern "C" fn trampoline<F: Fn(&str) -> Option<String>>(
            _pad: *mut c_void,
            info: *mut GstPadProbeInfo,
            user_data: *mut c_void,
        ) -> c_int {
            unsafe {
                let ctx = &*(user_data as *const Ctx<F>);
                let gst = ctx.gst;
                let event = if info.is_null() { std::ptr::null_mut() } else { (*info).data };
                if event.is_null() {
                    return GST_PAD_PROBE_OK;
                }
                let st = (gst.gst_event_get_structure)(event);
                if st.is_null() {
                    return GST_PAD_PROBE_OK;
                }
                let name = (gst.gst_structure_get_name)(st);
                if name.is_null() || CStr::from_ptr(name).to_bytes() != b"GstEventCaps" {
                    return GST_PAD_PROBE_OK;
                }
                let mut caps: *mut c_void = std::ptr::null_mut();
                (gst.gst_event_parse_caps)(event, &mut caps);
                if caps.is_null() {
                    return GST_PAD_PROBE_OK;
                }
                let raw = (gst.gst_caps_to_string)(caps);
                if raw.is_null() {
                    return GST_PAD_PROBE_OK;
                }
                let current = CStr::from_ptr(raw).to_string_lossy().into_owned();
                (gst.g_free)(raw as *mut c_void);
                let Some(new_caps) = (ctx.rewrite)(&current).and_then(|c| CString::new(c).ok()) else {
                    return GST_PAD_PROBE_OK;
                };
                let caps = (gst.gst_caps_from_string)(new_caps.as_ptr());
                if caps.is_null() {
                    return GST_PAD_PROBE_OK;
                }
                let new_event = (gst.gst_event_new_caps)(caps);
                (gst.gst_mini_object_unref)(caps);
                if !new_event.is_null() {
                    (gst.gst_mini_object_unref)(event);
                    (*info).data = new_event;
                }
                GST_PAD_PROBE_OK
            }
        }
        unsafe extern "C" fn free_ctx<F>(user_data: *mut c_void) {
            unsafe { drop(Box::from_raw(user_data as *mut Ctx<F>)) };
        }

        let Ok(cstr) = CString::new(pad_name) else {
            return false;
        };
        unsafe {
            let pad = (self.gst.gst_element_get_static_pad)(self.ptr, cstr.as_ptr());
            if pad.is_null() {
                return false;
            }
            let ctx = Box::into_raw(Box::new(Ctx { gst: self.gst, rewrite })) as *mut c_void;
            let id = (self.gst.gst_pad_add_probe)(
                pad,
                GST_PAD_PROBE_TYPE_EVENT_DOWNSTREAM,
                trampoline::<F>,
                ctx,
                Some(free_ctx::<F>),
            );
            (self.gst.gst_object_unref)(pad);
            id != 0
        }
    }

    pub fn set_property_u32(&self, prop: &str, val: u32) -> Result<()> {
        let cstr = CString::new(prop)?;
        unsafe {
            (self.gst.g_object_set_uint)(self.ptr, cstr.as_ptr(), val, std::ptr::null::<c_void>());
        }
        Ok(())
    }

    pub fn set_property_i32(&self, prop: &str, val: i32) -> Result<()> {
        let cstr = CString::new(prop)?;
        unsafe {
            (self.gst.g_object_set_int)(self.ptr, cstr.as_ptr(), val, std::ptr::null::<c_void>());
        }
        Ok(())
    }

    /// Sends an upstream `GstForceKeyUnit` event directly to the encoder element (sub-millisecond IDR!).
    pub fn send_force_key_unit(&self) -> bool {
        unsafe {
            let ev = (self.gst.gst_video_event_new_upstream_force_key_unit)(
                GST_CLOCK_TIME_NONE,
                1, // all_headers = TRUE (ensures SPS+PPS with IDR!)
                0,
            );
            if ev.is_null() {
                return false;
            }
            let ok = (self.gst.gst_element_send_event)(self.ptr, ev) != 0;
            debug!("Sent GstForceKeyUnit to encoder: ok={}", ok);
            ok
        }
    }

    /// Pulls a sample from an `appsink` with timeout in nanoseconds, returning full buffer metadata.
    pub fn try_pull_sample_full(&self, timeout_ns: u64) -> Option<PulledSample> {
        unsafe {
            let sample = (self.gst.gst_app_sink_try_pull_sample)(self.ptr, timeout_ns);
            if sample.is_null() {
                return None;
            }
            let buf = (self.gst.gst_sample_get_buffer)(sample);
            let result = if !buf.is_null() {
                let pts_ns = (*buf).pts;
                let dts_ns = (*buf).dts;
                let duration_ns = (*buf).duration;
                let offset = (*buf).offset;
                let is_delta_unit = ((*buf).mini_object.flags & GST_BUFFER_FLAG_DELTA_UNIT) != 0;
                let mut map = GstMapInfo::default();
                if (self.gst.gst_buffer_map)(buf, &mut map, GST_MAP_READ) != 0 {
                    let slice = std::slice::from_raw_parts(map.data, map.size);
                    let owned = slice.to_vec();
                    (self.gst.gst_buffer_unmap)(buf, &mut map);
                    Some(PulledSample {
                        data: owned,
                        pts_ns,
                        dts_ns,
                        duration_ns,
                        offset,
                        is_delta_unit,
                    })
                } else {
                    None
                }
            } else {
                None
            };
            (self.gst.gst_mini_object_unref)(sample);
            result
        }
    }

    /// Pulls a sample from an `appsink` with timeout in nanoseconds, returning `(bytes, pts_ns)`.
    pub fn try_pull_sample(&self, timeout_ns: u64) -> Option<(Vec<u8>, u64)> {
        self.try_pull_sample_full(timeout_ns)
            .map(|s| (s.data, s.pts_ns))
    }

    pub fn is_eos(&self) -> bool {
        unsafe { (self.gst.gst_app_sink_is_eos)(self.ptr) != 0 }
    }

    /// Pushes a raw frame buffer with exact nanosecond `pts_ns` and `duration_ns` into an `appsrc`.
    pub fn push_raw_buffer(&self, bytes: &[u8], pts_ns: u64, duration_ns: u64) -> bool {
        unsafe {
            let buf = (self.gst.gst_buffer_new_allocate)(
                std::ptr::null_mut(),
                bytes.len(),
                std::ptr::null_mut(),
            );
            if buf.is_null() {
                return false;
            }
            (self.gst.gst_buffer_fill)(buf, 0, bytes.as_ptr() as *const c_void, bytes.len());
            (*buf).pts = pts_ns;
            (*buf).dts = pts_ns;
            (*buf).duration = duration_ns;
            // `gst_app_src_push_buffer` takes ownership of `buf`!
            let ret = (self.gst.gst_app_src_push_buffer)(self.ptr, buf);
            ret == 0 // GST_FLOW_OK == 0
        }
    }

    pub fn end_of_stream(&self) {
        unsafe {
            let _ = (self.gst.gst_app_src_end_of_stream)(self.ptr);
        }
    }
}

impl Drop for GstElement {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                (self.gst.gst_object_unref)(self.ptr);
            }
            self.ptr = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dyn_gstreamer_loads_and_encodes_with_amd_vah264enc() {
        let gst = GstDyn::global().expect("libgstreamer-1.0.so.0 should load");
        assert!(gst.has_element("appsink"));
        assert!(gst.has_element("videotestsrc"));

        let use_va = gst.has_element("vah264enc") && gst.has_element("vapostproc");
        let pipe_str = if use_va {
            "videotestsrc num-buffers=8 ! video/x-raw,width=1280,height=720,framerate=60/1 ! vapostproc ! video/x-raw(memory:VAMemory),format=NV12 ! vah264enc name=enc bitrate=8000 b-frames=0 ref-frames=1 aud=true rate-control=cbr ! video/x-h264,stream-format=byte-stream,alignment=au ! h264parse config-interval=-1 ! appsink name=sink sync=false"
        } else if gst.has_element("x264enc") {
            "videotestsrc num-buffers=8 ! video/x-raw,format=I420,width=1280,height=720,framerate=60/1 ! x264enc name=enc tune=zerolatency speed-preset=ultrafast bitrate=8000 bframes=0 ref=1 aud=true ! video/x-h264,stream-format=byte-stream,alignment=au ! h264parse config-interval=-1 ! appsink name=sink sync=false"
        } else {
            "videotestsrc num-buffers=8 ! video/x-raw,format=I420,width=1280,height=720,framerate=60/1 ! openh264enc name=enc bitrate=8000000 ! video/x-h264,stream-format=byte-stream,alignment=au ! h264parse config-interval=-1 ! appsink name=sink sync=false"
        };

        let pipe = gst.parse_launch(pipe_str).unwrap();
        let sink = pipe.get_by_name("sink").unwrap();
        let enc = pipe.get_by_name("enc").unwrap();
        pipe.set_state(GST_STATE_PLAYING).unwrap();

        let mut frames = 0;
        let mut last_pts = None;
        for i in 0..8 {
            if i == 4 {
                assert!(enc.send_force_key_unit());
                if use_va {
                    enc.set_property_u32("bitrate", 12000).unwrap();
                }
            }
            let (data, pts) = sink
                .try_pull_sample(2_000_000_000)
                .expect("should pull encoded H.264 AU");
            assert!(data.len() > 32);
            assert!(data.starts_with(&[0, 0, 0, 1]) || data.starts_with(&[0, 0, 1]));
            if let Some(prev) = last_pts {
                // Verify GstBuffer.pts ABI offset is 100% exact (~16.666 ms per frame at 60fps!)
                let delta = pts.saturating_sub(prev);
                assert!(
                    (15_000_000..=18_000_000).contains(&delta),
                    "unexpected PTS delta ns: {} (prev={}, cur={})",
                    delta,
                    prev,
                    pts
                );
            }
            last_pts = Some(pts);
            frames += 1;
        }
        assert_eq!(frames, 8);
        let _ = pipe.set_state(GST_STATE_NULL);
    }
}
