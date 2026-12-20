//! The exporter's frames in a layout the compositor shows. reims-vgpu exports linear dma-bufs,
//! and on NVIDIA a linear buffer is one EGL can only sample (`external_only`): Hyprland leaves
//! LINEAR out of what it advertises there, takes such a buffer when given one, and shows black.
//! So each frame is copied on the GPU, one draw sampling the linear buffer as an external
//! texture, into a GBM buffer in a layout the compositor advertised: a few tenths of a
//! millisecond against the read-back, VNC and upload it replaces.
//!
//! EGL and GBM are opened at run time (`dlopen`), so the binary needs neither to start, and a
//! machine without them falls back to VNC frames.

use anyhow::{bail, Context, Result};
use std::ffi::{c_char, c_int, c_uint, c_void, CStr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

type P = *mut c_void;

const RTLD_NOW: c_int = 2;
const EGL_PLATFORM_GBM_KHR: c_uint = 0x31D7;
const EGL_OPENGL_ES_API: c_uint = 0x30A0;
const EGL_CONTEXT_CLIENT_VERSION: c_int = 0x3098;
const EGL_NONE: c_int = 0x3038;
const EGL_LINUX_DMA_BUF_EXT: c_uint = 0x3270;
const EGL_WIDTH: c_int = 0x3057;
const EGL_HEIGHT: c_int = 0x3056;
const EGL_LINUX_DRM_FOURCC_EXT: c_int = 0x3271;
const EGL_DMA_BUF_PLANE0_FD_EXT: c_int = 0x3272;
const EGL_DMA_BUF_PLANE0_OFFSET_EXT: c_int = 0x3273;
const EGL_DMA_BUF_PLANE0_PITCH_EXT: c_int = 0x3274;
const EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT: c_int = 0x3443;
const EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT: c_int = 0x3444;
const GL_TEXTURE_EXTERNAL_OES: c_uint = 0x8D65;
const GL_TEXTURE_MIN_FILTER: c_uint = 0x2801;
const GL_TEXTURE_MAG_FILTER: c_uint = 0x2800;
const GL_NEAREST: c_int = 0x2600;
const GL_RENDERBUFFER: c_uint = 0x8D41;
const GL_FRAMEBUFFER: c_uint = 0x8D40;
const GL_COLOR_ATTACHMENT0: c_uint = 0x8CE0;
const GL_FRAMEBUFFER_COMPLETE: c_uint = 0x8CD5;
const GL_VERTEX_SHADER: c_uint = 0x8B31;
const GL_FRAGMENT_SHADER: c_uint = 0x8B30;
const GL_COMPILE_STATUS: c_uint = 0x8B81;
const GL_LINK_STATUS: c_uint = 0x8B82;
const GL_FLOAT: c_uint = 0x1406;
const GL_TRIANGLE_STRIP: c_uint = 5;
const GBM_BO_USE_RENDERING: c_uint = 1 << 2;

unsafe extern "C" {
    fn dlopen(name: *const c_char, flags: c_int) -> P;
    fn dlsym(lib: P, name: *const c_char) -> P;
}

/// The entry points used, looked up once.
#[allow(non_snake_case)]
struct Api {
    eglGetPlatformDisplayEXT: unsafe extern "C" fn(c_uint, P, *const c_int) -> P,
    eglInitialize: unsafe extern "C" fn(P, *mut c_int, *mut c_int) -> c_uint,
    eglTerminate: unsafe extern "C" fn(P) -> c_uint,
    eglBindAPI: unsafe extern "C" fn(c_uint) -> c_uint,
    eglCreateContext: unsafe extern "C" fn(P, P, P, *const c_int) -> P,
    eglDestroyContext: unsafe extern "C" fn(P, P) -> c_uint,
    eglMakeCurrent: unsafe extern "C" fn(P, P, P, P) -> c_uint,
    eglGetError: unsafe extern "C" fn() -> c_int,
    eglCreateImageKHR: unsafe extern "C" fn(P, P, c_uint, P, *const c_int) -> P,
    eglDestroyImageKHR: unsafe extern "C" fn(P, P) -> c_uint,
    glEGLImageTargetTexture2DOES: unsafe extern "C" fn(c_uint, P),
    glEGLImageTargetRenderbufferStorageOES: unsafe extern "C" fn(c_uint, P),
    glCreateShader: unsafe extern "C" fn(c_uint) -> c_uint,
    glShaderSource: unsafe extern "C" fn(c_uint, c_int, *const *const c_char, *const c_int),
    glCompileShader: unsafe extern "C" fn(c_uint),
    glGetShaderiv: unsafe extern "C" fn(c_uint, c_uint, *mut c_int),
    glCreateProgram: unsafe extern "C" fn() -> c_uint,
    glAttachShader: unsafe extern "C" fn(c_uint, c_uint),
    glBindAttribLocation: unsafe extern "C" fn(c_uint, c_uint, *const c_char),
    glLinkProgram: unsafe extern "C" fn(c_uint),
    glGetProgramiv: unsafe extern "C" fn(c_uint, c_uint, *mut c_int),
    glUseProgram: unsafe extern "C" fn(c_uint),
    glGenTextures: unsafe extern "C" fn(c_int, *mut c_uint),
    glBindTexture: unsafe extern "C" fn(c_uint, c_uint),
    glTexParameteri: unsafe extern "C" fn(c_uint, c_uint, c_int),
    glGenRenderbuffers: unsafe extern "C" fn(c_int, *mut c_uint),
    glBindRenderbuffer: unsafe extern "C" fn(c_uint, c_uint),
    glGenFramebuffers: unsafe extern "C" fn(c_int, *mut c_uint),
    glBindFramebuffer: unsafe extern "C" fn(c_uint, c_uint),
    glFramebufferRenderbuffer: unsafe extern "C" fn(c_uint, c_uint, c_uint, c_uint),
    glCheckFramebufferStatus: unsafe extern "C" fn(c_uint) -> c_uint,
    glViewport: unsafe extern "C" fn(c_int, c_int, c_int, c_int),
    glVertexAttribPointer: unsafe extern "C" fn(c_uint, c_int, c_uint, u8, c_int, *const c_void),
    glEnableVertexAttribArray: unsafe extern "C" fn(c_uint),
    glDrawArrays: unsafe extern "C" fn(c_uint, c_int, c_int),
    glFinish: unsafe extern "C" fn(),
    glGetError: unsafe extern "C" fn() -> c_uint,
    gbm_create_device: unsafe extern "C" fn(c_int) -> P,
    gbm_device_destroy: unsafe extern "C" fn(P),
    gbm_bo_create: unsafe extern "C" fn(P, c_uint, c_uint, c_uint, c_uint) -> P,
    gbm_bo_create_with_modifiers2: Option<unsafe extern "C" fn(P, c_uint, c_uint, c_uint, *const u64, c_uint, c_uint) -> P>,
    gbm_bo_destroy: unsafe extern "C" fn(P),
    gbm_bo_get_fd: unsafe extern "C" fn(P) -> c_int,
    gbm_bo_get_stride: unsafe extern "C" fn(P) -> c_uint,
    gbm_bo_get_offset: unsafe extern "C" fn(P, c_int) -> c_uint,
    gbm_bo_get_modifier: unsafe extern "C" fn(P) -> u64,
}

fn open(names: &[&CStr]) -> Result<P> {
    names.iter().map(|n| unsafe { dlopen(n.as_ptr(), RTLD_NOW) }).find(|l| !l.is_null())
        .with_context(|| format!("no {}", names[0].to_string_lossy()))
}

impl Api {
    // Each transmute's target is the field's own type, spelled once in the struct.
    #[allow(clippy::missing_transmute_annotations)]
    fn load() -> Result<Api> {
        let egl = open(&[c"libEGL.so.1", c"libEGL.so"])?;
        let gbm = open(&[c"libgbm.so.1", c"libgbm.so"])?;
        let gpa: unsafe extern "C" fn(*const c_char) -> P = unsafe {
            let p = dlsym(egl, c"eglGetProcAddress".as_ptr());
            if p.is_null() { bail!("libEGL has no eglGetProcAddress"); }
            std::mem::transmute::<P, unsafe extern "C" fn(*const c_char) -> P>(p)
        };
        let any = |lib: P, name: &CStr| -> P {
            let p = unsafe { dlsym(lib, name.as_ptr()) };
            if p.is_null() { unsafe { gpa(name.as_ptr()) } } else { p }
        };
        macro_rules! f {
            ($lib:expr, $name:literal) => {{
                let p = any($lib, $name);
                if p.is_null() { bail!("no {}", $name.to_string_lossy()); }
                unsafe { std::mem::transmute::<P, _>(p) }
            }};
        }
        // GL entry points come through eglGetProcAddress, which every current EGL answers for core
        // functions too (EGL 1.5 / EGL_KHR_get_all_proc_addresses).
        let gl = std::ptr::null_mut();
        let w2 = unsafe { dlsym(gbm, c"gbm_bo_create_with_modifiers2".as_ptr()) };
        Ok(Api {
            eglGetPlatformDisplayEXT: f!(egl, c"eglGetPlatformDisplayEXT"),
            eglInitialize: f!(egl, c"eglInitialize"),
            eglTerminate: f!(egl, c"eglTerminate"),
            eglBindAPI: f!(egl, c"eglBindAPI"),
            eglCreateContext: f!(egl, c"eglCreateContext"),
            eglDestroyContext: f!(egl, c"eglDestroyContext"),
            eglMakeCurrent: f!(egl, c"eglMakeCurrent"),
            eglGetError: f!(egl, c"eglGetError"),
            eglCreateImageKHR: f!(egl, c"eglCreateImageKHR"),
            eglDestroyImageKHR: f!(egl, c"eglDestroyImageKHR"),
            glEGLImageTargetTexture2DOES: f!(gl, c"glEGLImageTargetTexture2DOES"),
            glEGLImageTargetRenderbufferStorageOES: f!(gl, c"glEGLImageTargetRenderbufferStorageOES"),
            glCreateShader: f!(gl, c"glCreateShader"),
            glShaderSource: f!(gl, c"glShaderSource"),
            glCompileShader: f!(gl, c"glCompileShader"),
            glGetShaderiv: f!(gl, c"glGetShaderiv"),
            glCreateProgram: f!(gl, c"glCreateProgram"),
            glAttachShader: f!(gl, c"glAttachShader"),
            glBindAttribLocation: f!(gl, c"glBindAttribLocation"),
            glLinkProgram: f!(gl, c"glLinkProgram"),
            glGetProgramiv: f!(gl, c"glGetProgramiv"),
            glUseProgram: f!(gl, c"glUseProgram"),
            glGenTextures: f!(gl, c"glGenTextures"),
            glBindTexture: f!(gl, c"glBindTexture"),
            glTexParameteri: f!(gl, c"glTexParameteri"),
            glGenRenderbuffers: f!(gl, c"glGenRenderbuffers"),
            glBindRenderbuffer: f!(gl, c"glBindRenderbuffer"),
            glGenFramebuffers: f!(gl, c"glGenFramebuffers"),
            glBindFramebuffer: f!(gl, c"glBindFramebuffer"),
            glFramebufferRenderbuffer: f!(gl, c"glFramebufferRenderbuffer"),
            glCheckFramebufferStatus: f!(gl, c"glCheckFramebufferStatus"),
            glViewport: f!(gl, c"glViewport"),
            glVertexAttribPointer: f!(gl, c"glVertexAttribPointer"),
            glEnableVertexAttribArray: f!(gl, c"glEnableVertexAttribArray"),
            glDrawArrays: f!(gl, c"glDrawArrays"),
            glFinish: f!(gl, c"glFinish"),
            glGetError: f!(gl, c"glGetError"),
            gbm_create_device: f!(gbm, c"gbm_create_device"),
            gbm_device_destroy: f!(gbm, c"gbm_device_destroy"),
            gbm_bo_create: f!(gbm, c"gbm_bo_create"),
            gbm_bo_create_with_modifiers2: (!w2.is_null()).then(|| unsafe { std::mem::transmute::<P, _>(w2) }),
            gbm_bo_destroy: f!(gbm, c"gbm_bo_destroy"),
            gbm_bo_get_fd: f!(gbm, c"gbm_bo_get_fd"),
            gbm_bo_get_stride: f!(gbm, c"gbm_bo_get_stride"),
            gbm_bo_get_offset: f!(gbm, c"gbm_bo_get_offset"),
            gbm_bo_get_modifier: f!(gbm, c"gbm_bo_get_modifier"),
        })
    }
}

/// A buffer to hand the compositor.
pub struct Target {
    pub fd: OwnedFd,
    pub stride: u32,
    pub offset: u32,
    pub modifier: u64,
}

/// A dma-buf's plane, as EGL imports it.
pub struct Plane<'a> {
    pub fd: &'a OwnedFd,
    pub stride: u32,
    pub offset: u32,
    pub modifier: u64,
}

pub struct Tiler {
    api: Api,
    _node: std::fs::File,
    gbm: P,
    display: P,
    context: P,
    size: (i32, i32),
    /// Each source's image and external texture.
    sources: Vec<(P, c_uint)>,
    /// Each target's GBM buffer, image and framebuffer.
    targets: Vec<(P, P, c_uint)>,
}

impl Tiler {
    /// `sources` imported to be sampled, and `count` targets of the same size and `fourcc` in
    /// one of `modifiers` (what the compositor advertised for it), on `node` (a render node).
    pub fn new(node: &std::path::Path, size: (i32, i32), fourcc: u32, sources: &[Plane], count: usize, modifiers: &[u64]) -> Result<(Tiler, Vec<Target>)> {
        let api = Api::load()?;
        let file = std::fs::OpenOptions::new().read(true).write(true).open(node).with_context(|| format!("{}", node.display()))?;
        let a = &api;
        let gbm = unsafe { (a.gbm_create_device)(file.as_raw_fd()) };
        if gbm.is_null() { bail!("gbm_create_device failed"); }
        let mut t = Tiler { api, _node: file, gbm, display: std::ptr::null_mut(), context: std::ptr::null_mut(), size, sources: Vec::new(), targets: Vec::new() };
        let out = t.setup(fourcc, sources, count, modifiers)?;
        Ok((t, out))
    }

    fn egl_error(&self, what: &str) -> anyhow::Error {
        anyhow::anyhow!("{what} failed (EGL error {:#x})", unsafe { (self.api.eglGetError)() })
    }

    fn import(&self, fourcc: u32, p: &Plane, fd: RawFd) -> Result<P> {
        let (w, h) = self.size;
        let attrs = [
            EGL_WIDTH, w, EGL_HEIGHT, h, EGL_LINUX_DRM_FOURCC_EXT, fourcc as c_int,
            EGL_DMA_BUF_PLANE0_FD_EXT, fd, EGL_DMA_BUF_PLANE0_OFFSET_EXT, p.offset as c_int,
            EGL_DMA_BUF_PLANE0_PITCH_EXT, p.stride as c_int,
            EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT, p.modifier as u32 as c_int,
            EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT, (p.modifier >> 32) as u32 as c_int,
            EGL_NONE,
        ];
        let img = unsafe { (self.api.eglCreateImageKHR)(self.display, std::ptr::null_mut(), EGL_LINUX_DMA_BUF_EXT, std::ptr::null_mut(), attrs.as_ptr()) };
        if img.is_null() { return Err(self.egl_error("eglCreateImage")); }
        Ok(img)
    }

    fn setup(&mut self, fourcc: u32, sources: &[Plane], count: usize, modifiers: &[u64]) -> Result<Vec<Target>> {
        let a = &self.api;
        unsafe {
            self.display = (a.eglGetPlatformDisplayEXT)(EGL_PLATFORM_GBM_KHR, self.gbm, std::ptr::null());
            if self.display.is_null() || (a.eglInitialize)(self.display, std::ptr::null_mut(), std::ptr::null_mut()) == 0 {
                return Err(self.egl_error("eglInitialize"));
            }
            (a.eglBindAPI)(EGL_OPENGL_ES_API);
            let ca = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
            self.context = (a.eglCreateContext)(self.display, std::ptr::null_mut(), std::ptr::null_mut(), ca.as_ptr());
            if self.context.is_null() { return Err(self.egl_error("eglCreateContext")); }
            if (a.eglMakeCurrent)(self.display, std::ptr::null_mut(), std::ptr::null_mut(), self.context) == 0 {
                return Err(self.egl_error("eglMakeCurrent"));
            }
        }
        self.program()?;
        for p in sources {
            let img = self.import(fourcc, p, p.fd.as_raw_fd())?;
            let a = &self.api;
            let mut tex = 0;
            unsafe {
                (a.glGenTextures)(1, &mut tex);
                (a.glBindTexture)(GL_TEXTURE_EXTERNAL_OES, tex);
                (a.glEGLImageTargetTexture2DOES)(GL_TEXTURE_EXTERNAL_OES, img);
                (a.glTexParameteri)(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
                (a.glTexParameteri)(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
            }
            self.sources.push((img, tex));
        }
        let (w, h) = (self.size.0 as c_uint, self.size.1 as c_uint);
        let mut out = Vec::new();
        for _ in 0..count {
            let a = &self.api;
            let bo = unsafe {
                match a.gbm_bo_create_with_modifiers2 {
                    Some(f) if !modifiers.is_empty() => f(self.gbm, w, h, fourcc, modifiers.as_ptr(), modifiers.len() as c_uint, GBM_BO_USE_RENDERING),
                    _ => (a.gbm_bo_create)(self.gbm, w, h, fourcc, GBM_BO_USE_RENDERING),
                }
            };
            if bo.is_null() { bail!("gbm_bo_create failed"); }
            let target = unsafe {
                let fd = (a.gbm_bo_get_fd)(bo);
                if fd < 0 { (a.gbm_bo_destroy)(bo); bail!("gbm_bo_get_fd failed"); }
                Target { fd: OwnedFd::from_raw_fd(fd), stride: (a.gbm_bo_get_stride)(bo), offset: (a.gbm_bo_get_offset)(bo, 0), modifier: (a.gbm_bo_get_modifier)(bo) }
            };
            if !modifiers.is_empty() && !modifiers.contains(&target.modifier) {
                unsafe { (a.gbm_bo_destroy)(bo); }
                bail!("GBM made a buffer of modifier {:#x}, which the compositor does not take", target.modifier);
            }
            let plane = Plane { fd: &target.fd, stride: target.stride, offset: target.offset, modifier: target.modifier };
            let img = match self.import(fourcc, &plane, target.fd.as_raw_fd()) {
                Ok(i) => i,
                Err(e) => { unsafe { (self.api.gbm_bo_destroy)(bo); } return Err(e); }
            };
            let a = &self.api;
            let (mut rb, mut fb) = (0, 0);
            let status = unsafe {
                (a.glGenRenderbuffers)(1, &mut rb);
                (a.glBindRenderbuffer)(GL_RENDERBUFFER, rb);
                (a.glEGLImageTargetRenderbufferStorageOES)(GL_RENDERBUFFER, img);
                (a.glGenFramebuffers)(1, &mut fb);
                (a.glBindFramebuffer)(GL_FRAMEBUFFER, fb);
                (a.glFramebufferRenderbuffer)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_RENDERBUFFER, rb);
                (a.glCheckFramebufferStatus)(GL_FRAMEBUFFER)
            };
            self.targets.push((bo, img, fb));
            if status != GL_FRAMEBUFFER_COMPLETE { bail!("a target cannot be drawn into (framebuffer status {status:#x})"); }
            out.push(target);
        }
        Ok(out)
    }

    fn program(&self) -> Result<()> {
        let a = &self.api;
        let vs = c"attribute vec2 p; varying vec2 t; void main() { t = p * 0.5 + 0.5; gl_Position = vec4(p, 0.0, 1.0); }";
        let fs = c"#extension GL_OES_EGL_image_external : require\nprecision mediump float; varying vec2 t; uniform samplerExternalOES s; void main() { gl_FragColor = texture2D(s, t); }";
        static QUAD: [f32; 8] = [-1.0, -1.0, 1.0, -1.0, -1.0, 1.0, 1.0, 1.0];
        unsafe {
            let prog = (a.glCreateProgram)();
            for (kind, src) in [(GL_VERTEX_SHADER, vs), (GL_FRAGMENT_SHADER, fs)] {
                let sh = (a.glCreateShader)(kind);
                let ptr = src.as_ptr();
                (a.glShaderSource)(sh, 1, &ptr, std::ptr::null());
                (a.glCompileShader)(sh);
                let mut ok = 0;
                (a.glGetShaderiv)(sh, GL_COMPILE_STATUS, &mut ok);
                if ok == 0 { bail!("a shader did not compile"); }
                (a.glAttachShader)(prog, sh);
            }
            (a.glBindAttribLocation)(prog, 0, c"p".as_ptr());
            (a.glLinkProgram)(prog);
            let mut ok = 0;
            (a.glGetProgramiv)(prog, GL_LINK_STATUS, &mut ok);
            if ok == 0 { bail!("the copy program did not link"); }
            (a.glUseProgram)(prog);
            (a.glVertexAttribPointer)(0, 2, GL_FLOAT, 0, 0, QUAD.as_ptr().cast());
            (a.glEnableVertexAttribArray)(0);
        }
        Ok(())
    }

    /// Source `src`'s frame into target `dst`, done when this returns (the compositor reads the
    /// target with no fence, and the exporter may draw into the source again).
    pub fn copy(&self, src: usize, dst: usize) -> Result<()> {
        let (Some(&(_, tex)), Some(&(_, _, fb))) = (self.sources.get(src), self.targets.get(dst)) else { bail!("no buffer {src} or {dst}") };
        let a = &self.api;
        let err = unsafe {
            (a.glBindFramebuffer)(GL_FRAMEBUFFER, fb);
            (a.glViewport)(0, 0, self.size.0, self.size.1);
            (a.glBindTexture)(GL_TEXTURE_EXTERNAL_OES, tex);
            (a.glDrawArrays)(GL_TRIANGLE_STRIP, 0, 4);
            (a.glFinish)();
            (a.glGetError)()
        };
        if err != 0 { bail!("the copy failed (GL error {err:#x})"); }
        Ok(())
    }
}

impl Drop for Tiler {
    fn drop(&mut self) {
        let a = &self.api;
        unsafe {
            if !self.display.is_null() {
                for &(img, _) in &self.sources { (a.eglDestroyImageKHR)(self.display, img); }
                for &(_, img, _) in &self.targets { (a.eglDestroyImageKHR)(self.display, img); }
                if !self.context.is_null() {
                    (a.eglMakeCurrent)(self.display, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
                    (a.eglDestroyContext)(self.display, self.context);
                }
                (a.eglTerminate)(self.display);
            }
            for &(bo, _, _) in &self.targets { (a.gbm_bo_destroy)(bo); }
            (a.gbm_device_destroy)(self.gbm);
        }
    }
}
