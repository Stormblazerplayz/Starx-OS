//! Rounded window corners, applied per element rather than per frame.
//!
//! The obvious way to do this is to take over `render_output`, set
//! `GlesFrame::override_default_tex_program` once, and draw every element
//! through it. That is what DESIGN.md used to say and it does not work here:
//! `render_output` is used by the *winit* backend and by `capture()`, which is
//! the screenshot verb — the ISO's real frame goes through
//! `DrmCompositor::render_frame`, which owns its frame and hands out no hook.
//! So a change made there would round the corners in development and in every
//! screenshot the checks read, and change nothing on a monitor.
//!
//! `RenderElement::draw` receives the frame, though, whoever is calling it. So
//! a wrapper element can set the override for the duration of its own draw and
//! clear it afterwards, and that works identically on both paths.
//!
//! Two details decide whether this reaches the screen at all:
//!
//!   * **`underlying_storage` returns `None`.** `DrmCompositor` promotes an
//!     element to a hardware plane when it can, scanning the client's buffer
//!     out directly — which skips composition, and with it this shader. The
//!     window would have square corners on the screen and round ones in the
//!     screenshot: the exact failure this module exists to avoid.
//!   * **`opaque_regions` is empty.** A rounded window is transparent at its
//!     corners. An element that claims to be opaque there tells the compositor
//!     it need not draw what is behind, and the corners fill with whatever was
//!     in the buffer last.
//!
//! On by default since it was looked at on a real scanout, with an A/B on the
//! same pixel (DESIGN.md, "Still open"); `STARX_ROUNDED=0` turns it off. See
//! `enabled()` for what it cost.

use smithay::backend::renderer::element::{Element, Id, Kind, RenderElement};
use smithay::backend::renderer::gles::{
    GlesError, GlesFrame, GlesRenderer, GlesTexProgram, Uniform, UniformName, UniformType,
};
use smithay::backend::renderer::utils::{CommitCounter, DamageSet, OpaqueRegions};
use smithay::utils::{Buffer as BufferCoords, Physical, Point, Rectangle, Scale, Transform};

/// How round, in logical pixels.
///
/// Taken from `shadow::RADIUS` rather than chosen here, because the shadow
/// under every window is drawn with the window's corner cut out of it. Two
/// numbers that merely agreed would be one edit away from a crescent of shadow
/// inside each corner, or wallpaper showing through where the shadow was
/// removed and the window no longer reaches. It is `radius.window` in
/// DESIGN.md, 18px, in one place.
pub const RADIUS: f32 = crate::shadow::RADIUS;

/// The default texture shader with a corner mask on the end.
///
/// Everything above the mask is smithay's own `texture.frag`, kept verbatim
/// including the `//_DEFINES_` line the renderer substitutes and the
/// EXTERNAL/NO_ALPHA/DEBUG_FLAGS branches — a custom shader replaces that file
/// wholesale, so anything dropped here is a feature silently lost.
const SHADER: &str = r#"#version 100

//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

precision mediump float;
#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

// The element's own destination size, the offset of that destination inside
// the window it belongs to, and the window's size. Three rather than one
// because a window is not one element: a client is free to build its content
// out of subsurfaces, and masking each of those against its own rectangle
// would round every one of them individually -- little rounded tiles inside a
// square window. The mask has to be the *window's* shape wherever a fragment
// happens to sit, so the fragment's position is converted into window space
// first.
uniform vec2 starx_size;
uniform vec2 starx_offset;
uniform vec2 starx_window;
uniform float starx_radius;

void main() {
    vec4 color = texture2D(tex, v_coords);

#if defined(NO_ALPHA)
    color = vec4(color.rgb, 1.0) * alpha;
#else
    color = color * alpha;
#endif

#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif

    // Distance from the rounded boundary, in pixels.
    //
    // `edge` is how far this fragment is from the nearest edge on each axis;
    // `over` is how far it reaches into the corner square. Away from a corner
    // one component of `over` is zero and the length is the straight-edge
    // distance, so the mask is 1 everywhere except the four corners.
    vec2 px = v_coords * starx_size + starx_offset;
    vec2 edge = min(px, starx_window - px);
    vec2 over = max(vec2(starx_radius) - edge, vec2(0.0));
    float dist = length(over);
    float mask = 1.0 - smoothstep(starx_radius - 1.0, starx_radius + 1.0, dist);

    gl_FragColor = color * mask;
}
"#;

/// Whether to round at all. Read once; an env var is not worth a syscall a frame.
///
/// On by default, and it was off until the cost was known rather than assumed.
/// Measured on the QEMU guest with a window actually on screen -- the first
/// attempt used `vm-test.py motion`, which opens the settings *panel*, a layer
/// surface this never touches, and so produced a comforting non-difference from
/// a desktop the feature does not affect. With a real window in the scene, two
/// runs each:
///
///     pointer sweep     off 265, 270     on 277, 251
///     sweep, compositor off 376, 387     on 380, 365
///
/// The ranges overlap and the best single sweep is a rounded one, so the extra
/// overdraw from reporting no opaque regions does not show above the noise on
/// two CPUs and software GL. `STARX_ROUNDED=0` turns it off.
pub fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(std::env::var("STARX_ROUNDED").as_deref(), Ok("0") | Ok("off"))
    })
}

/// Compile the shader. `None` if the driver will not have it, which is not
/// fatal: square corners are a disappointment, no desktop is a fault.
pub fn program(renderer: &mut GlesRenderer) -> Option<GlesTexProgram> {
    match renderer.compile_custom_texture_shader(
        SHADER,
        &[
            UniformName::new("starx_size", UniformType::_2f),
            UniformName::new("starx_offset", UniformType::_2f),
            UniformName::new("starx_window", UniformType::_2f),
            UniformName::new("starx_radius", UniformType::_1f),
        ],
    ) {
        Ok(p) => Some(p),
        Err(e) => {
            eprintln!("[starx] rounded corners unavailable: {e}");
            None
        }
    }
}

/// An element drawn through the corner shader.
#[derive(Debug)]
pub struct Rounded<E> {
    inner: E,
    program: GlesTexProgram,
    radius: f32,
    /// The window this element belongs to, in the same physical coordinates
    /// `draw` is handed. The mask is this shape, not the element's.
    window: Rectangle<i32, Physical>,
}

impl<E> Rounded<E> {
    pub fn new(
        inner: E,
        program: GlesTexProgram,
        radius: f32,
        window: Rectangle<i32, Physical>,
    ) -> Self {
        Self { inner, program, radius, window }
    }
}

impl<E: Element> Element for Rounded<E> {
    fn id(&self) -> &Id {
        self.inner.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }

    fn src(&self) -> Rectangle<f64, BufferCoords> {
        self.inner.src()
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        self.inner.location(scale)
    }

    fn transform(&self) -> Transform {
        self.inner.transform()
    }

    fn damage_since(&self, scale: Scale<f64>, commit: Option<CommitCounter>) -> DamageSet<i32, Physical> {
        self.inner.damage_since(scale, commit)
    }

    /// What the inner element says is opaque, *minus the four corners*.
    ///
    /// The corners are transparent now. An element that reports them opaque is
    /// telling the compositor not to bother drawing what is behind them, and
    /// the result is four little rectangles of stale buffer -- which is why this
    /// used to report nothing at all.
    ///
    /// Reporting nothing was safe and it was not free: with no opaque area, the
    /// compositor has to paint the wallpaper and then the window's shadow under
    /// *every pixel of every window*, on every frame, only to paint the window
    /// over them. On a machine that composes in software that is two thirds of
    /// the work of a frame spent on pixels nobody can see, and it is what held a
    /// window opening to about 35 frames a second (28 ms a frame, measured).
    ///
    /// So report the inside as opaque, in two overlapping rectangles that make a
    /// cross: the window with a corner's worth cut from its left and right
    /// sides, and the window with a corner's worth cut from its top and bottom.
    /// The four squares left out are exactly where the mask can make a pixel
    /// transparent. The cross is also pulled in by a pixel all round, because a
    /// window mid-animation is drawn at fractional sizes that round, and an edge
    /// pixel claimed opaque that is actually anti-aliased is a visible seam.
    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        let inner = self.inner.opaque_regions(scale);
        if inner.is_empty() {
            return OpaqueRegions::default();
        }
        let g = self.inner.geometry(scale);
        let w = self.window;
        let r = self.radius.ceil() as i32 + 1;
        let (cx, cy) = (w.size.w - 2 * r, w.size.h - 2);
        let (dx, dy) = (w.size.w - 2, w.size.h - 2 * r);
        if cx <= 0 || cy <= 0 || dx <= 0 || dy <= 0 {
            return OpaqueRegions::default();
        }
        // Absolute, because the window rectangle is; made local again at the end.
        let cross = [
            Rectangle::<i32, Physical>::new(
                Point::from((w.loc.x + r, w.loc.y + 1)),
                (cx, cy).into(),
            ),
            Rectangle::<i32, Physical>::new(
                Point::from((w.loc.x + 1, w.loc.y + r)),
                (dx, dy).into(),
            ),
        ];
        inner
            .into_iter()
            .flat_map(|o| {
                let abs = Rectangle::<i32, Physical>::new(o.loc + g.loc, o.size);
                cross.into_iter().filter_map(move |c| {
                    abs.intersection(c).map(|mut i| {
                        i.loc -= g.loc;
                        i
                    })
                })
            })
            .collect::<OpaqueRegions<_, _>>()
    }

    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }

    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl<E: RenderElement<GlesRenderer>> RenderElement<GlesRenderer> for Rounded<E> {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, BufferCoords>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), GlesError> {
        // Physical pixels throughout, so the radius is the same number of
        // screen pixels on every window rather than a fraction of each one's
        // texture. The offset places this element inside its window, which is
        // what lets a subsurface be masked by the window's corners instead of
        // growing four of its own.
        let offset = dst.loc - self.window.loc;
        frame.override_default_tex_program(
            self.program.clone(),
            vec![
                Uniform::new("starx_size", (dst.size.w as f32, dst.size.h as f32)),
                Uniform::new("starx_offset", (offset.x as f32, offset.y as f32)),
                Uniform::new(
                    "starx_window",
                    (self.window.size.w as f32, self.window.size.h as f32),
                ),
                Uniform::new("starx_radius", self.radius),
            ],
        );
        let drawn = self.inner.draw(frame, src, dst, damage, opaque_regions);
        // Cleared even when the draw failed: the override outlives this call
        // otherwise, and everything after it in the frame comes out rounded.
        frame.clear_tex_program_override();
        drawn
    }

    /// Never. See the module comment: letting this be scanned out on a plane
    /// bypasses composition and the shader with it, and the only place the
    /// difference shows is a real screen.
    fn underlying_storage(
        &self,
        _renderer: &mut GlesRenderer,
    ) -> Option<smithay::backend::renderer::element::UnderlyingStorage<'_>> {
        None
    }
}
