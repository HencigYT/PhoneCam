//! The camera picture: a `SurfaceTexture` on an external GL texture, drawn under the controls.

use crate::camera;
use crate::config::Size;
use crate::java::{Object, call, java};
use eframe::glow::{self, HasContext};
use jni::objects::{JFloatArray, JObject};
use jni::{JValue, jni_sig, jni_str};

const TEXTURE_EXTERNAL_OES: u32 = 0x8D65;

const VERTEX: &str = "#version 300 es
uniform mat4 matrix;
uniform int turns;
out vec2 uv;
void main() {
    vec2 p = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1));
    gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
    // The matrix gives the picture upright for the natural orientation; turn it with the display.
    if (turns == 1) p = vec2(p.y, 1.0 - p.x);
    else if (turns == 2) p = 1.0 - p;
    else if (turns == 3) p = vec2(1.0 - p.y, p.x);
    uv = (matrix * vec4(p, 0.0, 1.0)).xy;
}";

const FRAGMENT: &str = "#version 300 es
#extension GL_OES_EGL_image_external_essl3 : require
precision mediump float;
uniform samplerExternalOES picture;
in vec2 uv;
out vec4 color;
void main() {
    color = vec4(texture(picture, uv).rgb, 1.0);
}";

pub struct Preview {
    program: glow::Program,
    vertex_array: glow::VertexArray,
    texture: glow::Texture,
    matrix: Option<glow::UniformLocation>,
    turns: Option<glow::UniformLocation>,
    surface_texture: Object,
    surface: Object,
}

fn program(gl: &glow::Context) -> Result<glow::Program, String> {
    // SAFETY: plain GL calls on the context egui made current on this thread.
    unsafe {
        let program = gl.create_program()?;
        for (kind, source) in [
            (glow::VERTEX_SHADER, VERTEX),
            (glow::FRAGMENT_SHADER, FRAGMENT),
        ] {
            let shader = gl.create_shader(kind)?;
            gl.shader_source(shader, source);
            gl.compile_shader(shader);
            if !gl.get_shader_compile_status(shader) {
                return Err(gl.get_shader_info_log(shader));
            }
            gl.attach_shader(program, shader);
            gl.delete_shader(shader);
        }
        gl.link_program(program);
        if !gl.get_program_link_status(program) {
            return Err(gl.get_program_info_log(program));
        }
        Ok(program)
    }
}

impl Preview {
    /// Must be called with the GL context of `gl` current.
    pub fn new(gl: &glow::Context) -> Result<Self, String> {
        let program = program(gl)?;
        // SAFETY: plain GL calls on the context egui made current on this thread.
        let (vertex_array, texture, matrix, turns) = unsafe {
            let texture = gl.create_texture()?;
            gl.bind_texture(TEXTURE_EXTERNAL_OES, Some(texture));
            for (name, value) in [
                (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
            ] {
                gl.tex_parameter_i32(TEXTURE_EXTERNAL_OES, name, value as i32);
            }
            gl.bind_texture(TEXTURE_EXTERNAL_OES, None);
            (
                gl.create_vertex_array()?,
                texture,
                gl.get_uniform_location(program, "matrix"),
                gl.get_uniform_location(program, "turns"),
            )
        };
        let (listener, handler) = camera::frame_listener()?;
        let (surface_texture, surface) = java(|env, _| {
            let surface_texture = env.new_object(
                jni_str!("android/graphics/SurfaceTexture"),
                jni_sig!("(I)V"),
                &[JValue::from(texture.0.get() as i32)],
            )?;
            call!(
                env,
                &surface_texture,
                "setOnFrameAvailableListener",
                "(Landroid/graphics/SurfaceTexture$OnFrameAvailableListener;Landroid/os/Handler;)V",
                listener.as_obj(),
                handler.as_obj()
            )?;
            let surface = env.new_object(
                jni_str!("android/view/Surface"),
                jni_sig!("(Landroid/graphics/SurfaceTexture;)V"),
                &[JValue::from(&surface_texture)],
            )?;
            Ok((
                env.new_global_ref(&surface_texture)?,
                env.new_global_ref(&surface)?,
            ))
        })?;
        Ok(Self {
            program,
            vertex_array,
            texture,
            matrix,
            turns,
            surface_texture,
            surface,
        })
    }

    /// The `android.view.Surface` the camera draws into.
    pub fn surface(&self) -> &Object {
        &self.surface
    }

    /// The size of the camera's pictures; before a camera session is made.
    pub fn set_size(&self, (width, height): Size) {
        crate::java::best_effort("preview size", |env, _| {
            call!(
                env,
                self.surface_texture.as_obj(),
                "setDefaultBufferSize",
                "(II)V",
                width as i32,
                height as i32
            )?
            .v()
        });
    }

    /// Takes the newest picture and fills the viewport with it. GL thread only.
    pub fn paint(&self, gl: &glow::Context, display_degrees: u32) {
        let matrix = java(|env, _| {
            call!(env, self.surface_texture.as_obj(), "updateTexImage", "()V")?;
            let array: JFloatArray = env.new_float_array(16)?;
            call!(
                env,
                self.surface_texture.as_obj(),
                "getTransformMatrix",
                "([F)V",
                AsRef::<JObject>::as_ref(&array)
            )?;
            let mut matrix = [0.0; 16];
            array.get_region(env, 0, &mut matrix)?;
            Ok(matrix)
        });
        let Ok(matrix) = matrix else { return };
        // SAFETY: plain GL calls on the current context; egui_glow restores its own state afterwards.
        unsafe {
            gl.use_program(Some(self.program));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(TEXTURE_EXTERNAL_OES, Some(self.texture));
            gl.uniform_matrix_4_f32_slice(self.matrix.as_ref(), false, &matrix);
            gl.uniform_1_i32(self.turns.as_ref(), (display_degrees / 90) as i32);
            gl.bind_vertex_array(Some(self.vertex_array));
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            gl.bind_vertex_array(None);
            gl.bind_texture(TEXTURE_EXTERNAL_OES, None);
        }
    }
}
