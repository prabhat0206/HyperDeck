#![cfg(target_os = "macos")]
#![allow(non_camel_case_types, non_upper_case_globals, dead_code)]

use std::ffi::{c_char, c_void, CStr, CString};
use std::ptr;

pub const KCF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
pub const KCF_STRING_NORMALIZATION_FORM_C: isize = 2;
pub const KCF_NUMBER_SINT64_TYPE: isize = 4;
pub const KCF_NUMBER_FLOAT64_TYPE: isize = 6;

pub const HOST_CPU_LOAD_INFO: i32 = 3;
pub const HOST_CPU_LOAD_INFO_COUNT: u32 = 4;
pub const HOST_VM_INFO64: i32 = 4;
pub const HOST_VM_INFO64_COUNT: u32 = 104;

pub const PROC_PIDTBSDINFO: i32 = 3;
pub const PROC_PIDTBSDINFO_SIZE: i32 = 136;
pub const PROC_PIDTASKINFO: i32 = 4;
pub const PROC_PIDTASKINFO_SIZE: i32 = 96;
pub const PROC_PIDPATHINFO_MAXSIZE: u32 = 4096;

pub const CTL_KERN: libc::c_int = 1;
pub const KERN_PROCARGS2: libc::c_int = 49;

pub const CTL_NET: libc::c_int = 4;
pub const NET_RT_IFLIST2: libc::c_int = 6;
pub const RTM_IFINFO2: u8 = 0x12;

pub const CG_EVENT_LEFT_DOWN: u32 = 1;
pub const CG_EVENT_LEFT_UP: u32 = 2;
pub const CG_EVENT_RIGHT_DOWN: u32 = 3;
pub const CG_EVENT_RIGHT_UP: u32 = 4;
pub const CG_EVENT_MOUSE_MOVED: u32 = 5;
pub const CG_EVENT_LEFT_DRAGGED: u32 = 6;
pub const CG_MOUSE_BUTTON_LEFT: u32 = 0;
pub const CG_MOUSE_BUTTON_RIGHT: u32 = 1;
pub const CG_FIELD_MOUSE_CLICK_STATE: u32 = 1;
pub const CG_FIELD_MOUSE_DELTA_X: u32 = 4;
pub const CG_FIELD_MOUSE_DELTA_Y: u32 = 5;
pub const CG_HID_EVENT_TAP: u32 = 0;
pub const CG_SCROLL_EVENT_UNIT_PIXEL: u32 = 0;
pub const CG_EVENT_SOURCE_STATE_COMBINED_SESSION_STATE: i32 = 0;
pub const CG_ANY_INPUT_EVENT_TYPE: u32 = u32::MAX;

pub const CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
pub const CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
pub const CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
pub const CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct MachTimebaseInfo {
    pub numer: u32,
    pub denom: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct CGPoint {
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct CGSize {
    pub width: f64,
    pub height: f64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct CGRect {
    pub origin: CGPoint,
    pub size: CGSize,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct AudioObjectPropertyAddress {
    pub selector: u32,
    pub scope: u32,
    pub element: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct AudioStreamBasicDescription {
    pub m_sample_rate: f64,
    pub m_format_id: u32,
    pub m_format_flags: u32,
    pub m_bytes_per_packet: u32,
    pub m_frames_per_packet: u32,
    pub m_bytes_per_frame: u32,
    pub m_channels_per_frame: u32,
    pub m_bits_per_channel: u32,
    pub m_reserved: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct AudioBuffer {
    pub m_number_channels: u32,
    pub m_data_byte_size: u32,
    pub m_data: *mut c_void,
}

#[repr(C)]
pub struct AudioBufferList {
    pub m_number_buffers: u32,
    pub m_buffers: [AudioBuffer; 1],
}

pub type AudioDeviceIOProcID = *mut c_void;

pub type AudioDeviceIOProc = extern "C" fn(
    in_device: u32,
    in_now: *const c_void,
    in_input_data: *const AudioBufferList,
    in_input_time: *const c_void,
    out_output_data: *mut AudioBufferList,
    in_output_time: *const c_void,
    in_client_data: *mut c_void,
) -> i32;

pub type AudioObjectPropertyListenerProc = extern "C" fn(
    object_id: u32,
    num_addresses: u32,
    addresses: *const AudioObjectPropertyAddress,
    client_data: *mut c_void,
) -> i32;

unsafe extern "C" {
    // Mach / System
    pub fn mach_host_self() -> u32;
    pub fn mach_task_self() -> u32;
    pub fn host_page_size(host: u32, out_page_size: *mut libc::vm_size_t) -> i32;
    pub fn host_statistics(
        host: u32,
        flavor: i32,
        host_info_out: *mut i32,
        host_info_out_cnt: *mut u32,
    ) -> i32;
    pub fn host_statistics64(
        host: u32,
        flavor: i32,
        host_info_out: *mut u8,
        host_info_out_cnt: *mut u32,
    ) -> i32;
    pub fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;

    // libproc
    pub fn proc_listallpids(buffer: *mut c_void, buffersize: i32) -> i32;
    pub fn proc_pidinfo(
        pid: i32,
        flavor: i32,
        arg: u64,
        buffer: *mut c_void,
        buffersize: i32,
    ) -> i32;
    pub fn proc_pidpath(pid: i32, buffer: *mut c_void, buffersize: u32) -> i32;

    // IOKit
    pub fn IOServiceMatching(name: *const c_char) -> *mut c_void;
    pub fn IOServiceGetMatchingService(main_port: u32, matching: *mut c_void) -> u32;
    pub fn IOServiceGetMatchingServices(
        main_port: u32,
        matching: *mut c_void,
        existing: *mut u32,
    ) -> i32;
    pub fn IOIteratorNext(iterator: u32) -> u32;
    pub fn IOServiceOpen(
        service: u32,
        owning_task: u32,
        connect_type: u32,
        connect: *mut u32,
    ) -> i32;
    pub fn IOServiceClose(connect: u32) -> i32;
    pub fn IOObjectRelease(object: u32) -> i32;
    pub fn IOConnectCallStructMethod(
        connection: u32,
        selector: u32,
        input_struct: *const u8,
        input_struct_cnt: usize,
        output_struct: *mut u8,
        output_struct_cnt: *mut usize,
    ) -> i32;
    pub fn IORegistryEntryCreateCFProperties(
        entry: u32,
        properties: *mut *const c_void,
        allocator: *const c_void,
        options: u32,
    ) -> i32;

    // CoreFoundation
    pub fn CFRelease(cf: *const c_void);
    pub fn CFGetTypeID(cf: *const c_void) -> isize;
    pub fn CFBooleanGetTypeID() -> isize;
    pub fn CFBooleanGetValue(boolean: *const c_void) -> u8;
    pub fn CFStringGetTypeID() -> isize;
    pub fn CFStringCreateWithCString(
        alloc: *const c_void,
        c_str: *const c_char,
        encoding: u32,
    ) -> *const c_void;
    pub fn CFStringCreateWithBytes(
        alloc: *const c_void,
        bytes: *const u8,
        num_bytes: isize,
        encoding: u32,
        is_external_representation: u8,
    ) -> *const c_void;
    pub fn CFStringCreateMutableCopy(
        alloc: *const c_void,
        max_length: isize,
        the_string: *const c_void,
    ) -> *mut c_void;
    pub fn CFStringNormalize(the_string: *mut c_void, normalization_form: isize);
    pub fn CFStringGetLength(the_string: *const c_void) -> isize;
    pub fn CFStringGetCharacters(
        the_string: *const c_void,
        loc: isize,
        len: isize,
        buffer: *mut u16,
    );
    pub fn CFStringGetCString(
        the_string: *const c_void,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> u8;
    pub fn CFDictionaryGetTypeID() -> isize;
    pub fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
    pub fn CFNumberGetTypeID() -> isize;
    pub fn CFNumberGetValue(
        number: *const c_void,
        the_type: isize,
        value_ptr: *mut c_void,
    ) -> u8;
    pub fn CFDataCreate(alloc: *const c_void, bytes: *const u8, length: isize) -> *const c_void;
    pub fn CFPropertyListCreateWithData(
        alloc: *const c_void,
        data: *const c_void,
        options: usize,
        format: *mut usize,
        error: *mut *const c_void,
    ) -> *const c_void;

    // CoreAudio
    pub fn AudioObjectHasProperty(
        object_id: u32,
        address: *const AudioObjectPropertyAddress,
    ) -> u8;
    pub fn AudioObjectIsPropertySettable(
        object_id: u32,
        address: *const AudioObjectPropertyAddress,
        out_is_settable: *mut u8,
    ) -> i32;
    pub fn AudioObjectGetPropertyDataSize(
        object_id: u32,
        address: *const AudioObjectPropertyAddress,
        qualifier_data_size: u32,
        qualifier_data: *const c_void,
        out_data_size: *mut u32,
    ) -> i32;
    pub fn AudioObjectGetPropertyData(
        object_id: u32,
        address: *const AudioObjectPropertyAddress,
        qualifier_data_size: u32,
        qualifier_data: *const c_void,
        io_data_size: *mut u32,
        out_data: *mut c_void,
    ) -> i32;
    pub fn AudioObjectSetPropertyData(
        object_id: u32,
        address: *const AudioObjectPropertyAddress,
        qualifier_data_size: u32,
        qualifier_data: *const c_void,
        in_data_size: u32,
        in_data: *const c_void,
    ) -> i32;
    pub fn AudioObjectAddPropertyListener(
        object_id: u32,
        address: *const AudioObjectPropertyAddress,
        listener: AudioObjectPropertyListenerProc,
        client_data: *mut c_void,
    ) -> i32;
    pub fn AudioObjectRemovePropertyListener(
        object_id: u32,
        address: *const AudioObjectPropertyAddress,
        listener: AudioObjectPropertyListenerProc,
        client_data: *mut c_void,
    ) -> i32;
    pub fn AudioDeviceCreateIOProcID(
        in_device: u32,
        in_proc: AudioDeviceIOProc,
        in_client_data: *mut c_void,
        out_io_proc_id: *mut AudioDeviceIOProcID,
    ) -> i32;
    pub fn AudioDeviceDestroyIOProcID(in_device: u32, in_proc_id: AudioDeviceIOProcID) -> i32;
    pub fn AudioDeviceStart(in_device: u32, in_proc_id: AudioDeviceIOProcID) -> i32;
    pub fn AudioDeviceStop(in_device: u32, in_proc_id: AudioDeviceIOProcID) -> i32;

    // CoreMediaIO
    pub fn CMIOObjectGetPropertyDataSize(
        object_id: u32,
        address: *const AudioObjectPropertyAddress,
        qualifier_data_size: u32,
        qualifier_data: *const c_void,
        out_data_size: *mut u32,
    ) -> i32;
    pub fn CMIOObjectGetPropertyData(
        object_id: u32,
        address: *const AudioObjectPropertyAddress,
        qualifier_data_size: u32,
        qualifier_data: *const c_void,
        data_size: u32,
        out_data_used: *mut u32,
        out_data: *mut c_void,
    ) -> i32;

    // CoreGraphics & ApplicationServices
    pub fn CGSessionCopyCurrentDictionary() -> *const c_void;
    pub fn CGEventCreate(source: *const c_void) -> *mut c_void;
    pub fn CGEventGetLocation(event: *const c_void) -> CGPoint;
    pub fn CGEventCreateMouseEvent(
        source: *const c_void,
        mouse_type: u32,
        mouse_cursor_position: CGPoint,
        mouse_button: u32,
    ) -> *mut c_void;
    pub fn CGEventCreateScrollWheelEvent2(
        source: *const c_void,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> *mut c_void;
    pub fn CGEventCreateKeyboardEvent(
        source: *const c_void,
        virtual_key: u16,
        key_down: bool,
    ) -> *mut c_void;
    pub fn CGEventKeyboardSetUnicodeString(
        event: *mut c_void,
        string_length: usize,
        unicode_string: *const u16,
    );
    pub fn CGEventSetIntegerValueField(event: *mut c_void, field: u32, value: i64);
    pub fn CGEventSetFlags(event: *mut c_void, flags: u64);
    pub fn CGEventPost(tap: u32, event: *mut c_void);
    pub fn CGGetActiveDisplayList(
        max_displays: u32,
        active_displays: *mut u32,
        display_count: *mut u32,
    ) -> i32;
    pub fn CGDisplayBounds(display: u32) -> CGRect;
    pub fn CGEventSourceSecondsSinceLastEventType(state_id: i32, event_type: u32) -> f64;
    pub fn AXIsProcessTrusted() -> u8;
    pub fn CoreDockSendNotification(notification: *const c_void, unused: usize);
}

pub unsafe fn cfstring_new(s: &str) -> *const c_void {
    let Ok(cstr) = CString::new(s) else {
        return ptr::null();
    };
    unsafe { CFStringCreateWithCString(ptr::null(), cstr.as_ptr(), KCF_STRING_ENCODING_UTF8) }
}

pub unsafe fn cfstring_to_string(cf: *const c_void) -> Option<String> {
    if cf.is_null() {
        return None;
    }
    unsafe {
        if CFGetTypeID(cf) != CFStringGetTypeID() {
            return None;
        }
        let mut buf = [0i8; 1024];
        if CFStringGetCString(cf, buf.as_mut_ptr(), buf.len() as isize, KCF_STRING_ENCODING_UTF8)
            != 0
        {
            return Some(
                CStr::from_ptr(buf.as_ptr())
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        // Fallback for strings > 1023 bytes
        let len = CFStringGetLength(cf);
        if len <= 0 {
            return Some(String::new());
        }
        let mut u16_buf = vec![0u16; len as usize];
        CFStringGetCharacters(cf, 0, len, u16_buf.as_mut_ptr());
        Some(String::from_utf16_lossy(&u16_buf))
    }
}

pub unsafe fn cfdict_get_bool(dict: *const c_void, key: &str) -> Option<bool> {
    if dict.is_null() {
        return None;
    }
    unsafe {
        let k = cfstring_new(key);
        if k.is_null() {
            return None;
        }
        let val = CFDictionaryGetValue(dict, k);
        CFRelease(k);
        if val.is_null() || CFGetTypeID(val) != CFBooleanGetTypeID() {
            None
        } else {
            Some(CFBooleanGetValue(val) != 0)
        }
    }
}

pub unsafe fn cfdict_get_i64(dict: *const c_void, key: &str) -> Option<i64> {
    if dict.is_null() {
        return None;
    }
    unsafe {
        if CFGetTypeID(dict) != CFDictionaryGetTypeID() {
            return None;
        }
        let k = cfstring_new(key);
        if k.is_null() {
            return None;
        }
        let val = CFDictionaryGetValue(dict, k);
        CFRelease(k);
        if val.is_null() || CFGetTypeID(val) != CFNumberGetTypeID() {
            return None;
        }
        let mut out: i64 = 0;
        if CFNumberGetValue(
            val,
            KCF_NUMBER_SINT64_TYPE,
            (&mut out as *mut i64).cast::<c_void>(),
        ) != 0
        {
            Some(out)
        } else {
            None
        }
    }
}

pub unsafe fn cfdict_get_f64(dict: *const c_void, key: &str) -> Option<f64> {
    if dict.is_null() {
        return None;
    }
    unsafe {
        if CFGetTypeID(dict) != CFDictionaryGetTypeID() {
            return None;
        }
        let k = cfstring_new(key);
        if k.is_null() {
            return None;
        }
        let val = CFDictionaryGetValue(dict, k);
        CFRelease(k);
        if val.is_null() || CFGetTypeID(val) != CFNumberGetTypeID() {
            return None;
        }
        let mut out: f64 = 0.0;
        if CFNumberGetValue(
            val,
            KCF_NUMBER_FLOAT64_TYPE,
            (&mut out as *mut f64).cast::<c_void>(),
        ) != 0
            && out.is_finite()
        {
            Some(out)
        } else {
            None
        }
    }
}

pub unsafe fn cfdict_get_string(dict: *const c_void, key: &str) -> Option<String> {
    if dict.is_null() {
        return None;
    }
    unsafe {
        if CFGetTypeID(dict) != CFDictionaryGetTypeID() {
            return None;
        }
        let k = cfstring_new(key);
        if k.is_null() {
            return None;
        }
        let val = CFDictionaryGetValue(dict, k);
        CFRelease(k);
        cfstring_to_string(val)
    }
}

pub unsafe fn cfdict_get_dict(dict: *const c_void, key: &str) -> *const c_void {
    if dict.is_null() {
        return ptr::null();
    }
    unsafe {
        if CFGetTypeID(dict) != CFDictionaryGetTypeID() {
            return ptr::null();
        }
        let k = cfstring_new(key);
        if k.is_null() {
            return ptr::null();
        }
        let val = CFDictionaryGetValue(dict, k);
        CFRelease(k);
        if val.is_null() || CFGetTypeID(val) != CFDictionaryGetTypeID() {
            ptr::null()
        } else {
            val
        }
    }
}

pub fn nfc_utf16(text: &str) -> Vec<u16> {
    unsafe {
        let cf = CFStringCreateWithBytes(
            ptr::null(),
            text.as_ptr(),
            text.len() as isize,
            KCF_STRING_ENCODING_UTF8,
            0,
        );
        if cf.is_null() {
            return text.encode_utf16().collect();
        }
        let mutable = CFStringCreateMutableCopy(ptr::null(), 0, cf);
        CFRelease(cf);
        if mutable.is_null() {
            return text.encode_utf16().collect();
        }
        CFStringNormalize(mutable, KCF_STRING_NORMALIZATION_FORM_C);
        let len = CFStringGetLength(mutable);
        let mut out = if len > 0 {
            vec![0u16; len as usize]
        } else {
            Vec::new()
        };
        if len > 0 {
            CFStringGetCharacters(mutable, 0, len, out.as_mut_ptr());
        }
        CFRelease(mutable);
        out
    }
}

pub fn read_plist_cfbundle_icon_file(plist_bytes: &[u8]) -> Option<String> {
    unsafe {
        let data = CFDataCreate(
            ptr::null(),
            plist_bytes.as_ptr(),
            plist_bytes.len() as isize,
        );
        if data.is_null() {
            return None;
        }
        let plist = CFPropertyListCreateWithData(
            ptr::null(),
            data,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
        );
        CFRelease(data);
        if plist.is_null() {
            return None;
        }
        let icon = cfdict_get_string(plist, "CFBundleIconFile")
            .or_else(|| cfdict_get_string(plist, "CFBundleIconName"));
        CFRelease(plist);
        icon
    }
}

pub fn sysctl_string(name: &str) -> Option<String> {
    let c_name = CString::new(name).ok()?;
    let mut size: usize = 0;
    unsafe {
        if libc::sysctlbyname(c_name.as_ptr(), ptr::null_mut(), &mut size, ptr::null_mut(), 0) != 0
            || size == 0
        {
            return None;
        }
        let mut buf = vec![0u8; size];
        if libc::sysctlbyname(
            c_name.as_ptr(),
            buf.as_mut_ptr().cast::<c_void>(),
            &mut size,
            ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8(buf[..end].to_vec())
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
}

pub fn sysctl_u64(name: &str) -> Option<u64> {
    let c_name = CString::new(name).ok()?;
    let mut val: u64 = 0;
    let mut size = std::mem::size_of::<u64>();
    unsafe {
        if libc::sysctlbyname(
            c_name.as_ptr(),
            (&mut val as *mut u64).cast::<c_void>(),
            &mut size,
            ptr::null_mut(),
            0,
        ) == 0
        {
            Some(val)
        } else {
            None
        }
    }
}

pub fn mach_page_size() -> u64 {
    unsafe {
        let mut ps: libc::vm_size_t = 0;
        if host_page_size(mach_host_self(), &mut ps) == 0 && ps > 0 {
            ps as u64
        } else {
            16384
        }
    }
}

pub fn decode_gb18030(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return Some(String::new());
    }
    const KCF_STRING_ENCODING_GB_18030_2000: u32 = 0x0632;
    unsafe {
        let cf = CFStringCreateWithBytes(
            ptr::null(),
            bytes.as_ptr(),
            bytes.len() as isize,
            KCF_STRING_ENCODING_GB_18030_2000,
            0,
        );
        if cf.is_null() {
            return None;
        }
        let s = cfstring_to_string(cf);
        CFRelease(cf);
        s
    }
}
