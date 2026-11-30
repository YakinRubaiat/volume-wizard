//! Raw FFI bindings: CoreAudio / AudioUnit C APIs plus just enough of the
//! Objective-C runtime to drive `CATapDescription` (the only ObjC class we
//! need, from the CoreAudio framework) and a few Foundation/AppKit objects.
#![allow(non_snake_case, non_camel_case_types, dead_code)]

use std::ffi::{c_char, c_void, CString};

pub const fn fourcc(s: &[u8; 4]) -> u32 {
    (s[0] as u32) << 24 | (s[1] as u32) << 16 | (s[2] as u32) << 8 | s[3] as u32
}

// ---------------------------------------------------------------- obj-c

pub type Id = *mut c_void;
pub type Sel = *mut c_void;

extern "C" {
    static objc_msgSend: c_void;
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(s: *const c_char) -> Sel;
}

macro_rules! sel {
    ($name:literal) => {
        sel_registerName(concat!($name, "\0").as_ptr() as *const c_char)
    };
}

/// Typed calls through `objc_msgSend` by casting its address to the exact
/// signature — the standard arm64-safe technique (same ABI as the C call).
#[inline(always)]
pub(crate) unsafe fn call<R>(obj: Id, sel: Sel) -> R {
    let f: extern "C" fn(Id, Sel) -> R = std::mem::transmute(&objc_msgSend as *const c_void);
    f(obj, sel)
}

#[inline(always)]
pub(crate) unsafe fn call1<R, A>(obj: Id, sel: Sel, a: A) -> R {
    let f: extern "C" fn(Id, Sel, A) -> R = std::mem::transmute(&objc_msgSend as *const c_void);
    f(obj, sel, a)
}

#[inline(always)]
pub(crate) unsafe fn call2<R, A, B>(obj: Id, sel: Sel, a: A, b: B) -> R {
    let f: extern "C" fn(Id, Sel, A, B) -> R = std::mem::transmute(&objc_msgSend as *const c_void);
    f(obj, sel, a, b)
}

#[inline(always)]
pub(crate) unsafe fn call3<R, A, B, C>(obj: Id, sel: Sel, a: A, b: B, c: C) -> R {
    let f: extern "C" fn(Id, Sel, A, B, C) -> R =
        std::mem::transmute(&objc_msgSend as *const c_void);
    f(obj, sel, a, b, c)
}

#[inline(always)]
pub(crate) unsafe fn call4<R, A, B, C, D>(obj: Id, sel: Sel, a: A, b: B, c: C, d: D) -> R {
    let f: extern "C" fn(Id, Sel, A, B, C, D) -> R =
        std::mem::transmute(&objc_msgSend as *const c_void);
    f(obj, sel, a, b, c, d)
}

#[inline(always)]
pub(crate) unsafe fn call5<R, A, B, C, D, E>(obj: Id, sel: Sel, a: A, b: B, c: C, d: D, e: E) -> R {
    let f: extern "C" fn(Id, Sel, A, B, C, D, E) -> R =
        std::mem::transmute(&objc_msgSend as *const c_void);
    f(obj, sel, a, b, c, d, e)
}

/// Runtime selector lookup (interned by the ObjC runtime, never freed).
pub(crate) fn sel(name: &str) -> Sel {
    let c = CString::new(name).unwrap();
    unsafe { sel_registerName(c.as_ptr()) }
}

pub(crate) fn class(name: &str) -> Id {
    let c = CString::new(name).unwrap();
    unsafe { objc_getClass(c.as_ptr()) }
}

pub unsafe fn ns_string(s: &str) -> Id {
    let c = CString::new(s).unwrap();
    let cls = objc_getClass(c"NSString".as_ptr());
    let obj: Id = call(cls, sel!("alloc"));
    call1(obj, sel!("initWithUTF8String:"), c.as_ptr())
}

pub unsafe fn ns_number_u32(v: u32) -> Id {
    let cls = objc_getClass(c"NSNumber".as_ptr());
    call1(cls, sel!("numberWithUnsignedInt:"), v)
}

pub unsafe fn ns_number_bool(v: bool) -> Id {
    let cls = objc_getClass(c"NSNumber".as_ptr());
    call1(cls, sel!("numberWithBool:"), v as u8)
}

pub unsafe fn ns_array1(item: Id) -> Id {
    let cls = objc_getClass(c"NSArray".as_ptr());
    call1(cls, sel!("arrayWithObject:"), item)
}

/// NSMutableDictionary (toll-free bridgeable to CFDictionaryRef).
pub unsafe fn ns_mutable_dict() -> Id {
    let cls = objc_getClass(c"NSMutableDictionary".as_ptr());
    let obj: Id = call(cls, sel!("alloc"));
    call(obj, sel!("init"))
}

pub unsafe fn dict_set(dict: Id, key: &str, value: Id) {
    let k = ns_string(key);
    call2::<(), _, _>(dict, sel!("setObject:forKey:"), value, k);
}

pub unsafe fn id_to_string(obj: Id) -> Option<String> {
    if obj.is_null() {
        return None;
    }
    let ptr: *const c_char = call(obj, sel!("UTF8String"));
    if ptr.is_null() {
        return None;
    }
    Some(std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned())
}

pub unsafe fn autorelease_pool() -> Id {
    let cls = objc_getClass(c"NSAutoreleasePool".as_ptr());
    let obj: Id = call(cls, sel!("alloc"));
    call(obj, sel!("init"))
}

pub unsafe fn drain_pool(pool: Id) {
    call::<()>(pool, sel!("drain"));
}

/// Localized app name for a pid via NSRunningApplication.
pub unsafe fn app_name_for_pid(pid: i32) -> Option<String> {
    let cls = objc_getClass(c"NSRunningApplication".as_ptr());
    let app: Id = call1(cls, sel!("runningApplicationWithProcessIdentifier:"), pid);
    if app.is_null() {
        return None;
    }
    let name: Id = call(app, sel!("localizedName"));
    id_to_string(name)
}

/// The name an app bundle gives itself (CFBundleDisplayName / CFBundleName),
/// which can differ from its file name ("WhatsApp 2.app" → "WhatsApp").
pub unsafe fn bundle_display_name(app_path: &str) -> Option<String> {
    let cls = objc_getClass(c"NSBundle".as_ptr());
    let bundle: Id = call1(cls, sel!("bundleWithPath:"), ns_string(app_path));
    if bundle.is_null() {
        return None;
    }
    for key in ["CFBundleDisplayName", "CFBundleName"] {
        let value: Id = call1(bundle, sel!("objectForInfoDictionaryKey:"), ns_string(key));
        let is_string: u8 = if value.is_null() {
            0
        } else {
            call1(value, sel!("isKindOfClass:"), objc_getClass(c"NSString".as_ptr()))
        };
        if is_string != 0 {
            if let Some(name) = id_to_string(value).filter(|n| !n.trim().is_empty()) {
                return Some(name);
            }
        }
    }
    None
}

/// Full executable path of a process (libproc).
pub fn exe_path_for_pid(pid: i32) -> Option<String> {
    extern "C" {
        fn proc_pidpath(pid: i32, buf: *mut c_void, size: u32) -> i32;
    }
    let mut buf = [0u8; 4096];
    let n = unsafe { proc_pidpath(pid, buf.as_mut_ptr() as *mut c_void, buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    Some(String::from_utf8_lossy(&buf[..n as usize]).into_owned())
}

/// The app that "owns" a helper / XPC process (e.g. Safari for the WebKit
/// GPU process). Same lookup Activity Monitor and TCC use.
pub fn responsible_pid(pid: i32) -> Option<i32> {
    extern "C" {
        fn responsibility_get_pid_responsible_for_pid(pid: i32) -> i32;
    }
    let r = unsafe { responsibility_get_pid_responsible_for_pid(pid) };
    (r > 0).then_some(r)
}

// ---------------------------------------------------------------- CoreAudio

pub type AudioObjectID = u32;
pub type OSStatus = i32;
pub const NO_ERR: OSStatus = 0;

pub const K_AUDIO_OBJECT_SYSTEM_OBJECT: AudioObjectID = 1;
pub const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: u32 = fourcc(b"glob");
pub const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;

#[repr(C)]
pub struct AudioObjectPropertyAddress {
    pub selector: u32,
    pub scope: u32,
    pub element: u32,
}

extern "C" {
    pub fn AudioObjectGetPropertyDataSize(
        object: AudioObjectID,
        address: *const AudioObjectPropertyAddress,
        qualifier_size: u32,
        qualifier_data: *const c_void,
        size: *mut u32,
    ) -> OSStatus;

    pub fn AudioObjectGetPropertyData(
        object: AudioObjectID,
        address: *const AudioObjectPropertyAddress,
        qualifier_size: u32,
        qualifier_data: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> OSStatus;

    pub fn AudioHardwareCreateProcessTap(description: Id, out_id: *mut AudioObjectID) -> OSStatus;
    pub fn AudioHardwareDestroyProcessTap(tap: AudioObjectID) -> OSStatus;
    pub fn AudioHardwareCreateAggregateDevice(
        description: Id, /* CFDictionaryRef */
        out_id: *mut AudioObjectID,
    ) -> OSStatus;
    pub fn AudioHardwareDestroyAggregateDevice(device: AudioObjectID) -> OSStatus;
}

pub fn get_property<T: Default>(object: AudioObjectID, selector: u32) -> Result<T, OSStatus> {
    let mut addr = AudioObjectPropertyAddress {
        selector,
        scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut value = T::default();
    let mut size = std::mem::size_of::<T>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            &mut addr,
            0,
            std::ptr::null(),
            &mut size,
            &mut value as *mut T as *mut c_void,
        )
    };
    if status == NO_ERR {
        Ok(value)
    } else {
        Err(status)
    }
}

/// CATapDescription (CoreAudio framework ObjC class) covering every process
/// object of one app.
/// muteBehavior = CATapMuted(1) → the app's own output is silenced and its
/// audio flows only into the tap (this is what gives us volume control).
/// `exclusive` is left at NO: set to YES it would invert the list and tap
/// (and mute) every *other* process on the system.
pub unsafe fn make_tap_description(process_object_ids: &[AudioObjectID], name: &str) -> Id {
    let cls = objc_getClass(c"CATapDescription".as_ptr());
    let arr_cls = objc_getClass(c"NSMutableArray".as_ptr());
    let processes: Id = call(arr_cls, sel!("array"));
    for &id in process_object_ids {
        call1::<(), _>(processes, sel!("addObject:"), ns_number_u32(id));
    }
    let desc: Id = call(cls, sel!("alloc"));
    let desc: Id = call1(desc, sel!("initStereoMixdownOfProcesses:"), processes);
    if desc.is_null() {
        return desc;
    }
    call1::<(), _>(desc, sel!("setName:"), ns_string(name));
    call1::<(), _>(desc, sel!("setMuteBehavior:"), 1isize); // CATapMuted
    call1::<(), _>(desc, sel!("setPrivate:"), 1u8);
    desc
}

pub unsafe fn tap_uid(tap: AudioObjectID) -> Result<String, OSStatus> {
    // kAudioTapPropertyUID = 'tuid'; returns CFStringRef
    let cf_str: Id = get_property(tap, fourcc(b"tuid"))?;
    let mut buf = [0u8; 256];
    extern "C" {
        fn CFStringGetCString(s: Id, buf: *mut c_char, size: isize, encoding: u32) -> bool;
    }
    const UTF8: u32 = 0x08000100;
    if CFStringGetCString(cf_str, buf.as_mut_ptr() as *mut c_char, buf.len() as isize, UTF8) {
        Ok(std::ffi::CStr::from_ptr(buf.as_ptr() as *const c_char)
            .to_string_lossy()
            .into_owned())
    } else {
        Err(-1)
    }
}

// ------------------------------------------------------- device IO proc API

pub type AudioDeviceIOProcID = *mut c_void;

pub type AudioDeviceIOProc = extern "C" fn(
    device: AudioObjectID,
    now: *const AudioTimeStamp,
    input_data: *const AudioBufferList,
    input_time: *const AudioTimeStamp,
    output_data: *mut AudioBufferList,
    output_time: *const AudioTimeStamp,
    client_data: *mut c_void,
) -> OSStatus;

extern "C" {
    pub fn AudioDeviceCreateIOProcID(
        device: AudioObjectID,
        proc: AudioDeviceIOProc,
        client_data: *mut c_void,
        out_io_proc_id: *mut AudioDeviceIOProcID,
    ) -> OSStatus;
    pub fn AudioDeviceDestroyIOProcID(
        device: AudioObjectID,
        io_proc_id: AudioDeviceIOProcID,
    ) -> OSStatus;
    pub fn AudioDeviceStart(device: AudioObjectID, proc_id: AudioDeviceIOProcID) -> OSStatus;
    pub fn AudioDeviceStop(device: AudioObjectID, proc_id: AudioDeviceIOProcID) -> OSStatus;
}

pub const K_AUDIO_FORMAT_LINEAR_PCM: u32 = fourcc(b"lpcm");
pub const K_AUDIO_FORMAT_FLAG_IS_FLOAT: u32 = 1 << 0;
pub const K_AUDIO_FORMAT_FLAG_IS_PACKED: u32 = 1 << 3;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct AudioStreamBasicDescription {
    pub sample_rate: f64,
    pub format_id: u32,
    pub format_flags: u32,
    pub bytes_per_packet: u32,
    pub frames_per_packet: u32,
    pub bytes_per_frame: u32,
    pub channels_per_frame: u32,
    pub bits_per_channel: u32,
    pub reserved: u32,
}

impl AudioStreamBasicDescription {
    /// Interleaved stereo Float32.
    pub fn stereo_f32(sample_rate: f64) -> Self {
        Self {
            sample_rate,
            format_id: K_AUDIO_FORMAT_LINEAR_PCM,
            format_flags: K_AUDIO_FORMAT_FLAG_IS_FLOAT | K_AUDIO_FORMAT_FLAG_IS_PACKED,
            bytes_per_packet: 8,
            frames_per_packet: 1,
            bytes_per_frame: 8,
            channels_per_frame: 2,
            bits_per_channel: 32,
            reserved: 0,
        }
    }
}

#[repr(C)]
pub struct AudioTimeStamp {
    pub sample_time: f64,
    pub host_time: u64,
    pub rate_scalar: f64,
    pub word_clock_time: u64,
    pub smpte_time: [u8; 24],
    pub flags: u32,
    pub reserved: u32,
}

impl Default for AudioTimeStamp {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AudioBuffer {
    pub number_channels: u32,
    pub data_byte_size: u32,
    pub data: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AudioBufferList {
    pub number_buffers: u32,
    pub buffers: [AudioBuffer; 1],
}

// ---------------------------------------------------------------- AudioQueue
// Used only for *playback* (no HAL on the output side).

pub type AudioQueueRef = *mut c_void;
pub type AudioQueueBufferRef = *mut AudioQueueBuffer;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AudioQueueBuffer {
    pub audio_data_bytes_capacity: u32,
    pub audio_data: *mut c_void,
    pub audio_data_byte_size: u32,
    pub user_data: *mut c_void,
}

pub type AudioQueueOutputCallback = extern "C" fn(
    user_data: *mut c_void,
    aq: AudioQueueRef,
    buffer: AudioQueueBufferRef,
);

extern "C" {
    pub fn AudioQueueNewOutput(
        format: *const AudioStreamBasicDescription,
        callback: AudioQueueOutputCallback,
        user_data: *mut c_void,
        callback_run_loop: *const c_void, /* NULL → queue's internal thread */
        callback_run_loop_mode: *const c_void,
        flags: u32,
        out_aq: *mut AudioQueueRef,
    ) -> OSStatus;
    pub fn AudioQueueAllocateBuffer(
        aq: AudioQueueRef,
        byte_size: u32,
        out_buffer: *mut AudioQueueBufferRef,
    ) -> OSStatus;
    pub fn AudioQueueEnqueueBuffer(
        aq: AudioQueueRef,
        buffer: AudioQueueBufferRef,
        num_packet_descs: u32,
        packet_descs: *const c_void,
    ) -> OSStatus;
    pub fn AudioQueueStart(aq: AudioQueueRef, start_time: *const c_void) -> OSStatus;
    pub fn AudioQueueStop(aq: AudioQueueRef, immediate: bool) -> OSStatus;
    pub fn AudioQueueDispose(aq: AudioQueueRef, immediate: bool) -> OSStatus;
}
