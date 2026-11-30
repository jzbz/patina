//! mpv's render API, for OpenGL and for software rendering.
//!
//! An OpenGL render context belongs to the thread whose OpenGL context was
//! current when it was created; every method must be called on that thread
//! with that context current. A software context has no such tie but is
//! still used from one thread at a time (it is not `Sync`).

use super::{Mpv, Result, check, ffi};
use std::ffi::{c_int, c_void};
use std::ptr::{self, NonNull};
use std::sync::Arc;

/// Platform display connection that lets mpv share it for hardware decoding.
#[derive(Debug, Clone, Copy)]
pub enum NativeDisplay {
    None,
    X11(*mut c_void),
    Wayland(*mut c_void),
}

type UpdateCallback = Box<dyn Fn() + Send + Sync>;

pub struct RenderContext {
    raw: NonNull<ffi::mpv_render_context>,
    update: Option<NonNull<UpdateCallback>>,
    mpv: Arc<Mpv>,
}

impl RenderContext {
    /// Creates an OpenGL render context for `mpv`.
    ///
    /// # Safety
    /// An OpenGL context must be current on this thread, and must remain the
    /// current context whenever this render context is used or dropped.
    /// `get_proc_address` must resolve functions of that context for as long
    /// as the render context exists.
    pub unsafe fn new_opengl(
        mpv: Arc<Mpv>,
        get_proc_address: ffi::GetProcAddress,
        display: NativeDisplay,
    ) -> Result<Self> {
        let api = mpv.api();
        let mut init = ffi::mpv_opengl_init_params {
            get_proc_address: Some(get_proc_address),
            get_proc_address_ctx: ptr::null_mut(),
        };
        let mut advanced_control: c_int = 0;
        let mut params = vec![
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_API_TYPE,
                data: ffi::MPV_RENDER_API_TYPE_OPENGL.as_ptr() as *mut c_void,
            },
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_OPENGL_INIT_PARAMS,
                data: (&raw mut init).cast(),
            },
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_ADVANCED_CONTROL,
                data: (&raw mut advanced_control).cast(),
            },
        ];
        match display {
            NativeDisplay::X11(display) => params.push(ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_X11_DISPLAY,
                data: display,
            }),
            NativeDisplay::Wayland(display) => params.push(ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_WL_DISPLAY,
                data: display,
            }),
            NativeDisplay::None => {}
        }
        params.push(ffi::mpv_render_param {
            type_: ffi::MPV_RENDER_PARAM_INVALID,
            data: ptr::null_mut(),
        });

        let mut raw = ptr::null_mut();
        // SAFETY: the parameter list is terminated and every pointee outlives
        // the call; the caller guarantees a current GL context.
        let code =
            unsafe { (api.mpv_render_context_create)(&mut raw, mpv.raw(), params.as_mut_ptr()) };
        check(code, || "creating the mpv OpenGL renderer".to_owned())?;
        let raw = NonNull::new(raw)
            .ok_or_else(|| super::Error::new(-1, "mpv returned no render context"))?;
        Ok(Self {
            raw,
            update: None,
            mpv,
        })
    }

    /// Creates a software render context, which renders into memory.
    pub fn new_software(mpv: Arc<Mpv>) -> Result<Self> {
        let api = mpv.api();
        let mut params = [
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_API_TYPE,
                data: ffi::MPV_RENDER_API_TYPE_SW.as_ptr() as *mut c_void,
            },
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_INVALID,
                data: ptr::null_mut(),
            },
        ];
        let mut raw = ptr::null_mut();
        // SAFETY: terminated parameter list whose pointees outlive the call.
        let code =
            unsafe { (api.mpv_render_context_create)(&mut raw, mpv.raw(), params.as_mut_ptr()) };
        check(code, || "creating the mpv software renderer".to_owned())?;
        let raw = NonNull::new(raw)
            .ok_or_else(|| super::Error::new(-1, "mpv returned no render context"))?;
        Ok(Self {
            raw,
            update: None,
            mpv,
        })
    }

    /// Renders the current frame of a software context into `pixels`, as
    /// `width`×`height` RGB with an unused fourth byte per pixel.
    pub fn render_software(&self, width: u32, height: u32, pixels: &mut [u8]) -> Result<()> {
        if width == 0 || height == 0 {
            return Err(super::Error::new(
                -4,
                "software render dimensions must be non-zero",
            ));
        }
        let w = c_int::try_from(width)
            .map_err(|_| super::Error::new(-4, "software render width out of range"))?;
        let h = c_int::try_from(height)
            .map_err(|_| super::Error::new(-4, "software render height out of range"))?;
        let stride = usize::try_from(width)
            .ok()
            .and_then(|w| w.checked_mul(4))
            .ok_or_else(|| super::Error::new(-4, "software render stride overflow"))?;
        let required = usize::try_from(height)
            .ok()
            .and_then(|h| stride.checked_mul(h))
            .ok_or_else(|| super::Error::new(-4, "software render buffer size overflow"))?;
        if pixels.len() < required {
            return Err(super::Error::new(-4, "pixel buffer too small"));
        }
        if !pixels.as_ptr().addr().is_multiple_of(4) {
            return Err(super::Error::new(-4, "pixel buffer must be 4-byte aligned"));
        }
        let mut size: [c_int; 2] = [w, h];
        let mut stride_param: usize = stride;
        let mut params = [
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_SW_SIZE,
                data: size.as_mut_ptr().cast(),
            },
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_SW_FORMAT,
                data: c"rgb0".as_ptr() as *mut c_void,
            },
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_SW_STRIDE,
                data: (&raw mut stride_param).cast(),
            },
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_SW_POINTER,
                data: pixels.as_mut_ptr().cast(),
            },
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_INVALID,
                data: ptr::null_mut(),
            },
        ];
        // SAFETY: valid context; dimensions are positive `c_int`s, `pixels` is
        // 4-byte aligned and holds at least `stride * height` bytes, and all
        // pointees outlive the call.
        let code = unsafe {
            (self.mpv.api().mpv_render_context_render)(self.raw.as_ptr(), params.as_mut_ptr())
        };
        check(code, || "rendering a software frame".to_owned())
    }

    /// Calls `callback` whenever mpv has a new frame or wants a redraw.
    ///
    /// The callback runs on an mpv thread and must not call into mpv.
    pub fn set_update_callback(&mut self, callback: impl Fn() + Send + Sync + 'static) {
        // Convert to a raw pointer before handing it to mpv so we never move a
        // live `Box` while an mpv thread may be reading through `trampoline`.
        let callback = NonNull::from(Box::leak(Box::new(Box::new(callback) as UpdateCallback)));
        let data = callback.as_ptr().cast();
        // SAFETY: `data` stays valid until the callback is replaced or removed
        // in Drop, which happens before the allocation is reclaimed.
        unsafe {
            (self.mpv.api().mpv_render_context_set_update_callback)(
                self.raw.as_ptr(),
                Some(trampoline),
                data,
            );
        }
        if let Some(previous) = self.update.replace(callback) {
            // SAFETY: libmpv has already replaced the callback under its lock,
            // so `previous` will not be read again and was created by Box::leak.
            unsafe {
                drop(Box::from_raw(previous.as_ptr()));
            }
        }
    }

    /// Returns true when a new video frame is ready to be rendered.
    pub fn frame_ready(&self) -> bool {
        // SAFETY: valid context, called on its GL thread.
        let flags = unsafe { (self.mpv.api().mpv_render_context_update)(self.raw.as_ptr()) };
        flags & ffi::MPV_RENDER_UPDATE_FRAME != 0
    }

    /// Renders the current frame into framebuffer `fbo`, sized `width`×`height`.
    ///
    /// # Safety
    /// `fbo` must be a complete framebuffer of the current GL context.
    pub unsafe fn render(&self, fbo: u32, width: i32, height: i32, flip_y: bool) -> Result<()> {
        let mut target = ffi::mpv_opengl_fbo {
            fbo: fbo as c_int,
            w: width,
            h: height,
            internal_format: 0,
        };
        let mut flip: c_int = c_int::from(flip_y);
        // Never block the UI thread waiting for a frame's display time; frames
        // are already requested at the right moment by the update callback.
        let mut block: c_int = 0;
        let mut params = [
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_OPENGL_FBO,
                data: (&raw mut target).cast(),
            },
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_FLIP_Y,
                data: (&raw mut flip).cast(),
            },
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME,
                data: (&raw mut block).cast(),
            },
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_INVALID,
                data: ptr::null_mut(),
            },
        ];
        // SAFETY: valid context and terminated parameter list; the caller
        // guarantees the framebuffer.
        let code = unsafe {
            (self.mpv.api().mpv_render_context_render)(self.raw.as_ptr(), params.as_mut_ptr())
        };
        check(code, || "rendering video".to_owned())
    }

    /// Tells mpv a frame was presented, for its display-sync timing.
    pub fn report_swap(&self) {
        // SAFETY: valid context.
        unsafe { (self.mpv.api().mpv_render_context_report_swap)(self.raw.as_ptr()) }
    }
}

impl Drop for RenderContext {
    fn drop(&mut self) {
        let api = self.mpv.api();
        // SAFETY: the context is valid and (per `new_opengl`'s contract) its GL
        // context is current. The callback is cleared before its data is freed.
        unsafe {
            (api.mpv_render_context_set_update_callback)(self.raw.as_ptr(), None, ptr::null_mut());
            (api.mpv_render_context_free)(self.raw.as_ptr());
        }
        if let Some(update) = self.update.take() {
            // SAFETY: the callback was cleared and the render context freed, so
            // `update` is no longer aliased and was allocated by Box::leak.
            unsafe {
                drop(Box::from_raw(update.as_ptr()));
            }
        }
    }
}

unsafe extern "C" fn trampoline(data: *mut c_void) {
    if data.is_null() {
        return;
    }
    // SAFETY: `data` is the boxed callback registered in set_update_callback,
    // alive until the callback is unregistered. Panics must not unwind into C.
    let callback = unsafe { &*data.cast::<UpdateCallback>() };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn software_context() -> Option<RenderContext> {
        let builder = match Mpv::builder() {
            Ok(builder) => builder,
            Err(error) => {
                crate::mpv::testing::skip("PATINA_TEST_REQUIRE_MPV", &error);
                return None;
            }
        };
        for (name, value) in [
            ("vo", "libmpv"),
            ("ao", "null"),
            ("idle", "yes"),
            ("config", "no"),
            ("terminal", "no"),
        ] {
            builder.set_option(name, value).unwrap();
        }
        let mpv = Arc::new(builder.initialize().unwrap());
        Some(RenderContext::new_software(mpv).unwrap())
    }

    #[test]
    fn render_software_rejects_invalid_dimensions_and_unaligned_buffers() {
        let Some(mut ctx) = software_context() else {
            return;
        };
        // Guaranteed 4-byte aligned backing storage so slicing at +1 is unaligned.
        let mut backing = vec![0u32; 32];
        // SAFETY: `backing` is initialized and valid for `backing.len() * 4` bytes.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(backing.as_mut_ptr().cast::<u8>(), backing.len() * 4)
        };
        assert_eq!(bytes.as_ptr().addr() % 4, 0);

        let zero_err = ctx
            .render_software(0, 4, bytes)
            .expect_err("zero width must be rejected");
        assert_eq!(zero_err.code, -4);

        let zero_h_err = ctx
            .render_software(4, 0, bytes)
            .expect_err("zero height must be rejected");
        assert_eq!(zero_h_err.code, -4);

        let unaligned_err = ctx
            .render_software(4, 4, &mut bytes[1..])
            .expect_err("unaligned pixel buffer must be rejected");
        assert_eq!(unaligned_err.code, -4);

        let huge_err = ctx
            .render_software(u32::MAX, 2, bytes)
            .expect_err("dimensions exceeding c_int must be rejected");
        assert_eq!(huge_err.code, -4);

        let small_err = ctx
            .render_software(4, 4, &mut bytes[..60])
            .expect_err("short pixel buffer must be rejected");
        assert_eq!(small_err.code, -4);

        ctx.render_software(4, 4, &mut bytes[..64])
            .expect("valid aligned buffer should render");

        let first = Arc::new(());
        let first_weak = Arc::downgrade(&first);
        ctx.set_update_callback(move || {
            let _keep = &first;
        });
        let second = Arc::new(());
        let second_weak = Arc::downgrade(&second);
        ctx.set_update_callback(move || {
            let _keep = &second;
        });
        assert!(
            first_weak.upgrade().is_none(),
            "replaced update callback must be dropped"
        );
        drop(ctx);
        assert!(
            second_weak.upgrade().is_none(),
            "update callback must be dropped with RenderContext"
        );
    }
}
