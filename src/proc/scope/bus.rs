//! The small part of libsystemd's sd-bus API used by user scopes. Resolve the
//! entire ABI before connecting: no link-time requirement, even on Linux.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::ptr::{null, null_mut};
use std::sync::OnceLock;

type Handle = *mut c_void;
type Str = *const c_char;

// sd_bus_error, including the private ownership flag. Only sd_bus_error_free
// may release the strings (some errors borrow static storage).
#[repr(C)]
#[derive(Default)]
struct Error {
    name: Str,
    message: Str,
    need_free: c_int,
}

macro_rules! api {
    ($($name:ident: $ty:ty),+ $(,)?) => {
        struct Api { $($name: $ty),+ }

        impl Api {
            fn load() -> Option<Self> {
                // SAFETY: signatures below match systemd/sd-bus.h. Keep the one
                // dlopen reference for the process lifetime, like a linked DSO.
                unsafe {
                    let lib = libc::dlopen(c"libsystemd.so.0".as_ptr(), libc::RTLD_LOCAL | libc::RTLD_NOW);
                    if lib.is_null() { return None; }
                    Some(Self {
                        $($name: {
                            let ptr = libc::dlsym(lib, concat!(stringify!($name), "\0").as_ptr().cast());
                            if ptr.is_null() {
                                libc::dlclose(lib);
                                return None;
                            }
                            std::mem::transmute::<Handle, $ty>(ptr)
                        }),+
                    })
                }
            }
        }
    };
}

api! {
    sd_bus_new: unsafe extern "C" fn(*mut Handle) -> c_int,
    sd_bus_unref: unsafe extern "C" fn(Handle) -> Handle,
    sd_bus_set_address: unsafe extern "C" fn(Handle, Str) -> c_int,
    sd_bus_set_method_call_timeout: unsafe extern "C" fn(Handle, u64) -> c_int,
    sd_bus_start: unsafe extern "C" fn(Handle) -> c_int,
    sd_bus_error_free: unsafe extern "C" fn(*mut Error),
    sd_bus_call_method: unsafe extern "C" fn(Handle, Str, Str, Str, Str, *mut Error, *mut Handle, Str, ...) -> c_int,
    sd_bus_get_property: unsafe extern "C" fn(Handle, Str, Str, Str, Str, *mut Error, *mut Handle, Str) -> c_int,
    sd_bus_get_property_string: unsafe extern "C" fn(Handle, Str, Str, Str, Str, *mut Error, *mut Str) -> c_int,
    sd_bus_message_read_array: unsafe extern "C" fn(Handle, c_char, *mut *const c_void, *mut usize) -> c_int,
    sd_bus_message_unref: unsafe extern "C" fn(Handle) -> Handle,
}

const MANAGER: Str = c"/org/freedesktop/systemd1".as_ptr();
const UNIT: Str = c"org.freedesktop.systemd1.Unit".as_ptr();
const GONE: &CStr = c"org.freedesktop.systemd1.NoUnitForInvocationID";

pub(super) struct Bus {
    api: &'static Api,
    raw: Handle,
}

impl Drop for Bus {
    fn drop(&mut self) {
        // SAFETY: owns exactly one reference from sd_bus_new.
        unsafe { (self.api.sd_bus_unref)(self.raw) };
    }
}

fn check(rc: c_int) -> io::Result<()> {
    if rc < 0 {
        Err(io::Error::from_raw_os_error(-rc))
    } else {
        Ok(())
    }
}

impl Bus {
    pub(super) fn connect() -> io::Result<Self> {
        static API: OnceLock<Option<Api>> = OnceLock::new();
        let api = API
            .get_or_init(Api::load)
            .as_ref()
            .ok_or_else(|| io::Error::other("sd-bus unavailable"))?;
        let mut raw = null_mut();
        // SAFETY: all pointers are valid through the calls. Connect directly to
        // the local user manager, not a bus selected by a service's environment.
        unsafe {
            let addr = CString::new(format!(
                "unix:path=/run/user/{}/systemd/private",
                libc::geteuid()
            ))
            .unwrap();
            check((api.sd_bus_new)(&mut raw))?;
            let bus = Self { api, raw };
            check((api.sd_bus_set_method_call_timeout)(raw, 2_000_000))?;
            check((api.sd_bus_set_address)(raw, addr.as_ptr()))?;
            check((api.sd_bus_start)(raw))?;
            Ok(bus)
        }
    }

    // Only the precise remote errors listed by each caller mean 'unavailable'
    // or 'gone'. Local errno alone cannot distinguish them from transport loss.
    fn request(
        &self,
        absent: &[&CStr],
        call: impl FnOnce(&mut Error) -> c_int,
    ) -> io::Result<bool> {
        let mut error = Error::default();
        let rc = call(&mut error);
        // SAFETY: sd-bus sets optional NUL-terminated strings until error_free.
        unsafe {
            let result = if rc >= 0 {
                Ok(true)
            } else if !error.name.is_null() && absent.contains(&CStr::from_ptr(error.name)) {
                Ok(false)
            } else if !error.message.is_null() {
                Err(io::Error::other(
                    CStr::from_ptr(error.message).to_string_lossy().into_owned(),
                ))
            } else {
                Err(io::Error::from_raw_os_error(-rc))
            };
            (self.api.sd_bus_error_free)(&mut error);
            result
        }
    }

    pub(super) fn start(&self, name: &CStr, pidfd: BorrowedFd<'_>) -> io::Result<bool> {
        self.request(
            &[
                c"org.freedesktop.DBus.Error.UnknownProperty",
                c"org.freedesktop.DBus.Error.PropertyReadOnly",
            ],
            |error| {
                // SAFETY: sd_bus_message_append varargs: two strings, three (sv)
                // entries (borrowed fd in ah, uint64 timeout in usec, collect mode),
                // then zero auxiliary units. sd-bus duplicates the fd on append.
                unsafe {
                    (self.api.sd_bus_call_method)(
                        self.raw,
                        null(),
                        MANAGER,
                        c"org.freedesktop.systemd1.Manager".as_ptr(),
                        c"StartTransientUnit".as_ptr(),
                        error,
                        null_mut(),
                        c"ssa(sv)a(sa(sv))".as_ptr(),
                        name.as_ptr(),
                        c"fail".as_ptr(),
                        3u32,
                        c"CollectMode".as_ptr(),
                        c"s".as_ptr(),
                        c"inactive-or-failed".as_ptr(),
                        c"PIDFDs".as_ptr(),
                        c"ah".as_ptr(),
                        1u32,
                        pidfd.as_raw_fd(),
                        c"TimeoutStopUSec".as_ptr(),
                        c"t".as_ptr(),
                        10_000_000u64,
                        0u32,
                    )
                }
            },
        )
    }

    pub(super) fn invocation(&self, path: &CStr) -> io::Result<[u8; 16]> {
        let mut reply = null_mut();
        let mut data = null();
        let mut len = 0;
        // SAFETY: on success the message owns the byte array until unref.
        unsafe {
            check((self.api.sd_bus_get_property)(
                self.raw,
                null(),
                path.as_ptr(),
                UNIT,
                c"InvocationID".as_ptr(),
                null_mut(),
                &mut reply,
                c"ay".as_ptr(),
            ))?;
            let rc =
                (self.api.sd_bus_message_read_array)(reply, b'y' as c_char, &mut data, &mut len);
            let id = (rc > 0 && len == 16 && !data.is_null()).then(|| *data.cast::<[u8; 16]>());
            (self.api.sd_bus_message_unref)(reply);
            id.filter(|id| *id != [0; 16])
                .ok_or_else(|| io::Error::other("invalid systemd invocation ID"))
        }
    }

    pub(super) fn name(&self, path: &CStr) -> io::Result<Option<CString>> {
        let mut name = null();
        // SAFETY: a successful call returns a malloc-owned string; copy before freeing.
        unsafe {
            if !self.request(&[GONE], |error| {
                (self.api.sd_bus_get_property_string)(
                    self.raw,
                    null(),
                    path.as_ptr(),
                    UNIT,
                    c"Id".as_ptr(),
                    error,
                    &mut name,
                )
            })? {
                return Ok(None);
            }
            let owned = CStr::from_ptr(name).to_owned();
            libc::free(name.cast_mut().cast());
            Ok(Some(owned))
        }
    }

    pub(super) fn stop(&self, path: &CStr) -> io::Result<()> {
        // SAFETY: Unit.Stop takes one string; the reply job path isn't needed.
        self.request(&[GONE], |error| unsafe {
            (self.api.sd_bus_call_method)(
                self.raw,
                null(),
                path.as_ptr(),
                UNIT,
                c"Stop".as_ptr(),
                error,
                null_mut(),
                c"s".as_ptr(),
                c"replace".as_ptr(),
            )
        })
        .map(drop)
    }
}
