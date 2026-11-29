pub(crate) type Size = (u32, u32);

pub(crate) const MAX_PIXELS: u32 = 64_000_000;

/// Fits a source into the target and caps the output allocation even if the
/// caller has an enormous viewport or the source is only one pixel tall.
pub(crate) fn fit(source: Size, target: Size) -> Size {
    let (width, height) = (f64::from(source.0.max(1)), f64::from(source.1.max(1)));
    let max = f64::from(MAX_PIXELS);
    let scale = (f64::from(target.0.max(1)) / width)
        .min(f64::from(target.1.max(1)) / height)
        .min((max / (width * height)).sqrt());
    let w = (width * scale).clamp(1.0, max) as u32;
    let h = (height * scale).clamp(1.0, f64::from(MAX_PIXELS / w)) as u32;
    (w, h)
}
