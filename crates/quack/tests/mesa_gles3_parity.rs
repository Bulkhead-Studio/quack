// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Live Mesa OpenGL ES 3.2 (`llvmpipe` surfaceless EGL 1.5) GPU parity verifier.
//!
//! Two compilation modes share this file without adding extra Cargo dependencies:
//! - `mesa_gles3_standalone` (compiled by `tools/test-gpu-gles3.sh` against the
//!   patched `third_party/femtovg` `.rlib`s + `libEGL` + `libGLESv2`): drives
//!   `femtovg::renderer::OpenGl::new_from_function_cstr` directly across every
//!   eager/lazy shader, `GL_R8` Gray8 upload, glyph atlas pass, offscreen FBO +
//!   Gaussian blur + color matrix filters, `glInvalidateFramebuffer`, 200-command
//!   state-cache stress, and pixel-accurate `screenshot()` / `glReadPixels`.
//! - Cargo integration test (`--features gpu` on Linux): drives Slint's
//!   `FemtoVGRenderer` + `quack::ui::gpu::CompanionWindow` on a real
//!   Mesa surfaceless EGL 1.5 + OpenGL ES 3.2 context. Without `--features gpu`
//!   this file compiles cleanly to a no-op test crate.

#![allow(unexpected_cfgs)]
#![cfg_attr(not(mesa_gles3_standalone), allow(dead_code))]

#[cfg(mesa_gles3_standalone)]
mod standalone {
    use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

    use femtovg::{
        Canvas, Color, CompositeOperation, DrawCommand, GlyphDrawCommands, ImageFilter, ImageFlags,
        ImageSource, Paint, Path, PixelFormat, Quad, RenderTarget, renderer::OpenGl,
    };
    use imgref::Img;
    use rgb::{RGBA8, alt::Gray};

    const WIDTH: usize = 256;
    const HEIGHT: usize = 256;

    const EGL_PLATFORM_SURFACELESS_MESA: c_uint = 0x31DD;
    const EGL_OPENGL_ES_API: c_uint = 0x30A0;
    const EGL_TRUE: c_uint = 1;
    const EGL_VENDOR: c_int = 0x3053;
    const EGL_VERSION_ENUM: c_int = 0x3054;
    const EGL_SURFACE_TYPE: c_int = 0x3033;
    const EGL_PBUFFER_BIT: c_int = 0x0001;
    const EGL_RENDERABLE_TYPE: c_int = 0x3040;
    const EGL_OPENGL_ES3_BIT: c_int = 0x0040;
    const EGL_RED_SIZE: c_int = 0x3024;
    const EGL_GREEN_SIZE: c_int = 0x3023;
    const EGL_BLUE_SIZE: c_int = 0x3022;
    const EGL_ALPHA_SIZE: c_int = 0x3021;
    const EGL_DEPTH_SIZE: c_int = 0x3025;
    const EGL_STENCIL_SIZE: c_int = 0x3026;
    const EGL_WIDTH: c_int = 0x3057;
    const EGL_HEIGHT: c_int = 0x3056;
    const EGL_CONTEXT_MAJOR_VERSION: c_int = 0x3098;
    const EGL_CONTEXT_MINOR_VERSION: c_int = 0x30FB;
    const EGL_NONE: c_int = 0x3038;

    const GL_VERSION: c_uint = 0x1F02;
    const GL_RENDERER: c_uint = 0x1F01;
    const GL_RGBA: c_uint = 0x1908;
    const GL_UNSIGNED_BYTE: c_uint = 0x1401;
    const GL_FRAMEBUFFER: c_uint = 0x8D40;
    const GL_DEPTH: c_uint = 0x1801;
    const GL_STENCIL: c_uint = 0x1802;

    type EglDisplay = *mut c_void;
    type EglConfig = *mut c_void;
    type EglContext = *mut c_void;
    type EglSurface = *mut c_void;

    #[link(name = "EGL")]
    unsafe extern "C" {
        fn eglGetPlatformDisplay(
            platform: c_uint,
            native_display: *mut c_void,
            attrib_list: *const isize,
        ) -> EglDisplay;
        fn eglInitialize(dpy: EglDisplay, major: *mut c_int, minor: *mut c_int) -> c_uint;
        fn eglQueryString(dpy: EglDisplay, name: c_int) -> *const c_char;
        fn eglBindAPI(api: c_uint) -> c_uint;
        fn eglChooseConfig(
            dpy: EglDisplay,
            attrib_list: *const c_int,
            configs: *mut EglConfig,
            config_size: c_int,
            num_config: *mut c_int,
        ) -> c_uint;
        fn eglCreateContext(
            dpy: EglDisplay,
            config: EglConfig,
            share_context: EglContext,
            attrib_list: *const c_int,
        ) -> EglContext;
        fn eglCreatePbufferSurface(
            dpy: EglDisplay,
            config: EglConfig,
            attrib_list: *const c_int,
        ) -> EglSurface;
        fn eglMakeCurrent(
            dpy: EglDisplay,
            draw: EglSurface,
            read: EglSurface,
            ctx: EglContext,
        ) -> c_uint;
        fn eglGetProcAddress(procname: *const c_char) -> *const c_void;
        fn eglGetError() -> c_int;
        fn eglDestroySurface(dpy: EglDisplay, surface: EglSurface) -> c_uint;
        fn eglDestroyContext(dpy: EglDisplay, ctx: EglContext) -> c_uint;
        fn eglTerminate(dpy: EglDisplay) -> c_uint;
    }

    #[link(name = "GLESv2")]
    unsafe extern "C" {
        fn glGetError() -> c_uint;
        fn glGetString(name: c_uint) -> *const u8;
        fn glReadPixels(
            x: c_int,
            y: c_int,
            width: c_int,
            height: c_int,
            format: c_uint,
            gl_type: c_uint,
            pixels: *mut c_void,
        );
        fn glInvalidateFramebuffer(target: c_uint, num_attachments: c_int, attachments: *const c_uint);
    }

    static OBSERVED_GL_ERROR: AtomicU32 = AtomicU32::new(0);

    unsafe extern "C" fn intercepted_gl_get_error() -> c_uint {
        let err = unsafe { glGetError() };
        if err != 0 {
            let _ = OBSERVED_GL_ERROR.compare_exchange(0, err, Ordering::SeqCst, Ordering::SeqCst);
        }
        err
    }

    fn assert_no_gl_error(stage: &str) {
        let direct = unsafe { glGetError() };
        let intercepted = OBSERVED_GL_ERROR.swap(0, Ordering::SeqCst);
        assert_eq!(
            direct, 0,
            "direct glGetError() non-zero at stage '{stage}': 0x{direct:04x}"
        );
        assert_eq!(
            intercepted, 0,
            "femtovg-internal glGetError() non-zero at stage '{stage}': 0x{intercepted:04x}"
        );
    }

    struct EglSession {
        dpy: EglDisplay,
        surf: EglSurface,
        ctx: EglContext,
    }

    impl EglSession {
        fn new_surfaceless_gles3() -> Self {
            unsafe {
                let dpy = eglGetPlatformDisplay(
                    EGL_PLATFORM_SURFACELESS_MESA,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                );
                assert!(
                    !dpy.is_null(),
                    "eglGetPlatformDisplay(SURFACELESS_MESA) failed: 0x{:04x}",
                    eglGetError()
                );

                let mut major = 0;
                let mut minor = 0;
                assert_eq!(
                    eglInitialize(dpy, &mut major, &mut minor),
                    EGL_TRUE,
                    "eglInitialize failed: 0x{:04x}",
                    eglGetError()
                );
                assert!(
                    (major, minor) >= (1, 5),
                    "expected EGL >= 1.5, got {major}.{minor}"
                );

                let vendor = CStr::from_ptr(eglQueryString(dpy, EGL_VENDOR))
                    .to_string_lossy()
                    .into_owned();
                let egl_ver = CStr::from_ptr(eglQueryString(dpy, EGL_VERSION_ENUM))
                    .to_string_lossy()
                    .into_owned();

                assert_eq!(
                    eglBindAPI(EGL_OPENGL_ES_API),
                    EGL_TRUE,
                    "eglBindAPI(EGL_OPENGL_ES_API) failed: 0x{:04x}",
                    eglGetError()
                );

                let cfg_attribs = [
                    EGL_SURFACE_TYPE,
                    EGL_PBUFFER_BIT,
                    EGL_RENDERABLE_TYPE,
                    EGL_OPENGL_ES3_BIT,
                    EGL_RED_SIZE,
                    8,
                    EGL_GREEN_SIZE,
                    8,
                    EGL_BLUE_SIZE,
                    8,
                    EGL_ALPHA_SIZE,
                    8,
                    EGL_DEPTH_SIZE,
                    24,
                    EGL_STENCIL_SIZE,
                    8,
                    EGL_NONE,
                ];
                let mut cfg: EglConfig = std::ptr::null_mut();
                let mut num_cfg = 0;
                assert_eq!(
                    eglChooseConfig(dpy, cfg_attribs.as_ptr(), &mut cfg, 1, &mut num_cfg),
                    EGL_TRUE,
                    "eglChooseConfig failed: 0x{:04x}",
                    eglGetError()
                );
                assert!(num_cfg >= 1 && !cfg.is_null(), "no ES3 pbuffer EGLConfig");

                let ctx_32 = [
                    EGL_CONTEXT_MAJOR_VERSION,
                    3,
                    EGL_CONTEXT_MINOR_VERSION,
                    2,
                    EGL_NONE,
                ];
                let mut ctx = eglCreateContext(dpy, cfg, std::ptr::null_mut(), ctx_32.as_ptr());
                if ctx.is_null() {
                    let ctx_30 = [
                        EGL_CONTEXT_MAJOR_VERSION,
                        3,
                        EGL_CONTEXT_MINOR_VERSION,
                        0,
                        EGL_NONE,
                    ];
                    ctx = eglCreateContext(dpy, cfg, std::ptr::null_mut(), ctx_30.as_ptr());
                }
                assert!(
                    !ctx.is_null(),
                    "eglCreateContext(GLES 3.x) failed: 0x{:04x}",
                    eglGetError()
                );

                let pbuf_attribs = [
                    EGL_WIDTH,
                    WIDTH as c_int,
                    EGL_HEIGHT,
                    HEIGHT as c_int,
                    EGL_NONE,
                ];
                let surf = eglCreatePbufferSurface(dpy, cfg, pbuf_attribs.as_ptr());
                assert!(
                    !surf.is_null(),
                    "eglCreatePbufferSurface(256x256) failed: 0x{:04x}",
                    eglGetError()
                );

                assert_eq!(
                    eglMakeCurrent(dpy, surf, surf, ctx),
                    EGL_TRUE,
                    "eglMakeCurrent failed: 0x{:04x}",
                    eglGetError()
                );

                println!("EGL: {egl_ver} (vendor: {vendor})");
                Self { dpy, surf, ctx }
            }
        }
    }

    impl Drop for EglSession {
        fn drop(&mut self) {
            unsafe {
                eglMakeCurrent(
                    self.dpy,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
                eglDestroySurface(self.dpy, self.surf);
                eglDestroyContext(self.dpy, self.ctx);
                eglTerminate(self.dpy);
            }
        }
    }

    fn gl_string(name: c_uint) -> String {
        unsafe {
            let p = glGetString(name);
            assert!(!p.is_null(), "glGetString(0x{name:04x}) returned null");
            CStr::from_ptr(p.cast::<c_char>())
                .to_string_lossy()
                .into_owned()
        }
    }

    fn pixel_at(img: &imgref::ImgVec<RGBA8>, x: usize, y: usize) -> RGBA8 {
        img.buf()[y * img.width() + x]
    }

    fn assert_rgb_near(actual: RGBA8, expected: (u8, u8, u8), tol: u8, label: &str) {
        let dr = actual.r.abs_diff(expected.0);
        let dg = actual.g.abs_diff(expected.1);
        let db = actual.b.abs_diff(expected.2);
        assert!(
            dr <= tol && dg <= tol && db <= tol,
            "{label}: expected rgb{expected:?}±{tol}, got rgba({}, {}, {}, {})",
            actual.r,
            actual.g,
            actual.b,
            actual.a
        );
    }

    fn make_star_path(cx: f32, cy: f32, outer_r: f32, inner_r: f32, points: usize) -> Path {
        let mut path = Path::new();
        let total = points * 2;
        for i in 0..total {
            let angle = -std::f32::consts::FRAC_PI_2
                + (i as f32) * std::f32::consts::TAU / (total as f32);
            let r = if i % 2 == 0 { outer_r } else { inner_r };
            let x = cx + r * angle.cos();
            let y = cy + r * angle.sin();
            if i == 0 {
                path.move_to(x, y);
            } else {
                path.line_to(x, y);
            }
        }
        path.close();
        path
    }

    pub fn run() {
        let _egl = EglSession::new_surfaceless_gles3();

        let gl_version = gl_string(GL_VERSION);
        let gl_renderer = gl_string(GL_RENDERER);
        println!("GL_VERSION:  {gl_version}");
        println!("GL_RENDERER: {gl_renderer}");
        assert!(
            gl_version.starts_with("OpenGL ES 3."),
            "expected OpenGL ES 3.x context, got: {gl_version}"
        );
        assert_no_gl_error("context init");

        // Exercise direct default-framebuffer glInvalidateFramebuffer (DEPTH + STENCIL).
        unsafe {
            let atts = [GL_DEPTH, GL_STENCIL];
            glInvalidateFramebuffer(GL_FRAMEBUFFER, 2, atts.as_ptr());
        }
        assert_no_gl_error("direct default framebuffer glInvalidateFramebuffer");

        let renderer = unsafe {
            OpenGl::new_from_function_cstr(|name| {
                if name.to_bytes() == b"glGetError" {
                    intercepted_gl_get_error as *const c_void
                } else {
                    eglGetProcAddress(name.as_ptr())
                }
            })
        }
        .expect("OpenGl::new_from_function_cstr on Mesa GLES 3.2");

        assert!(
            !renderer.is_opengles(),
            "expected ES 3.0+ fast path (is_opengles_2_0 == false)"
        );
        assert_no_gl_error("OpenGl::new_from_function_cstr (eager 5 shaders)");

        let mut canvas = Canvas::new(renderer).expect("Canvas::new(OpenGl)");
        canvas.set_size(WIDTH as u32, HEIGHT as u32, 1.0);

        // Background Quiet Hardware slate clear.
        canvas.clear_rect(0, 0, WIDTH as u32, HEIGHT as u32, Color::rgb(16, 20, 28));

        // -----------------------------------------------------------------
        // Pass 1: Core startup shaders (eager 5): FillColor, FillImage,
        // TextureCopyUnclipped, and ConcaveFill (Stencil + FillColor).
        // -----------------------------------------------------------------
        let t_pass1 = Instant::now();

        // Warm Ivory (#efe9df) rounded rect
        let mut ivory_path = Path::new();
        ivory_path.rounded_rect(12.0, 12.0, 88.0, 60.0, 10.0);
        canvas.fill_path(&ivory_path, &Paint::color(Color::hex("#efe9df")));

        // RGBA8 texture upload + FillImage on rounded rect + TextureCopyUnclipped rect
        let rgba_pixels = vec![
            RGBA8 {
                r: 40,
                g: 180,
                b: 220,
                a: 255
            };
            32 * 32
        ];
        let rgba_img = canvas
            .create_image(
                ImageSource::Rgba(Img::new(&rgba_pixels[..], 32, 32)),
                ImageFlags::NEAREST,
            )
            .expect("create_image RGBA8");

        let mut fill_img_path = Path::new();
        fill_img_path.rounded_rect(112.0, 12.0, 64.0, 64.0, 8.0);
        canvas.fill_path(
            &fill_img_path,
            &Paint::image(rgba_img, 112.0, 12.0, 64.0, 64.0, 0.0, 1.0),
        );

        let mut copy_img_path = Path::new();
        copy_img_path.rect(188.0, 12.0, 56.0, 56.0);
        let mut copy_paint = Paint::image(rgba_img, 188.0, 12.0, 56.0, 56.0, 0.0, 1.0);
        copy_paint.set_anti_alias(false);
        canvas.fill_path(&copy_img_path, &copy_paint);

        // Concave 5-pointed star polygon (exercises ShaderType::Stencil + stencil buffer)
        let star = make_star_path(56.0, 132.0, 42.0, 16.0, 5);
        canvas.fill_path(&star, &Paint::color(Color::rgb(224, 108, 64)));

        canvas.flush();
        let pass1_ms = t_pass1.elapsed().as_secs_f64() * 1000.0;
        assert_no_gl_error("Pass 1 (eager shaders: FillColor, FillImage, TextureCopy, Stencil)");

        // -----------------------------------------------------------------
        // Pass 2: Lazy-compiled shaders on demand: FillGradient (linear),
        // FillGradientConic (conic), StencilStroke, offscreen RenderTarget::Image
        // + FilterImage (GaussianBlur) + FilterImageColorMatrix (invert).
        // -----------------------------------------------------------------
        let t_pass2 = Instant::now();

        let mut grad_path = Path::new();
        grad_path.rect(112.0, 88.0, 132.0, 36.0);
        canvas.fill_path(
            &grad_path,
            &Paint::linear_gradient(
                112.0,
                88.0,
                244.0,
                88.0,
                Color::rgb(240, 30, 30),
                Color::rgb(30, 60, 240),
            ),
        );

        let mut conic_path = Path::new();
        conic_path.circle(148.0, 168.0, 32.0);
        canvas.fill_path(
            &conic_path,
            &Paint::conic_gradient(148.0, 168.0, Color::rgb(250, 200, 20), Color::rgb(20, 210, 120)),
        );

        let mut stroke_path = Path::new();
        stroke_path.move_to(192.0, 140.0);
        stroke_path.line_to(240.0, 188.0);
        stroke_path.line_to(192.0, 188.0);
        stroke_path.line_to(240.0, 140.0);
        let mut stroke_paint = Paint::color(Color::rgb(200, 120, 250));
        stroke_paint.set_line_width(10.0);
        stroke_paint.set_stencil_strokes(true);
        canvas.stroke_path(&stroke_path, &stroke_paint);

        // Offscreen RenderTarget::Image + GaussianBlur + ColorMatrix
        let off_src = canvas
            .create_image_empty(48, 48, PixelFormat::Rgba8, ImageFlags::empty())
            .expect("off_src");
        let off_blur = canvas
            .create_image_empty(48, 48, PixelFormat::Rgba8, ImageFlags::empty())
            .expect("off_blur");
        let off_invert = canvas
            .create_image_empty(48, 48, PixelFormat::Rgba8, ImageFlags::empty())
            .expect("off_invert");

        canvas.set_render_target(RenderTarget::Image(off_src));
        canvas.clear_rect(0, 0, 48, 48, Color::rgba(0, 0, 0, 255));
        let mut green_box = Path::new();
        green_box.rect(14.0, 14.0, 20.0, 20.0);
        canvas.fill_path(&green_box, &Paint::color(Color::rgb(0, 255, 0)));

        // Switching back to Screen triggers glInvalidateFramebuffer(STENCIL_ATTACHMENT) on off_src FBO.
        canvas.set_render_target(RenderTarget::Screen);
        canvas.filter_image(off_blur, ImageFilter::GaussianBlur { sigma: 3.0 }, off_src);
        canvas.filter_image(off_invert, ImageFilter::invert(1.0), off_src);

        let mut blur_quad = Path::new();
        blur_quad.rounded_rect(12.0, 196.0, 48.0, 48.0, 2.0);
        let mut blur_paint = Paint::image(off_blur, 12.0, 196.0, 48.0, 48.0, 0.0, 1.0);
        blur_paint.set_anti_alias(false);
        canvas.fill_path(&blur_quad, &blur_paint);

        let mut inv_quad = Path::new();
        inv_quad.rounded_rect(72.0, 196.0, 48.0, 48.0, 2.0);
        let mut inv_paint = Paint::image(off_invert, 72.0, 196.0, 48.0, 48.0, 0.0, 1.0);
        inv_paint.set_anti_alias(false);
        canvas.fill_path(&inv_quad, &inv_paint);

        canvas.flush();
        let pass2_ms = t_pass2.elapsed().as_secs_f64() * 1000.0;
        assert_no_gl_error("Pass 2 (lazy shaders: FillGradient, Conic, StencilStroke, Blur, ColorMatrix)");

        // -----------------------------------------------------------------
        // Pass 3: GL_R8 Gray8 texture upload + sub-rect UNPACK_ROW_LENGTH
        // update + FillImage(texType=2) + GlyphDrawCommands(glyphtex).
        // -----------------------------------------------------------------
        let t_pass3 = Instant::now();

        let gray_zeros = vec![Gray::new(0u8); 16 * 16];
        let gray_img = canvas
            .create_image(
                ImageSource::Gray(Img::new(&gray_zeros[..], 16, 16)),
                ImageFlags::NEAREST,
            )
            .expect("create_image Gray8");
        let gray_ones = vec![Gray::new(255u8); 8 * 8];
        canvas
            .update_image(gray_img, ImageSource::Gray(Img::new(&gray_ones[..], 8, 8)), 4, 4)
            .expect("update_image Gray8 sub-rect");

        let mut gray_quad = Path::new();
        gray_quad.rounded_rect(132.0, 204.0, 32.0, 32.0, 2.0);
        let mut gray_paint = Paint::image_tint(
            gray_img,
            132.0,
            204.0,
            32.0,
            32.0,
            0.0,
            Color::rgb(0, 220, 240),
        );
        gray_paint.set_anti_alias(false);
        canvas.fill_path(&gray_quad, &gray_paint);

        // Glyph-path parity using the GL_R8 texture as alpha_glyphs (GL_TEXTURE0 + 1).
        canvas.draw_glyph_commands(
            GlyphDrawCommands {
                alpha_glyphs: vec![DrawCommand {
                    image_id: gray_img,
                    quads: vec![Quad {
                        x0: 176.0,
                        y0: 204.0,
                        s0: 0.25,
                        t0: 0.25,
                        x1: 208.0,
                        y1: 236.0,
                        s1: 0.75,
                        t1: 0.75,
                    }],
                }],
                color_glyphs: Vec::new(),
            },
            &Paint::color(Color::rgb(255, 180, 40)),
        );

        canvas.flush();
        let pass3_ms = t_pass3.elapsed().as_secs_f64() * 1000.0;
        assert_no_gl_error("Pass 3 (GL_R8 Gray8 upload + UNPACK_ROW_LENGTH + glyph-path)");

        // -----------------------------------------------------------------
        // Verify Pass 1..3 framebuffer pixels before Pass 4 stress test.
        // -----------------------------------------------------------------
        let shot = canvas.screenshot().expect("canvas.screenshot()");
        assert_eq!((shot.width(), shot.height()), (WIDTH, HEIGHT));
        assert_no_gl_error("screenshot()");

        // Cross-check direct glReadPixels at Warm Ivory rect center (56, 42)
        // remembering OpenGL glReadPixels uses bottom-left origin.
        let mut direct_px = [0u8; 4];
        unsafe {
            glReadPixels(
                56,
                (HEIGHT - 1 - 42) as c_int,
                1,
                1,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                direct_px.as_mut_ptr().cast::<c_void>(),
            );
        }
        assert_no_gl_error("direct glReadPixels");

        let bg_px = pixel_at(&shot, 4, 4);
        let ivory_px = pixel_at(&shot, 56, 42);
        let fill_img_px = pixel_at(&shot, 144, 44);
        let copy_img_px = pixel_at(&shot, 216, 40);
        let star_center_px = pixel_at(&shot, 56, 132);
        let star_notch_px = pixel_at(&shot, 76, 104);
        let grad_left_px = pixel_at(&shot, 116, 106);
        let grad_right_px = pixel_at(&shot, 240, 106);
        let conic_cw_px = pixel_at(&shot, 172, 174);
        let conic_ccw_px = pixel_at(&shot, 172, 162);
        let stroke_x_px = pixel_at(&shot, 216, 164);
        let blur_edge_px = pixel_at(&shot, 23, 220);
        let blur_center_px = pixel_at(&shot, 36, 220);
        let inv_border_px = pixel_at(&shot, 76, 200);
        let inv_center_px = pixel_at(&shot, 96, 220);
        let gray_corner_px = pixel_at(&shot, 134, 206);
        let gray_center_px = pixel_at(&shot, 148, 220);
        let glyph_center_px = pixel_at(&shot, 192, 220);

        assert_rgb_near(bg_px, (16, 20, 28), 1, "background clear");
        assert_rgb_near(ivory_px, (239, 233, 223), 1, "Warm Ivory #efe9df rounded rect");
        assert_eq!(
            (direct_px[0], direct_px[1], direct_px[2]),
            (ivory_px.r, ivory_px.g, ivory_px.b),
            "direct glReadPixels must match canvas.screenshot() at (56, 42)"
        );
        assert_rgb_near(fill_img_px, (40, 180, 220), 2, "RGBA8 FillImage rounded rect");
        assert_rgb_near(copy_img_px, (40, 180, 220), 2, "RGBA8 TextureCopyUnclipped rect");
        assert_rgb_near(star_center_px, (224, 108, 64), 2, "Concave star center");
        assert_rgb_near(star_notch_px, (16, 20, 28), 2, "Concave star stencil notch");
        assert!(
            grad_left_px.r > 200 && grad_left_px.b < 80,
            "Linear gradient left expected red-dominant, got {grad_left_px:?}"
        );
        assert!(
            grad_right_px.b > 200 && grad_right_px.r < 80,
            "Linear gradient right expected blue-dominant, got {grad_right_px:?}"
        );
        assert!(
            conic_cw_px.r > 200 && conic_cw_px.g > 150,
            "Conic gradient after 3 o'clock expected warm gold, got {conic_cw_px:?}"
        );
        assert!(
            conic_ccw_px.g > 150 && conic_ccw_px.r < 80,
            "Conic gradient before 3 o'clock expected emerald, got {conic_ccw_px:?}"
        );
        assert_rgb_near(stroke_x_px, (200, 120, 250), 3, "StencilStroke intersection");
        assert!(
            blur_edge_px.g > 15 && blur_edge_px.r < 10 && blur_edge_px.b < 10,
            "GaussianBlur edge expected green halo, got {blur_edge_px:?}"
        );
        assert!(
            blur_center_px.g > 150 && blur_center_px.r < 10 && blur_center_px.b < 10,
            "GaussianBlur center expected bright green, got {blur_center_px:?}"
        );
        assert_rgb_near(inv_border_px, (255, 255, 255), 3, "ColorMatrix invert(black)");
        assert_rgb_near(inv_center_px, (255, 0, 255), 3, "ColorMatrix invert(green)");
        assert_rgb_near(gray_corner_px, (16, 20, 28), 2, "Gray8 zeroed border");
        assert_rgb_near(gray_center_px, (0, 220, 240), 3, "Gray8 GL_R8 updated sub-rect");
        assert_rgb_near(glyph_center_px, (255, 180, 40), 3, "GlyphDrawCommands alpha mask");

        // -----------------------------------------------------------------
        // Pass 4: GL state shadow cache stress test (200 consecutive commands
        // alternating blend modes, textures, and solid fills) + pixel parity.
        // -----------------------------------------------------------------
        // Capture clean reference block rendered in an isolated flush.
        let mut ref_rect = Path::new();
        ref_rect.rect(220.0, 204.0, 24.0, 24.0);
        canvas.global_composite_operation(CompositeOperation::SourceOver);
        canvas.fill_path(&ref_rect, &Paint::color(Color::rgb(85, 170, 235)));
        let mut ref_inner = Path::new();
        ref_inner.rounded_rect(224.0, 208.0, 16.0, 16.0, 3.0);
        canvas.fill_path(
            &ref_inner,
            &Paint::image_tint(
                gray_img,
                224.0,
                208.0,
                16.0,
                16.0,
                0.0,
                Color::rgb(250, 90, 120),
            ),
        );
        canvas.flush();
        assert_no_gl_error("Pass 4 baseline reference");
        let baseline_shot = canvas.screenshot().expect("baseline screenshot");

        let t_pass4 = Instant::now();
        let ops = [
            CompositeOperation::SourceOver,
            CompositeOperation::Lighter,
            CompositeOperation::Copy,
            CompositeOperation::Xor,
        ];
        for i in 0..200usize {
            canvas.global_composite_operation(ops[i % ops.len()]);
            let mut p = Path::new();
            p.rect(220.0, 204.0, 24.0, 24.0);
            match i % 3 {
                0 => {
                    canvas.fill_path(&p, &Paint::image(rgba_img, 220.0, 204.0, 24.0, 24.0, 0.0, 0.5));
                }
                1 => {
                    canvas.fill_path(
                        &p,
                        &Paint::image_tint(
                            gray_img,
                            220.0,
                            204.0,
                            24.0,
                            24.0,
                            0.0,
                            Color::rgb(120, 200, 90),
                        ),
                    );
                }
                _ => {
                    canvas.fill_path(&p, &Paint::color(Color::rgb(60, 90, 140)));
                }
            }
        }
        // Reset blend mode to SourceOver and re-draw the exact reference block using Copy+SourceOver.
        canvas.global_composite_operation(CompositeOperation::Copy);
        canvas.fill_path(&ref_rect, &Paint::color(Color::rgb(85, 170, 235)));
        canvas.global_composite_operation(CompositeOperation::SourceOver);
        canvas.fill_path(
            &ref_inner,
            &Paint::image_tint(
                gray_img,
                224.0,
                208.0,
                16.0,
                16.0,
                0.0,
                Color::rgb(250, 90, 120),
            ),
        );
        canvas.flush();
        let pass4_ms = t_pass4.elapsed().as_secs_f64() * 1000.0;
        assert_no_gl_error("Pass 4 (200-command GL state cache stress)");

        let stressed_shot = canvas.screenshot().expect("stressed screenshot");
        let mut diffs = 0usize;
        for y in 204..228 {
            for x in 220..244 {
                if pixel_at(&baseline_shot, x, y) != pixel_at(&stressed_shot, x, y) {
                    diffs += 1;
                }
            }
        }
        assert_eq!(
            diffs, 0,
            "state-cache stress produced {diffs} pixel diffs in 24x24 parity block"
        );

        // Clean up allocated GPU images.
        canvas.delete_image(rgba_img);
        canvas.delete_image(off_src);
        canvas.delete_image(off_blur);
        canvas.delete_image(off_invert);
        canvas.delete_image(gray_img);
        canvas.flush();
        assert_no_gl_error("image deletion + final flush");

        println!(
            "PASSES OK: pass1={pass1_ms:.2}ms pass2={pass2_ms:.2}ms pass3={pass3_ms:.2}ms pass4(200cmds)={pass4_ms:.2}ms"
        );
        println!(
            "PIXELS OK: ivory=({},{},{}) star_center=({},{},{}) star_notch=({},{},{}) blur_edge=({},{},{}) inv_center=({},{},{}) gray_r8=({},{},{}) glyph=({},{},{})",
            ivory_px.r, ivory_px.g, ivory_px.b,
            star_center_px.r, star_center_px.g, star_center_px.b,
            star_notch_px.r, star_notch_px.g, star_notch_px.b,
            blur_edge_px.r, blur_edge_px.g, blur_edge_px.b,
            inv_center_px.r, inv_center_px.g, inv_center_px.b,
            gray_center_px.r, gray_center_px.g, gray_center_px.b,
            glyph_center_px.r, glyph_center_px.g, glyph_center_px.b,
        );
    }
}

#[cfg(mesa_gles3_standalone)]
fn main() {
    standalone::run();
}

#[cfg(all(not(mesa_gles3_standalone), target_os = "linux", feature = "gpu"))]
mod slint_gpu_parity {
    use std::cell::{Cell, RefCell};
    use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
    use std::num::NonZeroU32;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

    use quack::ui::Screen;
    use slint::PhysicalSize;
    use slint::platform::femtovg_renderer::{FemtoVGRenderer, OpenGLInterface};
    use slint::platform::{Platform, PlatformError, Renderer, WindowAdapter};

    const WIDTH: u32 = 1280;
    const HEIGHT: u32 = 800;

    const EGL_PLATFORM_SURFACELESS_MESA: c_uint = 0x31DD;
    const EGL_OPENGL_ES_API: c_uint = 0x30A0;
    const EGL_TRUE: c_uint = 1;
    const EGL_SURFACE_TYPE: c_int = 0x3033;
    const EGL_PBUFFER_BIT: c_int = 0x0001;
    const EGL_RENDERABLE_TYPE: c_int = 0x3040;
    const EGL_OPENGL_ES3_BIT: c_int = 0x0040;
    const EGL_RED_SIZE: c_int = 0x3024;
    const EGL_GREEN_SIZE: c_int = 0x3023;
    const EGL_BLUE_SIZE: c_int = 0x3022;
    const EGL_ALPHA_SIZE: c_int = 0x3021;
    const EGL_DEPTH_SIZE: c_int = 0x3025;
    const EGL_STENCIL_SIZE: c_int = 0x3026;
    const EGL_WIDTH: c_int = 0x3057;
    const EGL_HEIGHT: c_int = 0x3056;
    const EGL_CONTEXT_MAJOR_VERSION: c_int = 0x3098;
    const EGL_CONTEXT_MINOR_VERSION: c_int = 0x30FB;
    const EGL_NONE: c_int = 0x3038;
    const GL_VERSION: c_uint = 0x1F02;
    const GL_RENDERER: c_uint = 0x1F01;

    struct DynEgl {
        _egl_lib: *mut c_void,
        _gles_lib: *mut c_void,
        egl_get_platform_display:
            unsafe extern "C" fn(c_uint, *mut c_void, *const isize) -> *mut c_void,
        egl_initialize: unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_uint,
        egl_bind_api: unsafe extern "C" fn(c_uint) -> c_uint,
        egl_choose_config: unsafe extern "C" fn(
            *mut c_void,
            *const c_int,
            *mut *mut c_void,
            c_int,
            *mut c_int,
        ) -> c_uint,
        egl_create_context: unsafe extern "C" fn(
            *mut c_void,
            *mut c_void,
            *mut c_void,
            *const c_int,
        ) -> *mut c_void,
        egl_create_pbuffer_surface:
            unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_int) -> *mut c_void,
        egl_make_current:
            unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void) -> c_uint,
        egl_get_proc_address: unsafe extern "C" fn(*const c_char) -> *const c_void,
        egl_destroy_surface: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_uint,
        egl_destroy_context: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_uint,
        egl_terminate: unsafe extern "C" fn(*mut c_void) -> c_uint,
        gl_get_error: unsafe extern "C" fn() -> c_uint,
        gl_get_string: unsafe extern "C" fn(c_uint) -> *const u8,
        gl_tex_sub_image_2d: unsafe extern "C" fn(
            c_uint,
            c_int,
            c_int,
            c_int,
            c_int,
            c_int,
            c_uint,
            c_uint,
            *const c_void,
        ),
    }

    unsafe fn sym<T: Copy>(lib: *mut c_void, name: &CStr) -> T {
        let ptr = unsafe { libc::dlsym(lib, name.as_ptr()) };
        assert!(!ptr.is_null(), "missing symbol {}", name.to_string_lossy());
        unsafe { std::mem::transmute_copy(&ptr) }
    }

    impl DynEgl {
        fn load() -> Option<Self> {
            unsafe {
                let egl = libc::dlopen(c"libEGL.so.1".as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
                let gles =
                    libc::dlopen(c"libGLESv2.so.2".as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
                if egl.is_null() || gles.is_null() {
                    return None;
                }
                Some(Self {
                    _egl_lib: egl,
                    _gles_lib: gles,
                    egl_get_platform_display: sym(egl, c"eglGetPlatformDisplay"),
                    egl_initialize: sym(egl, c"eglInitialize"),
                    egl_bind_api: sym(egl, c"eglBindAPI"),
                    egl_choose_config: sym(egl, c"eglChooseConfig"),
                    egl_create_context: sym(egl, c"eglCreateContext"),
                    egl_create_pbuffer_surface: sym(egl, c"eglCreatePbufferSurface"),
                    egl_make_current: sym(egl, c"eglMakeCurrent"),
                    egl_get_proc_address: sym(egl, c"eglGetProcAddress"),
                    egl_destroy_surface: sym(egl, c"eglDestroySurface"),
                    egl_destroy_context: sym(egl, c"eglDestroyContext"),
                    egl_terminate: sym(egl, c"eglTerminate"),
                    gl_get_error: sym(gles, c"glGetError"),
                    gl_get_string: sym(gles, c"glGetString"),
                    gl_tex_sub_image_2d: sym(gles, c"glTexSubImage2D"),
                })
            }
        }
    }

    static SLINT_GL_ERR: AtomicU32 = AtomicU32::new(0);
    static mut REAL_GL_GET_ERROR: Option<unsafe extern "C" fn() -> c_uint> = None;
    static SLINT_GL_TEX_SUB_IMAGE_CALLS: AtomicU32 = AtomicU32::new(0);
    static SLINT_GL_TEX_SUB_IMAGE_LOG: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    static mut REAL_GL_TEX_SUB_IMAGE_2D: Option<
        unsafe extern "C" fn(
            c_uint,
            c_int,
            c_int,
            c_int,
            c_int,
            c_int,
            c_uint,
            c_uint,
            *const c_void,
        ),
    > = None;

    unsafe extern "C" fn slint_checked_gl_get_error() -> c_uint {
        let err = unsafe { (REAL_GL_GET_ERROR.unwrap())() };
        if err != 0 {
            let _ = SLINT_GL_ERR.compare_exchange(0, err, Ordering::SeqCst, Ordering::SeqCst);
        }
        err
    }

    #[allow(clippy::too_many_arguments)]
    unsafe extern "C" fn slint_counted_gl_tex_sub_image_2d(
        target: c_uint,
        level: c_int,
        xoffset: c_int,
        yoffset: c_int,
        width: c_int,
        height: c_int,
        format: c_uint,
        ty: c_uint,
        pixels: *const c_void,
    ) {
        SLINT_GL_TEX_SUB_IMAGE_CALLS.fetch_add(1, Ordering::SeqCst);
        if SLINT_GL_TEX_SUB_IMAGE_LOG.load(Ordering::Relaxed) {
            eprintln!(
                "glTexSubImage2D(x={xoffset}, y={yoffset}, w={width}, h={height}, fmt=0x{format:04x})"
            );
        }
        unsafe {
            (REAL_GL_TEX_SUB_IMAGE_2D.unwrap())(
                target, level, xoffset, yoffset, width, height, format, ty, pixels,
            );
        }
    }

    struct MesaSurfacelessContext {
        api: Arc<DynEgl>,
        dpy: *mut c_void,
        cfg: *mut c_void,
        surf: Cell<*mut c_void>,
        ctx: *mut c_void,
    }

    impl MesaSurfacelessContext {
        fn new(api: Arc<DynEgl>) -> Self {
            unsafe {
                let dpy = (api.egl_get_platform_display)(
                    EGL_PLATFORM_SURFACELESS_MESA,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                );
                assert!(!dpy.is_null(), "eglGetPlatformDisplay failed");
                let (mut maj, mut min) = (0, 0);
                assert_eq!((api.egl_initialize)(dpy, &mut maj, &mut min), EGL_TRUE);
                assert_eq!((api.egl_bind_api)(EGL_OPENGL_ES_API), EGL_TRUE);

                let cfg_attribs = [
                    EGL_SURFACE_TYPE,
                    EGL_PBUFFER_BIT,
                    EGL_RENDERABLE_TYPE,
                    EGL_OPENGL_ES3_BIT,
                    EGL_RED_SIZE,
                    8,
                    EGL_GREEN_SIZE,
                    8,
                    EGL_BLUE_SIZE,
                    8,
                    EGL_ALPHA_SIZE,
                    8,
                    EGL_DEPTH_SIZE,
                    24,
                    EGL_STENCIL_SIZE,
                    8,
                    EGL_NONE,
                ];
                let mut cfg = std::ptr::null_mut();
                let mut num_cfg = 0;
                assert_eq!(
                    (api.egl_choose_config)(dpy, cfg_attribs.as_ptr(), &mut cfg, 1, &mut num_cfg),
                    EGL_TRUE
                );
                assert!(num_cfg >= 1);

                let ctx_32 = [
                    EGL_CONTEXT_MAJOR_VERSION,
                    3,
                    EGL_CONTEXT_MINOR_VERSION,
                    2,
                    EGL_NONE,
                ];
                let mut ctx = (api.egl_create_context)(
                    dpy,
                    cfg,
                    std::ptr::null_mut(),
                    ctx_32.as_ptr(),
                );
                if ctx.is_null() {
                    let ctx_30 = [
                        EGL_CONTEXT_MAJOR_VERSION,
                        3,
                        EGL_CONTEXT_MINOR_VERSION,
                        0,
                        EGL_NONE,
                    ];
                    ctx = (api.egl_create_context)(
                        dpy,
                        cfg,
                        std::ptr::null_mut(),
                        ctx_30.as_ptr(),
                    );
                }
                assert!(!ctx.is_null(), "eglCreateContext(GLES 3.x) failed");

                let pbuf_attribs = [
                    EGL_WIDTH,
                    WIDTH as c_int,
                    EGL_HEIGHT,
                    HEIGHT as c_int,
                    EGL_NONE,
                ];
                let surf = (api.egl_create_pbuffer_surface)(dpy, cfg, pbuf_attribs.as_ptr());
                assert!(!surf.is_null(), "eglCreatePbufferSurface failed");
                assert_eq!((api.egl_make_current)(dpy, surf, surf, ctx), EGL_TRUE);

                REAL_GL_GET_ERROR = Some(api.gl_get_error);
                REAL_GL_TEX_SUB_IMAGE_2D = Some(api.gl_tex_sub_image_2d);

                Self {
                    api,
                    dpy,
                    cfg,
                    surf: Cell::new(surf),
                    ctx,
                }
            }
        }
    }

    impl Drop for MesaSurfacelessContext {
        fn drop(&mut self) {
            unsafe {
                (self.api.egl_make_current)(
                    self.dpy,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
                (self.api.egl_destroy_surface)(self.dpy, self.surf.get());
                (self.api.egl_destroy_context)(self.dpy, self.ctx);
                (self.api.egl_terminate)(self.dpy);
            }
        }
    }

    unsafe impl OpenGLInterface for MesaSurfacelessContext {
        fn ensure_current(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            let surf = self.surf.get();
            let ok = unsafe { (self.api.egl_make_current)(self.dpy, surf, surf, self.ctx) };
            if ok != EGL_TRUE {
                return Err("eglMakeCurrent failed".into());
            }
            Ok(())
        }

        fn swap_buffers(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            Ok(())
        }

        fn resize(
            &self,
            width: NonZeroU32,
            height: NonZeroU32,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            unsafe {
                let pbuf_attribs = [
                    EGL_WIDTH,
                    width.get() as c_int,
                    EGL_HEIGHT,
                    height.get() as c_int,
                    EGL_NONE,
                ];
                let new_surf =
                    (self.api.egl_create_pbuffer_surface)(self.dpy, self.cfg, pbuf_attribs.as_ptr());
                if new_surf.is_null() {
                    return Err("eglCreatePbufferSurface failed on resize".into());
                }
                let ok =
                    (self.api.egl_make_current)(self.dpy, new_surf, new_surf, self.ctx);
                if ok != EGL_TRUE {
                    (self.api.egl_destroy_surface)(self.dpy, new_surf);
                    return Err("eglMakeCurrent failed on resize".into());
                }
                let old_surf = self.surf.replace(new_surf);
                (self.api.egl_destroy_surface)(self.dpy, old_surf);
            }
            Ok(())
        }

        fn get_proc_address(&self, name: &CStr) -> *const c_void {
            if name.to_bytes() == b"glGetError" {
                slint_checked_gl_get_error as *const c_void
            } else if name.to_bytes() == b"glTexSubImage2D" {
                slint_counted_gl_tex_sub_image_2d as *const c_void
            } else {
                unsafe { (self.api.egl_get_proc_address)(name.as_ptr()) }
            }
        }
    }

    struct MesaWindowAdapter {
        window: slint::Window,
        renderer: FemtoVGRenderer,
        size: Cell<PhysicalSize>,
        redraw_requested: Cell<bool>,
    }

    impl WindowAdapter for MesaWindowAdapter {
        fn window(&self) -> &slint::Window {
            &self.window
        }

        fn size(&self) -> PhysicalSize {
            self.size.get()
        }

        fn set_size(&self, size: slint::WindowSize) {
            let phys = size.to_physical(1.0);
            self.size.set(phys);
            self.window
                .dispatch_event(slint::platform::WindowEvent::Resized {
                    size: phys.to_logical(1.0),
                });
        }

        fn renderer(&self) -> &dyn Renderer {
            &self.renderer
        }

        fn request_redraw(&self) {
            self.redraw_requested.set(true);
        }
    }

    struct MesaPlatform {
        adapter: RefCell<Option<Rc<MesaWindowAdapter>>>,
        api: Arc<DynEgl>,
    }

    impl Platform for MesaPlatform {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
            let ctx = MesaSurfacelessContext::new(Arc::clone(&self.api));
            let ver_ptr = unsafe { (self.api.gl_get_string)(GL_VERSION) };
            let ver = unsafe { CStr::from_ptr(ver_ptr.cast::<c_char>()) }.to_string_lossy();
            let ren_ptr = unsafe { (self.api.gl_get_string)(GL_RENDERER) };
            let ren = unsafe { CStr::from_ptr(ren_ptr.cast::<c_char>()) }.to_string_lossy();
            println!("Slint FemtoVGRenderer Mesa GL_VERSION={ver} GL_RENDERER={ren}");
            assert!(
                ver.starts_with("OpenGL ES 3."),
                "expected OpenGL ES 3.x, got {ver}"
            );

            let renderer = FemtoVGRenderer::new(ctx)?;
            let adapter = Rc::<MesaWindowAdapter>::new_cyclic(|weak| MesaWindowAdapter {
                window: slint::Window::new(weak.clone()),
                renderer,
                size: Cell::new(PhysicalSize::new(WIDTH, HEIGHT)),
                redraw_requested: Cell::new(true),
            });
            *self.adapter.borrow_mut() = Some(Rc::clone(&adapter));
            Ok(adapter)
        }
    }

    #[test]
    fn slint_femtovg_mesa_gles3_parity() {
        let Some(api) = DynEgl::load() else {
            eprintln!("skipping slint_femtovg_mesa_gles3_parity: libEGL.so.1/libGLESv2.so.2 absent");
            return;
        };
        // Only run automatically when surfaceless Mesa is requested or inside CI/container.
        if std::env::var_os("EGL_PLATFORM").is_none()
            && std::env::var_os("QUACK_MESA_GLES3").is_none()
        {
            // Probe surfaceless display; skip cleanly if no headless EGL display exists on host.
            let dpy = unsafe {
                (api.egl_get_platform_display)(
                    EGL_PLATFORM_SURFACELESS_MESA,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                )
            };
            if dpy.is_null() {
                eprintln!("skipping slint_femtovg_mesa_gles3_parity: no surfaceless EGL display");
                return;
            }
        }

        let api = Arc::new(api);
        slint::platform::set_platform(Box::new(MesaPlatform {
            adapter: RefCell::new(None),
            api: Arc::clone(&api),
        }))
        .expect("set_platform");

        let screen = <quack::ui::gpu::CompanionWindow as Screen>::create()
            .expect("CompanionWindow::create()");
        screen.set_gpu_renderer(true);

        let t0 = Instant::now();
        let snap = screen
            .window()
            .take_snapshot()
            .expect("Slint FemtoVGRenderer take_snapshot() on Mesa GLES 3.2");
        let render_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let direct_err = unsafe { (api.gl_get_error)() };
        let intercepted_err = SLINT_GL_ERR.swap(0, Ordering::SeqCst);
        assert_eq!(direct_err, 0, "glGetError() non-zero: 0x{direct_err:04x}");
        assert_eq!(
            intercepted_err, 0,
            "femtovg-internal glGetError() non-zero: 0x{intercepted_err:04x}"
        );

        assert_eq!((snap.width(), snap.height()), (WIDTH, HEIGHT));
        let non_black = snap
            .as_slice()
            .iter()
            .filter(|p| p.r > 0 || p.g > 0 || p.b > 0)
            .count();
        assert!(
            non_black > 1000,
            "expected CompanionWindow GPU snapshot to contain rendered pixels, got {non_black}"
        );
        println!(
            "Slint CompanionWindow FemtoVGRenderer snapshot OK: {}x{}, non_black={}, render={render_ms:.2}ms",
            snap.width(),
            snap.height(),
            non_black
        );

        // Slider drag regression check (unrotated orient-stage -> Rasterization::Atlas):
        // pre-warmed ASCII tabular digits must prevent busy glyph-atlas glTexSubImage2D
        // uploads across subsequent percentage updates.
        Screen::set_still(&screen, true);
        Screen::set_night(&screen, false, "", false);
        Screen::set_page(&screen, "home");
        Screen::set_state(&screen, "home");
        screen.set_brightness_auto(false);
        screen.set_brightness(90);
        Screen::set_volume_level(&screen, 30);
        screen.set_control_open(true);
        SLINT_GL_TEX_SUB_IMAGE_CALLS.store(0, Ordering::SeqCst);
        let _warm_tray = screen
            .window()
            .take_snapshot()
            .expect("warm control tray snapshot");
        let warm_uploads = SLINT_GL_TEX_SUB_IMAGE_CALLS.swap(0, Ordering::SeqCst);
        assert!(
            warm_uploads > 0,
            "expected warm control tray render to populate glyph atlas via glTexSubImage2D"
        );

        SLINT_GL_TEX_SUB_IMAGE_LOG.store(true, Ordering::SeqCst);
        for level in [89, 84, 76, 65, 52, 41, 27, 18] {
            screen.set_brightness(level);
            let _snap = screen
                .window()
                .take_snapshot()
                .expect("brightness slider sweep snapshot");
        }
        for level in [47_u8, 62, 85] {
            Screen::set_volume_level(&screen, level);
            let _snap = screen
                .window()
                .take_snapshot()
                .expect("volume slider sweep snapshot");
        }
        SLINT_GL_TEX_SUB_IMAGE_LOG.store(false, Ordering::SeqCst);

        let subimage_calls = SLINT_GL_TEX_SUB_IMAGE_CALLS.load(Ordering::SeqCst);
        let direct_err_tray = unsafe { (api.gl_get_error)() };
        let intercepted_err_tray = SLINT_GL_ERR.swap(0, Ordering::SeqCst);
        assert_eq!(
            subimage_calls, 0,
            "expected zero glTexSubImage2D calls during slider sweep after ASCII digit pre-warm, got {subimage_calls}"
        );
        assert_eq!(
            direct_err_tray, 0,
            "slider sweep glGetError() non-zero: 0x{direct_err_tray:04x}"
        );
        assert_eq!(
            intercepted_err_tray, 0,
            "slider sweep femtovg glGetError() non-zero: 0x{intercepted_err_tray:04x}"
        );
        println!(
            "GPU slider sweep zero-upload parity OK: warm_uploads={warm_uploads}, 11 percentage updates triggered 0 glTexSubImage2D calls"
        );
        screen.set_control_open(false);

        // Live GPU asymmetric corner marker rotation physics verification across 270° -> 0° and 0° -> 270°
        // (exercises real FemtoVGRenderer `transform-rotation` and `transform-scale`).
        use quack::ui::orientation::signed_rotation_delta_deg;
        use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

        fn corner_marker_image(w: u32, h: u32, rx: u32, ry: u32, size: u32) -> Image {
            let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
            let px = buf.make_mut_slice();
            px.fill(Rgba8Pixel::new(0, 0, 0, 255));
            for y in ry..(ry + size).min(h) {
                for x in rx..(rx + size).min(w) {
                    px[(y * w + x) as usize] = Rgba8Pixel::new(255, 24, 24, 255);
                }
            }
            Image::from_rgba8(buf)
        }

        fn red_marker_centroid(buf: &SharedPixelBuffer<Rgba8Pixel>) -> (f64, f64, usize) {
            let w = buf.width() as usize;
            let h = buf.height() as usize;
            let slice = buf.as_slice();
            let mut sx = 0.0_f64;
            let mut sy = 0.0_f64;
            let mut n = 0usize;
            for y in 0..h {
                for x in 0..w {
                    let p = slice[y * w + x];
                    if p.r >= 20 && p.r > p.g.saturating_add(14) && p.r > p.b.saturating_add(14) {
                        sx += x as f64;
                        sy += y as f64;
                        n += 1;
                    }
                }
            }
            assert!(n > 500, "expected visible GPU red corner marker pixels, got {n}");
            (sx / n as f64, sy / n as f64, n)
        }

        Screen::set_still(&screen, false);
        Screen::set_night(&screen, false, "", false);
        Screen::set_page(&screen, "home");
        Screen::set_state(&screen, "home");
        Screen::set_sounds_controls_visible(&screen, false);

        // 1. 270° -> 0° (landscape -> portrait): delta = +90 -> orient-tilt = -9.9° (CCW).
        // Marker at (80..200, 80..200) -> unrotated scaled centroid (166, 190); CCW moves LEFT + DOWN.
        let delta_l2p = signed_rotation_delta_deg(270, 0);
        assert_eq!(delta_l2p, 90);
        Screen::set_sounds_fullbleed(
            &screen,
            "Marker",
            "",
            corner_marker_image(800, 1280, 80, 80, 120),
            false,
            "",
        );
        Screen::set_orient_delta_deg(&screen, delta_l2p);
        screen.window().set_size(PhysicalSize::new(800, 1280));
        let snap_l2p = screen
            .window()
            .take_snapshot()
            .expect("GPU 270->0 rotated snapshot");
        assert_eq!((snap_l2p.width(), snap_l2p.height()), (800, 1280));
        let (cx_l2p, cy_l2p, _) = red_marker_centroid(&snap_l2p);
        assert!(
            cx_l2p < 130.0 && cy_l2p > 215.0,
            "GPU 270°->0° corner marker must rotate CCW (left+down of 166,190), got ({cx_l2p:.1}, {cy_l2p:.1})"
        );

        // 2. 0° -> 270° (portrait -> landscape): delta = -90 -> orient-tilt = +9.9° (CW).
        // Marker at (140..260, 80..200) -> unrotated scaled centroid (244, 166); CW moves RIGHT + UP.
        let delta_p2l = signed_rotation_delta_deg(0, 270);
        assert_eq!(delta_p2l, -90);
        Screen::set_sounds_fullbleed(
            &screen,
            "Marker",
            "",
            corner_marker_image(1280, 800, 140, 80, 120),
            false,
            "",
        );
        Screen::set_orient_delta_deg(&screen, delta_p2l);
        screen.window().set_size(PhysicalSize::new(1280, 800));
        let snap_p2l = screen
            .window()
            .take_snapshot()
            .expect("GPU 0->270 rotated snapshot");
        assert_eq!((snap_p2l.width(), snap_p2l.height()), (1280, 800));
        let (cx_p2l, cy_p2l, _) = red_marker_centroid(&snap_p2l);
        assert!(
            cx_p2l > 268.0 && cy_p2l < 135.0,
            "GPU 0°->270° corner marker must rotate CW (right+up of 244,166), got ({cx_p2l:.1}, {cy_p2l:.1})"
        );

        let direct_err2 = unsafe { (api.gl_get_error)() };
        let intercepted_err2 = SLINT_GL_ERR.swap(0, Ordering::SeqCst);
        assert_eq!(direct_err2, 0, "post-rotation glGetError() non-zero: 0x{direct_err2:04x}");
        assert_eq!(
            intercepted_err2, 0,
            "post-rotation femtovg glGetError() non-zero: 0x{intercepted_err2:04x}"
        );
        println!(
            "GPU orientation asymmetric corner marker OK: 270->0=({cx_l2p:.1},{cy_l2p:.1}) CCW, 0->270=({cx_p2l:.1},{cy_p2l:.1}) CW"
        );

        // Live GPU 2.5D horizontal card-flip parity & resting-cost check (Voice -> Sound + A -> B)
        // in both Landscape (1280x800) and Portrait (800x1280).
        fn solid_img(w: u32, h: u32, rgb: [u8; 3]) -> Image {
            let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
            buf.make_mut_slice().fill(Rgba8Pixel::new(rgb[0], rgb[1], rgb[2], 255));
            Image::from_rgba8(buf)
        }
        fn citrus_bg_count(buf: &SharedPixelBuffer<Rgba8Pixel>) -> usize {
            buf.as_slice()
                .iter()
                .filter(|p| p.r.abs_diff(36) <= 4 && p.g.abs_diff(33) <= 4 && p.b.abs_diff(30) <= 4)
                .count()
        }
        fn green_count(buf: &SharedPixelBuffer<Rgba8Pixel>) -> usize {
            buf.as_slice()
                .iter()
                .filter(|p| p.g >= 150 && p.r <= 90 && p.b <= 110)
                .count()
        }

        for (label, (w_px, h_px)) in [("landscape", (1280u32, 800u32)), ("portrait", (800u32, 1280u32))] {
            Screen::set_still(&screen, true);
            Screen::clear_sounds_fullbleed(&screen);
            Screen::set_page(&screen, "home");
            Screen::set_state(&screen, "speaking");
            screen.window().set_size(PhysicalSize::new(w_px, h_px));
            slint::platform::update_timers_and_animations();
            let _ = screen.window().take_snapshot().expect("gpu voice settle");

            Screen::set_still(&screen, false);
            slint::platform::update_timers_and_animations();
            Screen::set_sounds_visual_key(&screen, &format!("cow|{label}|v1"));
            Screen::set_sounds_fullbleed(
                &screen,
                "Cow",
                "",
                solid_img(640, 400, [30, 200, 60]),
                false,
                "",
            );
            // Flush changed sounds-live -> 4ms kick -> sample mid-turn GPU foreshortening (~130ms).
            slint::platform::update_timers_and_animations();
            std::thread::sleep(std::time::Duration::from_millis(16));
            slint::platform::update_timers_and_animations();
            std::thread::sleep(std::time::Duration::from_millis(115));
            slint::platform::update_timers_and_animations();
            let t0 = std::time::Instant::now();
            let mid_snap = screen.window().take_snapshot().expect("gpu mid-flip frame");
            let max_flip_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let gpu_table_px = citrus_bg_count(&mid_snap);
            assert!(
                gpu_table_px > 20_000,
                "GPU {label}: expected foreshortened card over Theme.screen-bg table during flip (table_px={gpu_table_px})"
            );
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while !Screen::is_transitions_settled(&screen) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
                slint::platform::update_timers_and_animations();
            }
            assert!(
                Screen::is_transitions_settled(&screen),
                "GPU {label}: card flip must settle cleanly"
            );
            let t_rest = std::time::Instant::now();
            let rest_snap = screen.window().take_snapshot().expect("gpu resting sound");
            let rest_ms = t_rest.elapsed().as_secs_f64() * 1000.0;
            assert!(
                green_count(&rest_snap) > 200_000,
                "GPU {label}: settled card must render full-bleed artwork"
            );

            // Also verify Sound A -> Sound B swap flip on real Mesa GLES3 (same title, new key).
            slint::platform::update_timers_and_animations();
            Screen::set_sounds_fullbleed(
                &screen,
                "Cow",
                "",
                solid_img(640, 400, [40, 120, 230]),
                false,
                "",
            );
            Screen::set_sounds_visual_key(&screen, &format!("cow|{label}|v2"));
            slint::platform::update_timers_and_animations();
            std::thread::sleep(std::time::Duration::from_millis(16));
            slint::platform::update_timers_and_animations();
            std::thread::sleep(std::time::Duration::from_millis(95));
            slint::platform::update_timers_and_animations();
            let swap_snap = screen.window().take_snapshot().expect("gpu swap mid-flip");
            let swap_table_px = citrus_bg_count(&swap_snap);
            assert!(
                swap_table_px > 15_000,
                "GPU {label}: A->B swap must show foreshortened card over Theme.screen-bg table (table_px={swap_table_px})"
            );
            let swap_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while !Screen::is_transitions_settled(&screen) && std::time::Instant::now() < swap_deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
                slint::platform::update_timers_and_animations();
            }
            assert!(
                Screen::is_transitions_settled(&screen),
                "GPU {label}: A->B card flip must settle cleanly"
            );

            let flip_gl_err = unsafe { (api.gl_get_error)() };
            let flip_slint_err = SLINT_GL_ERR.swap(0, Ordering::SeqCst);
            assert_eq!(flip_gl_err, 0, "GPU {label}: card-flip glGetError()=0x{flip_gl_err:04x}");
            assert_eq!(flip_slint_err, 0, "GPU {label}: card-flip femtovg glGetError()=0x{flip_slint_err:04x}");
            println!(
                "GPU card-flip {label} OK: llvmpipe_max_flip={max_flip_ms:.1}ms llvmpipe_rest={rest_ms:.1}ms swap_table={swap_table_px}px gl_err=0"
            );
        }
    }
}
