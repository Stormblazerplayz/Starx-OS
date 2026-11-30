//! Drawing a window somewhere other than where it is, at a different size.
//!
//! smithay's `RescaleRenderElement` scales an element about a point by *one*
//! factor, which is enough for a window growing in place or an overview tile
//! (a uniform shrink about the right origin is also a move -- see `overview.rs`).
//! It is not enough for a window going from one shape to another: maximising a
//! 900x600 window to 1280x740 is 1.42 wide and 1.23 tall, and a single factor has
//! to pick one of them and leave the window the wrong shape for the whole flight.
//! Minimising into a 120x30 chip is worse.
//!
//! So this is the same wrapper with two factors and a shift. Everything about it
//! is the arithmetic `RescaleRenderElement` already does, done per axis, and then
//! moved: the element is scaled by `(sx, sy)` about `origin` and the result is
//! shifted by `shift`. Choosing `origin` as the window's own top-left makes the
//! three numbers read naturally -- `shift` is where the corner went, `(sx, sy)` is
//! how much bigger the window got -- and any rectangle-to-rectangle mapping is
//! exactly one `Warp`.
//!
//! The edges are rounded, not the corner and the size separately. A window
//! sliding along at a fraction of a pixel a frame would otherwise have its right
//! edge flicker between two columns as the rounding of its width and of its
//! position disagreed, which shows up as a shimmer down the side of every
//! animation.

use smithay::backend::renderer::element::{
    Element, Id, Kind, RenderElement, UnderlyingStorage,
};
use smithay::backend::renderer::utils::{CommitCounter, DamageSet, OpaqueRegions};
use smithay::backend::renderer::Renderer;
use smithay::utils::{Buffer as BufferCoords, Physical, Point, Rectangle, Scale, Size, Transform};

/// An element drawn scaled by `(sx, sy)` about `origin`, then moved by `shift`.
#[derive(Debug)]
pub struct Warp<E> {
    element: E,
    origin: Point<i32, Physical>,
    sx: f64,
    sy: f64,
    shift: Point<i32, Physical>,
}

impl<E: Element> Warp<E> {
    pub fn new(
        element: E,
        origin: Point<i32, Physical>,
        sx: f64,
        sy: f64,
        shift: Point<i32, Physical>,
    ) -> Self {
        // A zero or negative factor would make an empty rectangle the damage
        // tracker then has to reason about. The smallest a window is ever drawn
        // is a speck, not nothing.
        Self { element, origin, sx: sx.max(1.0e-3), sy: sy.max(1.0e-3), shift }
    }

    /// The rectangle a source rectangle (in the element's own physical
    /// coordinates, relative to `origin`) lands in, edges rounded.
    fn map(&self, r: Rectangle<i32, Physical>) -> Rectangle<i32, Physical> {
        let x0 = (r.loc.x as f64 * self.sx).round();
        let y0 = (r.loc.y as f64 * self.sy).round();
        let x1 = ((r.loc.x + r.size.w) as f64 * self.sx).round();
        let y1 = ((r.loc.y + r.size.h) as f64 * self.sy).round();
        Rectangle::new(
            Point::from((x0 as i32, y0 as i32)),
            Size::from(((x1 - x0) as i32, (y1 - y0) as i32)),
        )
    }
}

impl<E: Element> Element for Warp<E> {
    fn id(&self) -> &Id {
        self.element.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.element.current_commit()
    }

    fn src(&self) -> Rectangle<f64, BufferCoords> {
        self.element.src()
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        let mut g = self.element.geometry(scale);
        // Relative to the origin, scaled, and then put back and shifted.
        g.loc -= self.origin;
        let mut out = self.map(g);
        out.loc += self.origin + self.shift;
        out
    }

    fn transform(&self) -> Transform {
        self.element.transform()
    }

    /// Damage is in the element's own coordinates, so it scales and does not
    /// move -- the same rule `RescaleRenderElement` follows. Rounded outwards:
    /// damage that is a pixel too small leaves a pixel of the last frame behind.
    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        let factor = Scale::from((self.sx, self.sy));
        self.element
            .damage_since(scale, commit)
            .into_iter()
            .map(|rect| rect.to_f64().upscale(factor).to_i32_up())
            .collect::<DamageSet<_, _>>()
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        let factor = Scale::from((self.sx, self.sy));
        self.element
            .opaque_regions(scale)
            .into_iter()
            .map(|rect| rect.to_f64().upscale(factor).to_i32_round())
            .collect::<OpaqueRegions<_, _>>()
    }

    fn alpha(&self) -> f32 {
        self.element.alpha()
    }

    fn kind(&self) -> Kind {
        self.element.kind()
    }
}

impl<R: Renderer, E: RenderElement<R>> RenderElement<R> for Warp<E> {
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, BufferCoords>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), R::Error> {
        self.element.draw(frame, src, dst, damage, opaque_regions)
    }

    #[inline]
    fn underlying_storage(&self, renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        self.element.underlying_storage(renderer)
    }
}
