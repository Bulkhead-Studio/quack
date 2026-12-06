use std::{collections::HashMap, mem, rc::Rc};

#[cfg(not(target_arch = "wasm32"))]
use std::ffi::c_void;

#[cfg(all(feature = "glutin", not(target_arch = "wasm32")))]
use glutin::display::GlDisplay;

use fnv::FnvHashMap;
use imgref::ImgVec;
use rgb::RGBA8;

use crate::{
    renderer::{GlyphTexture, ImageId, Vertex},
    BlendFactor, Color, CompositeOperationState, ErrorKind, FillRule, ImageFilter, ImageFlags, ImageInfo,
    ImageSource, ImageStore, PixelFormat, Scissor, Transform2D,
};

#[cfg(feature = "quack-qa-render-detail")]
use crate::quack_qa_render::{self as render_qa, Counter, Measure, SlowestCommand, Span};

use glow::HasContext;

use super::{Command, CommandType, Params, RenderTarget, Renderer, ShaderType, SurfacelessRenderer};

mod program;
use program::MainProgram;

mod gl_texture;
use gl_texture::GlTexture;

mod framebuffer;
use framebuffer::Framebuffer;

mod uniform_array;
use uniform_array::UniformArray;

const VERTEX_RING_LEN: usize = 4;
const INITIAL_VERTEX_BUFFER_BYTES: usize = 256 * 1024;

/// Represents an OpenGL renderer.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug)]
pub struct OpenGl {
    debug: bool,
    antialias: bool,
    is_opengles_2_0: bool,
    supports_invalidate_framebuffer: bool,
    view: [f32; 2],
    screen_view: [f32; 2],
    // All types of the vertex/fragment shader, indexed by shader_type when has_glyph_texture is true
    main_programs_with_glyph_texture: [Option<MainProgram>; 11],
    // Same shader programs but with has_glyph_texture being false
    main_programs_without_glyph_texture: [Option<MainProgram>; 11],
    current_program: u8,
    current_program_needs_glyph_texture: bool,
    cached_blend: Option<CompositeOperationState>,
    cached_tex0: Option<(u32, Option<<glow::Context as glow::HasContext>::Texture>)>,
    cached_tex1: Option<Option<<glow::Context as glow::HasContext>::Texture>>,
    active_tex_unit: Option<u32>,
    vert_arr: Option<<glow::Context as glow::HasContext>::VertexArray>,
    vert_buffs: [Option<<glow::Context as glow::HasContext>::Buffer>; VERTEX_RING_LEN],
    vert_buff_caps: [usize; VERTEX_RING_LEN],
    vert_buff_cursor: usize,
    framebuffers: FnvHashMap<ImageId, Result<Framebuffer, ErrorKind>>,
    context: Rc<glow::Context>,
    screen_target: Option<Framebuffer>,
    current_render_target: RenderTarget,
}

impl OpenGl {
    /// Creates a new OpenGL renderer from a function loader.
    ///
    /// # Safety
    /// This function is unsafe because it requires a function loader that can load OpenGL functions
    /// and create a valid OpenGL context.
    #[cfg(not(target_arch = "wasm32"))]
    pub unsafe fn new_from_function<F>(load_fn: F) -> Result<Self, ErrorKind>
    where
        F: FnMut(&str) -> *const c_void,
    {
        let context = glow::Context::from_loader_function(load_fn);
        let version = context.get_parameter_string(glow::VERSION);
        let is_opengles_2_0 = version.starts_with("OpenGL ES 2.");
        Self::new_from_context(context, is_opengles_2_0)
    }

    /// Creates a new OpenGL renderer from a function loader that takes C-style strings.
    ///
    /// # Safety
    /// This function is unsafe because it requires a function loader that can load OpenGL functions
    /// and create a valid OpenGL context.
    #[cfg(not(target_arch = "wasm32"))]
    pub unsafe fn new_from_function_cstr<F>(load_fn: F) -> Result<Self, ErrorKind>
    where
        F: FnMut(&std::ffi::CStr) -> *const c_void,
    {
        let context = glow::Context::from_loader_function_cstr(load_fn);
        let version = context.get_parameter_string(glow::VERSION);
        let is_opengles_2_0 = version.starts_with("OpenGL ES 2.");
        Self::new_from_context(context, is_opengles_2_0)
    }

    /// Creates a new OpenGL renderer from a Glutin display.
    #[cfg(all(feature = "glutin", not(target_arch = "wasm32")))]
    pub fn new_from_glutin_display(display: &impl GlDisplay) -> Result<Self, ErrorKind> {
        unsafe { OpenGl::new_from_function_cstr(|s| display.get_proc_address(s).cast()) }
    }

    /// Creates a new OpenGL renderer from an HTML canvas element in a WASM32 target.
    #[cfg(target_arch = "wasm32")]
    pub fn new_from_html_canvas(canvas: &web_sys::HtmlCanvasElement) -> Result<Self, ErrorKind> {
        let attrs = web_sys::WebGlContextAttributes::new();
        attrs.set_stencil(true);
        attrs.set_antialias(false);

        use wasm_bindgen::JsCast;
        let webgl2_context = match canvas.get_context_with_context_options("webgl2", &attrs) {
            Ok(Some(context)) => context.dyn_into::<web_sys::WebGl2RenderingContext>().unwrap(),
            _ => {
                return Err(ErrorKind::GeneralError(
                    "Canvas::getContext failed to retrieve WebGL 2 context".to_owned(),
                ))
            }
        };

        let context = glow::Context::from_webgl2_context(webgl2_context);
        Self::new_from_context(context, true)
    }

    const DEFAULT_SHADER: ShaderType = ShaderType::FillColor;
    const EAGER_SHADERS_WITHOUT_GLYPH: [ShaderType; 3] =
        [ShaderType::FillColor, ShaderType::FillImage, ShaderType::Stencil];
    const EAGER_SHADERS_WITH_GLYPH: [ShaderType; 2] = [ShaderType::FillColor, ShaderType::FillImage];

    fn detect_invalidate_framebuffer(
        is_opengles_2_0: bool,
        version: &glow::Version,
        has_arb_invalidate_subdata: bool,
    ) -> bool {
        if is_opengles_2_0 {
            return false;
        }
        if version.is_embedded {
            version.major >= 3
        } else {
            version.major > 4 || (version.major == 4 && version.minor >= 3) || has_arb_invalidate_subdata
        }
    }

    fn invalidate_attachments_for_target(
        target: RenderTarget,
        has_external_screen_target: bool,
    ) -> &'static [u32] {
        match (target, has_external_screen_target) {
            // Per Khronos OpenGL ES 3.0 §4.5, default framebuffer 0 uses DEPTH/STENCIL (never *_ATTACHMENT).
            (RenderTarget::Screen, false) => &[glow::DEPTH, glow::STENCIL],
            // External FBO passed via set_screen_target() has depth + stencil attachments.
            (RenderTarget::Screen, true) => &[glow::DEPTH_ATTACHMENT, glow::STENCIL_ATTACHMENT],
            // FemtoVG offscreen image FBOs attach only color + STENCIL_ATTACHMENT (framebuffer.rs).
            (RenderTarget::Image(_), _) => &[glow::STENCIL_ATTACHMENT],
        }
    }

    fn invalidate_ephemeral_attachments(&self) {
        if !self.supports_invalidate_framebuffer {
            return;
        }
        #[cfg(feature = "quack-qa-render-detail")]
        let _cpu = Measure::new(Span::InvalidateFb);
        let attachments = Self::invalidate_attachments_for_target(
            self.current_render_target,
            self.screen_target.is_some(),
        );
        unsafe {
            self.context.invalidate_framebuffer(glow::FRAMEBUFFER, attachments);
        }
    }

    fn reset_state_cache(&mut self) {
        self.cached_blend = None;
        self.cached_tex0 = None;
        self.cached_tex1 = None;
        self.active_tex_unit = None;
    }

    fn invalidate_texture_cache(&mut self) {
        self.cached_tex0 = None;
        self.cached_tex1 = None;
    }

    fn set_active_texture(&mut self, unit: u32) {
        if self.active_tex_unit != Some(unit) {
            unsafe {
                self.context.active_texture(unit);
            }
            self.active_tex_unit = Some(unit);
        }
    }

    fn new_from_context(context: glow::Context, is_opengles_2_0: bool) -> Result<Self, ErrorKind> {
        let debug = cfg!(debug_assertions);
        let antialias = true;

        let version = context.version();
        let has_arb_invalidate = context.supported_extensions().contains("GL_ARB_invalidate_subdata");
        let supports_invalidate_framebuffer =
            Self::detect_invalidate_framebuffer(is_opengles_2_0, version, has_arb_invalidate);

        let context = Rc::new(context);

        let mut main_programs_with_glyph_texture: [Option<MainProgram>; 11] = std::array::from_fn(|_| None);
        let mut main_programs_without_glyph_texture: [Option<MainProgram>; 11] = std::array::from_fn(|_| None);

        for shader_type in Self::EAGER_SHADERS_WITHOUT_GLYPH {
            main_programs_without_glyph_texture[shader_type.to_u8() as usize] =
                Some(MainProgram::new(&context, antialias, shader_type, false)?);
        }
        for shader_type in Self::EAGER_SHADERS_WITH_GLYPH {
            main_programs_with_glyph_texture[shader_type.to_u8() as usize] =
                Some(MainProgram::new(&context, antialias, shader_type, true)?);
        }

        let mut opengl = Self {
            debug,
            antialias,
            is_opengles_2_0,
            supports_invalidate_framebuffer,
            view: [0.0, 0.0],
            screen_view: [0.0, 0.0],
            main_programs_with_glyph_texture,
            main_programs_without_glyph_texture,
            current_program: Self::DEFAULT_SHADER.to_u8(),
            current_program_needs_glyph_texture: false,
            cached_blend: None,
            cached_tex0: None,
            cached_tex1: None,
            active_tex_unit: None,
            vert_arr: None,
            vert_buffs: [None; VERTEX_RING_LEN],
            vert_buff_caps: [0; VERTEX_RING_LEN],
            vert_buff_cursor: 0,
            framebuffers: HashMap::default(),
            context,
            screen_target: None,
            current_render_target: RenderTarget::Screen,
        };

        unsafe {
            opengl.vert_arr = opengl.context.create_vertex_array().ok();
            for slot in 0..VERTEX_RING_LEN {
                if let Ok(buf) = opengl.context.create_buffer() {
                    opengl.context.bind_buffer(glow::ARRAY_BUFFER, Some(buf));
                    opengl.context.buffer_data_size(
                        glow::ARRAY_BUFFER,
                        INITIAL_VERTEX_BUFFER_BYTES as i32,
                        glow::DYNAMIC_DRAW,
                    );
                    opengl.vert_buffs[slot] = Some(buf);
                    opengl.vert_buff_caps[slot] = INITIAL_VERTEX_BUFFER_BYTES;
                }
            }
            opengl.context.bind_buffer(glow::ARRAY_BUFFER, None);
        }

        opengl.warm_busy_subimage_blitter();

        Ok(opengl)
    }

    /// Checks if the renderer is using OpenGL ES.
    pub fn is_opengles(&self) -> bool {
        self.is_opengles_2_0
    }

    fn check_error(&self, label: &str) {
        if !self.debug {
            return;
        }

        let err = unsafe { self.context.get_error() };

        if err == glow::NO_ERROR {
            return;
        }

        let message = match err {
            glow::INVALID_ENUM => "Invalid enum",
            glow::INVALID_VALUE => "Invalid value",
            glow::INVALID_OPERATION => "Invalid operation",
            glow::OUT_OF_MEMORY => "Out of memory",
            glow::INVALID_FRAMEBUFFER_OPERATION => "Invalid framebuffer operation",
            _ => "Unknown error",
        };

        log::error!("({err}) Error on {label} - {message}");
    }

    fn gl_factor(factor: BlendFactor) -> u32 {
        match factor {
            BlendFactor::Zero => glow::ZERO,
            BlendFactor::One => glow::ONE,
            BlendFactor::SrcColor => glow::SRC_COLOR,
            BlendFactor::OneMinusSrcColor => glow::ONE_MINUS_SRC_COLOR,
            BlendFactor::DstColor => glow::DST_COLOR,
            BlendFactor::OneMinusDstColor => glow::ONE_MINUS_DST_COLOR,
            BlendFactor::SrcAlpha => glow::SRC_ALPHA,
            BlendFactor::OneMinusSrcAlpha => glow::ONE_MINUS_SRC_ALPHA,
            BlendFactor::DstAlpha => glow::DST_ALPHA,
            BlendFactor::OneMinusDstAlpha => glow::ONE_MINUS_DST_ALPHA,
            BlendFactor::SrcAlphaSaturate => glow::SRC_ALPHA_SATURATE,
        }
    }

    fn set_composite_operation(&mut self, blend_state: CompositeOperationState) {
        if self.cached_blend == Some(blend_state) {
            return;
        }
        unsafe {
            self.context.blend_func_separate(
                Self::gl_factor(blend_state.src_rgb),
                Self::gl_factor(blend_state.dst_rgb),
                Self::gl_factor(blend_state.src_alpha),
                Self::gl_factor(blend_state.dst_alpha),
            );
        }
        self.cached_blend = Some(blend_state);
    }

    fn convex_fill(&mut self, images: &ImageStore<GlTexture>, cmd: &Command, gpu_paint: &Params) {
        self.set_uniforms(images, gpu_paint, cmd.image, cmd.glyph_texture);

        for drawable in &cmd.drawables {
            if let Some((start, count)) = drawable.fill_verts {
                unsafe {
                    self.context.draw_arrays(glow::TRIANGLES, start as i32, count as i32);
                }
            }

            if let Some((start, count)) = drawable.stroke_verts {
                unsafe {
                    self.context
                        .draw_arrays(glow::TRIANGLE_STRIP, start as i32, count as i32);
                }
            }
        }

        self.check_error("convex_fill");
    }

    fn concave_fill(
        &mut self,
        images: &ImageStore<GlTexture>,
        cmd: &Command,
        stencil_paint: &Params,
        fill_paint: &Params,
    ) {
        unsafe {
            self.context.enable(glow::STENCIL_TEST);
            self.context.stencil_mask(0xff);
            self.context.stencil_func(glow::ALWAYS, 0, 0xff);
            self.context.color_mask(false, false, false, false);
            //glow::DepthMask(glow::FALSE);
        }

        self.set_uniforms(images, stencil_paint, None, GlyphTexture::None);

        unsafe {
            self.context
                .stencil_op_separate(glow::FRONT, glow::KEEP, glow::KEEP, glow::INCR_WRAP);
            self.context
                .stencil_op_separate(glow::BACK, glow::KEEP, glow::KEEP, glow::DECR_WRAP);
            self.context.disable(glow::CULL_FACE);
        }

        for drawable in &cmd.drawables {
            if let Some((start, count)) = drawable.fill_verts {
                unsafe {
                    self.context.draw_arrays(glow::TRIANGLES, start as i32, count as i32);
                }
            }
        }

        unsafe {
            self.context.enable(glow::CULL_FACE);
            // Draw anti-aliased pixels
            self.context.color_mask(true, true, true, true);
            //glow::DepthMask(glow::TRUE);
        }

        self.set_uniforms(images, fill_paint, cmd.image, cmd.glyph_texture);

        if self.antialias {
            unsafe {
                match cmd.fill_rule {
                    FillRule::NonZero => self.context.stencil_func(glow::EQUAL, 0x0, 0xff),
                    FillRule::EvenOdd => self.context.stencil_func(glow::EQUAL, 0x0, 0x1),
                }

                self.context.stencil_op(glow::KEEP, glow::KEEP, glow::KEEP);
            }

            // draw fringes
            for drawable in &cmd.drawables {
                if let Some((start, count)) = drawable.stroke_verts {
                    unsafe {
                        self.context
                            .draw_arrays(glow::TRIANGLE_STRIP, start as i32, count as i32);
                    }
                }
            }
        }

        unsafe {
            match cmd.fill_rule {
                FillRule::NonZero => self.context.stencil_func(glow::NOTEQUAL, 0x0, 0xff),
                FillRule::EvenOdd => self.context.stencil_func(glow::NOTEQUAL, 0x0, 0x1),
            }

            self.context.stencil_op(glow::ZERO, glow::ZERO, glow::ZERO);

            if let Some((start, count)) = cmd.triangles_verts {
                self.context
                    .draw_arrays(glow::TRIANGLE_STRIP, start as i32, count as i32);
            }

            self.context.disable(glow::STENCIL_TEST);
        }

        self.check_error("concave_fill");
    }

    fn stroke(&mut self, images: &ImageStore<GlTexture>, cmd: &Command, paint: &Params) {
        self.set_uniforms(images, paint, cmd.image, cmd.glyph_texture);

        for drawable in &cmd.drawables {
            if let Some((start, count)) = drawable.stroke_verts {
                unsafe {
                    self.context
                        .draw_arrays(glow::TRIANGLE_STRIP, start as i32, count as i32);
                }
            }
        }

        self.check_error("stroke");
    }

    fn stencil_stroke(&mut self, images: &ImageStore<GlTexture>, cmd: &Command, paint1: &Params, paint2: &Params) {
        unsafe {
            self.context.enable(glow::STENCIL_TEST);
            self.context.stencil_mask(0xff);

            // Fill the stroke base without overlap
            self.context.stencil_func(glow::EQUAL, 0x0, 0xff);
            self.context.stencil_op(glow::KEEP, glow::KEEP, glow::INCR);
        }

        self.set_uniforms(images, paint2, cmd.image, cmd.glyph_texture);

        for drawable in &cmd.drawables {
            if let Some((start, count)) = drawable.stroke_verts {
                unsafe {
                    self.context
                        .draw_arrays(glow::TRIANGLE_STRIP, start as i32, count as i32);
                }
            }
        }

        // Draw anti-aliased pixels.
        self.set_uniforms(images, paint1, cmd.image, cmd.glyph_texture);

        unsafe {
            self.context.stencil_func(glow::EQUAL, 0x0, 0xff);
            self.context.stencil_op(glow::KEEP, glow::KEEP, glow::KEEP);
        }

        for drawable in &cmd.drawables {
            if let Some((start, count)) = drawable.stroke_verts {
                unsafe {
                    self.context
                        .draw_arrays(glow::TRIANGLE_STRIP, start as i32, count as i32);
                }
            }
        }

        unsafe {
            // Clear stencil buffer.
            self.context.color_mask(false, false, false, false);
            self.context.stencil_func(glow::ALWAYS, 0x0, 0xff);
            self.context.stencil_op(glow::ZERO, glow::ZERO, glow::ZERO);
        }

        for drawable in &cmd.drawables {
            if let Some((start, count)) = drawable.stroke_verts {
                unsafe {
                    self.context
                        .draw_arrays(glow::TRIANGLE_STRIP, start as i32, count as i32);
                }
            }
        }

        unsafe {
            self.context.color_mask(true, true, true, true);
            self.context.disable(glow::STENCIL_TEST);
        }

        self.check_error("stencil_stroke");
    }

    fn triangles(&mut self, images: &ImageStore<GlTexture>, cmd: &Command, paint: &Params) {
        self.set_uniforms(images, paint, cmd.image, cmd.glyph_texture);

        if let Some((start, count)) = cmd.triangles_verts {
            unsafe {
                self.context.draw_arrays(glow::TRIANGLES, start as i32, count as i32);
            }
        }

        self.check_error("triangles");
    }

    fn set_uniforms(
        &mut self,
        images: &ImageStore<GlTexture>,
        paint: &Params,
        image_tex: Option<ImageId>,
        glyph_tex: GlyphTexture,
    ) {
        self.select_main_program(paint);
        let arr = UniformArray::from(paint);
        self.main_program().set_config(arr.as_slice());
        self.check_error("set_uniforms uniforms");

        let tex_info = image_tex.and_then(|id| images.get(id));
        let tex = tex_info.map(GlTexture::id);
        let is_external = tex_info.map(|t| t.external).unwrap_or(false);

        const TEXTURE_EXTERNAL_OES: u32 = 0x8D65;
        let target0 = if is_external {
            TEXTURE_EXTERNAL_OES
        } else {
            glow::TEXTURE_2D
        };

        if self.cached_tex0 != Some((target0, tex)) {
            self.set_active_texture(glow::TEXTURE0);
            unsafe {
                self.context.bind_texture(target0, tex);
            }
            self.cached_tex0 = Some((target0, tex));
        }

        let glyphtex = glyph_tex.image_id().and_then(|id| images.get(id).map(GlTexture::id));

        if self.cached_tex1 != Some(glyphtex) {
            self.set_active_texture(glow::TEXTURE0 + 1);
            unsafe {
                self.context.bind_texture(glow::TEXTURE_2D, glyphtex);
            }
            self.cached_tex1 = Some(glyphtex);
        }

        self.check_error("set_uniforms texture");
    }

    fn clear_rect(&self, x: u32, y: u32, width: u32, height: u32, color: Color) {
        unsafe {
            self.context.enable(glow::SCISSOR_TEST);
            self.context.scissor(
                x as i32,
                self.view[1] as i32 - (height as i32 + y as i32),
                width as i32,
                height as i32,
            );
            self.context.clear_color(color.r, color.g, color.b, color.a);
            self.context.clear(glow::COLOR_BUFFER_BIT | glow::STENCIL_BUFFER_BIT);
            self.context.disable(glow::SCISSOR_TEST);
        }
    }

    fn set_target(&mut self, images: &ImageStore<GlTexture>, target: RenderTarget) {
        if target != self.current_render_target
            && matches!(self.current_render_target, RenderTarget::Image(cur_id) if self.framebuffers.contains_key(&cur_id))
        {
            self.invalidate_ephemeral_attachments();
        }
        self.current_render_target = target;
        match (target, &self.screen_target) {
            (RenderTarget::Screen, None) => unsafe {
                Framebuffer::unbind(&self.context);
                self.view = self.screen_view;
                self.context.viewport(0, 0, self.view[0] as i32, self.view[1] as i32);
            },
            (RenderTarget::Screen, Some(framebuffer)) => {
                framebuffer.bind();
                self.view = self.screen_view;
                unsafe {
                    self.context.viewport(0, 0, self.view[0] as i32, self.view[1] as i32);
                }
            }
            (RenderTarget::Image(id), _) => {
                let context = self.context.clone();
                if let Some(texture) = images.get(id) {
                    if let Ok(fb) = self
                        .framebuffers
                        .entry(id)
                        .or_insert_with(|| {
                            #[cfg(feature = "quack-qa-render-detail")]
                            render_qa::increment(Counter::NewFramebuffers);
                            Framebuffer::new(&context, texture)
                        })
                    {
                        fb.bind();

                        self.view[0] = texture.info().width() as f32;
                        self.view[1] = texture.info().height() as f32;

                        unsafe {
                            self.context
                                .viewport(0, 0, texture.info().width() as i32, texture.info().height() as i32);
                        }
                    }
                }
            }
        }
    }

    /// Make the "Screen" `RenderTarget` actually render to a framebuffer object. This is useful when
    /// embedding femtovg into another program where final composition is handled by an external task.
    /// The given `framebuffer_object` must refer to a Framebuffer Object created on the current OpenGL
    /// Context, and must have a depth & stencil attachment.
    ///
    /// Pass `None` to clear any previous Framebuffer Object ID that was passed and target rendering to
    /// the default target (normally the window).
    pub fn set_screen_target(&mut self, framebuffer_object: Option<<glow::Context as glow::HasContext>::Framebuffer>) {
        match framebuffer_object {
            Some(fbo_id) => self.screen_target = Some(Framebuffer::from_external(&self.context, fbo_id)),
            None => self.screen_target = None,
        }
    }

    fn render_filtered_image(
        &mut self,
        images: &mut ImageStore<GlTexture>,
        cmd: Command,
        target_image: ImageId,
        filter: ImageFilter,
    ) {
        match filter {
            ImageFilter::GaussianBlur { sigma } => self.render_gaussian_blur(images, cmd, target_image, sigma),
            ImageFilter::ColorMatrix { matrix } => self.render_color_matrix(images, cmd, target_image, matrix),
        }
    }

    fn render_color_matrix(
        &mut self,
        images: &mut ImageStore<GlTexture>,
        cmd: Command,
        target_image: ImageId,
        matrix: [f32; 20],
    ) {
        let original_render_target = self.current_render_target;
        let source_image_info = images.get(cmd.image.unwrap()).unwrap().info();

        let image_paint = crate::Paint::image(
            cmd.image.unwrap(),
            0.,
            0.,
            source_image_info.width() as _,
            source_image_info.height() as _,
            0.,
            1.,
        );
        let mut params = Params::new(
            images,
            &Transform2D::default(),
            &image_paint.flavor,
            &GlyphTexture::default(),
            &Scissor::default(),
            0.,
            0.,
            0.,
        );
        params.shader_type = ShaderType::FilterImageColorMatrix;
        // The color matrix rides the scissor/paint-matrix uniform slots, which are
        // dead during a filter pass (no scissor, no paint gradient): frag[0..2]
        // hold the first 12 values, frag[3..4] the last 8, so no uniform-array
        // growth is needed. The shader reads them back as a row-major 4x5 matrix.
        params.scissor_mat.copy_from_slice(&matrix[..12]);
        params.paint_mat[..8].copy_from_slice(&matrix[12..20]);

        self.set_target(images, RenderTarget::Image(target_image));
        self.main_program().set_view(self.view);
        self.clear_rect(
            0,
            0,
            source_image_info.width() as _,
            source_image_info.height() as _,
            Color::rgbaf(0., 0., 0., 0.),
        );
        self.triangles(images, &cmd, &params);

        self.set_target(images, original_render_target);
        self.main_program().set_view(self.view);
    }

    fn render_gaussian_blur(
        &mut self,
        images: &mut ImageStore<GlTexture>,
        mut cmd: Command,
        target_image: ImageId,
        sigma: f32,
    ) {
        let original_render_target = self.current_render_target;

        // The filtering happens in two passes, first a horizontal blur and then the vertial blur. The
        // first pass therefore renders into an intermediate, temporarily allocated texture.

        let source_image_info = images.get(cmd.image.unwrap()).unwrap().info();

        let image_paint = crate::Paint::image(
            cmd.image.unwrap(),
            0.,
            0.,
            source_image_info.width() as _,
            source_image_info.height() as _,
            0.,
            1.,
        );
        let mut blur_params = Params::new(
            images,
            &Transform2D::default(),
            &image_paint.flavor,
            &GlyphTexture::default(),
            &Scissor::default(),
            0.,
            0.,
            0.,
        );
        blur_params.shader_type = ShaderType::FilterImage;

        let gauss_coeff_x = 1. / ((2. * std::f32::consts::PI).sqrt() * sigma);
        let gauss_coeff_y = f32::exp(-0.5 / (sigma * sigma));
        let gauss_coeff_z = gauss_coeff_y * gauss_coeff_y;

        blur_params.image_blur_filter_coeff[0] = gauss_coeff_x;
        blur_params.image_blur_filter_coeff[1] = gauss_coeff_y;
        blur_params.image_blur_filter_coeff[2] = gauss_coeff_z;

        blur_params.image_blur_filter_direction = [1.0, 0.0];

        // GLES 2.0 does not allow non-constant loop indices, so limit the standard devitation to allow for a upper fixed limit
        // on the number of iterations in the fragment shader.
        blur_params.image_blur_filter_sigma = sigma.min(8.);

        let horizontal_blur_buffer = images.alloc(self, source_image_info).unwrap();
        self.set_target(images, RenderTarget::Image(horizontal_blur_buffer));
        self.main_program().set_view(self.view);

        self.clear_rect(
            0,
            0,
            source_image_info.width() as _,
            source_image_info.height() as _,
            Color::rgbaf(0., 0., 0., 0.),
        );

        self.triangles(images, &cmd, &blur_params);

        self.set_target(images, RenderTarget::Image(target_image));
        self.main_program().set_view(self.view);

        self.clear_rect(
            0,
            0,
            source_image_info.width() as _,
            source_image_info.height() as _,
            Color::rgbaf(0., 0., 0., 0.),
        );

        blur_params.image_blur_filter_direction = [0.0, 1.0];

        cmd.image = Some(horizontal_blur_buffer);

        self.triangles(images, &cmd, &blur_params);

        images.remove(self, horizontal_blur_buffer);

        // restore previous render target and view
        self.set_target(images, original_render_target);
        self.main_program().set_view(self.view);
    }

    fn main_program(&self) -> &MainProgram {
        let programs = if self.current_program_needs_glyph_texture {
            &self.main_programs_with_glyph_texture
        } else {
            &self.main_programs_without_glyph_texture
        };
        programs[self.current_program as usize]
            .as_ref()
            .expect("internal error: invalid shader program selected for given paint")
    }

    fn ensure_program(&mut self, shader_type: ShaderType, with_glyph_texture: bool) -> &MainProgram {
        let idx = shader_type.to_u8() as usize;
        let programs = if with_glyph_texture {
            &mut self.main_programs_with_glyph_texture
        } else {
            &mut self.main_programs_without_glyph_texture
        };
        let antialias = self.antialias;
        let context = &self.context;
        programs[idx].get_or_insert_with(|| {
            #[cfg(feature = "quack-qa-render-detail")]
            let _cpu = Measure::new(Span::ShaderCompile);
            #[cfg(feature = "quack-qa-render-detail")]
            render_qa::increment(Counter::NewPrograms);
            MainProgram::new(context, antialias, shader_type, with_glyph_texture)
                .expect("internal error: failed to compile shader program")
        })
    }

    fn select_main_program(&mut self, params: &Params) {
        let program_index = params.shader_type.to_u8();
        let needs_glyph = params.uses_glyph_texture();
        if program_index != self.current_program || needs_glyph != self.current_program_needs_glyph_texture {
            self.current_program = program_index;
            self.current_program_needs_glyph_texture = needs_glyph;

            let view = self.view;
            let program = self.ensure_program(params.shader_type, needs_glyph);
            program.bind();
            // Bind the two uniform samplers to texture units
            program.set_tex(0);
            program.set_glyphtex(1);
            program.set_view(view);
        }
    }

    fn next_vertex_buffer_capacity(current_bytes: usize, required_bytes: usize) -> usize {
        let floor = INITIAL_VERTEX_BUFFER_BYTES.max(required_bytes);
        if current_bytes >= required_bytes {
            return current_bytes.max(INITIAL_VERTEX_BUFFER_BYTES);
        }
        floor.checked_next_power_of_two().unwrap_or(required_bytes)
    }

    // Pre-compile Mesa Freedreno's internal u_blitter shader/pipeline for busy
    // GL_RGBA8 glTexSubImage2D uploads using the pre-allocated VBO ring slot 0
    // (preserving its 256 KiB DYNAMIC_DRAW allocation via buffer_sub_data).
    fn warm_busy_subimage_blitter(&mut self) {
        let verts = [
            Vertex {
                x: 0.0,
                y: 0.0,
                u: 0.0,
                v: 0.0,
            },
            Vertex {
                x: 0.0,
                y: 64.0,
                u: 0.0,
                v: 1.0,
            },
            Vertex {
                x: 64.0,
                y: 0.0,
                u: 1.0,
                v: 0.0,
            },
        ];
        let (Some(vert_arr), Some(vert_buff)) = (self.vert_arr, self.vert_buffs[0]) else {
            return;
        };
        if self.vert_buff_caps[0] < mem::size_of_val(&verts) {
            return;
        }
        if self.main_programs_with_glyph_texture[ShaderType::FillColor.to_u8() as usize].is_none() {
            return;
        }

        let info = ImageInfo::new(ImageFlags::NEAREST, 64, 64, PixelFormat::Rgba8);
        let Ok(dst_tex) = GlTexture::new(&self.context, info, self.is_opengles_2_0) else {
            return;
        };
        let Ok(mut atlas_tex) = GlTexture::new(&self.context, info, self.is_opengles_2_0) else {
            dst_tex.delete(&self.context);
            return;
        };
        let Ok(fbo) = Framebuffer::new(&self.context, &dst_tex) else {
            atlas_tex.delete(&self.context);
            dst_tex.delete(&self.context);
            return;
        };

        let mut params = Params::default();
        params.shader_type = ShaderType::FillColor;
        params.glyph_texture_type = 1;
        params.inner_col = [1.0, 1.0, 1.0, 1.0];
        params.scissor_ext = [-1.0, -1.0];
        params.scissor_scale = [1.0, 1.0];
        params.stroke_thr = -1.0;
        let uniform_arr = UniformArray::from(&params);

        let vertex_size = mem::size_of::<Vertex>();
        fbo.bind();
        unsafe {
            self.context.viewport(0, 0, 64, 64);
            self.context.disable(glow::CULL_FACE);
            self.context.disable(glow::SCISSOR_TEST);
            self.context.disable(glow::DEPTH_TEST);
            self.context.disable(glow::STENCIL_TEST);
            self.context.disable(glow::BLEND);
        }

        {
            let program = self.main_programs_with_glyph_texture[ShaderType::FillColor.to_u8() as usize]
                .as_ref()
                .expect("FillColor+glyph shader checked above");
            program.bind();
            program.set_tex(0);
            program.set_glyphtex(1);
            program.set_view([64.0, 64.0]);
            program.set_config(uniform_arr.as_slice());

            unsafe {
                self.context.bind_vertex_array(Some(vert_arr));
                self.context.bind_buffer(glow::ARRAY_BUFFER, Some(vert_buff));
                self.context
                    .buffer_sub_data_u8_slice(glow::ARRAY_BUFFER, 0, verts.align_to().1);
                self.context.enable_vertex_attrib_array(0);
                self.context.enable_vertex_attrib_array(1);
                self.context
                    .vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, vertex_size as i32, 0);
                self.context.vertex_attrib_pointer_f32(
                    1,
                    2,
                    glow::FLOAT,
                    false,
                    vertex_size as i32,
                    2 * mem::size_of::<f32>() as i32,
                );
                self.context.active_texture(glow::TEXTURE0 + 1);
                self.context.bind_texture(glow::TEXTURE_2D, Some(atlas_tex.id()));
                self.context.draw_arrays(glow::TRIANGLES, 0, 3);
                self.context.flush();
            }

            let sub = ImgVec::new(vec![RGBA8::new(255, 255, 255, 255); 16 * 16], 16, 16);
            let _ = atlas_tex.update(&self.context, ImageSource::Rgba(sub.as_ref()), 4, 4, self.is_opengles_2_0);

            unsafe {
                self.context.active_texture(glow::TEXTURE0 + 1);
                self.context.bind_texture(glow::TEXTURE_2D, Some(atlas_tex.id()));
                self.context.draw_arrays(glow::TRIANGLES, 0, 3);
                self.context.flush();
                self.context.finish();

                self.context.disable_vertex_attrib_array(0);
                self.context.disable_vertex_attrib_array(1);
                self.context.bind_vertex_array(None);
                self.context.bind_buffer(glow::ARRAY_BUFFER, None);
                self.context.active_texture(glow::TEXTURE0 + 1);
                self.context.bind_texture(glow::TEXTURE_2D, None);
                self.context.active_texture(glow::TEXTURE0);
                self.context.bind_texture(glow::TEXTURE_2D, None);
            }
            program.unbind();
        }

        Framebuffer::unbind(&self.context);
        drop(fbo);
        atlas_tex.delete(&self.context);
        dst_tex.delete(&self.context);
        self.reset_state_cache();
        self.check_error("warm_busy_subimage_blitter");
    }
}

impl Renderer for OpenGl {
    type Image = GlTexture;
    type NativeTexture = <glow::Context as glow::HasContext>::Texture;
    type ExternalTexture = <glow::Context as glow::HasContext>::Texture;
    type RenderOutput = ();
    type CommandBuffer = ();

    fn set_size(&mut self, width: u32, height: u32, _dpi: f32) {
        self.view[0] = width as f32;
        self.view[1] = height as f32;

        self.screen_view = self.view;

        unsafe {
            self.context.viewport(0, 0, width as i32, height as i32);
        }
    }

    fn get_native_texture(&self, image: &Self::Image) -> Result<Self::NativeTexture, ErrorKind> {
        Ok(image.id())
    }

    fn render(
        &mut self,
        _output: impl Into<Self::RenderOutput>,
        images: &mut ImageStore<Self::Image>,
        verts: &[Vertex],
        commands: Vec<Command>,
    ) {
        #[cfg(feature = "quack-qa-render-detail")]
        let _cpu = Measure::new(Span::Flush);
        #[cfg(feature = "quack-qa-render-detail")]
        if render_qa::active() {
            let mut counts = [0u64; render_qa::COUNTERS.len()];
            counts[Counter::Flushes as usize] = 1;
            counts[Counter::Commands as usize] = commands.len() as u64;
            counts[Counter::Vertices as usize] = verts.len() as u64;
            let source_in = CompositeOperationState::new(crate::CompositeOperation::SourceIn);
            let mut offscreen = matches!(self.current_render_target, RenderTarget::Image(_));
            for cmd in &commands {
                counts[Counter::Textured as usize] += u64::from(cmd.image.is_some());
                counts[Counter::Glyphs as usize] += u64::from(cmd.glyph_texture.image_id().is_some());
                if let CommandType::SetRenderTarget(target) = &cmd.cmd_type {
                    offscreen = matches!(target, RenderTarget::Image(_));
                    if let RenderTarget::Image(id) = target {
                        counts[Counter::OffscreenTargets as usize] += 1;
                        if let Some(texture) = images.get(*id) {
                            let info = texture.info();
                            counts[Counter::OffscreenPixels as usize] +=
                                (info.width() * info.height()) as u64;
                        }
                    }
                }
                if offscreen && cmd.composite_operation == source_in {
                    counts[Counter::SourceInOffscreen as usize] += 1;
                }
                if matches!(cmd.cmd_type, CommandType::RenderFilteredImage { .. }) {
                    counts[Counter::Filtered as usize] += 1;
                }
            }
            render_qa::note(counts);
        }
        self.reset_state_cache();
        self.current_program = Self::DEFAULT_SHADER.to_u8();
        self.current_program_needs_glyph_texture = false;
        let program = self.main_program();
        program.bind();
        program.set_tex(0);
        program.set_glyphtex(1);
        program.set_view(self.view);

        unsafe {
            self.context.enable(glow::CULL_FACE);

            self.context.cull_face(glow::BACK);
            self.context.front_face(glow::CCW);
            self.context.enable(glow::BLEND);
            self.context.disable(glow::DEPTH_TEST);
            self.context.disable(glow::SCISSOR_TEST);
            self.context.color_mask(true, true, true, true);
            self.context.stencil_mask(0xffff_ffff);
            self.context.stencil_op(glow::KEEP, glow::KEEP, glow::KEEP);
            self.context.stencil_func(glow::ALWAYS, 0, 0xffff_ffff);
            self.context.active_texture(glow::TEXTURE0);
            self.context.bind_texture(glow::TEXTURE_2D, None);
            self.context.active_texture(glow::TEXTURE0 + 1);
            self.context.bind_texture(glow::TEXTURE_2D, None);

            self.context.bind_vertex_array(self.vert_arr);

            let vertex_size = mem::size_of::<Vertex>();

            {
                #[cfg(feature = "quack-qa-render-detail")]
                let _cpu = Measure::new(Span::BufferData);
                let slot = self.vert_buff_cursor;
                self.vert_buff_cursor = (self.vert_buff_cursor + 1) % VERTEX_RING_LEN;
                let vert_buff = self.vert_buffs[slot];
                self.context.bind_buffer(glow::ARRAY_BUFFER, vert_buff);
                let vert_bytes = verts.align_to().1;
                if vert_buff.is_some() && !vert_bytes.is_empty() {
                    let cur_cap = self.vert_buff_caps[slot];
                    if vert_bytes.len() > cur_cap {
                        let new_cap =
                            Self::next_vertex_buffer_capacity(cur_cap, vert_bytes.len()).min(i32::MAX as usize);
                        self.context
                            .buffer_data_size(glow::ARRAY_BUFFER, new_cap as i32, glow::DYNAMIC_DRAW);
                        self.vert_buff_caps[slot] = new_cap;
                    }
                    self.context.buffer_sub_data_u8_slice(glow::ARRAY_BUFFER, 0, vert_bytes);
                }
            }

            self.context.enable_vertex_attrib_array(0);
            self.context.enable_vertex_attrib_array(1);

            self.context
                .vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, vertex_size as i32, 0);
            self.context.vertex_attrib_pointer_f32(
                1,
                2,
                glow::FLOAT,
                false,
                vertex_size as i32,
                2 * mem::size_of::<f32>() as i32,
            );
        }

        self.cached_tex0 = Some((glow::TEXTURE_2D, None));
        self.cached_tex1 = Some(None);
        self.active_tex_unit = Some(glow::TEXTURE0 + 1);

        self.check_error("render prepare");

        {
            #[cfg(feature = "quack-qa-render-detail")]
            let _cpu = Measure::new(Span::Commands);
            #[cfg(feature = "quack-qa-render-detail")]
            let mut cmd_idx: u32 = 0;
            for cmd in commands {
                #[cfg(feature = "quack-qa-render-detail")]
                let cmd_meta = if render_qa::active() {
                    let (kind, shader_type) = match &cmd.cmd_type {
                        CommandType::ConvexFill { params } => (1u8, params.shader_type.to_u8()),
                        CommandType::ConcaveFill { fill_params, .. } => (2u8, fill_params.shader_type.to_u8()),
                        CommandType::Stroke { params } => (3u8, params.shader_type.to_u8()),
                        CommandType::StencilStroke { params1, .. } => (4u8, params1.shader_type.to_u8()),
                        CommandType::Triangles { params } => (5u8, params.shader_type.to_u8()),
                        CommandType::ClearRect { .. } => (6u8, 255u8),
                        CommandType::SetRenderTarget(_) => (7u8, 255u8),
                        CommandType::RenderFilteredImage { .. } => (8u8, 255u8),
                    };
                    let mut cmd_verts: u32 = cmd
                        .drawables
                        .iter()
                        .map(|d| {
                            d.fill_verts.map_or(0, |(_, c)| c as u32)
                                + d.stroke_verts.map_or(0, |(_, c)| c as u32)
                        })
                        .sum();
                    cmd_verts += cmd.triangles_verts.map_or(0, |(_, c)| c as u32);
                    Some((
                        render_qa::now_ns(),
                        kind,
                        shader_type,
                        cmd.glyph_texture.image_id().is_some(),
                        cmd.image.is_some(),
                        cmd_verts,
                    ))
                } else {
                    None
                };

                self.set_composite_operation(cmd.composite_operation);

                match cmd.cmd_type {
                    CommandType::ConvexFill { ref params } => self.convex_fill(images, &cmd, params),
                    CommandType::ConcaveFill {
                        ref stencil_params,
                        ref fill_params,
                    } => self.concave_fill(images, &cmd, stencil_params, fill_params),
                    CommandType::Stroke { ref params } => self.stroke(images, &cmd, params),
                    CommandType::StencilStroke {
                        ref params1,
                        ref params2,
                    } => self.stencil_stroke(images, &cmd, params1, params2),
                    CommandType::Triangles { ref params } => self.triangles(images, &cmd, params),
                    CommandType::ClearRect { color } => {
                        if let Some((start, _)) = cmd.triangles_verts {
                            let x = verts[start].x as _;
                            let y = verts[start].y as _;
                            let width = verts[start + 1].x as u32 - x;
                            let height = verts[start + 1].y as u32 - y;
                            self.clear_rect(x, y, width, height, color);
                        }
                    }
                    CommandType::SetRenderTarget(target) => {
                        self.set_target(images, target);
                        self.main_program().set_view(self.view);
                    }
                    CommandType::RenderFilteredImage { target_image, filter } => {
                        self.render_filtered_image(images, cmd, target_image, filter)
                    }
                }

                #[cfg(feature = "quack-qa-render-detail")]
                {
                    if let Some((Some(start_ns), kind, shader_type, has_glyph, has_image, cmd_verts)) = cmd_meta {
                        if let Some(end_ns) = render_qa::now_ns() {
                            render_qa::record_command(SlowestCommand {
                                index: cmd_idx,
                                kind,
                                shader_type,
                                has_glyph,
                                has_image,
                                verts: cmd_verts,
                                cpu_ns: end_ns.saturating_sub(start_ns),
                            });
                        }
                    }
                    cmd_idx = cmd_idx.saturating_add(1);
                }
            }
        }

        unsafe {
            self.context.disable_vertex_attrib_array(0);
            self.context.disable_vertex_attrib_array(1);
            self.context.bind_vertex_array(None);

            self.context.disable(glow::CULL_FACE);
            self.context.bind_buffer(glow::ARRAY_BUFFER, None);
            self.context.bind_texture(glow::TEXTURE_2D, None);
        }

        self.main_program().unbind();
        self.invalidate_ephemeral_attachments();
        self.reset_state_cache();

        self.check_error("render done");
    }

    fn alloc_image(&mut self, info: ImageInfo) -> Result<Self::Image, ErrorKind> {
        #[cfg(feature = "quack-qa-render-detail")]
        let _cpu = Measure::new(Span::TextureAlloc);
        #[cfg(feature = "quack-qa-render-detail")]
        if render_qa::active() {
            let mut counts = [0; render_qa::COUNTERS.len()];
            counts[Counter::TextureAllocations as usize] = 1;
            counts[Counter::TextureAllocPixels as usize] = (info.width() * info.height()) as u64;
            render_qa::note(counts);
        }
        self.invalidate_texture_cache();
        Self::Image::new(&self.context, info, self.is_opengles_2_0)
    }

    fn create_image_from_native_texture(
        &mut self,
        native_texture: Self::NativeTexture,
        info: ImageInfo,
    ) -> Result<Self::Image, ErrorKind> {
        Ok(Self::Image::new_from_native_texture(native_texture, info, false))
    }

    fn create_image_from_external_texture(
        &mut self,
        native_texture: Self::ExternalTexture,
        info: ImageInfo,
    ) -> Result<Self::Image, ErrorKind> {
        Ok(Self::Image::new_from_native_texture(native_texture, info, true))
    }

    fn update_image(
        &mut self,
        image: &mut Self::Image,
        data: ImageSource,
        x: usize,
        y: usize,
    ) -> Result<(), ErrorKind> {
        #[cfg(feature = "quack-qa-render-detail")]
        let _cpu = Measure::new(Span::TextureUpload);
        #[cfg(feature = "quack-qa-render-detail")]
        if render_qa::active() {
            let mut counts = [0; render_qa::COUNTERS.len()];
            let size = data.dimensions();
            let pixels = (size.width * size.height) as u64;
            counts[Counter::TextureUploads as usize] = 1;
            counts[Counter::TextureUploadPixels as usize] = pixels;
            if matches!(data, ImageSource::Gray(_)) {
                counts[Counter::GrayUploadPixels as usize] = pixels;
            }
            render_qa::note(counts);
        }
        self.invalidate_texture_cache();
        image.update(&self.context, data, x, y, self.is_opengles_2_0)
    }

    fn delete_image(&mut self, image: Self::Image, image_id: ImageId) {
        #[cfg(feature = "quack-qa-render-detail")]
        let _cpu = Measure::new(Span::DeleteImage);
        #[cfg(feature = "quack-qa-render-detail")]
        render_qa::increment(Counter::DeletedImages);
        self.invalidate_texture_cache();
        // Per OpenGL ES 3.0 §4.4.1, deleting the currently bound FBO implicitly rebinds
        // default framebuffer 0; mirror that reset so we never invalidate STENCIL_ATTACHMENT on FBO 0.
        if self.current_render_target == RenderTarget::Image(image_id) {
            self.current_render_target = RenderTarget::Screen;
        }
        self.framebuffers.remove(&image_id);
        image.delete(&self.context);
    }

    fn screenshot(&mut self) -> Result<ImgVec<RGBA8>, ErrorKind> {
        //let mut image = image::RgbaImage::new(self.view[0] as u32, self.view[1] as u32);
        let w = self.view[0] as usize;
        let h = self.view[1] as usize;

        let mut image = ImgVec::new(
            vec![
                RGBA8 {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255
                };
                w * h
            ],
            w,
            h,
        );

        unsafe {
            self.context.read_pixels(
                0,
                0,
                self.view[0] as i32,
                self.view[1] as i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(image.buf_mut().align_to_mut().1)),
            );
        }

        // OpenGL readback is bottom-up. Swap rows inside the tightly packed
        // image to avoid a second full-size allocation for every captured frame.
        for y in 0..h / 2 {
            let bottom = (h - 1 - y) * w;
            let (upper, lower) = image.buf_mut().split_at_mut(bottom);
            upper[y * w..(y + 1) * w].swap_with_slice(&mut lower[..w]);
        }

        Ok(image)
    }
}

impl SurfacelessRenderer for OpenGl {
    fn render_surfaceless(&mut self, images: &mut ImageStore<Self::Image>, verts: &[Vertex], commands: Vec<Command>) {
        self.render((), images, verts, commands)
    }
}

impl Drop for OpenGl {
    fn drop(&mut self) {
        if let Some(vert_arr) = self.vert_arr {
            unsafe {
                self.context.delete_vertex_array(vert_arr);
            }
        }

        for vert_buff in self.vert_buffs.into_iter().flatten() {
            unsafe {
                self.context.delete_buffer(vert_buff);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::renderer::Void;

    fn gl_version(major: u32, minor: u32, is_embedded: bool) -> glow::Version {
        glow::Version {
            major,
            minor,
            is_embedded,
            revision: None,
            vendor_info: String::new(),
        }
    }

    #[test]
    fn detect_invalidate_framebuffer_respects_gles_and_gl_versions() {
        assert!(!OpenGl::detect_invalidate_framebuffer(
            true,
            &gl_version(2, 0, true),
            false
        ));
        assert!(!OpenGl::detect_invalidate_framebuffer(
            true,
            &gl_version(3, 0, true),
            true
        ));
        assert!(!OpenGl::detect_invalidate_framebuffer(
            false,
            &gl_version(2, 0, true),
            true
        ));
        assert!(OpenGl::detect_invalidate_framebuffer(
            false,
            &gl_version(3, 0, true),
            false
        ));
        assert!(OpenGl::detect_invalidate_framebuffer(
            false,
            &gl_version(3, 2, true),
            false
        ));
        assert!(!OpenGl::detect_invalidate_framebuffer(
            false,
            &gl_version(4, 2, false),
            false
        ));
        assert!(OpenGl::detect_invalidate_framebuffer(
            false,
            &gl_version(4, 2, false),
            true
        ));
        assert!(OpenGl::detect_invalidate_framebuffer(
            false,
            &gl_version(4, 3, false),
            false
        ));
        assert!(OpenGl::detect_invalidate_framebuffer(
            false,
            &gl_version(4, 6, false),
            false
        ));
    }

    #[test]
    fn invalidate_attachments_follow_khronos_fbo_rules() {
        assert_eq!(
            OpenGl::invalidate_attachments_for_target(RenderTarget::Screen, false),
            &[glow::DEPTH, glow::STENCIL]
        );
        assert_eq!(
            OpenGl::invalidate_attachments_for_target(RenderTarget::Screen, true),
            &[glow::DEPTH_ATTACHMENT, glow::STENCIL_ATTACHMENT]
        );

        let mut store = ImageStore::new();
        let mut void_renderer = Void;
        let image_id = store
            .alloc(
                &mut void_renderer,
                ImageInfo::new(ImageFlags::empty(), 1, 1, PixelFormat::Rgba8),
            )
            .unwrap();
        assert_eq!(
            OpenGl::invalidate_attachments_for_target(RenderTarget::Image(image_id), false),
            &[glow::STENCIL_ATTACHMENT]
        );
        assert_eq!(
            OpenGl::invalidate_attachments_for_target(RenderTarget::Image(image_id), true),
            &[glow::STENCIL_ATTACHMENT]
        );
    }

    #[test]
    fn eager_startup_shaders_cover_default_and_five_core_variants() {
        assert_eq!(
            OpenGl::EAGER_SHADERS_WITHOUT_GLYPH.len() + OpenGl::EAGER_SHADERS_WITH_GLYPH.len(),
            5
        );
        assert!(OpenGl::EAGER_SHADERS_WITHOUT_GLYPH.contains(&OpenGl::DEFAULT_SHADER));
        assert!(OpenGl::EAGER_SHADERS_WITH_GLYPH.contains(&OpenGl::DEFAULT_SHADER));
        for shader in [
            ShaderType::FillGradient,
            ShaderType::FillImage,
            ShaderType::Stencil,
            ShaderType::FillImageGradient,
            ShaderType::FilterImage,
            ShaderType::FillColor,
            ShaderType::TextureCopyUnclipped,
            ShaderType::FillColorUnclipped,
            ShaderType::FillGradientConic,
            ShaderType::FillImageGradientConic,
            ShaderType::FilterImageColorMatrix,
        ] {
            assert!((shader.to_u8() as usize) < 11);
        }
    }

    #[test]
    fn vertex_buffer_ring_capacity_rounds_up_without_shrinking() {
        assert_eq!(
            OpenGl::next_vertex_buffer_capacity(0, 0),
            INITIAL_VERTEX_BUFFER_BYTES
        );
        assert_eq!(
            OpenGl::next_vertex_buffer_capacity(INITIAL_VERTEX_BUFFER_BYTES, 16 * 1024),
            INITIAL_VERTEX_BUFFER_BYTES
        );
        assert_eq!(
            OpenGl::next_vertex_buffer_capacity(
                INITIAL_VERTEX_BUFFER_BYTES,
                INITIAL_VERTEX_BUFFER_BYTES,
            ),
            INITIAL_VERTEX_BUFFER_BYTES
        );
        assert_eq!(
            OpenGl::next_vertex_buffer_capacity(
                INITIAL_VERTEX_BUFFER_BYTES,
                INITIAL_VERTEX_BUFFER_BYTES + 1,
            ),
            INITIAL_VERTEX_BUFFER_BYTES * 2
        );
        assert_eq!(
            OpenGl::next_vertex_buffer_capacity(
                INITIAL_VERTEX_BUFFER_BYTES,
                INITIAL_VERTEX_BUFFER_BYTES * 3,
            ),
            INITIAL_VERTEX_BUFFER_BYTES * 4
        );
        assert_eq!(
            OpenGl::next_vertex_buffer_capacity(
                INITIAL_VERTEX_BUFFER_BYTES * 4,
                INITIAL_VERTEX_BUFFER_BYTES * 2,
            ),
            INITIAL_VERTEX_BUFFER_BYTES * 4
        );
    }
}
